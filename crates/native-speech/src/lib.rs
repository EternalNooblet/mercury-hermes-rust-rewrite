//! In-process Whisper on CPU. Model assets are supplied locally, never fetched by this crate.
use anyhow::{Context, Result, ensure};
use candle_core::{DType, Device, IndexOp, Tensor};
use candle_nn::{VarBuilder, ops::softmax};
use candle_transformers::models::whisper::{Config, audio, model::Whisper};
use std::path::Path;
use tokenizers::Tokenizer;

pub const SAMPLE_RATE: usize = 16_000;
const WINDOW: usize = 30 * SAMPLE_RATE;
const HOP: usize = 160;
const FFT: usize = 400;

pub struct Recognizer {
    model: Whisper,
    tokenizer: Tokenizer,
    filters: Vec<f32>,
    suppressed: Vec<bool>,
    sot: u32,
    eot: u32,
    transcribe: u32,
    no_timestamps: u32,
    no_speech: u32,
}

impl Recognizer {
    pub fn load(dir: &Path) -> Result<Self> {
        let config: Config = serde_json::from_slice(&std::fs::read(dir.join("config.json"))?)?;
        ensure!(
            config.num_mel_bins == 80
                && config.vocab_size == 51_865
                && config.d_model == 512
                && config.max_source_positions == 1500
                && config.max_target_positions == 448,
            "Expected the multilingual Whisper base model"
        );
        let tokenizer =
            Tokenizer::from_file(dir.join("tokenizer.json")).map_err(anyhow::Error::msg)?;
        let token = |t: &str| {
            tokenizer
                .token_to_id(t)
                .with_context(|| format!("Missing Whisper token {t}"))
        };
        // Use owned weights, so replacing a file on disk cannot invalidate a live mapping.
        let weights = std::fs::read(dir.join("model.safetensors"))?;
        let vb = VarBuilder::from_buffered_safetensors(weights, DType::F32, &Device::Cpu)?;
        let mut suppressed = vec![false; config.vocab_size];
        for &id in &config.suppress_tokens {
            if let Some(value) = suppressed.get_mut(id as usize) {
                *value = true;
            }
        }
        let no_timestamps = token("<|notimestamps|>")?;
        for value in suppressed.iter_mut().skip(no_timestamps as usize) {
            *value = true;
        }
        let eot = token("<|endoftext|>")?;
        // Only normal text and EOT may be generated in this mode.
        for value in suppressed.iter_mut().skip(eot as usize + 1) {
            *value = true;
        }
        ensure!(eot == 50_257, "Expected the Whisper base tokenizer");
        suppressed[eot as usize] = false;
        let (sot, transcribe, no_speech) = (
            token("<|startoftranscript|>")?,
            token("<|transcribe|>")?,
            token("<|nospeech|>").or_else(|_| token("<|nocaptions|>"))?,
        );
        Ok(Self {
            model: Whisper::load(&vb, config)?,
            tokenizer,
            filters: mel_filters(80),
            suppressed,
            sot,
            eot,
            transcribe,
            no_timestamps,
            no_speech,
        })
    }

    /// Mono 16 kHz PCM. Check cancellation between windows and decoding steps.
    pub fn transcribe(
        &mut self,
        samples: &[i16],
        locale: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<String> {
        let code = locale
            .trim()
            .split(['-', '_'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let code = if code.is_empty() { "en" } else { &code };
        ensure!(
            code.len() <= 3 && code.bytes().all(|b| b.is_ascii_lowercase()),
            "Use a Whisper language code, such as en or fr"
        );
        let lang = self
            .tokenizer
            .token_to_id(&format!("<|{code}|>"))
            .with_context(|| format!("Whisper does not support language {code}"))?;
        let mut parts = Vec::new();
        for window in samples.chunks(WINDOW) {
            if cancelled() {
                break;
            }
            if window.iter().all(|s| s.unsigned_abs() < 32) {
                continue;
            }
            let pcm: Vec<_> = window.iter().map(|&s| f32::from(s) / 32768.0).collect();
            let bins = self.model.config.num_mel_bins;
            let mel = audio::pcm_to_mel(&self.model.config, &pcm, &self.filters);
            let frames = mel.len() / bins;
            // Whisper base expects a 30-second window, zero-padded for short utterances.
            let mel = Tensor::from_vec(mel, (1, bins, frames), &Device::Cpu)?
                .narrow(2, 0, (WINDOW / HOP).min(frames))?
                .contiguous()?;
            let features = self.model.encoder.forward(&mel, true)?;
            let mut tokens = vec![self.sot, lang, self.transcribe, self.no_timestamps];
            let mut no_speech = 0.0;
            let mut sum_logprob = 0.0;
            // Limit the work of a looping decoder on noise or short clips.
            let max_tokens =
                (24 + pcm.len() * 7 / SAMPLE_RATE).min(self.model.config.max_target_positions / 2);
            for step in 0..max_tokens {
                if cancelled() {
                    return Ok(String::new());
                }
                let ids = Tensor::new(tokens.as_slice(), &Device::Cpu)?.unsqueeze(0)?;
                let hidden = self.model.decoder.forward(&ids, &features, step == 0)?;
                if step == 0 {
                    let first = self
                        .model
                        .decoder
                        .final_linear(&hidden.narrow(1, 0, 1)?)?
                        .i(0)?
                        .i(0)?;
                    no_speech = softmax(&first, 0)?
                        .i(self.no_speech as usize)?
                        .to_scalar::<f32>()?;
                }
                let last = self
                    .model
                    .decoder
                    .final_linear(&hidden.narrow(1, tokens.len() - 1, 1)?)?
                    .i(0)?
                    .i(0)?;
                let mut logits = last.to_vec1::<f32>()?;
                for (id, logit) in logits.iter_mut().enumerate() {
                    if self.suppressed[id] || (step == 0 && (id == self.eot as usize || id == 220))
                    {
                        *logit = f32::NEG_INFINITY;
                    }
                }
                let (next, peak) = logits
                    .iter()
                    .copied()
                    .enumerate()
                    .max_by(|a, b| a.1.total_cmp(&b.1))
                    .context("Whisper returned no scores")?;
                ensure!(peak.is_finite(), "Whisper returned invalid scores");
                sum_logprob -= logits.iter().map(|x| (x - peak).exp()).sum::<f32>().ln();
                if next as u32 == self.eot {
                    break;
                }
                tokens.push(next as u32);
                if let Some(repeat) = repetition_start(&tokens[4..]) {
                    tokens.truncate(4 + repeat);
                    break;
                }
            }
            let count = (tokens.len() - 4).max(1);
            if no_speech > 0.6 && sum_logprob / (count as f32) < -1.0 {
                continue;
            }
            let text = self
                .tokenizer
                .decode(&tokens[4..], true)
                .map_err(anyhow::Error::msg)?;
            if !text.trim().is_empty() {
                parts.push(text.trim().to_owned());
            }
        }
        Ok(parts.join(" "))
    }
}

// Stop a stuck decoder rather than repeating the same words until the token limit.
fn repetition_start(tokens: &[u32]) -> Option<usize> {
    let n = tokens.len();
    (1..=8).find_map(|width| {
        let tail = tokens.get(n.checked_sub(width * 4)?..)?;
        let unit = &tail[..width];
        (tail.chunks_exact(width).all(|part| part == unit)).then_some(n - width * 3)
    })
}

// Slaney-scaled, area-normalized triangular filters (Whisper's 80-bin frontend).
fn mel_filters(bins: usize) -> Vec<f32> {
    fn hz(mel: f64) -> f64 {
        if mel < 15.0 {
            mel * (200.0 / 3.0)
        } else {
            1000.0 * ((mel - 15.0) * (6.4_f64.ln() / 27.0)).exp()
        }
    }
    let max_mel = 15.0 + (8.0_f64.ln() / 6.4_f64.ln()) * 27.0;
    let edges: Vec<_> = (0..bins + 2)
        .map(|i| hz(max_mel * i as f64 / (bins + 1) as f64))
        .collect();
    edges
        .windows(3)
        .flat_map(|edge| {
            let (a, b, c) = (edge[0], edge[1], edge[2]);
            (0..=FFT / 2).map(move |k| {
                let f = k as f64 * SAMPLE_RATE as f64 / FFT as f64;
                (((f - a) / (b - a)).min((c - f) / (c - b)).max(0.0) * 2.0 / (c - a)) as f32
            })
        })
        .collect()
}

/// Match whole words at the start, ignoring punctuation/case. Return the remaining
/// command as originally transcribed, without the punctuation following the wake phrase.
pub fn wake_command<'a>(phrase: &str, transcript: &'a str) -> Option<&'a str> {
    fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
        text.split_inclusive(|ch: char| !ch.is_alphanumeric())
            .scan(0, |offset, chunk| {
                *offset += chunk.len();
                let word = chunk.trim_end_matches(|ch: char| !ch.is_alphanumeric());
                Some((*offset - (chunk.len() - word.len()), word))
            })
            .filter(|(_, word)| !word.is_empty())
    }
    let mut actual = words(transcript);
    let mut end = None;
    for (_, expected) in words(phrase) {
        let (at, observed) = actual.next()?;
        if expected.to_lowercase() != observed.to_lowercase() {
            return None;
        }
        end = Some(at);
    }
    Some(
        transcript[end?..]
            .trim_start_matches(|ch: char| !ch.is_alphanumeric())
            .trim_end(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_phrase_only_matches_whole_words_at_the_start() {
        assert_eq!(
            wake_command("Hey Jerry", "Hey, Jerry! Open my notes."),
            Some("Open my notes.")
        );
        assert_eq!(wake_command("hey jerry", "HEY JERRY."), Some(""));
        assert_eq!(wake_command("hey jerry", "Okay, hey Jerry."), None);
        assert_eq!(wake_command("hey jerry", "Hey Terry!"), None);
        assert_eq!(wake_command("hey jerry", "Hey Jerrys"), None);
        assert_eq!(wake_command(" ... ", "Hello"), None);
        assert_eq!(wake_command("Hé Jerry", "HÉ Jerry, ça va?"), Some("ça va?"));
    }

    #[test]
    fn repeated_units_are_bounded() {
        assert_eq!(repetition_start(&[2, 4, 3, 2, 4, 3]), None);
        assert_eq!(repetition_start(&[1, 2, 3, 2, 3, 2, 3, 2, 3]), Some(3));
    }

    #[test]
    fn slaney_filters_have_whisper_shape_and_expected_first_weight() {
        let filters = mel_filters(80);
        assert_eq!(filters.len(), 80 * 201);
        assert!((filters[1] - 0.02486).abs() < 0.0001, "{}", filters[1]);
        assert!(
            filters
                .chunks(201)
                .all(|band| band[0] == 0.0 && band.iter().any(|p| *p > 0.0))
        );
    }
}
