//! Real-time audio format conversion and anti-aliased streaming resampling to 16 kHz mono `f32`.
//!
//! Meeting platforms (WebRTC, Google Meet, Zoom, Teams, LiveKit, Discord) typically deliver 48 kHz
//! (or 44.1 kHz / 24 kHz / 8 kHz) 16-bit signed integer (`s16le`) or float (`f32le`) mono/stereo frames.

use alloc::vec::Vec;
#[cfg(not(feature = "std"))]
use crate::compat::F32Ext;
use crate::SAMPLE_RATE;

/// Wire PCM sample encoding coming from an Agent Bot or WebRTC audio track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcmFormat {
    /// 16-bit signed little-endian integer PCM (`i16` in `[-32768, 32767]`).
    S16Le,
    /// 32-bit IEEE float little-endian PCM (`f32` in `[-1.0, 1.0]`).
    F32Le,
}

impl PcmFormat {
    pub fn from_str_name(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("s16le")
            || s.eq_ignore_ascii_case("pcm16")
            || s.eq_ignore_ascii_case("i16")
            || s.eq_ignore_ascii_case("int16")
        {
            Some(Self::S16Le)
        } else if s.eq_ignore_ascii_case("f32le")
            || s.eq_ignore_ascii_case("f32")
            || s.eq_ignore_ascii_case("float32")
        {
            Some(Self::F32Le)
        } else {
            None
        }
    }

    pub fn bytes_per_sample(self) -> usize {
        match self {
            Self::S16Le => 2,
            Self::F32Le => 4,
        }
    }
}

/// Converts raw little-endian PCM bytes (`S16Le` or `F32Le`) with `channels` (`>= 1`) into mono `f32` in `[-1.0, 1.0]`.
pub fn decode_pcm_to_mono_f32(bytes: &[u8], format: PcmFormat, channels: u16) -> Vec<f32> {
    let ch = (channels.max(1)) as usize;
    let bps = format.bytes_per_sample();
    let frame_bytes = bps * ch;
    if frame_bytes == 0 || bytes.len() < frame_bytes {
        return Vec::new();
    }
    let frames = bytes.len() / frame_bytes;
    let mut out = Vec::with_capacity(frames);
    let inv_ch = 1.0f32 / (ch as f32);

    match format {
        PcmFormat::S16Le => {
            const SCALE: f32 = 1.0 / 32768.0;
            for f in bytes[..frames * frame_bytes].chunks_exact(frame_bytes) {
                if ch == 1 {
                    let s = i16::from_le_bytes([f[0], f[1]]);
                    out.push((s as f32) * SCALE);
                } else {
                    let mut sum = 0.0f32;
                    for c in f.chunks_exact(2) {
                        let s = i16::from_le_bytes([c[0], c[1]]);
                        sum += (s as f32) * SCALE;
                    }
                    out.push((sum * inv_ch).clamp(-1.0, 1.0));
                }
            }
        }
        PcmFormat::F32Le => {
            for f in bytes[..frames * frame_bytes].chunks_exact(frame_bytes) {
                if ch == 1 {
                    let v = f32::from_le_bytes([f[0], f[1], f[2], f[3]]);
                    out.push(if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 });
                } else {
                    let mut sum = 0.0f32;
                    for c in f.chunks_exact(4) {
                        let v = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                        if v.is_finite() {
                            sum += v;
                        }
                    }
                    out.push((sum * inv_ch).clamp(-1.0, 1.0));
                }
            }
        }
    }
    out
}

/// Converts mono/multi-channel `i16` samples directly into mono `f32` in `[-1.0, 1.0]`.
pub fn i16_to_mono_f32(samples: &[i16], channels: u16) -> Vec<f32> {
    let ch = (channels.max(1)) as usize;
    const SCALE: f32 = 1.0 / 32768.0;
    if ch == 1 {
        return samples.iter().map(|&s| (s as f32) * SCALE).collect();
    }
    let inv_ch = 1.0f32 / (ch as f32);
    samples
        .chunks_exact(ch)
        .map(|frame| {
            let sum: f32 = frame.iter().map(|&s| (s as f32) * SCALE).sum();
            (sum * inv_ch).clamp(-1.0, 1.0)
        })
        .collect()
}

/// Stateful streaming resampler that converts arbitrary input sample rates (`8000..=192000` Hz)
/// into `tinyasr::SAMPLE_RATE` (`16000` Hz) mono `f32` without clicks or phase discontinuities across chunks.
#[derive(Clone, Debug)]
pub struct StreamingResampler {
    src_rate: u32,
    // State for 48 kHz -> 16 kHz (5-tap FIR anti-aliasing decimation by 3)
    fir48_hist: [f32; 4],
    fir48_phase: usize,
    // State for 32 kHz -> 16 kHz (3-tap FIR anti-aliasing decimation by 2)
    fir32_hist: [f32; 2],
    fir32_phase: usize,
    // State for general box-integrating anti-aliased downsampler (`src_rate > 16000`)
    down_acc: f64,
    down_weight: f64,
    // State for fractional linear upsampler (`src_rate < 16000`)
    up_prev: Option<f32>,
    up_pos: f64,
    // Byte remainder when streaming unaligned raw PCM packets over TCP/WebSocket
    byte_rem: Vec<u8>,
}

impl StreamingResampler {
    pub fn new(src_rate: u32) -> Self {
        Self {
            src_rate: src_rate.clamp(4_000, 192_000),
            fir48_hist: [0.0; 4],
            fir48_phase: 0,
            fir32_hist: [0.0; 2],
            fir32_phase: 0,
            down_acc: 0.0,
            down_weight: 0.0,
            up_prev: None,
            up_pos: 0.0,
            byte_rem: Vec::new(),
        }
    }

    pub fn src_rate(&self) -> u32 {
        self.src_rate
    }

    pub fn set_src_rate(&mut self, src_rate: u32) {
        let clamped = src_rate.clamp(4_000, 192_000);
        if clamped != self.src_rate {
            *self = Self::new(clamped);
        }
    }

    /// Decodes raw PCM bytes (preserving any trailing unaligned bytes across packets) and resamples to 16 kHz mono `f32`.
    pub fn process_pcm_bytes(&mut self, bytes: &[u8], format: PcmFormat, channels: u16) -> Vec<f32> {
        let frame_bytes = format.bytes_per_sample() * (channels.max(1) as usize);
        if self.byte_rem.is_empty() && bytes.len() % frame_bytes == 0 {
            let mono = decode_pcm_to_mono_f32(bytes, format, channels);
            return self.process_mono_f32(&mono);
        }
        self.byte_rem.extend_from_slice(bytes);
        let usable = (self.byte_rem.len() / frame_bytes) * frame_bytes;
        if usable == 0 {
            return Vec::new();
        }
        let mono = decode_pcm_to_mono_f32(&self.byte_rem[..usable], format, channels);
        self.byte_rem.drain(..usable);
        self.process_mono_f32(&mono)
    }

    /// Resamples mono `f32` samples at `self.src_rate` to `16_000` Hz mono `f32`.
    pub fn process_mono_f32(&mut self, input: &[f32]) -> Vec<f32> {
        if input.is_empty() {
            return Vec::new();
        }
        if self.src_rate == SAMPLE_RATE {
            return input
                .iter()
                .map(|&v| if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 })
                .collect();
        }
        if self.src_rate == 48_000 {
            return self.process_48k(input);
        }
        if self.src_rate == 32_000 {
            return self.process_32k(input);
        }
        if self.src_rate > SAMPLE_RATE {
            self.process_downsample_box(input)
        } else {
            self.process_upsample_linear(input)
        }
    }

    /// Exact 3:1 decimation with 5-tap symmetric low-pass anti-aliasing filter `[0.1, 0.2, 0.4, 0.2, 0.1]`.
    fn process_48k(&mut self, input: &[f32]) -> Vec<f32> {
        let mut out = Vec::with_capacity(input.len() / 3 + 1);
        let mut h = self.fir48_hist;
        let mut phase = self.fir48_phase;

        for &raw in input {
            let x = if raw.is_finite() { raw.clamp(-1.0, 1.0) } else { 0.0 };
            if phase == 2 {
                let y = 0.1 * (h[0] + x) + 0.2 * (h[1] + h[3]) + 0.4 * h[2];
                out.push(y.clamp(-1.0, 1.0));
                phase = 0;
            } else {
                phase += 1;
            }
            h[0] = h[1];
            h[1] = h[2];
            h[2] = h[3];
            h[3] = x;
        }

        self.fir48_hist = h;
        self.fir48_phase = phase;
        out
    }

    /// Exact 2:1 decimation with 3-tap symmetric low-pass anti-aliasing filter `[0.25, 0.5, 0.25]`.
    fn process_32k(&mut self, input: &[f32]) -> Vec<f32> {
        let mut out = Vec::with_capacity(input.len() / 2 + 1);
        let mut h = self.fir32_hist;
        let mut phase = self.fir32_phase;

        for &raw in input {
            let x = if raw.is_finite() { raw.clamp(-1.0, 1.0) } else { 0.0 };
            if phase == 1 {
                let y = 0.25 * (h[0] + x) + 0.5 * h[1];
                out.push(y.clamp(-1.0, 1.0));
                phase = 0;
            } else {
                phase = 1;
            }
            h[0] = h[1];
            h[1] = x;
        }

        self.fir32_hist = h;
        self.fir32_phase = phase;
        out
    }

    /// Box-integrating fractional anti-aliased downsampler for arbitrary `src_rate > 16000` (e.g. `44100` or `24000`).
    fn process_downsample_box(&mut self, input: &[f32]) -> Vec<f32> {
        let ratio = (self.src_rate as f64) / (SAMPLE_RATE as f64); // > 1.0 input samples per output sample
        let mut out = Vec::with_capacity(((input.len() as f64) / ratio) as usize + 2);
        let mut acc = self.down_acc;
        let mut weight = self.down_weight;

        for &raw in input {
            let x = if raw.is_finite() { raw.clamp(-1.0, 1.0) as f64 } else { 0.0 };
            let need = ratio - weight;
            if need <= 1.0 {
                acc += x * need;
                out.push(((acc / ratio) as f32).clamp(-1.0, 1.0));
                let leftover = 1.0 - need;
                acc = x * leftover;
                weight = leftover;
            } else {
                acc += x;
                weight += 1.0;
            }
        }

        self.down_acc = acc;
        self.down_weight = weight;
        out
    }

    /// Fractional linear interpolation upsampler for `src_rate < 16000` (e.g. `8000` Hz PSTN/telephony audio).
    fn process_upsample_linear(&mut self, input: &[f32]) -> Vec<f32> {
        let step = (self.src_rate as f64) / (SAMPLE_RATE as f64); // < 1.0
        let mut out = Vec::with_capacity(((input.len() as f64) / step) as usize + 2);
        let mut idx = 0usize;
        let mut prev = match self.up_prev {
            Some(p) => p,
            None => {
                let first = if input[0].is_finite() { input[0].clamp(-1.0, 1.0) } else { 0.0 };
                self.up_prev = Some(first);
                self.up_pos = 0.0;
                first
            }
        };
        let mut pos = self.up_pos;

        while idx < input.len() {
            let cur = if input[idx].is_finite() { input[idx].clamp(-1.0, 1.0) } else { 0.0 };
            while pos <= 1.0 {
                let t = pos as f32;
                let y = prev + (cur - prev) * t;
                out.push(y.clamp(-1.0, 1.0));
                pos += step;
            }
            pos -= 1.0;
            prev = cur;
            idx += 1;
        }

        self.up_prev = Some(prev);
        self.up_pos = pos;
        out
    }
}

/// Decodes a standard RIFF/WAVE buffer (PCM16, PCM24, PCM32, or IEEE Float32; any sample rate & channel count)
/// directly to `16 kHz` mono `f32` in pure Rust with zero external dependencies.
pub fn decode_wav_to_16k_mono_f32(wav: &[u8]) -> Result<Vec<f32>, &'static str> {
    if wav.len() < 44 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file");
    }
    let mut pos = 12usize;
    let mut audio_format: u16 = 0;
    let mut channels: u16 = 0;
    let mut sample_rate: u32 = 0;
    let mut bits_per_sample: u16 = 0;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= wav.len() {
        let id = &wav[pos..pos + 4];
        let size = u32::from_le_bytes([wav[pos + 4], wav[pos + 5], wav[pos + 6], wav[pos + 7]]) as usize;
        pos += 8;
        let end = pos.saturating_add(size).min(wav.len());
        if id == b"fmt " && end - pos >= 16 {
            audio_format = u16::from_le_bytes([wav[pos], wav[pos + 1]]);
            channels = u16::from_le_bytes([wav[pos + 2], wav[pos + 3]]);
            sample_rate = u32::from_le_bytes([wav[pos + 4], wav[pos + 5], wav[pos + 6], wav[pos + 7]]);
            bits_per_sample = u16::from_le_bytes([wav[pos + 14], wav[pos + 15]]);
            // WAVE_FORMAT_EXTENSIBLE (0xFFFE): subformat tag at offset 24
            if audio_format == 0xFFFE && end - pos >= 26 {
                audio_format = u16::from_le_bytes([wav[pos + 24], wav[pos + 25]]);
            }
        } else if id == b"data" {
            data_slice = Some(&wav[pos..end]);
            break;
        }
        // Chunks are word-aligned (padded to even byte boundary)
        pos = end + (size & 1);
    }

    let raw = data_slice.ok_or("WAV missing data chunk")?;
    if channels == 0 || sample_rate == 0 {
        return Err("WAV missing valid fmt chunk");
    }
    let ch = channels as usize;
    let mono: Vec<f32> = match (audio_format, bits_per_sample) {
        (1, 16) => decode_pcm_to_mono_f32(raw, PcmFormat::S16Le, channels),
        (3, 32) => decode_pcm_to_mono_f32(raw, PcmFormat::F32Le, channels),
        (1, 24) => {
            let stride = 3 * ch;
            let frames = raw.len() / stride;
            let mut out = Vec::with_capacity(frames);
            for f in 0..frames {
                let mut sum = 0.0f32;
                for c in 0..ch {
                    let o = f * stride + c * 3;
                    let b0 = raw[o] as i32;
                    let b1 = (raw[o + 1] as i32) << 8;
                    let b2 = (raw[o + 2] as i8 as i32) << 16;
                    sum += ((b0 | b1 | b2) as f32) / 8_388_608.0;
                }
                out.push((sum / ch as f32).clamp(-1.0, 1.0));
            }
            out
        }
        (1, 32) => {
            let stride = 4 * ch;
            let frames = raw.len() / stride;
            let mut out = Vec::with_capacity(frames);
            for f in 0..frames {
                let mut sum = 0.0f32;
                for c in 0..ch {
                    let o = f * stride + c * 4;
                    let v = i32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]);
                    sum += (v as f32) / 2_147_483_648.0;
                }
                out.push((sum / ch as f32).clamp(-1.0, 1.0));
            }
            out
        }
        _ => return Err("unsupported WAV sample format (expected PCM16/24/32 or Float32)"),
    };

    let mut rs = StreamingResampler::new(sample_rate);
    Ok(rs.process_mono_f32(&mono))
}

/// Live per-speaker signal quality telemetry used to distinguish true digital clipping,
/// near-silent tracks, and healthy speech levels without guessing from a single `maxPeak`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioSignalStats {
    pub chunks: u64,
    pub samples: u64,
    pub raw_max_peak: f32,
    pub conditioned_max_peak: f32,
    pub raw_clipped_samples: u64,
    pub near_silent_chunks: u64,
    pub last_rms_dbfs: f32,
    pub current_gain_db: f32,
}

#[inline]
fn linear_to_dbfs(v: f32) -> f32 {
    if v > 1e-5 {
        20.0 * v.log10()
    } else {
        -100.0
    }
}

/// Stateful 16 kHz speech signal conditioner:
/// 1. 70 Hz 1-pole High-Pass Filter (removes DC offset & 50/60 Hz hum that skew VAD/Fbank energy).
/// 2. Voice-Gated Deadband AGC (`[-25, -16] dBFS` unity deadband: lifts quiet `-42 dBFS` speech up to `+15.6 dB`,
///    attenuates hot `0 dBFS` streams, and never boosts background hiss during silence).
/// 3. C1-continuous rational soft-knee limiter above `0.82` (`-1.7 dBFS`) preventing hard digital clipping.
#[derive(Clone, Debug)]
pub struct AudioConditioner {
    hp_prev_x: f32,
    hp_prev_y: f32,
    gain: f32,
    enabled: bool,
    stats: AudioSignalStats,
}

impl Default for AudioConditioner {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioConditioner {
    /// `exp(-2 * pi * 70 / 16000)` for 70 Hz 1-pole high-pass at 16 kHz.
    const HP_ALPHA_16K: f32 = 0.972_883_4;
    const KNEE: f32 = 0.82;
    const HEADROOM: f32 = 0.175;

    pub fn new() -> Self {
        Self {
            hp_prev_x: 0.0,
            hp_prev_y: 0.0,
            gain: 1.0,
            enabled: true,
            stats: AudioSignalStats {
                last_rms_dbfs: -100.0,
                current_gain_db: 0.0,
                ..AudioSignalStats::default()
            },
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.gain = 1.0;
        }
    }

    pub fn stats(&self) -> &AudioSignalStats {
        &self.stats
    }

    /// Conditions 16 kHz mono `f32` audio in-place in 40 ms (`640`-sample) frames.
    pub fn process_16k_in_place(&mut self, samples: &mut [f32]) {
        if samples.is_empty() {
            return;
        }
        for block in samples.chunks_mut(640) {
            let n = block.len();
            self.stats.chunks += 1;
            self.stats.samples += n as u64;

            let mut hp_sum_sq = 0.0f32;
            let mut hp_peak = 0.0f32;
            let mut px = self.hp_prev_x;
            let mut py = self.hp_prev_y;

            for s in block.iter_mut() {
                let raw = if s.is_finite() { *s } else { 0.0 };
                let raw_abs = raw.abs();
                if raw_abs > self.stats.raw_max_peak {
                    self.stats.raw_max_peak = raw_abs;
                }
                if raw_abs >= 0.999 {
                    self.stats.raw_clipped_samples += 1;
                }
                if self.enabled {
                    py = Self::HP_ALPHA_16K * (py + raw - px);
                    px = raw;
                    *s = py;
                    let a = py.abs();
                    if a > hp_peak {
                        hp_peak = a;
                    }
                    hp_sum_sq += py * py;
                } else {
                    *s = raw.clamp(-1.0, 1.0);
                    if raw_abs > hp_peak {
                        hp_peak = raw_abs;
                    }
                    hp_sum_sq += (*s) * (*s);
                }
            }
            self.hp_prev_x = px;
            self.hp_prev_y = py;

            let hp_rms = (hp_sum_sq / (n as f32)).sqrt();
            if hp_rms < 0.0022 {
                self.stats.near_silent_chunks += 1;
            }

            if !self.enabled {
                if hp_peak > self.stats.conditioned_max_peak {
                    self.stats.conditioned_max_peak = hp_peak;
                }
                self.stats.last_rms_dbfs = linear_to_dbfs(hp_rms);
                self.stats.current_gain_db = 0.0;
                continue;
            }

            // Voice-gated deadband AGC:
            // - Silence (< -53 dBFS): relax gain gently toward 1.0 (never boost background noise).
            // - Quiet speech (-53 .. -25 dBFS): lift smoothly toward -21.4 dBFS (0.085), capped at +15.6 dB (6.0x).
            // - Healthy speech deadband (-25 .. -16 dBFS): keep current gain (idempotent if browser already conditioned!).
            // - Loud input (> -16 dBFS or peak * gain > 0.88): fast attack attenuation down to 0.35x (-9.1 dB).
            if hp_rms < 0.0022 {
                self.gain += (1.0 - self.gain) * 0.03;
            } else {
                let mut desired = self.gain;
                if hp_rms < 0.056 {
                    desired = (0.085 / hp_rms.max(0.0022)).min(6.0);
                } else if hp_rms > 0.16 {
                    desired = (0.12 / hp_rms).max(0.35);
                }
                if hp_peak * desired > 0.88 {
                    desired = (0.85 / hp_peak.max(1e-4)).max(0.35);
                }
                let alpha = if desired < self.gain { 0.40 } else { 0.10 };
                self.gain += (desired - self.gain) * alpha;
            }

            let g = self.gain;
            let mut cond_sum_sq = 0.0f32;
            let mut cond_peak = 0.0f32;

            for s in block.iter_mut() {
                let mut y = (*s) * g;
                let ay = y.abs();
                // C1-continuous rational soft-knee limiter: slope=1 at KNEE, strictly < KNEE + HEADROOM (0.995)
                if ay > Self::KNEE {
                    let u = (ay - Self::KNEE) / Self::HEADROOM;
                    let soft = Self::KNEE + Self::HEADROOM * (u / (1.0 + u));
                    y = if y < 0.0 { -soft } else { soft };
                }
                let out_abs = y.abs();
                if out_abs > cond_peak {
                    cond_peak = out_abs;
                }
                cond_sum_sq += y * y;
                *s = y;
            }

            if cond_peak > self.stats.conditioned_max_peak {
                self.stats.conditioned_max_peak = cond_peak;
            }
            let cond_rms = (cond_sum_sq / (n as f32)).sqrt();
            self.stats.last_rms_dbfs = linear_to_dbfs(cond_rms);
            self.stats.current_gain_db = linear_to_dbfs(self.gain);
        }
    }
}

/// Conditions a complete 16 kHz mono buffer for batch / one-shot transcription (`/v1/audio/transcriptions`),
/// using a two-pass utterance-aware gain normalization when quiet speech is detected plus soft-knee limiting.
pub fn condition_batch_16k(samples: &[f32]) -> Vec<f32> {
    let mut out = samples.to_vec();
    let mut cond = AudioConditioner::new();
    // Pre-warm gain estimate on first voiced frame so the very first word of a quiet WAV file is lifted immediately
    for frame in samples.chunks(640) {
        let rms = (frame.iter().map(|&x| x * x).sum::<f32>() / (frame.len().max(1) as f32)).sqrt();
        if rms >= 0.0025 {
            if rms < 0.056 {
                cond.gain = (0.085 / rms).min(6.0);
            } else if rms > 0.18 {
                cond.gain = (0.12 / rms).max(0.35);
            }
            break;
        }
    }
    cond.process_16k_in_place(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_48k_and_44k1_across_chunks_seamlessly() {
        let mut rs48 = StreamingResampler::new(48_000);
        // Push 100 chunks of 20ms @ 48kHz (960 samples each = 96,000 samples = 2.0s)
        let mut total_out = 0usize;
        for _ in 0..100 {
            let chunk = alloc::vec![0.5f32; 960];
            let out = rs48.process_mono_f32(&chunk);
            assert_eq!(out.len(), 320); // 20ms @ 16kHz = exact 320 samples!
            total_out += out.len();
        }
        assert_eq!(total_out, 32_000);

        let mut rs44 = StreamingResampler::new(44_100);
        let one_sec = alloc::vec![0.25f32; 44_100];
        let out44 = rs44.process_mono_f32(&one_sec);
        assert!((out44.len() as i64 - 16_000).abs() <= 1);
    }

    #[test]
    fn decodes_s16le_stereo_and_unaligned_bytes() {
        // 2 stereo frames: L=16384 (+0.5), R=16384 (+0.5)
        let mut raw = Vec::new();
        for _ in 0..4 {
            raw.extend_from_slice(&16384i16.to_le_bytes());
        }
        let mut rs = StreamingResampler::new(16_000);
        // Split on an odd byte boundary (3 bytes, then 5 bytes)
        let p1 = rs.process_pcm_bytes(&raw[..3], PcmFormat::S16Le, 2);
        assert_eq!(p1.len(), 0);
        let p2 = rs.process_pcm_bytes(&raw[3..], PcmFormat::S16Le, 2);
        assert_eq!(p2.len(), 2);
        assert!((p2[0] - 0.5).abs() < 1e-3);
    }

    #[test]
    fn conditioner_lifts_quiet_speech_soft_limits_peaks_and_ignores_silence() {
        let mut cond = AudioConditioner::new();

        // 1. Pure near-silence (-72 dBFS hiss): gain must stay near 1.0 (0 dB), never amplifying hiss
        let mut silence = alloc::vec![0.0002f32; 6400];
        for (i, s) in silence.iter_mut().enumerate() {
            if i % 2 == 1 {
                *s = -*s;
            }
        }
        cond.process_16k_in_place(&mut silence);
        assert!(cond.stats().current_gain_db.abs() < 0.5);
        assert!(cond.stats().near_silent_chunks >= 10);

        // 2. Quiet 400 Hz tone (~ -38 dBFS, peak 0.015): must be lifted smoothly by >= +10 dB
        let mut quiet: Vec<f32> = (0..16_000)
            .map(|i| 0.015 * ((i as f32 * 2.0 * core::f32::consts::PI * 400.0) / 16_000.0).sin())
            .collect();
        cond.process_16k_in_place(&mut quiet);
        assert!(
            cond.stats().current_gain_db > 10.0,
            "expected quiet voice boost >10dB, got {}dB",
            cond.stats().current_gain_db
        );
        assert!(cond.stats().last_rms_dbfs > -27.0 && cond.stats().last_rms_dbfs < -16.0);

        // 3. Hot clipped transient (amplitude 1.25): soft-limited strictly < 0.995 with raw clipping counted
        let mut hot: Vec<f32> = (0..3200)
            .map(|i| if (i / 20) % 2 == 0 { 1.25 } else { -1.25 })
            .collect();
        cond.process_16k_in_place(&mut hot);
        assert!(cond.stats().raw_clipped_samples > 0);
        assert!(cond.stats().conditioned_max_peak < 0.996);
        assert!(hot.iter().all(|v| v.abs() < 0.996));
    }
}
