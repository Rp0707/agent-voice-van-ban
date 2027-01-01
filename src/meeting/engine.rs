//! Multi-speaker, multi-model, real-time meeting transcription engine built on top of `tinyasr`.
//!
//! Features:
//! - Shared multi-model pool (`ModelPool`) loading multiple `.tzf` / `.tzf.gz` recognizers (e.g. `vi` + `en`),
//!   Silero VAD, `tinylid` spoken language ID, and `tinypar` paragraphing.
//! - Zero-drop Auto-LID (`"auto"` per-speaker and `"auto-turn"` per-utterance bilingual switching) that buffers
//!   initial audio, detects the spoken language once voiced speech is heard, and replays buffered audio into the
//!   matched `Session` so zero initial words are dropped.
//! - Multi-speaker room timeline synchronization (`MeetingRoom`, `SpeakerStream`), dynamic meeting context/hotword
//!   biasing (`MeetingContext`), and structured JSON/Markdown/SRT/LLM-context exports.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::lid::Model as LidModel;
use crate::meeting::audio::{
    AudioConditioner, PcmFormat, StreamingResampler, condition_batch_16k,
};
use crate::meeting::gzip::decode_maybe_gz;
use crate::{DEFAULT_BEAM, DEFAULT_CONTEXT_SCORE, Event, Files, Models, Options, SAMPLE_RATE, Session, Word};

/// Minimum voiced speech duration (in samples at 16 kHz) before Auto-LID locks onto a language during streaming.
const LID_MIN_SPEECH_SAMPLES: usize = (SAMPLE_RATE as usize * 11) / 10; // 1.1 s of pure VAD speech
/// Fallback minimum voiced speech duration when `flush()` is called on a very short utterance.
const LID_FLUSH_MIN_SPEECH_SAMPLES: usize = SAMPLE_RATE as usize / 4; // 0.25 s
/// Maximum raw audio buffered while waiting for voiced speech during Auto-LID (12 s @ 16 kHz).
const LID_MAX_BUFFER_SAMPLES: usize = 12 * SAMPLE_RATE as usize;
/// Minimum LID probability required when `tinylid` agrees with `default_lang`.
const LID_MIN_CONFIDENCE: f32 = 0.35;
/// Higher LID probability required to switch AWAY from `default_lang` (prevents short noisy tonal clips
/// in Vietnamese meetings from falsely jumping into Thai/Cantonese/Khmer across 75 candidate languages).
const LID_SWITCH_CONFIDENCE: f32 = 0.62;

/// Join `tinyasr::Word` tokens into readable text respecting `w.join` (no leading space for CJK/Khmer/linebreaks).
pub fn join_words(words: &[Word]) -> String {
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        if w.text.is_empty() {
            continue;
        }
        let prev_newline = out.ends_with('\n');
        if i > 0 && !w.join && !prev_newline && !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&w.text);
    }
    out
}

/// Formats milliseconds from meeting start as `MM:SS` or `HH:MM:SS`.
pub fn format_timestamp_ms(ms: u64) -> String {
    let total_sec = ms / 1000;
    let h = total_sec / 3600;
    let m = (total_sec % 3600) / 60;
    let s = total_sec % 60;
    if h > 0 {
        alloc::format!("{h:02}:{m:02}:{s:02}")
    } else {
        alloc::format!("{m:02}:{s:02}")
    }
}

fn format_srt_time(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1_000;
    let rem = ms % 1_000;
    alloc::format!("{h:02}:{m:02}:{s:02},{rem:03}")
}

/// Escapes a string as a valid JSON string literal (including surrounding quotes).
pub fn json_escape(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let v = c as usize;
                out.push_str("\\u00");
                out.push(HEX[(v >> 4) & 15] as char);
                out.push(HEX[v & 15] as char);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Complete catalog mapping `tinyasr` `.tzf` model basenames to the language codes they serve (75+ languages).
pub const MODEL_CATALOG: &[(&str, &[&str])] = &[
    ("vi", &["vi"]),
    ("en-ru-uk", &["en", "ru", "uk"]),
    ("en-es-it-pt", &["en", "es", "it", "pt"]),
    ("zh", &["zh-Hans", "zh-Hant"]),
    ("yue", &["yue"]),
    ("ja", &["ja", "ja-Hira", "ja-Kana"]),
    ("ko", &["ko"]),
    ("fr-de", &["fr", "de"]),
    ("th-lo", &["th", "lo"]),
    ("id-ms", &["id", "ms"]),
    ("en-km", &["km"]),
    ("my", &["my"]),
    ("ar", &["ar", "ar-EG", "ar-Levantine", "ar-Gulf", "ar-IQ", "ar-MA", "ar-DZ", "ar-TN", "ar-LY", "ar-SD", "ar-YE", "ar-MR"]),
    ("hi-mr-ur", &["hi", "hi-Deva", "mr", "mr-Deva", "ur"]),
    ("bn", &["bn"]),
    ("gu-bn-pa-si-or-as", &["gu", "bn", "pa", "si", "or", "as"]),
    ("ta-te-kn-ml", &["ta", "te", "kn", "ml"]),
    ("fa", &["fa"]),
    ("tr-az", &["tr", "az"]),
    ("nl-sv-no-da-is-af", &["nl", "sv", "no-Bokmål", "no-Nynorsk", "da", "is", "af"]),
    ("pl-cs-sk", &["pl", "cs", "sk"]),
    ("bg-sr-hr-bs-sl-mk", &["bg", "sr", "sr_latn", "hr", "bs", "sl", "mk"]),
    ("hu-fi-et", &["hu", "fi", "et"]),
    ("ro-sq", &["ro", "sq"]),
    ("el", &["el"]),
    ("he", &["he"]),
    ("lt-lv", &["lt", "lv"]),
    ("ka-hy", &["ka", "hy"]),
    ("kk-ky", &["kk", "ky"]),
    ("uz", &["uz-Latn", "uz-Latin-Russian", "uz-Cyrl"]),
    ("ku", &["ku-Kurmanji", "ku-Sorani"]),
    ("tt-ba", &["tt", "ba"]),
    ("mn", &["mn"]),
    ("tg", &["tg"]),
    ("tk", &["tk"]),
    ("am", &["am"]),
    ("be", &["be"]),
];

#[cfg(feature = "std")]
struct LazyRegistry {
    dir: std::path::PathBuf,
    vad_bytes: Vec<u8>,
    para_bytes: Option<Vec<u8>>,
    threads: usize,
    /// Normalized language key -> `(model_file_path, canonical_code)`.
    lazy_files: BTreeMap<String, (std::path::PathBuf, String)>,
    /// Model file path -> already-loaded leaked `&'static Models`.
    loaded_files: BTreeMap<std::path::PathBuf, &'static Models>,
    /// Normalized language key -> `(&'static Models, canonical_code)` populated after lazy load.
    resolved: BTreeMap<String, (&'static Models, String)>,
}

/// Shared pool of ASR language models (preloaded + on-demand lazy loading across all 75 languages),
/// Silero VAD, `tinylid`, and `tinypar`.
pub struct ModelPool {
    models: Vec<Models>,
    /// Lowercase language code -> `(model_index, canonical_model_lang_code)` for eagerly loaded models.
    lang_map: BTreeMap<String, (usize, String)>,
    /// Hot preloaded candidate codes (used by default `auto` / `auto-turn` so short utterances don't gamble across 75 lazy languages).
    eager_candidates: Vec<String>,
    /// Ordered unique candidate codes across all available models (preloaded + lazy on disk) for `auto-all` & `supported_langs`.
    candidates: Vec<String>,
    lid: Option<LidModel>,
    default_lang: String,
    #[cfg(feature = "std")]
    lazy: Option<std::sync::Mutex<LazyRegistry>>,
}

impl ModelPool {
    /// Builds a `ModelPool` from raw (or `.gz` compressed) byte slices.
    pub fn from_model_bytes(
        asr_blobs: &[(&str, &[u8])],
        vad_blob: &[u8],
        lid_blob: Option<&[u8]>,
        para_blob: Option<&[u8]>,
        #[allow(unused_variables)] threads: usize,
    ) -> Result<Self, String> {
        if asr_blobs.is_empty() {
            return Err("ModelPool: at least one ASR model (.tzf / .tzf.gz) is required".into());
        }
        let vad = decode_maybe_gz(vad_blob).map_err(|e| alloc::format!("vad: {e}"))?;
        let para = match para_blob {
            Some(b) if !b.is_empty() => Some(decode_maybe_gz(b).map_err(|e| alloc::format!("tinypar: {e}"))?),
            _ => None,
        };

        let mut models = Vec::with_capacity(asr_blobs.len());
        let mut lang_map: BTreeMap<String, (usize, String)> = BTreeMap::new();
        let mut candidates: Vec<String> = Vec::new();

        for (label, raw_asr) in asr_blobs {
            let asr = decode_maybe_gz(raw_asr).map_err(|e| alloc::format!("asr ({label}): {e}"))?;
            let mut m = Models::load(Files { asr: &asr, vad: &vad })
                .map_err(|e| alloc::format!("asr ({label}): {e}"))?;
            if let Some(ref p) = para {
                m.set_para(Some(p)).map_err(|e| alloc::format!("tinypar ({label}): {e}"))?;
            }
            #[cfg(feature = "std")]
            if threads > 1 {
                m.set_threads(threads);
            }

            let idx = models.len();
            for code in m.langs() {
                let canon = code.to_string();
                let key = canon.to_ascii_lowercase().replace('_', "-");
                if !lang_map.contains_key(&key) {
                    lang_map.insert(key.clone(), (idx, canon.clone()));
                    candidates.push(canon.clone());
                }
                if let Some(base) = key.split('-').next() {
                    if !base.is_empty() && !lang_map.contains_key(base) {
                        lang_map.insert(base.to_string(), (idx, canon));
                    }
                }
            }
            models.push(m);
        }

        let lid = match lid_blob {
            Some(b) if !b.is_empty() => {
                let lid_bytes = decode_maybe_gz(b).map_err(|e| alloc::format!("tinylid: {e}"))?;
                let mut l = LidModel::from_bytes(&lid_bytes).map_err(|e| alloc::format!("tinylid: {e}"))?;
                l.set_vad(&vad).map_err(|e| alloc::format!("tinylid set_vad: {e}"))?;
                #[cfg(feature = "std")]
                if threads > 1 {
                    l.set_threads(threads);
                }
                Some(l)
            }
            _ => None,
        };

        let default_lang = if lang_map.contains_key("vi") {
            "vi".to_string()
        } else if lang_map.contains_key("en") {
            "en".to_string()
        } else {
            candidates.first().cloned().unwrap_or_else(|| "en".to_string())
        };

        let eager_candidates = candidates.clone();

        Ok(Self {
            models,
            lang_map,
            eager_candidates,
            candidates,
            lid,
            default_lang,
            #[cfg(feature = "std")]
            lazy: None,
        })
    }

    /// Loads selected `.tzf` / `.tzf.gz` model files eagerly from `dir`, AND indexes every other `.tzf(.gz)` model
    /// present in `dir` (all 75 languages in [`MODEL_CATALOG`]) for automatic zero-config on-demand loading!
    /// Pass `&["all"]` in `asr_filenames` to preload every model in `dir` upfront.
    #[cfg(feature = "std")]
    pub fn load_from_dir(
        dir: impl AsRef<std::path::Path>,
        asr_filenames: &[&str],
        threads: usize,
    ) -> Result<Self, String> {
        let dir = dir.as_ref();
        let find_file = |names: &[&str]| -> Option<Vec<u8>> {
            for name in names {
                let p = dir.join(name);
                if p.exists() {
                    if let Ok(b) = std::fs::read(&p) {
                        return Some(b);
                    }
                }
            }
            None
        };

        let vad_raw = find_file(&["silero_vad.onnx", "silero_vad.onnx.gz"])
            .ok_or_else(|| alloc::format!("silero_vad.onnx(.gz) not found in {}", dir.display()))?;
        let lid_raw = find_file(&["tinylid.bin", "tinylid.bin.gz"]);
        let para_raw = find_file(&["tinypar.tpar", "tinypar.tpar.gz"]);

        let resolve_model_path = |stem_or_name: &str| -> Option<std::path::PathBuf> {
            for cand in [
                stem_or_name.to_string(),
                alloc::format!("{stem_or_name}.tzf"),
                alloc::format!("{stem_or_name}.tzf.gz"),
            ] {
                let p = dir.join(&cand);
                if p.exists() {
                    return Some(p);
                }
            }
            None
        };

        let preload_all = asr_filenames.iter().any(|s| s.trim().eq_ignore_ascii_case("all"));
        let mut eager_paths: Vec<(String, std::path::PathBuf)> = Vec::new();

        if preload_all {
            for &(stem, _) in MODEL_CATALOG {
                if let Some(p) = resolve_model_path(stem) {
                    if !eager_paths.iter().any(|(_, ep)| ep == &p) {
                        eager_paths.push((stem.to_string(), p));
                    }
                }
            }
        } else {
            for &name in asr_filenames {
                let p = resolve_model_path(name)
                    .ok_or_else(|| alloc::format!("ASR model '{name}' not found in {}", dir.display()))?;
                if !eager_paths.iter().any(|(_, ep)| ep == &p) {
                    eager_paths.push((name.to_string(), p));
                }
            }
        }

        let mut loaded_blobs: Vec<(String, Vec<u8>)> = Vec::with_capacity(eager_paths.len());
        for (label, p) in &eager_paths {
            let bytes = std::fs::read(p).map_err(|e| alloc::format!("cannot read {}: {e}", p.display()))?;
            loaded_blobs.push((label.clone(), bytes));
        }

        let refs: Vec<(&str, &[u8])> = loaded_blobs.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
        let mut pool = Self::from_model_bytes(
            &refs,
            &vad_raw,
            lid_raw.as_deref(),
            para_raw.as_deref(),
            threads,
        )?;

        // Register all remaining .tzf(.gz) models in `dir` from MODEL_CATALOG for instant on-demand lazy loading!
        let vad_uncompressed = decode_maybe_gz(&vad_raw).map_err(|e| alloc::format!("vad: {e}"))?;
        let para_uncompressed = match para_raw {
            Some(ref b) if !b.is_empty() => Some(decode_maybe_gz(b).map_err(|e| alloc::format!("tinypar: {e}"))?),
            _ => None,
        };
        let mut lazy_files: BTreeMap<String, (std::path::PathBuf, String)> = BTreeMap::new();

        for &(stem, codes) in MODEL_CATALOG {
            let Some(path) = resolve_model_path(stem) else {
                continue;
            };
            if eager_paths.iter().any(|(_, ep)| ep == &path) {
                continue;
            }
            for &code in codes {
                let canon = code.to_string();
                let key = canon.to_ascii_lowercase().replace('_', "-");
                if !pool.lang_map.contains_key(&key) && !lazy_files.contains_key(&key) {
                    lazy_files.insert(key.clone(), (path.clone(), canon.clone()));
                    pool.candidates.push(canon.clone());
                }
                if let Some(base) = key.split('-').next() {
                    if !base.is_empty() && !pool.lang_map.contains_key(base) && !lazy_files.contains_key(base) {
                        lazy_files.insert(base.to_string(), (path.clone(), canon));
                    }
                }
            }
        }

        if !lazy_files.is_empty() {
            pool.lazy = Some(std::sync::Mutex::new(LazyRegistry {
                dir: dir.to_path_buf(),
                vad_bytes: vad_uncompressed,
                para_bytes: para_uncompressed,
                threads,
                lazy_files,
                loaded_files: BTreeMap::new(),
                resolved: BTreeMap::new(),
            }));
        }

        Ok(pool)
    }

    pub fn set_default_lang(&mut self, lang: &str) -> Result<(), String> {
        let (_, canon) = self.resolve_lang(lang)?;
        self.default_lang = canon;
        Ok(())
    }

    pub fn default_lang(&self) -> &str {
        &self.default_lang
    }

    pub fn supported_langs(&self) -> &[String] {
        &self.candidates
    }

    pub fn preloaded_model_count(&self) -> usize {
        self.models.len()
    }

    pub fn has_lid(&self) -> bool {
        self.lid.is_some()
    }

    /// Resolves a language tag (e.g. `"vi"`, `"en"`, `"ja"`, `"ko"`, `"zh"`, `"fr"`) to its loaded `(&Models, canonical_code)`,
    /// transparently decompressing and loading the corresponding `.tzf(.gz)` model on first use if needed!
    pub fn resolve_lang(&self, lang: &str) -> Result<(&Models, String), String> {
        let key = lang.trim().to_ascii_lowercase().replace('_', "-");
        if let Some((idx, canon)) = self.lang_map.get(&key) {
            return Ok((&self.models[*idx], canon.clone()));
        }
        let base_opt = key.split('-').next().filter(|b| !b.is_empty());
        if let Some(base) = base_opt {
            if let Some((idx, canon)) = self.lang_map.get(base) {
                return Ok((&self.models[*idx], canon.clone()));
            }
        }

        #[cfg(feature = "std")]
        if let Some(ref lazy_mtx) = self.lazy {
            let mut reg = match lazy_mtx.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            let lookup_key = if reg.resolved.contains_key(&key) || reg.lazy_files.contains_key(&key) {
                Some(key.clone())
            } else {
                base_opt
                    .filter(|b| reg.resolved.contains_key(*b) || reg.lazy_files.contains_key(*b))
                    .map(|b| b.to_string())
            };

            if let Some(k) = lookup_key {
                if let Some((m_ref, canon)) = reg.resolved.get(&k) {
                    return Ok((*m_ref, canon.clone()));
                }
                if let Some((path, _hint_canon)) = reg.lazy_files.get(&k).cloned() {
                    let m_static: &'static Models = if let Some(&cached) = reg.loaded_files.get(&path) {
                        cached
                    } else {
                        eprintln!(
                            "[tinyasr-meeting] Lazy-loading model '{}' on demand for language '{}'...",
                            path.strip_prefix(&reg.dir).unwrap_or(&path).display(),
                            lang
                        );
                        let raw = std::fs::read(&path)
                            .map_err(|e| alloc::format!("lazy load {}: {e}", path.display()))?;
                        let asr = decode_maybe_gz(&raw)
                            .map_err(|e| alloc::format!("lazy gunzip {}: {e}", path.display()))?;
                        let mut m = Models::load(Files {
                            asr: &asr,
                            vad: &reg.vad_bytes,
                        })
                        .map_err(|e| alloc::format!("lazy parse {}: {e}", path.display()))?;
                        if let Some(ref p) = reg.para_bytes {
                            let _ = m.set_para(Some(p));
                        }
                        if reg.threads > 1 {
                            m.set_threads(reg.threads);
                        }
                        let leaked: &'static Models = alloc::boxed::Box::leak(alloc::boxed::Box::new(m));
                        reg.loaded_files.insert(path.clone(), leaked);
                        for code in leaked.langs() {
                            let c_str = code.to_string();
                            let c_key = c_str.to_ascii_lowercase().replace('_', "-");
                            reg.resolved.entry(c_key.clone()).or_insert((leaked, c_str.clone()));
                            if let Some(b) = c_key.split('-').next() {
                                if !b.is_empty() {
                                    reg.resolved.entry(b.to_string()).or_insert((leaked, c_str));
                                }
                            }
                        }
                        leaked
                    };
                    if let Some((m_ref, canon)) = reg.resolved.get(&k) {
                        return Ok((*m_ref, canon.clone()));
                    }
                    let first_canon = m_static.langs().first().copied().unwrap_or("en").to_string();
                    return Ok((m_static, first_canon));
                }
            }
        }

        Err(alloc::format!(
            "language '{lang}' is not loaded in ModelPool (available: {})",
            self.candidates.join(", ")
        ))
    }

    /// Runs `tinylid` over 16 kHz mono audio across all loaded/indexed languages, returning `(voiced_speech_samples, Option<(canonical_lang, probability)>)`.
    pub fn detect_language(&self, audio_16k: &[f32]) -> (usize, Option<(String, f32)>) {
        self.detect_language_scoped(audio_16k, &self.candidates)
    }

    /// Runs `tinylid` restricted to `allowed` candidate codes (or hot preloaded candidates when `allowed` is empty).
    pub fn detect_language_scoped(
        &self,
        audio_16k: &[f32],
        allowed: &[String],
    ) -> (usize, Option<(String, f32)>) {
        let Some(ref lid) = self.lid else {
            return (audio_16k.len(), Some((self.default_lang.clone(), 1.0)));
        };
        let speech = lid.speech(audio_16k);
        let voiced_len = speech.as_ref().map_or(audio_16k.len(), |s| s.len());
        if voiced_len == 0 {
            return (0, None);
        }
        let active_cands: &[String] = if !allowed.is_empty() {
            allowed
        } else if !self.eager_candidates.is_empty() {
            &self.eager_candidates
        } else {
            &self.candidates
        };
        let cand_refs: Vec<&str> = active_cands.iter().map(|s| s.as_str()).collect();
        let detected = lid.detect(audio_16k, &cand_refs).map(|(code, p)| (code, p));
        (voiced_len, detected)
    }

    /// Applies asymmetric hysteresis so `default_lang` (e.g. `"vi"`) is retained unless another language
    /// reaches strong confidence (`>= LID_SWITCH_CONFIDENCE`).
    fn choose_lid_lang(&self, det: Option<(String, f32)>) -> (String, f32) {
        let def = self.default_lang();
        let def_base = def.split(['-', '_']).next().unwrap_or(def);
        match det {
            Some((l, p)) => {
                let l_base = l.split(['-', '_']).next().unwrap_or(l.as_str());
                if l_base.eq_ignore_ascii_case(def_base) && p >= LID_MIN_CONFIDENCE {
                    (l, p)
                } else if p >= LID_SWITCH_CONFIDENCE {
                    (l, p)
                } else {
                    (def.to_string(), p)
                }
            }
            None => (def.to_string(), 0.0),
        }
    }

    /// Resolves a list of canonical candidate codes for scoped `auto` / `auto-turn` specs.
    fn resolve_auto_scope(&self, scope_spec: Option<&str>, allow_all_75: bool) -> Vec<String> {
        if let Some(csv) = scope_spec {
            let mut out = Vec::new();
            for item in csv.split([',', ';', '+']) {
                let t = item.trim();
                if t.is_empty() {
                    continue;
                }
                if let Ok((_, canon)) = self.resolve_lang(t) {
                    if !out.contains(&canon) {
                        out.push(canon);
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
        if allow_all_75 {
            return self.candidates.clone();
        }
        // Default Vietnamese-first bilingual scope (`vi` + `en`) when `vi` is default_lang, preventing accidental
        // switches into Russian/Spanish/Thai on 1s noisy WebRTC chunks while still supporting English turns!
        if self.default_lang.eq_ignore_ascii_case("vi") {
            let mut vi_en = Vec::new();
            if let Ok((_, vi_c)) = self.resolve_lang("vi") {
                vi_en.push(vi_c);
            }
            if let Ok((_, en_c)) = self.resolve_lang("en") {
                if !vi_en.contains(&en_c) {
                    vi_en.push(en_c);
                }
            }
            if vi_en.len() >= 2 {
                return vi_en;
            }
        }
        if !self.eager_candidates.is_empty() {
            self.eager_candidates.clone()
        } else {
            self.candidates.clone()
        }
    }
}

/// Meeting metadata and custom jargon/hotwords used to bias RNN-T / TDT beam search across all speakers.
#[derive(Clone, Debug)]
pub struct MeetingContext {
    pub title: String,
    pub agenda: String,
    pub participants: Vec<String>,
    pub hotwords: Vec<String>,
    pub bias_score: f32,
}

impl Default for MeetingContext {
    fn default() -> Self {
        Self {
            title: String::new(),
            agenda: String::new(),
            participants: Vec::new(),
            hotwords: Vec::new(),
            bias_score: DEFAULT_CONTEXT_SCORE,
        }
    }
}

impl MeetingContext {
    fn apply_to_session(&self, session: &mut Session<'_>) {
        let score = if self.bias_score > 0.0 { self.bias_score } else { DEFAULT_CONTEXT_SCORE };
        if !self.hotwords.is_empty() && self.title.trim().is_empty() && self.agenda.trim().is_empty() && self.participants.is_empty() {
            let refs: Vec<&str> = self.hotwords.iter().map(|s| s.as_str()).collect();
            session.set_context_phrases(&refs, score);
            return;
        }
        let participants_joined = self.participants.join(", ");
        let hotwords_joined = self.hotwords.join(", ");
        let mut sources: Vec<(&str, f32)> = Vec::new();
        if !hotwords_joined.trim().is_empty() {
            sources.push((&hotwords_joined, 4.0));
        }
        if !participants_joined.trim().is_empty() {
            sources.push((&participants_joined, 3.0));
        }
        if !self.title.trim().is_empty() {
            sources.push((&self.title, 2.5));
        }
        if !self.agenda.trim().is_empty() {
            sources.push((&self.agenda, 1.5));
        }
        session.set_context(&sources, score);
    }
}

/// Timed word aligned to the global meeting timeline (milliseconds from room start).
#[derive(Clone, Debug, PartialEq)]
pub struct TimedWord {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub join: bool,
}

/// A finalized, speaker-attributed utterance in the meeting transcript.
#[derive(Clone, Debug)]
pub struct Utterance {
    pub seq: u64,
    pub room_id: String,
    pub speaker_id: String,
    pub speaker_name: String,
    pub lang: String,
    pub text: String,
    pub words: Vec<TimedWord>,
    pub start_ms: u64,
    pub end_ms: u64,
    pub wall_time_ms: u64,
}

impl Utterance {
    pub fn to_json(&self) -> String {
        let mut o = String::from("{\"seq\":");
        o.push_str(&self.seq.to_string());
        o.push_str(",\"room_id\":");
        json_escape(&self.room_id, &mut o);
        o.push_str(",\"speaker_id\":");
        json_escape(&self.speaker_id, &mut o);
        o.push_str(",\"speaker_name\":");
        json_escape(&self.speaker_name, &mut o);
        o.push_str(",\"lang\":");
        json_escape(&self.lang, &mut o);
        o.push_str(",\"timestamp\":");
        json_escape(&format_timestamp_ms(self.start_ms), &mut o);
        o.push_str(",\"start_ms\":");
        o.push_str(&self.start_ms.to_string());
        o.push_str(",\"end_ms\":");
        o.push_str(&self.end_ms.to_string());
        o.push_str(",\"wall_time_ms\":");
        o.push_str(&self.wall_time_ms.to_string());
        o.push_str(",\"text\":");
        json_escape(&self.text, &mut o);
        o.push_str(",\"words\":");
        push_timed_words_json(&self.words, &mut o);
        o.push('}');
        o
    }
}

/// Live in-progress subtitle for one active speaker.
#[derive(Clone, Debug)]
pub struct ActivePartial {
    pub speaker_id: String,
    pub speaker_name: String,
    pub lang: String,
    pub open_text: String,
    pub tail_text: String,
    pub full_text: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Real-time events emitted by a `MeetingRoom` for UIs and Agent Bots.
#[derive(Clone, Debug)]
pub enum MeetingEvent {
    SpeakerJoined {
        room_id: String,
        speaker_id: String,
        speaker_name: String,
        lang_mode: String,
    },
    LanguageDetected {
        room_id: String,
        speaker_id: String,
        speaker_name: String,
        lang: String,
        confidence: f32,
    },
    Partial {
        room_id: String,
        speaker_id: String,
        speaker_name: String,
        lang: String,
        open_text: String,
        tail_text: String,
        full_text: String,
        start_ms: u64,
        end_ms: u64,
    },
    Commit(Utterance),
    TurnEnd {
        room_id: String,
        speaker_id: String,
        speaker_name: String,
        at_ms: u64,
        probability: f32,
    },
    ContextUpdated {
        room_id: String,
        title: String,
        hotwords_count: usize,
    },
}

impl MeetingEvent {
    pub fn to_json(&self) -> String {
        let mut o = String::with_capacity(256);
        match self {
            MeetingEvent::SpeakerJoined { room_id, speaker_id, speaker_name, lang_mode } => {
                o.push_str("{\"type\":\"speaker_joined\",\"room_id\":");
                json_escape(room_id, &mut o);
                o.push_str(",\"speaker_id\":");
                json_escape(speaker_id, &mut o);
                o.push_str(",\"speaker_name\":");
                json_escape(speaker_name, &mut o);
                o.push_str(",\"lang_mode\":");
                json_escape(lang_mode, &mut o);
                o.push('}');
            }
            MeetingEvent::LanguageDetected { room_id, speaker_id, speaker_name, lang, confidence } => {
                o.push_str("{\"type\":\"lang_detected\",\"room_id\":");
                json_escape(room_id, &mut o);
                o.push_str(",\"speaker_id\":");
                json_escape(speaker_id, &mut o);
                o.push_str(",\"speaker_name\":");
                json_escape(speaker_name, &mut o);
                o.push_str(",\"lang\":");
                json_escape(lang, &mut o);
                o.push_str(&alloc::format!(",\"confidence\":{confidence:.3}}}"));
            }
            MeetingEvent::Partial {
                room_id,
                speaker_id,
                speaker_name,
                lang,
                open_text,
                tail_text,
                full_text,
                start_ms,
                end_ms,
            } => {
                o.push_str("{\"type\":\"partial\",\"room_id\":");
                json_escape(room_id, &mut o);
                o.push_str(",\"speaker_id\":");
                json_escape(speaker_id, &mut o);
                o.push_str(",\"speaker_name\":");
                json_escape(speaker_name, &mut o);
                o.push_str(",\"lang\":");
                json_escape(lang, &mut o);
                o.push_str(",\"open_text\":");
                json_escape(open_text, &mut o);
                o.push_str(",\"tail_text\":");
                json_escape(tail_text, &mut o);
                o.push_str(",\"full_text\":");
                json_escape(full_text, &mut o);
                o.push_str(",\"timestamp\":");
                json_escape(&format_timestamp_ms(*start_ms), &mut o);
                o.push_str(",\"start_ms\":");
                o.push_str(&start_ms.to_string());
                o.push_str(",\"end_ms\":");
                o.push_str(&end_ms.to_string());
                o.push('}');
            }
            MeetingEvent::Commit(u) => {
                o.push_str("{\"type\":\"commit\",\"utterance\":");
                o.push_str(&u.to_json());
                o.push('}');
            }
            MeetingEvent::TurnEnd { room_id, speaker_id, speaker_name, at_ms, probability } => {
                o.push_str("{\"type\":\"turn_end\",\"room_id\":");
                json_escape(room_id, &mut o);
                o.push_str(",\"speaker_id\":");
                json_escape(speaker_id, &mut o);
                o.push_str(",\"speaker_name\":");
                json_escape(speaker_name, &mut o);
                o.push_str(",\"at_ms\":");
                o.push_str(&at_ms.to_string());
                o.push_str(&alloc::format!(",\"probability\":{probability:.3}}}"));
            }
            MeetingEvent::ContextUpdated { room_id, title, hotwords_count } => {
                o.push_str("{\"type\":\"context_updated\",\"room_id\":");
                json_escape(room_id, &mut o);
                o.push_str(",\"title\":");
                json_escape(title, &mut o);
                o.push_str(",\"hotwords_count\":");
                o.push_str(&hotwords_count.to_string());
                o.push('}');
            }
        }
        o
    }
}

fn push_timed_words_json(words: &[TimedWord], out: &mut String) {
    out.push('[');
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"text\":");
        json_escape(&w.text, out);
        out.push_str(",\"start_ms\":");
        out.push_str(&w.start_ms.to_string());
        out.push_str(",\"end_ms\":");
        out.push_str(&w.end_ms.to_string());
        if w.join {
            out.push_str(",\"join\":true");
        }
        out.push('}');
    }
    out.push(']');
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LangStrategy {
    /// Fixed single language code (e.g. `"vi"`, `"en"`).
    Fixed,
    /// Detect spoken language once on initial speech, then lock for lowest continuous streaming latency.
    AutoOnce,
    /// Re-detect spoken language on every new utterance turn (ideal for mixed Vietnamese + English streams).
    AutoPerTurn,
}

struct SpeakerStream<'pool> {
    speaker_id: String,
    speaker_name: String,
    strategy: LangStrategy,
    active_lang: String,
    lid_allowed: Vec<String>,
    resampler: StreamingResampler,
    conditioner: AudioConditioner,
    session: Option<Session<'pool>>,
    /// Meeting timeline offset (ms from room creation) corresponding to `0.0s` of the current `Session` or `lid_buf`.
    session_anchor_ms: u64,
    /// Total 16 kHz samples fed into the current `Session` (or `lid_buf` before session starts).
    session_samples: u64,
    /// Zero-drop replay buffer while waiting for Auto-LID to hear enough speech.
    lid_buf: Vec<f32>,
    lid_samples_since_check: usize,
    latest_partial: Option<ActivePartial>,
    beam: usize,
    low_cpu: bool,
}

impl<'pool> SpeakerStream<'pool> {
    fn new(
        pool: &'pool ModelPool,
        ctx: &MeetingContext,
        speaker_id: String,
        speaker_name: String,
        lang_spec: &str,
        sample_rate: u32,
        anchor_ms: u64,
        beam: usize,
        low_cpu: bool,
    ) -> Result<Self, String> {
        let spec = lang_spec.trim();
        let (mode_head, scope_tail) = match spec.split_once(':') {
            Some((h, t)) => (h.trim(), Some(t.trim())),
            None => (spec, None),
        };
        let is_auto_once = mode_head.is_empty()
            || mode_head.eq_ignore_ascii_case("auto")
            || mode_head.eq_ignore_ascii_case("auto-all");
        let is_auto_turn = mode_head.eq_ignore_ascii_case("auto-turn")
            || mode_head.eq_ignore_ascii_case("bilingual")
            || mode_head.eq_ignore_ascii_case("auto-turn-all");
        let allow_all_75 = mode_head.eq_ignore_ascii_case("auto-all")
            || mode_head.eq_ignore_ascii_case("auto-turn-all");

        let (strategy, active_lang, lid_allowed, session) = if is_auto_once {
            let allowed = pool.resolve_auto_scope(scope_tail, allow_all_75);
            if pool.has_lid() && allowed.len() > 1 {
                (LangStrategy::AutoOnce, pool.default_lang().to_string(), allowed, None)
            } else {
                let target = allowed.first().map_or(pool.default_lang(), |s| s.as_str());
                let (m, canon) = pool.resolve_lang(target)?;
                let mut s = Session::new(m, &canon, Self::make_opts(beam, low_cpu))?;
                ctx.apply_to_session(&mut s);
                (LangStrategy::Fixed, canon, Vec::new(), Some(s))
            }
        } else if is_auto_turn {
            let allowed = pool.resolve_auto_scope(scope_tail, allow_all_75);
            if pool.has_lid() && allowed.len() > 1 {
                (LangStrategy::AutoPerTurn, pool.default_lang().to_string(), allowed, None)
            } else {
                let target = allowed.first().map_or(pool.default_lang(), |s| s.as_str());
                let (m, canon) = pool.resolve_lang(target)?;
                let mut s = Session::new(m, &canon, Self::make_opts(beam, low_cpu))?;
                ctx.apply_to_session(&mut s);
                (LangStrategy::Fixed, canon, Vec::new(), Some(s))
            }
        } else {
            let (m, canon) = pool.resolve_lang(spec)?;
            let mut s = Session::new(m, &canon, Self::make_opts(beam, low_cpu))?;
            ctx.apply_to_session(&mut s);
            (LangStrategy::Fixed, canon, Vec::new(), Some(s))
        };

        Ok(Self {
            speaker_id,
            speaker_name,
            strategy,
            active_lang,
            lid_allowed,
            resampler: StreamingResampler::new(sample_rate),
            conditioner: AudioConditioner::new(),
            session,
            session_anchor_ms: anchor_ms,
            session_samples: 0,
            lid_buf: Vec::new(),
            lid_samples_since_check: 0,
            latest_partial: None,
            beam,
            low_cpu,
        })
    }

    fn make_opts(beam: usize, low_cpu: bool) -> Options {
        Options {
            beam: if beam == 0 { DEFAULT_BEAM } else { beam },
            low_cpu,
            ..Default::default()
        }
    }

    fn lang_mode_label(&self) -> String {
        match self.strategy {
            LangStrategy::Fixed => self.active_lang.clone(),
            LangStrategy::AutoOnce => alloc::format!("auto({})", self.active_lang),
            LangStrategy::AutoPerTurn => alloc::format!("auto-turn({})", self.active_lang),
        }
    }
}

/// Manages a live multi-speaker meeting room with synchronized timestamps, Auto-LID, and rolling transcripts.
pub struct MeetingRoom<'pool> {
    pool: &'pool ModelPool,
    room_id: String,
    created_wall_ms: u64,
    context: MeetingContext,
    speakers: BTreeMap<String, SpeakerStream<'pool>>,
    utterances: Vec<Utterance>,
    next_seq: u64,
    default_beam: usize,
    low_cpu: bool,
}

impl<'pool> MeetingRoom<'pool> {
    pub fn new(pool: &'pool ModelPool, room_id: impl Into<String>, created_wall_ms: u64) -> Self {
        Self {
            pool,
            room_id: room_id.into(),
            created_wall_ms,
            context: MeetingContext::default(),
            speakers: BTreeMap::new(),
            utterances: Vec::new(),
            next_seq: 1,
            default_beam: DEFAULT_BEAM,
            low_cpu: false,
        }
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn created_wall_ms(&self) -> u64 {
        self.created_wall_ms
    }

    pub fn context(&self) -> &MeetingContext {
        &self.context
    }

    pub fn utterances(&self) -> &[Utterance] {
        &self.utterances
    }

    pub fn speaker_count(&self) -> usize {
        self.speakers.len()
    }

    pub fn set_decode_options(&mut self, beam: usize, low_cpu: bool) {
        self.default_beam = if beam == 0 { DEFAULT_BEAM } else { beam };
        self.low_cpu = low_cpu;
    }

    /// Updates meeting title, agenda, participant names, and hotwords, immediately refreshing context graphs
    /// on all active speaker sessions.
    pub fn update_context(&mut self, ctx: MeetingContext) -> MeetingEvent {
        self.context = ctx;
        for sp in self.speakers.values_mut() {
            if let Some(ref mut s) = sp.session {
                self.context.apply_to_session(s);
            }
        }
        MeetingEvent::ContextUpdated {
            room_id: self.room_id.clone(),
            title: self.context.title.clone(),
            hotwords_count: self.context.hotwords.len(),
        }
    }

    /// Registers or updates a speaker track in the room.
    pub fn ensure_speaker(
        &mut self,
        speaker_id: &str,
        speaker_name: &str,
        lang_spec: &str,
        sample_rate: u32,
        now_wall_ms: u64,
    ) -> Result<Option<MeetingEvent>, String> {
        let id = if speaker_id.trim().is_empty() { "speaker-1" } else { speaker_id.trim() };
        let name = if speaker_name.trim().is_empty() { id } else { speaker_name.trim() };

        if let Some(existing) = self.speakers.get_mut(id) {
            if !speaker_name.trim().is_empty() {
                existing.speaker_name = name.to_string();
            }
            existing.resampler.set_src_rate(sample_rate);
            return Ok(None);
        }

        // Automatically include participant display name in context biasing!
        if !self.context.participants.iter().any(|p| p.eq_ignore_ascii_case(name)) {
            self.context.participants.push(name.to_string());
            for sp in self.speakers.values_mut() {
                if let Some(ref mut s) = sp.session {
                    self.context.apply_to_session(s);
                }
            }
        }

        let anchor_ms = now_wall_ms.saturating_sub(self.created_wall_ms);
        let sp = SpeakerStream::new(
            self.pool,
            &self.context,
            id.to_string(),
            name.to_string(),
            lang_spec,
            sample_rate,
            anchor_ms,
            self.default_beam,
            self.low_cpu,
        )?;
        let lang_mode = sp.lang_mode_label();
        self.speakers.insert(id.to_string(), sp);

        Ok(Some(MeetingEvent::SpeakerJoined {
            room_id: self.room_id.clone(),
            speaker_id: id.to_string(),
            speaker_name: name.to_string(),
            lang_mode,
        }))
    }

    /// Explicitly switches a speaker's language (`"vi"`, `"en"`, `"auto"`, `"auto-turn"`), flushing any open phrase first.
    pub fn set_speaker_language(
        &mut self,
        speaker_id: &str,
        lang_spec: &str,
        now_wall_ms: u64,
    ) -> Result<Vec<MeetingEvent>, String> {
        let mut out = self.flush_speaker(speaker_id, now_wall_ms);
        let Some(old) = self.speakers.remove(speaker_id) else {
            return Ok(out);
        };
        let anchor_ms = now_wall_ms
            .saturating_sub(self.created_wall_ms)
            .max(old.session_anchor_ms + (old.session_samples * 1000) / (SAMPLE_RATE as u64));
        let sp = SpeakerStream::new(
            self.pool,
            &self.context,
            old.speaker_id,
            old.speaker_name,
            lang_spec,
            old.resampler.src_rate(),
            anchor_ms,
            old.beam,
            old.low_cpu,
        )?;
        let evt = MeetingEvent::SpeakerJoined {
            room_id: self.room_id.clone(),
            speaker_id: sp.speaker_id.clone(),
            speaker_name: sp.speaker_name.clone(),
            lang_mode: sp.lang_mode_label(),
        };
        self.speakers.insert(speaker_id.to_string(), sp);
        out.push(evt);
        Ok(out)
    }

    /// Feeds raw PCM bytes (`s16le` or `f32le`, any sample rate, mono/stereo) for `speaker_id` and returns live events.
    #[allow(clippy::too_many_arguments)]
    pub fn push_pcm_bytes(
        &mut self,
        speaker_id: &str,
        speaker_name: &str,
        lang_spec: &str,
        pcm_bytes: &[u8],
        sample_rate: u32,
        channels: u16,
        format: PcmFormat,
        now_wall_ms: u64,
    ) -> Result<Vec<MeetingEvent>, String> {
        let mut events = Vec::new();
        let id = if speaker_id.trim().is_empty() { "speaker-1" } else { speaker_id.trim() };
        if let Some(joined) = self.ensure_speaker(id, speaker_name, lang_spec, sample_rate, now_wall_ms)? {
            events.push(joined);
        }
        let pcm_16k = {
            let sp = self.speakers.get_mut(id).unwrap();
            sp.resampler.set_src_rate(sample_rate);
            let mut resampled = sp.resampler.process_pcm_bytes(pcm_bytes, format, channels);
            sp.conditioner.process_16k_in_place(&mut resampled);
            resampled
        };
        if !pcm_16k.is_empty() {
            self.push_f32_16k_internal(id, &pcm_16k, now_wall_ms, &mut events)?;
        }
        Ok(events)
    }

    /// Feeds 16 kHz mono `f32` audio for `speaker_id` (passing through `AudioConditioner` deadband AGC + soft limiter).
    pub fn push_f32_16k(
        &mut self,
        speaker_id: &str,
        speaker_name: &str,
        lang_spec: &str,
        pcm_16k: &[f32],
        now_wall_ms: u64,
    ) -> Result<Vec<MeetingEvent>, String> {
        let mut events = Vec::new();
        let id = if speaker_id.trim().is_empty() { "speaker-1" } else { speaker_id.trim() };
        if let Some(joined) = self.ensure_speaker(id, speaker_name, lang_spec, SAMPLE_RATE, now_wall_ms)? {
            events.push(joined);
        }
        if !pcm_16k.is_empty() {
            let conditioned = {
                let sp = self.speakers.get_mut(id).unwrap();
                let mut buf = pcm_16k.to_vec();
                sp.conditioner.process_16k_in_place(&mut buf);
                buf
            };
            self.push_f32_16k_internal(id, &conditioned, now_wall_ms, &mut events)?;
        }
        Ok(events)
    }

    fn push_f32_16k_internal(
        &mut self,
        speaker_id: &str,
        pcm_16k: &[f32],
        now_wall_ms: u64,
        events: &mut Vec<MeetingEvent>,
    ) -> Result<(), String> {
        let pool = self.pool;
        let room_id = self.room_id.clone();

        // Step 1: If waiting for Auto-LID, buffer audio and check every 0.32s whether >= 1.1s of voiced speech is ready.
        let need_lid_start = {
            let sp = self.speakers.get_mut(speaker_id).unwrap();
            if sp.session.is_none() {
                if sp.lid_buf.is_empty() && sp.session_samples == 0 {
                    sp.session_anchor_ms = now_wall_ms.saturating_sub(self.created_wall_ms);
                }
                sp.lid_buf.extend_from_slice(pcm_16k);
                sp.lid_samples_since_check += pcm_16k.len();
                if sp.lid_buf.len() > LID_MAX_BUFFER_SAMPLES {
                    let drop_n = sp.lid_buf.len() - LID_MAX_BUFFER_SAMPLES;
                    sp.lid_buf.drain(..drop_n);
                    sp.session_anchor_ms += (drop_n as u64 * 1000) / (SAMPLE_RATE as u64);
                }
                sp.lid_samples_since_check >= 5120 // check every 320 ms
            } else {
                false
            }
        };

        if need_lid_start {
            let chosen = {
                let sp = self.speakers.get_mut(speaker_id).unwrap();
                sp.lid_samples_since_check = 0;
                let (voiced, det) = pool.detect_language_scoped(&sp.lid_buf, &sp.lid_allowed);
                let short_turn_ready = voiced >= LID_FLUSH_MIN_SPEECH_SAMPLES
                    && sp.lid_buf.len() >= (SAMPLE_RATE as usize * 2);
                if voiced >= LID_MIN_SPEECH_SAMPLES || short_turn_ready {
                    Some(pool.choose_lid_lang(det))
                } else {
                    None
                }
            };

            if let Some((lang, confidence)) = chosen {
                let (m, canon) = pool.resolve_lang(&lang)?;
                let replay = {
                    let sp = self.speakers.get_mut(speaker_id).unwrap();
                    let mut s = Session::new(m, &canon, SpeakerStream::make_opts(sp.beam, sp.low_cpu))?;
                    self.context.apply_to_session(&mut s);
                    sp.active_lang = canon.clone();
                    sp.session = Some(s);
                    events.push(MeetingEvent::LanguageDetected {
                        room_id: room_id.clone(),
                        speaker_id: sp.speaker_id.clone(),
                        speaker_name: sp.speaker_name.clone(),
                        lang: canon,
                        confidence,
                    });
                    core::mem::take(&mut sp.lid_buf)
                };
                self.run_session_push(speaker_id, &replay, now_wall_ms, false, events)?;
                return Ok(());
            }
            return Ok(());
        }

        // Step 2: Normal active session streaming push.
        let has_session = self.speakers.get(speaker_id).is_some_and(|sp| sp.session.is_some());
        if has_session {
            self.run_session_push(speaker_id, pcm_16k, now_wall_ms, false, events)?;
        }
        Ok(())
    }

    fn run_session_push(
        &mut self,
        speaker_id: &str,
        pcm_16k: &[f32],
        now_wall_ms: u64,
        is_finish: bool,
        events: &mut Vec<MeetingEvent>,
    ) -> Result<(), String> {
        let (raw_events, anchor_ms, sp_id, sp_name, sp_lang, strategy, beam, low_cpu, total_samples) = {
            let sp = self.speakers.get_mut(speaker_id).unwrap();
            let Some(ref mut s) = sp.session else {
                return Ok(());
            };
            let evs = if is_finish {
                s.finish()
            } else {
                sp.session_samples += pcm_16k.len() as u64;
                s.push(pcm_16k)
            };
            (
                evs,
                sp.session_anchor_ms,
                sp.speaker_id.clone(),
                sp.speaker_name.clone(),
                sp.active_lang.clone(),
                sp.strategy,
                sp.beam,
                sp.low_cpu,
                sp.session_samples,
            )
        };

        let mut committed_in_batch = false;
        let mut partial_is_empty = true;

        for ev in raw_events {
            match ev {
                Event::Partial { open, tail } => {
                    let open_text = join_words(&open);
                    let tail_text = join_words(&tail);
                    let mut full_text = open_text.clone();
                    if !tail_text.is_empty() {
                        let join_no_space = tail.first().is_some_and(|w| w.join);
                        if !full_text.is_empty() && !join_no_space {
                            full_text.push(' ');
                        }
                        full_text.push_str(&tail_text);
                    }
                    let start_sec = open
                        .first()
                        .or_else(|| tail.first())
                        .map_or((total_samples as f32) / (SAMPLE_RATE as f32), |w| w.start);
                    let end_sec = tail
                        .last()
                        .or_else(|| open.last())
                        .map_or(start_sec, |w| w.end);
                    let start_ms = anchor_ms + (start_sec.max(0.0) * 1000.0) as u64;
                    let end_ms = anchor_ms + (end_sec.max(start_sec) * 1000.0) as u64;

                    partial_is_empty = full_text.trim().is_empty();
                    if let Some(sp) = self.speakers.get_mut(speaker_id) {
                        if partial_is_empty {
                            sp.latest_partial = None;
                        } else {
                            sp.latest_partial = Some(ActivePartial {
                                speaker_id: sp_id.clone(),
                                speaker_name: sp_name.clone(),
                                lang: sp_lang.clone(),
                                open_text: open_text.clone(),
                                tail_text: tail_text.clone(),
                                full_text: full_text.clone(),
                                start_ms,
                                end_ms,
                            });
                        }
                    }

                    events.push(MeetingEvent::Partial {
                        room_id: self.room_id.clone(),
                        speaker_id: sp_id.clone(),
                        speaker_name: sp_name.clone(),
                        lang: sp_lang.clone(),
                        open_text,
                        tail_text,
                        full_text,
                        start_ms,
                        end_ms,
                    });
                }
                Event::Commit(words) => {
                    let text = join_words(&words);
                    if text.trim().is_empty() {
                        continue;
                    }
                    committed_in_batch = true;
                    let timed: Vec<TimedWord> = words
                        .iter()
                        .map(|w| TimedWord {
                            text: w.text.clone(),
                            start_ms: anchor_ms + (w.start.max(0.0) * 1000.0) as u64,
                            end_ms: anchor_ms + (w.end.max(w.start) * 1000.0) as u64,
                            join: w.join,
                        })
                        .collect();
                    let start_ms = timed.first().map_or(anchor_ms, |w| w.start_ms);
                    let end_ms = timed.last().map_or(start_ms, |w| w.end_ms);
                    let seq = self.next_seq;
                    self.next_seq += 1;

                    let utt = Utterance {
                        seq,
                        room_id: self.room_id.clone(),
                        speaker_id: sp_id.clone(),
                        speaker_name: sp_name.clone(),
                        lang: sp_lang.clone(),
                        text: text.trim().to_string(),
                        words: timed,
                        start_ms,
                        end_ms,
                        wall_time_ms: now_wall_ms,
                    };
                    self.utterances.push(utt.clone());
                    if let Some(sp) = self.speakers.get_mut(speaker_id) {
                        sp.latest_partial = None;
                    }
                    events.push(MeetingEvent::Commit(utt));
                }
                Event::Eou { at, p } => {
                    let at_ms = anchor_ms + (at.max(0.0) * 1000.0) as u64;
                    events.push(MeetingEvent::TurnEnd {
                        room_id: self.room_id.clone(),
                        speaker_id: sp_id.clone(),
                        speaker_name: sp_name.clone(),
                        at_ms,
                        probability: p,
                    });
                }
                Event::Replace(_) => {
                    // Paragraph replacement at finish(): utterances are already stored per speaker turn in meeting mode.
                }
            }
        }

        // If `AutoPerTurn` bilingual mode is active and a turn cleanly committed with no open partial remaining,
        // reset session to Auto-LID mode so the very next sentence can be recognized in another language!
        if !is_finish && strategy == LangStrategy::AutoPerTurn && committed_in_batch && partial_is_empty {
            if let Some(sp) = self.speakers.get_mut(speaker_id) {
                sp.session_anchor_ms += (sp.session_samples * 1000) / (SAMPLE_RATE as u64);
                sp.session_samples = 0;
                sp.session = None;
                sp.lid_buf.clear();
                sp.lid_samples_since_check = 0;
                let _ = (beam, low_cpu);
            }
        }
        Ok(())
    }

    /// Flushes any pending audio for one speaker (e.g. when they mute or leave), finalizing open words.
    pub fn flush_speaker(&mut self, speaker_id: &str, now_wall_ms: u64) -> Vec<MeetingEvent> {
        let mut events = Vec::new();
        let pending_lid = {
            let Some(sp) = self.speakers.get_mut(speaker_id) else {
                return events;
            };
            if sp.session.is_none() && !sp.lid_buf.is_empty() {
                Some((core::mem::take(&mut sp.lid_buf), sp.lid_allowed.clone()))
            } else {
                None
            }
        };

        if let Some((buf, allowed)) = pending_lid {
            let (voiced, det) = self.pool.detect_language_scoped(&buf, &allowed);
            if voiced >= LID_FLUSH_MIN_SPEECH_SAMPLES {
                let (lang, conf) = self.pool.choose_lid_lang(det);
                if let Ok((m, canon)) = self.pool.resolve_lang(&lang) {
                    if let Some(sp) = self.speakers.get_mut(speaker_id) {
                        if let Ok(mut s) = Session::new(m, &canon, SpeakerStream::make_opts(sp.beam, sp.low_cpu)) {
                            self.context.apply_to_session(&mut s);
                            sp.active_lang = canon.clone();
                            sp.session = Some(s);
                            events.push(MeetingEvent::LanguageDetected {
                                room_id: self.room_id.clone(),
                                speaker_id: sp.speaker_id.clone(),
                                speaker_name: sp.speaker_name.clone(),
                                lang: canon,
                                confidence: conf,
                            });
                        }
                    }
                    let _ = self.run_session_push(speaker_id, &buf, now_wall_ms, false, &mut events);
                }
            }
        }

        let _ = self.run_session_push(speaker_id, &[], now_wall_ms, true, &mut events);

        // Immediately prepare a fresh session (or Auto-LID slot) so the speaker can keep speaking later!
        if let Some(sp) = self.speakers.get_mut(speaker_id) {
            sp.session_anchor_ms = now_wall_ms
                .saturating_sub(self.created_wall_ms)
                .max(sp.session_anchor_ms + (sp.session_samples * 1000) / (SAMPLE_RATE as u64));
            sp.session_samples = 0;
            sp.latest_partial = None;
            match sp.strategy {
                LangStrategy::Fixed | LangStrategy::AutoOnce => {
                    if let Ok((m, canon)) = self.pool.resolve_lang(&sp.active_lang) {
                        if let Ok(mut s) = Session::new(m, &canon, SpeakerStream::make_opts(sp.beam, sp.low_cpu)) {
                            self.context.apply_to_session(&mut s);
                            sp.session = Some(s);
                        }
                    }
                }
                LangStrategy::AutoPerTurn => {
                    sp.session = None;
                    sp.lid_buf.clear();
                }
            }
        }
        events
    }

    /// Flushes all speakers in the meeting room.
    pub fn flush_all(&mut self, now_wall_ms: u64) -> Vec<MeetingEvent> {
        let ids: Vec<String> = self.speakers.keys().cloned().collect();
        let mut all = Vec::new();
        for id in ids {
            all.extend(self.flush_speaker(&id, now_wall_ms));
        }
        all
    }

    /// Returns currently active (unfinished) live speaker partials.
    pub fn active_partials(&self) -> Vec<ActivePartial> {
        self.speakers
            .values()
            .filter_map(|sp| sp.latest_partial.clone())
            .collect()
    }

    /// Formats the meeting transcript as clean Markdown for reading or saving notes.
    pub fn format_markdown(&self, limit: Option<usize>) -> String {
        let mut out = String::new();
        let title = if self.context.title.trim().is_empty() {
            &self.room_id
        } else {
            self.context.title.trim()
        };
        out.push_str(&alloc::format!("# Meeting Transcript: {title}\n\n"));
        if !self.context.agenda.trim().is_empty() {
            out.push_str(&alloc::format!("> **Agenda:** {}\n\n", self.context.agenda.trim()));
        }

        let slice = match limit {
            Some(n) if n < self.utterances.len() => &self.utterances[self.utterances.len() - n..],
            _ => &self.utterances[..],
        };
        for u in slice {
            out.push_str(&alloc::format!(
                "- **[{}]** **{}** *({})*: {}\n",
                format_timestamp_ms(u.start_ms),
                u.speaker_name,
                u.lang,
                u.text
            ));
        }
        for p in self.active_partials() {
            out.push_str(&alloc::format!(
                "- **[{}]** **{}** *({}, đang nói…)*: {}\n",
                format_timestamp_ms(p.start_ms),
                p.speaker_name,
                p.lang,
                p.full_text
            ));
        }
        out
    }

    /// Formats a compact rolling window specifically structured for injection into an AI Agent Bot's LLM prompt.
    pub fn format_for_llm(&self, max_utterances: usize) -> String {
        let mut out = String::new();
        out.push_str("<meeting_live_context>\n");
        if !self.context.title.trim().is_empty() {
            out.push_str(&alloc::format!("Title: {}\n", self.context.title.trim()));
        }
        if !self.context.agenda.trim().is_empty() {
            out.push_str(&alloc::format!("Agenda: {}\n", self.context.agenda.trim()));
        }
        if !self.context.participants.is_empty() {
            out.push_str(&alloc::format!("Participants: {}\n", self.context.participants.join(", ")));
        }
        out.push_str("Transcript:\n");
        let cap = max_utterances.max(1);
        let slice = if self.utterances.len() > cap {
            &self.utterances[self.utterances.len() - cap..]
        } else {
            &self.utterances[..]
        };
        for u in slice {
            out.push_str(&alloc::format!(
                "[{}] {} ({}): {}\n",
                format_timestamp_ms(u.start_ms),
                u.speaker_name,
                u.lang,
                u.text
            ));
        }
        for p in self.active_partials() {
            out.push_str(&alloc::format!(
                "[{}] {} ({}, speaking): {}\n",
                format_timestamp_ms(p.start_ms),
                p.speaker_name,
                p.lang,
                p.full_text
            ));
        }
        out.push_str("</meeting_live_context>");
        out
    }

    /// Exports finalized utterances as standard `.srt` subtitles.
    pub fn format_srt(&self) -> String {
        let mut out = String::new();
        for (idx, u) in self.utterances.iter().enumerate() {
            let end_ms = u.end_ms.max(u.start_ms + 500);
            out.push_str(&alloc::format!(
                "{}\n{} --> {}\n[{}] {}\n\n",
                idx + 1,
                format_srt_time(u.start_ms),
                format_srt_time(end_ms),
                u.speaker_name,
                u.text
            ));
        }
        out
    }

    /// Exports full room snapshot as JSON (`utterances`, `active_partials`, `context`, `supported_langs`).
    pub fn to_snapshot_json(&self, limit: Option<usize>) -> String {
        let mut o = String::with_capacity(1024);
        o.push_str("{\"room_id\":");
        json_escape(&self.room_id, &mut o);
        o.push_str(",\"title\":");
        json_escape(&self.context.title, &mut o);
        o.push_str(",\"agenda\":");
        json_escape(&self.context.agenda, &mut o);
        o.push_str(",\"supported_langs\":[");
        for (i, l) in self.pool.supported_langs().iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            json_escape(l, &mut o);
        }
        o.push_str("],\"hotwords\":[");
        for (i, hw) in self.context.hotwords.iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            json_escape(hw, &mut o);
        }
        o.push_str("],\"participants\":[");
        for (i, p) in self.context.participants.iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            json_escape(p, &mut o);
        }
        o.push_str("],\"utterances\":[");
        let slice = match limit {
            Some(n) if n < self.utterances.len() => &self.utterances[self.utterances.len() - n..],
            _ => &self.utterances[..],
        };
        for (i, u) in slice.iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            o.push_str(&u.to_json());
        }
        o.push_str("],\"active_partials\":[");
        for (i, p) in self.active_partials().iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            o.push_str("{\"speaker_id\":");
            json_escape(&p.speaker_id, &mut o);
            o.push_str(",\"speaker_name\":");
            json_escape(&p.speaker_name, &mut o);
            o.push_str(",\"lang\":");
            json_escape(&p.lang, &mut o);
            o.push_str(",\"open_text\":");
            json_escape(&p.open_text, &mut o);
            o.push_str(",\"tail_text\":");
            json_escape(&p.tail_text, &mut o);
            o.push_str(",\"full_text\":");
            json_escape(&p.full_text, &mut o);
            o.push_str(",\"timestamp\":");
            json_escape(&format_timestamp_ms(p.start_ms), &mut o);
            o.push_str(",\"start_ms\":");
            o.push_str(&p.start_ms.to_string());
            o.push_str(",\"end_ms\":");
            o.push_str(&p.end_ms.to_string());
            o.push('}');
        }
        o.push_str("],\"audio_health\":[");
        for (i, sp) in self.speakers.values().enumerate() {
            if i > 0 {
                o.push(',');
            }
            let st = sp.conditioner.stats();
            o.push_str("{\"speaker_id\":");
            json_escape(&sp.speaker_id, &mut o);
            o.push_str(",\"speaker_name\":");
            json_escape(&sp.speaker_name, &mut o);
            o.push_str(",\"lang_mode\":");
            json_escape(&sp.lang_mode_label(), &mut o);
            o.push_str(&alloc::format!(
                ",\"chunks\":{},\"rms_dbfs\":{:.1},\"raw_max_peak\":{:.4},\"max_peak\":{:.4},\"raw_clipped_samples\":{},\"near_silent_chunks\":{},\"gain_db\":{:.1}}}",
                st.chunks,
                st.last_rms_dbfs,
                st.raw_max_peak,
                st.conditioned_max_peak,
                st.raw_clipped_samples,
                st.near_silent_chunks,
                st.current_gain_db
            ));
        }
        o.push_str("]}");
        o
    }

    /// Returns the latest committed utterance sequence number (0 if none yet).
    pub fn latest_seq(&self) -> u64 {
        self.utterances.last().map_or(0, |u| u.seq)
    }

    /// Returns total committed utterances in this room.
    pub fn utterance_count(&self) -> usize {
        self.utterances.len()
    }

    /// Returns registered speaker display names in this room.
    pub fn speaker_names(&self) -> Vec<String> {
        self.speakers.values().map(|s| s.speaker_name.clone()).collect()
    }

    /// Ultra-low-token incremental delta / summary formatter for AI agents (VNBot / MCP / LLM).
    pub fn format_compact(&self, opts: &crate::meeting::compact::CompactOptions) -> crate::meeting::compact::CompactResult {
        let partials = if opts.include_partial {
            self.active_partials()
        } else {
            Vec::new()
        };
        crate::meeting::compact::compact_utterances(&self.utterances, &partials, opts)
    }
}

impl ModelPool {
    /// One-shot transcription of 16 kHz mono `f32` audio (used by OpenAI-compatible `/v1/audio/transcriptions`).
    /// Supports explicit language (`vi`, `en`, `ja`, ...), `"auto"` via TinyLID, and optional prompt hotwords.
    pub fn transcribe_16k(
        &self,
        samples_16k: &[f32],
        lang: Option<&str>,
        prompt: Option<&str>,
    ) -> Result<(String, String), String> {
        if samples_16k.is_empty() {
            return Ok((String::new(), self.default_lang().to_string()));
        }
        let conditioned = condition_batch_16k(samples_16k);
        let chosen_lang = match lang.map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto")) {
            Some(l) => l.to_string(),
            None => {
                let allowed = self.resolve_auto_scope(None, false);
                let (_voiced, det) = self.detect_language_scoped(&conditioned, &allowed);
                self.choose_lid_lang(det).0
            }
        };
        let (models, canon) = self.resolve_lang(&chosen_lang)?;
        let opts = Options {
            beam: DEFAULT_BEAM,
            low_cpu: false,
            ..Default::default()
        };
        let mut session = Session::new(models, &canon, opts)
            .map_err(|e| alloc::format!("session init failed: {e:?}"))?;
        if let Some(p) = prompt.map(str::trim).filter(|s| !s.is_empty()) {
            let phrases: Vec<(&str, f32)> = p
                .split(|c| c == ',' || c == '\n' || c == ';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| (s, 1.0f32))
                .collect();
            if !phrases.is_empty() {
                session.set_context(&phrases, DEFAULT_CONTEXT_SCORE);
            }
        }
        let mut parts: Vec<String> = Vec::new();
        for chunk in conditioned.chunks(SAMPLE_RATE as usize) {
            for ev in session.push(chunk) {
                if let Event::Commit(words) = ev {
                    let t = join_words(&words);
                    if !t.trim().is_empty() {
                        parts.push(t.trim().to_string());
                    }
                }
            }
        }
        for ev in session.finish() {
            if let Event::Commit(words) = ev {
                let t = join_words(&words);
                if !t.trim().is_empty() {
                    parts.push(t.trim().to_string());
                }
            }
        }
        Ok((parts.join(" ").trim().to_string(), canon))
    }
}
