# Try native speech recognition

[Mercury documentation](INDEX.md)

## Purpose

Try local dictation and a custom wake phrase without a Python recognizer.

## Overview

On Windows and Linux, an experimental desktop build can run dictation, conversation
input and custom wake-phrase detection in-process on the CPU. It uses Candle and
Whisper base, without invoking the Python speech host or a separate Hermes install
for those tasks. System speech output, the macOS voice path, and the default backend
are unchanged. This does not remove Python from other Mercury features.

## Set up the model

1. Build with the [normal desktop prerequisites](../README.md#build-from-source)
   and the extra feature: `cargo build --locked --release -p hermes-desktop --features native-voice`.
2. Download these three files (about 280 MiB total) from the pinned
   [OpenAI Whisper base release](https://huggingface.co/openai/whisper-base/tree/e37978b90ca9030d5170a5c07aadb050351a65bb)
   into one directory. Verify the SHA-256 digests below with `Get-FileHash` on
   Windows or `sha256sum` on Linux.
3. Set `MERCURY_NATIVE_VOICE_MODEL` to that directory before launching the desktop,
   or put the files in `speech-models/whisper-base` under the desktop's active
   profile data directory. Mercury does not download the files itself.
4. In **Voice & Audio**, enable **Use experimental Rust speech recognition**.
   Verify dictation first. If you also want a wake phrase, type one, save voice
   settings, and turn on **Listen for a wake phrase**. Blank Language means
   English with this backend; set a language code such as `fr` to change it.

| File | SHA-256 |
| --- | --- |
| `config.json` | `a153c53883a6799b6f056b4a8d1a515c9926d03994682ba88a7616618d7da0c1` |
| `model.safetensors` | `07cadb9f25677c8d50df603e66a98fbd842cce45047139baeb16e6219a1e807b` |
| `tokenizer.json` | `27fc476bfe7f17299480be2273fc0608e4d5a99aba2ab5dec5374b4482d1a566` |

## What to expect

Only an explicitly enabled wake listener keeps the microphone open while idle.
A simple signal-level gate bounds the buffered audio and waits for a pause before
recognition. The first words must match the typed phrase, ignoring punctuation
and case. A phrase by itself opens a voice conversation; a command in the same
utterance is passed to the conversation. If you already have a draft, the command
is added without sending it. Wake capture stops for dictation and speech playback.

Audio is processed in memory for this path. No microphone recording or wake
transcript is uploaded by the recognizer. A command sent to the agent is handled
like any other message and may go to the configured model provider.
This is not a streaming recognizer. It does not listen during inference and can
miss quiet or very long utterances. An exact transcript match can still miss
names that Whisper spells differently. Turn off the experimental option to
restore the previous backend.

## Test it

- Model-independent: `cargo test --locked -p mercury-native-speech`.
- Desktop voice: `cargo test --locked -p hermes-desktop --features native-voice --lib voice::`.
- Recognizer probe: `cargo run --locked --release -p mercury-native-speech --example wake_probe -- MODEL_DIR "Hey Jerry" CLIP.pcm ...`.
  Use signed 16-bit little-endian mono PCM at 16 kHz. The probe reports each
  transcript, prefix match and inference time.

## Related docs

- [Run your first chat](first-chat.md)
- [Desktop verification](verification.md)

## Notes

The model stays in RAM while the experimental backend is enabled after first use. No GPU is needed.
