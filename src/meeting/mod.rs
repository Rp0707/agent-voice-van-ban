//! Real-time multi-speaker meeting transcription plugin layer for `tinyasr`.
//!
//! Bridges live meeting audio streams (48 kHz / 44.1 kHz / 16 kHz `s16le` or `f32le` mono/stereo tracks from Agent Bots)
//! to `tinyasr` with native `.gz` model loading, anti-aliased streaming resampling, zero-drop Auto-LID (`vi` / `en` / 75 langs),
//! meeting context/hotword biasing, and live transcript formatting for both human readers and LLM agents.

pub mod audio;
pub mod compact;
pub mod engine;
pub mod gzip;

pub use audio::{
    AudioConditioner, AudioSignalStats, PcmFormat, StreamingResampler, condition_batch_16k,
    decode_pcm_to_mono_f32, decode_wav_to_16k_mono_f32, i16_to_mono_f32,
};
pub use compact::{CompactOptions, CompactResult, compact_utterances, estimate_tokens, is_filler_only};
pub use engine::{
    ActivePartial, MODEL_CATALOG, MeetingContext, MeetingEvent, MeetingRoom, ModelPool, TimedWord,
    Utterance, format_timestamp_ms, join_words, json_escape,
};
pub use gzip::{decode_maybe_gz, decompress_gzip, is_gzip};
