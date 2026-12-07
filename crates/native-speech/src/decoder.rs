//! Incremental decoder for Candle-format Whisper weights. Keys and values are
//! reused across emitted tokens; both caches reset at each audio window.
use candle_core::{Device, IndexOp, Result, Tensor};
use candle_nn::{LayerNorm, Module, ops::softmax_last_dim};
use candle_transformers::{
    models::whisper::Config,
    quantized_nn::{Embedding, Linear, layer_norm, linear, linear_no_bias},
    quantized_var_builder::VarBuilder,
};

struct Attention {
    query: Linear,
    key: Linear,
    value: Linear,
    out: Linear,
    heads: usize,
    cache: Option<(Tensor, Tensor)>,
}

impl Attention {
    fn load(n: usize, heads: usize, vb: VarBuilder) -> Result<Self> {
        Ok(Self {
            query: linear(n, n, vb.pp("q_proj"))?,
            key: linear_no_bias(n, n, vb.pp("k_proj"))?,
            value: linear(n, n, vb.pp("v_proj"))?,
            out: linear(n, n, vb.pp("out_proj"))?,
            heads,
            cache: None,
        })
    }

    fn heads(&self, x: Tensor) -> Result<Tensor> {
        let (batch, len, width) = x.dims3()?;
        x.reshape((batch, len, self.heads, width / self.heads))?
            .transpose(1, 2)
    }

    fn forward(
        &mut self,
        x: &Tensor,
        context: Option<&Tensor>,
        mask: Option<&Tensor>,
    ) -> Result<Tensor> {
        let width = x.dim(2)?;
        let scale = ((width / self.heads) as f64).powf(-0.25);
        let q = (self.heads(self.query.forward(x)?)? * scale)?;
        if context.is_none() || self.cache.is_none() {
            let from = context.unwrap_or(x);
            let k = (self.heads(self.key.forward(from)?)? * scale)?;
            let v = self.heads(self.value.forward(from)?)?.contiguous()?;
            self.cache = Some(if let Some((prev_k, prev_v)) = self.cache.as_ref() {
                // Only self-attention grows. Cross-attention projects the audio once.
                (
                    Tensor::cat(&[prev_k, &k], 2)?,
                    Tensor::cat(&[prev_v, &v], 2)?,
                )
            } else {
                (k, v)
            });
        }
        let (k, v) = self.cache.as_ref().expect("attention cache initialized");
        let scores = q.matmul(&k.transpose(2, 3)?)?;
        let scores = if let Some(mask) = mask {
            scores.broadcast_add(mask)?
        } else {
            scores
        };
        let values = softmax_last_dim(&scores)?
            .matmul(v)?
            .transpose(1, 2)?
            .flatten_from(2)?;
        self.out.forward(&values)
    }
}

struct Layer {
    causal: Attention,
    causal_norm: LayerNorm,
    cross: Attention,
    cross_norm: LayerNorm,
    mlp_in: Linear,
    mlp_out: Linear,
    mlp_norm: LayerNorm,
}

impl Layer {
    fn load(n: usize, heads: usize, vb: VarBuilder) -> Result<Self> {
        Ok(Self {
            causal: Attention::load(n, heads, vb.pp("self_attn"))?,
            causal_norm: layer_norm(n, 1e-5, vb.pp("self_attn_layer_norm"))?,
            cross: Attention::load(n, heads, vb.pp("encoder_attn"))?,
            cross_norm: layer_norm(n, 1e-5, vb.pp("encoder_attn_layer_norm"))?,
            mlp_in: linear(n, 4 * n, vb.pp("fc1"))?,
            mlp_out: linear(4 * n, n, vb.pp("fc2"))?,
            mlp_norm: layer_norm(n, 1e-5, vb.pp("final_layer_norm"))?,
        })
    }

    fn forward(&mut self, x: Tensor, audio: &Tensor, mask: Option<&Tensor>) -> Result<Tensor> {
        let causal = self
            .causal
            .forward(&self.causal_norm.forward(&x)?, None, mask)?;
        let x = (x + causal)?;
        let cross = self
            .cross
            .forward(&self.cross_norm.forward(&x)?, Some(audio), None)?;
        let x = (x + cross)?;
        let update = x
            .apply(&self.mlp_norm)?
            .apply(&self.mlp_in)?
            .gelu()?
            .apply(&self.mlp_out)?;
        x + update
    }
}

pub struct Decoder {
    tokens: Embedding,
    output: candle_core::quantized::QMatMul,
    positions: Tensor,
    layers: Vec<Layer>,
    norm: LayerNorm,
    mask: Tensor,
    offset: usize,
}

impl Decoder {
    pub fn load(vb: VarBuilder, config: &Config) -> Result<Self> {
        let n = config.d_model;
        let vocab = config.vocab_size;
        let positions = config.max_target_positions;
        let emb = vb.pp("embed_tokens");
        let masks = (0..positions)
            .flat_map(|i| (0..positions).map(move |j| if j > i { f32::NEG_INFINITY } else { 0.0 }))
            .collect::<Vec<_>>();
        Ok(Self {
            output: candle_core::quantized::QMatMul::from_arc(emb.get((vocab, n), "weight")?)?,
            tokens: Embedding::new(vocab, n, emb)?,
            positions: vb
                .get((positions, n), "embed_positions.weight")?
                .dequantize(vb.device())?,
            layers: (0..config.decoder_layers)
                .map(|i| {
                    Layer::load(
                        n,
                        config.decoder_attention_heads,
                        vb.pp(format!("layers.{i}")),
                    )
                })
                .collect::<Result<_>>()?,
            norm: layer_norm(n, 1e-5, vb.pp("layer_norm"))?,
            mask: Tensor::from_vec(masks, (positions, positions), vb.device())?,
            offset: 0,
        })
    }

    pub fn reset(&mut self) {
        self.offset = 0;
        for layer in &mut self.layers {
            layer.causal.cache = None;
            layer.cross.cache = None;
        }
    }

    pub fn forward(&mut self, tokens: &[u32], audio: &Tensor) -> Result<Tensor> {
        let start = self.offset;
        let end = start + tokens.len();
        let ids = Tensor::new(tokens, &Device::Cpu)?.unsqueeze(0)?;
        let positions = self.positions.narrow(0, start, tokens.len())?;
        let mut x = self.tokens.forward(&ids)?.broadcast_add(&positions)?;
        let mask = (tokens.len() > 1)
            .then(|| self.mask.i((start..end, 0..end)))
            .transpose()?;
        for layer in &mut self.layers {
            x = layer.forward(x, audio, mask.as_ref())?;
        }
        self.offset = end;
        self.norm.forward(&x)
    }

    pub fn logits(&self, x: &Tensor) -> Result<Tensor> {
        self.output.forward(x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use candle_transformers::models::whisper::quantized_model::Whisper;

    #[test]
    fn cached_hidden_states_match_full_prefix_and_reset() -> anyhow::Result<()> {
        let Some(dir) =
            std::env::var_os("MERCURY_TEST_WHISPER_MODEL").map(std::path::PathBuf::from)
        else {
            return Ok(());
        };
        let config: Config = serde_json::from_slice(&std::fs::read(dir.join("config.json"))?)?;
        let vb = VarBuilder::from_gguf(dir.join("model.gguf"), &Device::Cpu)?;
        let test_tokens = [50258u32, 50259, 50359, 50363, 1911, 24528, 13];
        let audio = Tensor::arange(0_u32, (12 * config.d_model) as u32, &Device::Cpu)?
            .to_dtype(candle_core::DType::F32)?
            .reshape((1, 12, config.d_model))?;
        let audio = (audio / (12 * config.d_model) as f64)?;
        let mut incremental = Decoder::load(vb.pp("model.decoder"), &config)?;
        let mut original = Whisper::load(&vb, config)?.decoder;
        let _ = incremental.forward(&test_tokens[..4], &audio)?;
        for at in 4..test_tokens.len() {
            let actual = incremental.forward(&test_tokens[at..=at], &audio)?;
            let ids = Tensor::new(&test_tokens[..=at], &Device::Cpu)?.unsqueeze(0)?;
            let expected = original.forward(&ids, &audio, true)?.narrow(1, at, 1)?;
            // Quantized GEMM tiles a token differently in the batched and
            // incremental paths, so compare hidden states with a tolerance.
            let error = (&actual - &expected)?
                .abs()?
                .mean_all()?
                .to_scalar::<f32>()?;
            assert!(error < 0.025, "token {at} average absolute error {error}");
        }
        incremental.reset();
        let first = incremental.forward(&test_tokens[..4], &audio)?;
        incremental.reset();
        let again = incremental.forward(&test_tokens[..4], &audio)?;
        assert_eq!(
            (&first - &again)?.abs()?.max_all()?.to_scalar::<f32>()?,
            0.0
        );
        let different_audio = (&audio * -1.0)?;
        incremental.reset();
        let actual = incremental.forward(&test_tokens[..4], &different_audio)?;
        let ids = Tensor::new(&test_tokens[..4], &Device::Cpu)?.unsqueeze(0)?;
        let expected = original.forward(&ids, &different_audio, true)?;
        let error = (&actual - &expected)?
            .abs()?
            .mean_all()?
            .to_scalar::<f32>()?;
        assert!(
            error < 0.025,
            "new utterance cross-attention error: {error}"
        );
        Ok(())
    }
}
