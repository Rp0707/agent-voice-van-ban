//! Ultra-low-token transcript compaction & incremental cursor engine for AI Agents (VNBot / MCP / LLM).
//!
//! Pure safe Rust (`alloc`-only, zero external dependencies):
//! - Monotonic cursor delta (`since_seq`): agents only read NEW utterances since last poll.
//! - Consecutive same-speaker turn merging: cuts repeated speaker/timestamp prefixes by 50-70%.
//! - Standalone filler & duplicate stripping (Vietnamese + English backchannels).
//! - Keyword / mention watch filtering (`watch`) for near-zero idle token burn.
//! - Hard token budget enforcement (`max_tokens`) with UTF-8/Vietnamese-aware token estimation.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::meeting::engine::{ActivePartial, Utterance, format_timestamp_ms, json_escape};

/// Standalone Vietnamese & English filler/backchannel utterances that add noise and burn tokens.
const FILLER_PHRASES: &[&str] = &[
    "ừ", "ừm", "ờ", "ờm", "à", "à ừ", "ơ", "ớ", "hả", "hử", "ha", "hà",
    "uh", "um", "uhm", "uh-huh", "mm", "hmm", "hm", "mhm", "ah", "er", "erm",
];

/// Fast, dependency-free token estimator calibrated for mixed Vietnamese + English text.
///
/// - ASCII runs average ~4 bytes per BPE token.
/// - Non-ASCII UTF-8 characters (Vietnamese diacritics, CJK, Cyrillic) average ~1.4-2.0 chars per token.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_chars = 0usize;
    let mut non_ascii_chars = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    // ~0.26 tokens/ASCII char + ~0.62 tokens/non-ASCII char, rounded up.
    ((ascii_chars * 26 + non_ascii_chars * 62 + 99) / 100).max(1)
}

/// Returns `true` if `text` is empty or consists solely of punctuation / filler backchannel words.
pub fn is_filler_only(text: &str) -> bool {
    let cleaned: String = text
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect();
    let norm = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if norm.is_empty() {
        return true;
    }
    if norm.len() > 12 {
        return false;
    }
    FILLER_PHRASES.iter().any(|&f| norm == f)
}

/// Options controlling Rust-side token compaction for agent polling & summaries.
#[derive(Clone, Debug)]
pub struct CompactOptions {
    /// Return only utterances with `seq > since_seq` (0 = from beginning).
    pub since_seq: u64,
    /// Hard upper bound on estimated output tokens (0 = unlimited).
    pub max_tokens: usize,
    /// Merge consecutive utterances from the same speaker separated by at most this many milliseconds.
    pub merge_gap_ms: u64,
    /// Drop standalone filler/backchannel utterances.
    pub drop_fillers: bool,
    /// Drop exact consecutive duplicates from the same speaker.
    pub dedup: bool,
    /// Include compact `[MM:SS]` timestamps on merged turns.
    pub include_timestamps: bool,
    /// Include unfinished live partial captions at the end.
    pub include_partial: bool,
    /// Optional case-insensitive keywords; when non-empty, keep matching turns (+1 preceding turn for context).
    pub watch_keywords: Vec<String>,
    /// Optional speaker filter (matches `speaker_id` or `speaker_name` case-insensitively).
    pub speakers: Vec<String>,
}

impl Default for CompactOptions {
    fn default() -> Self {
        Self {
            since_seq: 0,
            max_tokens: 320,
            merge_gap_ms: 15_000,
            drop_fillers: true,
            dedup: true,
            include_timestamps: true,
            include_partial: false,
            watch_keywords: Vec::new(),
            speakers: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct MergedTurn {
    speaker_id: String,
    speaker_name: String,
    start_ms: u64,
    end_ms: u64,
    text: String,
}

/// Result of Rust-side token compaction.
#[derive(Clone, Debug)]
pub struct CompactResult {
    /// Latest sequence number present in the room (pass back as `since_seq` next poll).
    pub cursor: u64,
    /// Number of raw utterances inspected after `since_seq`.
    pub total_new: usize,
    /// Number of merged turns included in `text`.
    pub returned_lines: usize,
    /// Older merged turns omitted to fit `max_tokens`.
    pub dropped_older: usize,
    /// Noise/filler/duplicate utterances dropped before formatting.
    pub dropped_noise: usize,
    /// Estimated token count of `text`.
    pub est_tokens: usize,
    /// Estimated token count of equivalent raw JSON utterances (for measuring savings).
    pub raw_json_est_tokens: usize,
    /// Compact plain-text transcript ready for LLM / MCP consumption.
    pub text: String,
}

impl CompactResult {
    /// Percentage of tokens saved compared to raw JSON (0..=100).
    pub fn saved_pct(&self) -> u32 {
        if self.raw_json_est_tokens == 0 || self.est_tokens >= self.raw_json_est_tokens {
            return 0;
        }
        (((self.raw_json_est_tokens - self.est_tokens) * 100) / self.raw_json_est_tokens) as u32
    }

    /// Ultra-compact JSON representation for REST/SDK callers.
    pub fn to_json(&self) -> String {
        let mut o = String::with_capacity(self.text.len() + 128);
        o.push_str("{\"cursor\":");
        o.push_str(&self.cursor.to_string());
        o.push_str(",\"new\":");
        o.push_str(&self.total_new.to_string());
        o.push_str(",\"lines\":");
        o.push_str(&self.returned_lines.to_string());
        o.push_str(",\"dropped_older\":");
        o.push_str(&self.dropped_older.to_string());
        o.push_str(",\"dropped_noise\":");
        o.push_str(&self.dropped_noise.to_string());
        o.push_str(",\"est_tokens\":");
        o.push_str(&self.est_tokens.to_string());
        o.push_str(",\"saved_pct\":");
        o.push_str(&self.saved_pct().to_string());
        o.push_str(",\"text\":");
        json_escape(&self.text, &mut o);
        o.push('}');
        o
    }

    /// Minimal plain-text envelope for MCP tool responses (avoids JSON key overhead inside LLM context).
    pub fn to_mcp_text(&self) -> String {
        if self.text.is_empty() {
            return alloc::format!("cursor={} (no new speech)", self.cursor);
        }
        let mut out = String::with_capacity(self.text.len() + 48);
        out.push_str(&alloc::format!("cursor={}", self.cursor));
        if self.dropped_older > 0 {
            out.push_str(&alloc::format!(" (+{} older omitted)", self.dropped_older));
        }
        out.push('\n');
        out.push_str(&self.text);
        out
    }
}

/// Compacts meeting utterances into the smallest possible token representation while preserving
/// speaker attribution, timeline order, and latest context within `opts.max_tokens`.
pub fn compact_utterances(
    utterances: &[Utterance],
    partials: &[ActivePartial],
    opts: &CompactOptions,
) -> CompactResult {
    let cursor = utterances.last().map_or(opts.since_seq, |u| u.seq);
    let speaker_filters: Vec<String> = opts
        .speakers
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let watch_filters: Vec<String> = opts
        .watch_keywords
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut total_new = 0usize;
    let mut dropped_noise = 0usize;
    let mut raw_json_bytes = 0usize;
    let mut merged: Vec<MergedTurn> = Vec::new();
    let mut last_raw_text_by_speaker: Option<(String, String)> = None;

    for u in utterances {
        if u.seq <= opts.since_seq {
            continue;
        }
        total_new += 1;
        // Approximate raw JSON footprint for savings metric (~135 bytes overhead per utterance + text).
        raw_json_bytes += 135 + u.speaker_name.len() + u.speaker_id.len() + u.text.len();

        if !speaker_filters.is_empty() {
            let sid = u.speaker_id.to_lowercase();
            let sname = u.speaker_name.to_lowercase();
            if !speaker_filters.iter().any(|f| sid == *f || sname.contains(f.as_str())) {
                continue;
            }
        }

        let trimmed = u.text.trim();
        if opts.drop_fillers && is_filler_only(trimmed) {
            dropped_noise += 1;
            continue;
        }

        if opts.dedup {
            let norm = trimmed.to_lowercase();
            if let Some((ref prev_sp, ref prev_norm)) = last_raw_text_by_speaker {
                if prev_sp == &u.speaker_id && prev_norm == &norm {
                    dropped_noise += 1;
                    continue;
                }
            }
            last_raw_text_by_speaker = Some((u.speaker_id.clone(), norm));
        }

        let can_merge = merged.last().is_some_and(|prev| {
            prev.speaker_id == u.speaker_id
                && u.start_ms.saturating_sub(prev.end_ms) <= opts.merge_gap_ms
        });
        if can_merge {
            if let Some(prev) = merged.last_mut() {
                if !prev.text.is_empty() {
                    prev.text.push(' ');
                }
                prev.text.push_str(trimmed);
                prev.end_ms = prev.end_ms.max(u.end_ms);
            }
        } else {
            merged.push(MergedTurn {
                speaker_id: u.speaker_id.clone(),
                speaker_name: u.speaker_name.clone(),
                start_ms: u.start_ms,
                end_ms: u.end_ms,
                text: trimmed.to_string(),
            });
        }
    }

    // Apply optional keyword watch filter (keeps matched turns + 1 preceding turn for context).
    if !watch_filters.is_empty() && !merged.is_empty() {
        let mut keep = alloc::vec![false; merged.len()];
        for (i, t) in merged.iter().enumerate() {
            let hay = t.text.to_lowercase();
            if watch_filters.iter().any(|kw| hay.contains(kw.as_str())) {
                keep[i] = true;
                if i > 0 {
                    keep[i - 1] = true;
                }
            }
        }
        let mut filtered = Vec::new();
        for (i, t) in merged.into_iter().enumerate() {
            if keep[i] {
                filtered.push(t);
            }
        }
        merged = filtered;
    }

    // Format candidate lines (ultra-compact: `[MM:SS] Name: text` or `Name: text`).
    let mut lines: Vec<String> = Vec::with_capacity(merged.len() + partials.len());
    for t in &merged {
        let line = if opts.include_timestamps {
            alloc::format!("[{}] {}: {}", format_timestamp_ms(t.start_ms), t.speaker_name, t.text)
        } else {
            alloc::format!("{}: {}", t.speaker_name, t.text)
        };
        lines.push(line);
    }
    if opts.include_partial {
        for p in partials {
            let txt = p.full_text.trim();
            if txt.is_empty() {
                continue;
            }
            if !speaker_filters.is_empty() {
                let sid = p.speaker_id.to_lowercase();
                let sname = p.speaker_name.to_lowercase();
                if !speaker_filters.iter().any(|f| sid == *f || sname.contains(f.as_str())) {
                    continue;
                }
            }
            lines.push(alloc::format!("{} (live): {}", p.speaker_name, txt));
        }
    }

    // Enforce hard token budget from newest -> oldest so recent speech is never truncated.
    let mut selected_rev: Vec<String> = Vec::new();
    let mut used_tokens = 0usize;
    let mut dropped_older = 0usize;

    for line in lines.into_iter().rev() {
        let line_toks = estimate_tokens(&line) + 1;
        if opts.max_tokens > 0 && !selected_rev.is_empty() && used_tokens + line_toks > opts.max_tokens {
            dropped_older += 1;
            continue;
        }
        if opts.max_tokens > 0 && selected_rev.is_empty() && line_toks > opts.max_tokens {
            // Single newest line exceeds budget: trim cleanly on a UTF-8 char boundary.
            let max_chars = (opts.max_tokens * 3).max(24);
            let truncated: String = line.chars().take(max_chars).collect();
            let with_ellipsis = alloc::format!("{truncated}…");
            used_tokens = estimate_tokens(&with_ellipsis);
            selected_rev.push(with_ellipsis);
        } else {
            used_tokens += line_toks;
            selected_rev.push(line);
        }
    }

    selected_rev.reverse();
    let returned_lines = selected_rev.len();
    let text = selected_rev.join("\n");
    let est_tokens = estimate_tokens(&text);
    let raw_json_est_tokens = if raw_json_bytes == 0 {
        0
    } else {
        (raw_json_bytes / 3).max(est_tokens)
    };

    CompactResult {
        cursor,
        total_new,
        returned_lines,
        dropped_older,
        dropped_noise,
        est_tokens,
        raw_json_est_tokens,
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_utt(seq: u64, sp: &str, start_ms: u64, end_ms: u64, text: &str) -> Utterance {
        Utterance {
            seq,
            room_id: "r".into(),
            speaker_id: sp.into(),
            speaker_name: sp.into(),
            lang: "vi".into(),
            text: text.into(),
            words: Vec::new(),
            start_ms,
            end_ms,
            wall_time_ms: start_ms,
        }
    }

    #[test]
    fn merges_consecutive_speaker_and_strips_fillers() {
        let utts = vec![
            mk_utt(1, "An", 1000, 2000, "Chào mọi người"),
            mk_utt(2, "An", 2500, 3000, "ừm"),
            mk_utt(3, "An", 3200, 5000, "hôm nay chốt API VNBot"),
            mk_utt(4, "An", 5500, 6500, "hôm nay chốt API VNBot"), // exact dup
            mk_utt(5, "Bình", 7000, 9000, "OK để mình xử lý phần Rust"),
        ];
        let res = compact_utterances(&utts, &[], &CompactOptions::default());
        assert_eq!(res.cursor, 5);
        assert_eq!(res.dropped_noise, 2);
        assert_eq!(res.returned_lines, 2);
        assert!(res.text.contains("[00:01] An: Chào mọi người hôm nay chốt API VNBot"));
        assert!(res.text.contains("[00:07] Bình: OK để mình xử lý phần Rust"));
        assert!(res.saved_pct() >= 50, "expected >=50% token savings, got {}%", res.saved_pct());
    }

    #[test]
    fn incremental_cursor_returns_only_new_lines() {
        let utts = vec![
            mk_utt(1, "An", 1000, 2000, "Câu cũ một"),
            mk_utt(2, "Bình", 3000, 4000, "Câu cũ hai"),
            mk_utt(3, "An", 10000, 12000, "Câu mới cần agent đọc"),
        ];
        let opts = CompactOptions {
            since_seq: 2,
            ..Default::default()
        };
        let res = compact_utterances(&utts, &[], &opts);
        assert_eq!(res.cursor, 3);
        assert_eq!(res.total_new, 1);
        assert_eq!(res.returned_lines, 1);
        assert!(!res.text.contains("Câu cũ"));
        assert!(res.text.contains("Câu mới cần agent đọc"));

        // Next poll with cursor=3 returns empty
        let opts2 = CompactOptions {
            since_seq: res.cursor,
            ..Default::default()
        };
        let res2 = compact_utterances(&utts, &[], &opts2);
        assert_eq!(res2.total_new, 0);
        assert!(res2.text.is_empty());
        assert_eq!(res2.to_mcp_text(), "cursor=3 (no new speech)");
    }

    #[test]
    fn watch_keywords_and_token_budget() {
        let utts = vec![
            mk_utt(1, "An", 1000, 2000, "Thời tiết hôm nay đẹp quá"),
            mk_utt(2, "Bình", 3000, 4000, "Anh em chuẩn bị sprint mới"),
            mk_utt(3, "An", 25000, 27000, "Nhờ VNBot ghi lại deadline thứ Sáu"),
            mk_utt(4, "Chi", 45000, 47000, "Mọi người ăn trưa gì chưa"),
        ];
        let opts = CompactOptions {
            watch_keywords: vec!["vnbot".into()],
            ..Default::default()
        };
        let res = compact_utterances(&utts, &[], &opts);
        assert_eq!(res.returned_lines, 2); // turn 2 (context) + turn 3 (match)
        assert!(res.text.contains("VNBot"));
        assert!(!res.text.contains("Thời tiết"));
        assert!(!res.text.contains("ăn trưa"));
    }
}
