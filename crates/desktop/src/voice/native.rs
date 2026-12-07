//! Lifecycle and configuration for the experimental native recognizer.
use mercury_native_speech::Recognizer;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Default)]
pub(super) struct Worker(Arc<Mutex<Option<Recognizer>>>);

impl Worker {
    pub(super) fn model_dir(data: &Path) -> PathBuf {
        std::env::var_os("MERCURY_NATIVE_VOICE_MODEL")
            .map(PathBuf::from)
            .unwrap_or_else(|| data.join("speech-models").join("whisper-base"))
    }

    pub(super) fn check(data: &Path) -> Result<PathBuf, String> {
        let dir = Self::model_dir(data);
        if ["config.json", "model.safetensors", "tokenizer.json"]
            .iter()
            .all(|name| dir.join(name).is_file())
        {
            Ok(dir)
        } else {
            Err(format!(
                "Native voice needs the Whisper base model in {}. See the native voice setup guide.",
                dir.display()
            ))
        }
    }

    pub(super) fn transcribe(
        &self,
        data: &Path,
        language: &str,
        samples: &[i16],
        cancelled: &AtomicBool,
    ) -> Result<String, String> {
        let dir = Self::check(data)?;
        let mut cache = self.0.lock().map_err(|_| "Native speech worker stopped.")?;
        let stopped = || cancelled.load(Ordering::Acquire);
        if stopped() {
            return Ok(String::new());
        }
        if cache.is_none() {
            *cache = Some(
                Recognizer::load(&dir)
                    .map_err(|error| format!("Whisper model could not be loaded: {error:#}"))?,
            );
        }
        cache
            .as_mut()
            .expect("model just loaded")
            .transcribe(samples, language, stopped)
            .map_err(|error| format!("Native transcription failed: {error:#}"))
    }
}
