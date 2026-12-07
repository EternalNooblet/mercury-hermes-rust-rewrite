//! In-process Whisper on CPU. Model assets are supplied locally, never fetched by this crate.
use anyhow::{Context, Result, ensure};
use candle_core::{Device, IndexOp, Tensor};
use candle_nn::ops::softmax;
use candle_transformers::{
    models::whisper::{
        Config,
        quantized_model::{AudioEncoder, Whisper},
    },
    quantized_var_builder::VarBuilder,
};
use std::path::Path;
use tokenizers::Tokenizer;

mod decoder;
use decoder::Decoder;

pub const SAMPLE_RATE: usize = 16_000;
const WINDOW: usize = 30 * SAMPLE_RATE;
const HOP: usize = 160;
/// Whisper still sees leading speech followed by silence. For short clips,
/// avoid encoding the whole 30-second padding; never truncate actual audio.
const SHORT_CONTEXT_FRAMES: usize = 1600;
const FFT: usize = 400;
const SPECTRUM_BINS: usize = FFT / 2 + 1;

pub struct Recognizer {
    encoder: AudioEncoder,
    max_target_positions: usize,
    decoder: Decoder,
    tokenizer: Tokenizer,
    frontend: Frontend,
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
        let vb = VarBuilder::from_gguf(dir.join("model.gguf"), &Device::Cpu)?;
        let decoder = Decoder::load(vb.pp("model.decoder"), &config)?;
        let max_target_positions = config.max_target_positions;
        let encoder = Whisper::load(&vb, config)?.encoder;
        Ok(Self {
            encoder,
            max_target_positions,
            decoder,
            tokenizer,
            frontend: Frontend::new(),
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
        let mut lang = if code.is_empty() {
            None
        } else {
            ensure!(
                code.len() <= 3 && code.bytes().all(|b| b.is_ascii_lowercase()),
                "Use a Whisper language code, such as en or fr"
            );
            Some(
                self.tokenizer
                    .token_to_id(&format!("<|{code}|>"))
                    .with_context(|| format!("Whisper does not support language {code}"))?,
            )
        };
        let mut parts = Vec::new();
        for window in samples.chunks(WINDOW) {
            if cancelled() {
                break;
            }
            if too_quiet(window) {
                continue;
            }
            let pcm: Vec<_> = window.iter().map(|&s| f32::from(s) / 32768.0).collect();
            let cap = context_frames(pcm.len());
            let mel = self.frontend.log_mel(&pcm, cap)?;
            let features = self.encoder.forward(&mel, true)?;
            let language = if let Some(language) = lang {
                language
            } else {
                // In the pinned multilingual base tokenizer, language tokens are the
                // 99 entries after SOT. Resolve once, from the first non-silent window.
                self.decoder.reset();
                let hidden = self.decoder.forward(&[self.sot], &features)?;
                let logits = self.decoder.logits(&hidden)?.i(0)?.i(0)?;
                let start = self.sot + 1;
                let values = logits.narrow(0, start as usize, 99)?.to_vec1::<f32>()?;
                let best = values
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.total_cmp(b.1))
                    .context("Whisper returned no language scores")?
                    .0;
                let language = start + best as u32;
                lang = Some(language);
                language
            };
            let mut tokens = vec![self.sot, language, self.transcribe, self.no_timestamps];
            self.decoder.reset();
            let mut no_speech = 0.0;
            let mut sum_logprob = 0.0;
            // Limit the work of a looping decoder on noise or short clips.
            let max_tokens = (24 + pcm.len() * 7 / SAMPLE_RATE).min(self.max_target_positions / 2);
            for step in 0..max_tokens {
                if cancelled() {
                    return Ok(String::new());
                }
                let input = if step == 0 {
                    tokens.as_slice()
                } else {
                    &tokens[tokens.len() - 1..]
                };
                let hidden = self.decoder.forward(input, &features)?;
                if step == 0 {
                    let first = self.decoder.logits(&hidden.narrow(1, 0, 1)?)?.i(0)?.i(0)?;
                    no_speech = softmax(&first, 0)?
                        .i(self.no_speech as usize)?
                        .to_scalar::<f32>()?;
                }
                let last = self
                    .decoder
                    .logits(&hidden.narrow(1, input.len() - 1, 1)?)?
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
            if reject_no_speech(no_speech, sum_logprob, count) {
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

struct Frontend {
    filters: Vec<Vec<(usize, f32)>>,
    fft: std::sync::Arc<dyn rustfft::Fft<f32>>,
    hann: [f32; FFT],
}

impl Frontend {
    fn new() -> Self {
        Self {
            filters: mel_filters(80)
                .chunks_exact(SPECTRUM_BINS)
                .map(|band| {
                    band.iter()
                        .copied()
                        .enumerate()
                        .filter(|(_, weight)| *weight > 0.0)
                        .collect()
                })
                .collect(),
            fft: rustfft::FftPlanner::new().plan_fft_forward(FFT),
            hann: std::array::from_fn(|i| {
                0.5 * (1.0 - (i as f32 * std::f32::consts::TAU / FFT as f32).cos())
            }),
        }
    }

    fn log_mel(&self, pcm: &[f32], frames: usize) -> candle_core::Result<Tensor> {
        use rustfft::num_complex::Complex32;
        const FLOOR: f32 = -10.0;
        let bins = self.filters.len();
        let mut mel = vec![FLOOR; bins * frames];
        let mut buf = [Complex32::new(0.0, 0.0); FFT];
        let mut scratch = vec![Complex32::new(0.0, 0.0); self.fft.get_inplace_scratch_len()];
        let mut power = [0.0; SPECTRUM_BINS];
        let active = active_frames(pcm.len(), frames);
        let mut peak = FLOOR;
        for frame in 0..active {
            for (i, entry) in buf.iter_mut().enumerate() {
                let at = (frame * HOP + i) as isize - (FFT / 2) as isize;
                let signal = pcm.get(at.unsigned_abs()).copied().unwrap_or(0.0);
                *entry = Complex32::new(signal * self.hann[i], 0.0);
            }
            self.fft.process_with_scratch(&mut buf, &mut scratch);
            for (out, sample) in power.iter_mut().zip(buf.iter()) {
                *out = sample.norm_sqr();
            }
            for (band, weights) in self.filters.iter().enumerate() {
                let energy: f32 = weights.iter().map(|&(k, weight)| weight * power[k]).sum();
                let value = energy.max(1e-10).log10();
                mel[band * frames + frame] = value;
                peak = peak.max(value);
            }
        }
        for v in &mut mel {
            *v = (v.max(peak - 8.0) + 4.0) / 4.0;
        }
        Tensor::from_vec(mel, (1, bins, frames), &Device::Cpu)
    }
}

fn active_frames(samples: usize, frames: usize) -> usize {
    // A window stops needing an FFT once its left edge reaches the end of the audio.
    frames.min((samples + FFT / 2).div_ceil(HOP))
}

fn too_quiet(samples: &[i16]) -> bool {
    samples.iter().all(|sample| sample.unsigned_abs() < 32)
}

fn reject_no_speech(no_speech: f32, total_log_probability: f32, token_count: usize) -> bool {
    no_speech > 0.6 && total_log_probability / (token_count as f32) < -1.0
}

fn context_frames(samples: usize) -> usize {
    SHORT_CONTEXT_FRAMES
        .max(samples.div_ceil(HOP) + 25)
        .min(WINDOW / HOP)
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
        let linear_hz = mel.min(15.0) * (1000.0 / 15.0);
        let log_mel = (mel - 15.0).max(0.0);
        linear_hz * (log_mel * (6.4_f64.ln() / 27.0)).exp()
    }
    let max_mel = 15.0 + (8.0_f64.ln() / 6.4_f64.ln()) * 27.0;
    let edges: Vec<_> = (0..bins + 2)
        .map(|i| hz(max_mel * i as f64 / (bins + 1) as f64))
        .collect();
    edges
        .windows(3)
        .flat_map(|edge| {
            let (a, b, c) = (edge[0], edge[1], edge[2]);
            (0..SPECTRUM_BINS).map(move |k| {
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
    fn log_mel_matches_direct_transform_with_a_silence_tail() -> anyhow::Result<()> {
        // Two incommensurate tones and an impulse exercise interpolation across
        // bands, reflection at the left edge, and right-edge zero padding.
        let mut pcm: Vec<_> = (0..475)
            .map(|i| {
                let time = i as f64 / 16_000.0;
                (0.3 * (std::f64::consts::TAU * 437.0 * time).sin()
                    + 0.08 * (std::f64::consts::TAU * 2291.0 * time).cos()) as f32
            })
            .collect();
        pcm[474] = 0.9;
        let frames = 10;
        let actual = Frontend::new().log_mel(&pcm, frames)?.to_vec3::<f32>()?;
        let filters = mel_filters(80);
        let mut reference = vec![vec![0.0_f64; frames]; 80];
        let mut peak = -10.0_f64;
        for t in 0..frames {
            let mut power = [0.0; 201];
            for (bin, energy) in power.iter_mut().enumerate() {
                let mut re = 0.0;
                let mut im = 0.0;
                for n in 0..400 {
                    let at = (160 * t + n).abs_diff(200);
                    let signal = f64::from(*pcm.get(at).unwrap_or(&0.0));
                    let window = (std::f64::consts::PI * n as f64 / 400.0).sin().powi(2);
                    let angle = std::f64::consts::TAU * (bin * n) as f64 / 400.0;
                    re += signal * window * angle.cos();
                    im += signal * window * angle.sin();
                }
                *energy = re * re + im * im;
            }
            for (row, band) in reference.iter_mut().zip(filters.chunks_exact(201)) {
                let energy: f64 = power.iter().zip(band).map(|(p, w)| p * f64::from(*w)).sum();
                row[t] = energy.max(1e-10).log10();
                peak = peak.max(row[t]);
            }
        }
        for (band, (actual, expected)) in actual[0].iter().zip(reference).enumerate() {
            for (frame, (&actual, expected)) in actual.iter().zip(expected).enumerate() {
                let expected = 1.0 + 0.25 * expected.max(peak - 8.0);
                assert!(
                    (f64::from(actual) - expected).abs() < 0.0002,
                    "mel band {band}, frame {frame}: {actual}, expected {expected}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn neural_speech_sets_the_wake_command_without_false_matches() -> anyhow::Result<()> {
        let Some(dir) = std::env::var_os("MERCURY_TEST_WHISPER_MODEL") else {
            return Ok(());
        };
        let mut recognizer = Recognizer::load(Path::new(&dir))?;
        let config: Config =
            serde_json::from_slice(&std::fs::read(Path::new(&dir).join("config.json"))?)?;
        let eot = recognizer.eot as usize;
        let mut suppressed = vec![false; config.vocab_size];
        for id in config.suppress_tokens {
            suppressed[id as usize] = true;
        }
        suppressed[eot..].fill(true);
        suppressed[eot] = false;
        assert_eq!(recognizer.suppressed, suppressed);
        assert_eq!(recognizer.sot, 50258);
        assert_eq!(recognizer.max_target_positions, 448);
        let clips: &[(&[u8], &str, &str, Option<&str>)] = &[
            (
                include_bytes!("../tests/fixtures/1.pcm"),
                "en-US",
                "hey jerry turn down the volume",
                Some("turn down the volume"),
            ),
            (
                include_bytes!("../tests/fixtures/2.pcm"),
                "en",
                "terry open my notes",
                None,
            ),
            (
                include_bytes!("../tests/fixtures/3.pcm"),
                "",
                "i keep saying hey jerry but nothing happens",
                None,
            ),
        ];
        let normalize = |text: &str| {
            text.split(|ch: char| !ch.is_alphabetic())
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase()
        };
        for &(bytes, locale, spoken, command) in clips {
            let pcm: Vec<_> = bytes
                .chunks_exact(2)
                .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            let transcript = recognizer.transcribe(&pcm, locale, || false)?;
            assert!(
                normalize(&transcript).ends_with(spoken),
                "expected {spoken:?}, got {transcript:?}"
            );
            assert_eq!(
                wake_command("hey jerry", &transcript)
                    .map(normalize)
                    .as_deref(),
                command
            );
            assert_eq!(recognizer.transcribe(&pcm, locale, || true)?, "");
        }
        assert_eq!(recognizer.transcribe(&[0; 4096], "en", || false)?, "");
        assert!(
            recognizer
                .transcribe(&[0; 100], "invalid", || false)
                .is_err()
        );
        assert!(recognizer.transcribe(&[0; 100], "zz", || false).is_err());
        Ok(())
    }

    #[test]
    fn encoder_context_keeps_long_audio_and_avoids_excess_silence() {
        assert_eq!(context_frames(SAMPLE_RATE), SHORT_CONTEXT_FRAMES);
        assert_eq!(context_frames(18 * SAMPLE_RATE), 1825);
        assert_eq!(context_frames(WINDOW), WINDOW / HOP);
    }

    #[test]
    fn the_fft_stops_when_windows_only_contain_right_padding() {
        assert_eq!(active_frames(120, 10), 2);
        assert_eq!(active_frames(121, 10), 3);
        assert_eq!(active_frames(475, 10), 5);
        assert_eq!(active_frames(475, 2), 2);
    }

    #[test]
    fn near_silence_and_low_confidence_require_their_exact_thresholds() {
        assert!(too_quiet(&[0, 31, -31]));
        assert!(!too_quiet(&[32, 0]));
        assert!(!too_quiet(&[0, -32]));
        assert!(!too_quiet(&[i16::MIN]));

        assert!(reject_no_speech(0.61, -3.01, 3));
        assert!(!reject_no_speech(0.60, -3.01, 3));
        assert!(!reject_no_speech(0.61, -3.00, 3));
        assert!(!reject_no_speech(0.61, -2.99, 3));
        assert!(!reject_no_speech(0.1, -40.0, 4));
    }

    #[test]
    fn repeated_units_are_bounded() {
        assert_eq!(repetition_start(&[2, 4, 3, 2, 4, 3]), None);
        assert_eq!(repetition_start(&[1, 2, 3, 2, 3, 2, 3, 2, 3]), Some(3));
        assert_eq!(repetition_start(&[7, 7, 7]), None);
        assert_eq!(repetition_start(&[7, 7, 7, 7]), Some(1));
        for width in 1..=8 {
            let block: Vec<_> = (0..width).collect();
            let mut tokens = vec![99, 98];
            tokens.extend(block.repeat(4));
            assert_eq!(repetition_start(&tokens), Some(2 + width as usize));
        }
        let block: Vec<_> = (0..9).collect();
        assert_eq!(repetition_start(&block.repeat(4)), None);
    }

    #[test]
    fn slaney_filters_match_whisper_weights_across_the_spectrum() {
        let filters = mel_filters(80);
        assert_eq!(filters.len(), 80 * 201);
        // Sample the Slaney filters in OpenAI Whisper's mel_80 fixture at f572f216.
        for (band, bin, expected) in [
            (0, 1, 0.024_862_595),
            (13, 13, 0.025_880_683),
            (24, 23, 0.018_935_489),
            (24, 24, 0.005_927_106),
            (32, 32, 0.014_853_145),
            (53, 71, 0.008_880_467),
            (79, 186, 0.000_366_742),
            (79, 192, 0.003_164_712),
            (79, 199, 0.000_448_759),
        ] {
            let actual = filters[band * 201 + bin];
            assert!(
                (actual - expected).abs() < 1e-7,
                "band {band}, bin {bin}: {actual}"
            );
        }
        assert!(
            filters
                .chunks(201)
                .all(|band| band[0] == 0.0 && band.iter().any(|p| *p > 0.0))
        );
    }
}
