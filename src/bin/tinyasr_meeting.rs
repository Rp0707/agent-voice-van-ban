//! Standalone Real-Time Meeting Plugin Server for `tinyasr`.
//!
//! Zero external dependencies (`std` only):
//! - Dedicated ASR Actor thread managing `ModelPool` + multi-room `MeetingRoom` instances
//! - RFC 6455 WebSocket audio ingest (`/ws/audio`) & live event streaming (`/ws/events`)
//! - HTTP/1.1 REST & SSE endpoints (`/api/transcript`, `/api/context`, `/api/flush`, `/api/events`, `/api/health`)
//! - Embedded Live Meeting Reader UI (`GET /`)

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use tinyasr::DEFAULT_CONTEXT_SCORE;
use tinyasr::meeting::{
    CompactOptions, CompactResult, MeetingContext, MeetingEvent, MeetingRoom, ModelPool, PcmFormat,
    decode_wav_to_16k_mono_f32, json_escape,
};

const READER_HTML: &str = include_str!("../../web/meeting_reader.html");
const BETA_VERSION: &str = "0.3.0-beta.1";
const BETA_LABEL: &str = "BẢN BETA MỚI — VNBot & Low-Token Rust";
const GITHUB_REPO_URL: &str = "https://github.com/Rp0707/agent-voice-van-ban";

fn now_wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

// ---------------------------------------------------------------------------
// Actor Commands & Live Event Broadcast Bus
// ---------------------------------------------------------------------------

enum TranscriptFormat {
    Json,
    Markdown,
    Llm,
    Srt,
}

enum EngineCmd {
    PushAudio {
        room: String,
        speaker_id: String,
        speaker_name: String,
        lang: String,
        pcm: Vec<u8>,
        rate: u32,
        channels: u16,
        format: PcmFormat,
        reply: Sender<Result<Vec<MeetingEvent>, String>>,
    },
    FlushSpeaker {
        room: String,
        speaker_id: Option<String>,
        reply: Sender<Vec<MeetingEvent>>,
    },
    SetSpeakerLang {
        room: String,
        speaker_id: String,
        lang: String,
        reply: Sender<Result<Vec<MeetingEvent>, String>>,
    },
    UpdateContext {
        room: String,
        ctx: MeetingContext,
        reply: Sender<MeetingEvent>,
    },
    GetSnapshot {
        room: String,
        format: TranscriptFormat,
        limit: Option<usize>,
        reply: Sender<String>,
    },
    GetCompactDelta {
        room: String,
        opts: CompactOptions,
        reply: Sender<CompactResult>,
    },
    GetRoomStatus {
        room: String,
        reply: Sender<String>,
    },
    ListRooms {
        reply: Sender<String>,
    },
}

type SubscriberList = Arc<Mutex<Vec<(String, Sender<String>)>>>;

#[derive(Clone)]
struct WebhookRule {
    id: u64,
    room: String,
    url: String,
    watch: Vec<String>,
    max_tokens: usize,
    cooldown_ms: u64,
    last_fired_ms: u64,
    last_seq: u64,
}

type HookList = Arc<Mutex<Vec<WebhookRule>>>;

fn broadcast_events(subs: &SubscriberList, room: &str, events: &[MeetingEvent]) {
    if events.is_empty() {
        return;
    }
    let payloads: Vec<String> = events.iter().map(|e| e.to_json()).collect();
    let mut guard = match subs.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    guard.retain(|(sub_room, tx)| {
        if sub_room != "*" && sub_room != room {
            return true;
        }
        for p in &payloads {
            if tx.send(p.clone()).is_err() {
                return false;
            }
        }
        true
    });
}

/// Evaluates registered Rust webhooks on newly committed utterances.
/// Fires an async HTTP POST ONLY when watch keywords match and cooldown has elapsed (0 LLM tokens while idle!).
fn maybe_dispatch_webhooks(
    hooks: &HookList,
    room_key: &str,
    room: &MeetingRoom<'_>,
    events: &[MeetingEvent],
) {
    let commits: Vec<&tinyasr::meeting::Utterance> = events
        .iter()
        .filter_map(|e| match e {
            MeetingEvent::Commit(u) => Some(u),
            _ => None,
        })
        .collect();
    if commits.is_empty() {
        return;
    }
    let now = now_wall_ms();
    let mut to_send: Vec<(String, String)> = Vec::new();

    if let Ok(mut guard) = hooks.lock() {
        for h in guard.iter_mut() {
            if h.room != "*" && h.room != room_key {
                continue;
            }
            if now.saturating_sub(h.last_fired_ms) < h.cooldown_ms {
                continue;
            }
            let matched = if h.watch.is_empty() {
                true
            } else {
                commits.iter().any(|u| {
                    let low = u.text.to_lowercase();
                    h.watch.iter().any(|kw| low.contains(kw.as_str()))
                })
            };
            if !matched {
                continue;
            }
            let opts = CompactOptions {
                since_seq: h.last_seq,
                max_tokens: h.max_tokens,
                watch_keywords: h.watch.clone(),
                ..Default::default()
            };
            let res = room.format_compact(&opts);
            if res.text.is_empty() {
                continue;
            }
            h.last_fired_ms = now;
            h.last_seq = res.cursor;
            to_send.push((h.url.clone(), res.to_json()));
        }
    }

    for (url, payload) in to_send {
        thread::spawn(move || {
            let _ = std::process::Command::new("curl")
                .args([
                    "-fsS",
                    "--max-time",
                    "8",
                    "-X",
                    "POST",
                    "-H",
                    "Content-Type: application/json",
                    "-d",
                    &payload,
                    &url,
                ])
                .output();
        });
    }
}

fn run_engine_actor(
    pool: &'static ModelPool,
    rx: Receiver<EngineCmd>,
    subs: SubscriberList,
    hooks: HookList,
) {
    let mut rooms: BTreeMap<String, MeetingRoom<'static>> = BTreeMap::new();

    let ensure_room = |rooms: &mut BTreeMap<String, MeetingRoom<'static>>, name: &str| {
        let key = if name.trim().is_empty() { "default" } else { name.trim() };
        if !rooms.contains_key(key) {
            rooms.insert(key.to_string(), MeetingRoom::new(pool, key, now_wall_ms()));
        }
        key.to_string()
    };

    while let Ok(cmd) = rx.recv() {
        match cmd {
            EngineCmd::PushAudio {
                room,
                speaker_id,
                speaker_name,
                lang,
                pcm,
                rate,
                channels,
                format,
                reply,
            } => {
                let rkey = ensure_room(&mut rooms, &room);
                let res = rooms.get_mut(&rkey).unwrap().push_pcm_bytes(
                    &speaker_id,
                    &speaker_name,
                    &lang,
                    &pcm,
                    rate,
                    channels,
                    format,
                    now_wall_ms(),
                );
                if let Ok(ref evs) = res {
                    broadcast_events(&subs, &rkey, evs);
                    maybe_dispatch_webhooks(&hooks, &rkey, rooms.get(&rkey).unwrap(), evs);
                }
                let _ = reply.send(res);
            }
            EngineCmd::FlushSpeaker { room, speaker_id, reply } => {
                let rkey = ensure_room(&mut rooms, &room);
                let evs = {
                    let r = rooms.get_mut(&rkey).unwrap();
                    match speaker_id {
                        Some(ref sp) if !sp.trim().is_empty() => r.flush_speaker(sp.trim(), now_wall_ms()),
                        _ => r.flush_all(now_wall_ms()),
                    }
                };
                broadcast_events(&subs, &rkey, &evs);
                maybe_dispatch_webhooks(&hooks, &rkey, rooms.get(&rkey).unwrap(), &evs);
                let _ = reply.send(evs);
            }
            EngineCmd::SetSpeakerLang { room, speaker_id, lang, reply } => {
                let rkey = ensure_room(&mut rooms, &room);
                let res = rooms
                    .get_mut(&rkey)
                    .unwrap()
                    .set_speaker_language(&speaker_id, &lang, now_wall_ms());
                if let Ok(ref evs) = res {
                    broadcast_events(&subs, &rkey, evs);
                }
                let _ = reply.send(res);
            }
            EngineCmd::UpdateContext { room, ctx, reply } => {
                let rkey = ensure_room(&mut rooms, &room);
                let ev = rooms.get_mut(&rkey).unwrap().update_context(ctx);
                broadcast_events(&subs, &rkey, std::slice::from_ref(&ev));
                let _ = reply.send(ev);
            }
            EngineCmd::GetSnapshot { room, format, limit, reply } => {
                let rkey = ensure_room(&mut rooms, &room);
                let r = rooms.get(&rkey).unwrap();
                let out = match format {
                    TranscriptFormat::Json => r.to_snapshot_json(limit),
                    TranscriptFormat::Markdown => r.format_markdown(limit),
                    TranscriptFormat::Llm => r.format_for_llm(limit.unwrap_or(50)),
                    TranscriptFormat::Srt => r.format_srt(),
                };
                let _ = reply.send(out);
            }
            EngineCmd::GetCompactDelta { room, opts, reply } => {
                let rkey = ensure_room(&mut rooms, &room);
                let r = rooms.get(&rkey).unwrap();
                let res = r.format_compact(&opts);
                let _ = reply.send(res);
            }
            EngineCmd::GetRoomStatus { room, reply } => {
                let rkey = ensure_room(&mut rooms, &room);
                let r = rooms.get(&rkey).unwrap();
                let speakers = r.speaker_names();
                let sp_str = if speakers.is_empty() {
                    "none".to_string()
                } else {
                    speakers.join(",")
                };
                let status = format!(
                    "room={} seq={} utterances={} speakers={} langs={} title={}",
                    rkey,
                    r.latest_seq(),
                    r.utterance_count(),
                    sp_str,
                    pool.supported_langs().len(),
                    if r.context().title.is_empty() { "-" } else { r.context().title.trim() }
                );
                let _ = reply.send(status);
            }
            EngineCmd::ListRooms { reply } => {
                let mut o = String::from("{\"rooms\":[");
                for (i, (id, r)) in rooms.iter().enumerate() {
                    if i > 0 {
                        o.push(',');
                    }
                    o.push_str("{\"room_id\":");
                    json_escape(id, &mut o);
                    o.push_str(",\"title\":");
                    json_escape(&r.context().title, &mut o);
                    o.push_str(",\"speakers\":");
                    o.push_str(&r.speaker_count().to_string());
                    o.push_str(",\"utterances\":");
                    o.push_str(&r.utterances().len().to_string());
                    o.push('}');
                }
                o.push_str("]}");
                let _ = reply.send(o);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal RFC 6455 WebSocket + SHA-1 + Base64 + Query/JSON Parsers
// ---------------------------------------------------------------------------

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            let j = i * 4;
            w[i] = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn ws_accept_key(client_key: &str) -> String {
    let mut s = String::from(client_key.trim());
    s.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64_encode(&sha1(s.as_bytes()))
}

enum WsFrame {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong,
    Close,
}

fn read_ws_message(r: &mut impl Read) -> std::io::Result<WsFrame> {
    let mut msg_opcode: Option<u8> = None;
    let mut msg_buf: Vec<u8> = Vec::new();

    loop {
        let mut hdr = [0u8; 2];
        r.read_exact(&mut hdr)?;
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        let mut len = (hdr[1] & 0x7f) as usize;

        if len == 126 {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            len = u16::from_be_bytes(b) as usize;
        } else if len == 127 {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            let l64 = u64::from_be_bytes(b);
            if l64 > 32 * 1024 * 1024 {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "ws frame too large"));
            }
            len = l64 as usize;
        }

        let mut mask = [0u8; 4];
        if masked {
            r.read_exact(&mut mask)?;
        }

        let mut payload = vec![0u8; len];
        if len > 0 {
            r.read_exact(&mut payload)?;
        }
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
        }

        match opcode {
            0x8 => return Ok(WsFrame::Close),
            0x9 => return Ok(WsFrame::Ping(payload)),
            0xA => return Ok(WsFrame::Pong),
            0x1 | 0x2 => {
                msg_opcode = Some(opcode);
                msg_buf.extend_from_slice(&payload);
                if fin {
                    break;
                }
            }
            0x0 => {
                msg_buf.extend_from_slice(&payload);
                if fin {
                    break;
                }
            }
            _ => return Ok(WsFrame::Close),
        }
    }

    match msg_opcode.unwrap_or(0x2) {
        0x1 => {
            let s = String::from_utf8(msg_buf)
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid utf8"))?;
            Ok(WsFrame::Text(s))
        }
        _ => Ok(WsFrame::Binary(msg_buf)),
    }
}

fn write_ws_frame(w: &mut impl Write, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut hdr = Vec::with_capacity(10);
    hdr.push(0x80 | (opcode & 0x0f));
    if payload.len() < 126 {
        hdr.push(payload.len() as u8);
    } else if payload.len() <= u16::MAX as usize {
        hdr.push(126);
        hdr.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        hdr.push(127);
        hdr.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    w.write_all(&hdr)?;
    w.write_all(payload)?;
    w.flush()
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(q: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for part in q.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (url_decode(k), url_decode(v)),
            None => (url_decode(part), String::new()),
        };
        map.insert(k, v);
    }
    map
}

/// Lightweight JSON field extractors for control/context JSON payloads (`{"type":"...", "title":"...", "hotwords":[...]}`).
fn json_get_str(json: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let idx = json.find(&pat)?;
    let after = json[idx + pat.len()..].trim_start();
    let after = after.strip_prefix(':')?.trim_start();
    if !after.starts_with('"') {
        return None;
    }
    let mut chars = after[1..].chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => {
                if let Some(esc) = chars.next() {
                    match esc {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'u' => {
                            let hex: String = chars.by_ref().take(4).collect();
                            if let Ok(code) = u32::from_str_radix(&hex, 16) {
                                if let Some(ch) = char::from_u32(code) {
                                    out.push(ch);
                                }
                            }
                        }
                        other => out.push(other),
                    }
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn json_get_u32(json: &str, key: &str) -> Option<u32> {
    let pat = format!("\"{key}\"");
    let idx = json.find(&pat)?;
    let after = json[idx + pat.len()..].trim_start().strip_prefix(':')?.trim_start();
    let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    num_str.parse().ok()
}

fn json_get_str_array(json: &str, key: &str) -> Vec<String> {
    let pat = format!("\"{key}\"");
    let Some(idx) = json.find(&pat) else {
        return Vec::new();
    };
    let Some(after) = json[idx + pat.len()..].trim_start().strip_prefix(':') else {
        return Vec::new();
    };
    let after = after.trim_start();
    if !after.starts_with('[') {
        return Vec::new();
    }
    let mut items = Vec::new();
    let mut chars = after[1..].chars();
    let mut in_str = false;
    let mut cur = String::new();
    while let Some(c) = chars.next() {
        if !in_str {
            match c {
                ']' => break,
                '"' => {
                    in_str = true;
                    cur.clear();
                }
                _ => {}
            }
        } else {
            match c {
                '"' => {
                    in_str = false;
                    let trimmed = cur.trim();
                    if !trimmed.is_empty() {
                        items.push(trimmed.to_string());
                    }
                }
                '\\' => {
                    if let Some(esc) = chars.next() {
                        cur.push(esc);
                    }
                }
                other => cur.push(other),
            }
        }
    }
    items
}

fn parse_context_json(body: &str) -> MeetingContext {
    MeetingContext {
        title: json_get_str(body, "title").unwrap_or_default(),
        agenda: json_get_str(body, "agenda").unwrap_or_default(),
        participants: json_get_str_array(body, "participants"),
        hotwords: json_get_str_array(body, "hotwords"),
        bias_score: DEFAULT_CONTEXT_SCORE,
    }
}

fn json_get_u64(body: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"");
    let pos = body.find(&needle)?;
    let rest = &body[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() { None } else { digits.parse().ok() }
}

fn json_get_bool(body: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\"");
    let pos = body.find(&needle)?;
    let rest = &body[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if after.starts_with("true") {
        Some(true)
    } else if after.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

/// Extracts raw JSON-RPC `id` literal (number, quoted string, or `null`) to echo verbatim in responses.
fn json_get_id_raw(body: &str) -> Option<String> {
    let needle = "\"id\"";
    let pos = body.find(needle)?;
    let rest = &body[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if after.starts_with('"') {
        let mut out = String::from("\"");
        let mut esc = false;
        for ch in after[1..].chars() {
            out.push(ch);
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                return Some(out);
            }
        }
        None
    } else if after.starts_with("null") {
        Some("null".into())
    } else {
        let num: String = after
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        if num.is_empty() { None } else { Some(num) }
    }
}

/// Splits a comma/semicolon-separated string into non-empty trimmed items.
fn split_csv(s: &str) -> Vec<String> {
    s.split(|c| c == ',' || c == ';')
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// Pure-Rust Multipart/Form-Data Parser & Audio Upload Decoder (OpenAI STT)
// ---------------------------------------------------------------------------

struct MultipartPart {
    name: String,
    filename: Option<String>,
    data: Vec<u8>,
}

fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| from + i)
}

fn extract_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';') {
        let trimmed = part.trim();
        if let Some(rest) = trimmed.strip_prefix("boundary=").or_else(|| trimmed.strip_prefix("BOUNDARY=")) {
            let b = rest.trim().trim_matches('"');
            if !b.is_empty() {
                return Some(b.to_string());
            }
        }
    }
    None
}

fn parse_multipart_form(body: &[u8], boundary: &str) -> Vec<MultipartPart> {
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut parts = Vec::new();
    let mut pos = match find_bytes(body, delim_bytes, 0) {
        Some(i) => i + delim_bytes.len(),
        None => return parts,
    };

    loop {
        if pos + 2 <= body.len() && &body[pos..pos + 2] == b"--" {
            break;
        }
        if pos + 2 <= body.len() && &body[pos..pos + 2] == b"\r\n" {
            pos += 2;
        } else if pos < body.len() && body[pos] == b'\n' {
            pos += 1;
        }
        let header_end = match find_bytes(body, b"\r\n\r\n", pos) {
            Some(i) => i,
            None => break,
        };
        let header_str = String::from_utf8_lossy(&body[pos..header_end]);
        let data_start = header_end + 4;
        let next_delim = match find_bytes(body, delim_bytes, data_start) {
            Some(i) => i,
            None => break,
        };
        let mut data_end = next_delim;
        if data_end >= 2 && &body[data_end - 2..data_end] == b"\r\n" {
            data_end -= 2;
        } else if data_end >= 1 && body[data_end - 1] == b'\n' {
            data_end -= 1;
        }

        let mut name = String::new();
        let mut filename = None;
        for line in header_str.lines() {
            if line.to_ascii_lowercase().starts_with("content-disposition:") {
                for seg in line.split(';') {
                    let s = seg.trim();
                    if let Some(v) = s.strip_prefix("name=") {
                        name = v.trim().trim_matches('"').to_string();
                    } else if let Some(v) = s.strip_prefix("filename=") {
                        filename = Some(v.trim().trim_matches('"').to_string());
                    }
                }
            }
        }
        if !name.is_empty() {
            parts.push(MultipartPart {
                name,
                filename,
                data: body[data_start..data_end].to_vec(),
            });
        }
        pos = next_delim + delim_bytes.len();
    }
    parts
}

/// Decodes uploaded audio bytes into `16 kHz` mono `f32`:
/// 1. Pure-Rust RIFF/WAVE decoder (zero subprocesses, instant for VNBot's 16kHz PCM16 WAVs).
/// 2. Optional `ffmpeg` fallback for compressed containers (`webm`, `ogg`, `mp3`, `m4a`, `flac`).
fn decode_audio_upload_to_16k(bytes: &[u8]) -> Result<Vec<f32>, String> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return decode_wav_to_16k_mono_f32(bytes).map_err(|e| e.to_string());
    }
    use std::process::{Command, Stdio};
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            "pipe:0",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| {
            "Audio is not WAV and `ffmpeg` is not installed. Upload PCM WAV (16kHz/48kHz) or install ffmpeg.".to_string()
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(bytes);
    }
    let out = child.wait_with_output().map_err(|e| format!("ffmpeg wait failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("ffmpeg decode error: {}", err.trim()));
    }
    Ok(tinyasr::meeting::decode_pcm_to_mono_f32(
        &out.stdout,
        PcmFormat::S16Le,
        1,
    ))
}

// ---------------------------------------------------------------------------
// Built-in Zero-Dependency MCP Server (Streamable HTTP JSON-RPC 2.0)
// Ultra-compact tool schemas & responses designed for minimum agent token burn
// ---------------------------------------------------------------------------

const MCP_TOOLS_LIST_JSON: &str = r#"{"tools":[{"name":"meeting_delta","description":"Get ONLY new compact meeting lines since since_seq cursor. Minimal tokens.","inputSchema":{"type":"object","properties":{"room":{"type":"string"},"since_seq":{"type":"integer"},"max_tokens":{"type":"integer"},"watch":{"type":"string","description":"Comma keywords filter"},"include_partial":{"type":"boolean"}}}},{"name":"meeting_context","description":"Set meeting title, agenda, hotwords to improve ASR accuracy.","inputSchema":{"type":"object","properties":{"room":{"type":"string"},"title":{"type":"string"},"agenda":{"type":"string"},"hotwords":{"type":"array","items":{"type":"string"}}}}},{"name":"meeting_summary_input","description":"Get compacted full meeting transcript fitted within max_tokens budget.","inputSchema":{"type":"object","properties":{"room":{"type":"string"},"max_tokens":{"type":"integer"},"speakers":{"type":"string","description":"Comma speaker filter"}}}},{"name":"meeting_status","description":"Get 1-line meeting status (seq, speakers, language count).","inputSchema":{"type":"object","properties":{"room":{"type":"string"}}}}]}"#;

fn mcp_text_result(id_raw: &str, text: &str, is_error: bool) -> String {
    let mut o = String::with_capacity(text.len() + 96);
    o.push_str("{\"jsonrpc\":\"2.0\",\"id\":");
    o.push_str(id_raw);
    o.push_str(",\"result\":{\"content\":[{\"type\":\"text\",\"text\":");
    json_escape(text, &mut o);
    o.push_str("}]");
    if is_error {
        o.push_str(",\"isError\":true");
    }
    o.push_str("}}");
    o
}

fn handle_mcp_rpc(body: &str, engine_tx: &Sender<EngineCmd>) -> Option<String> {
    let method = json_get_str(body, "method").unwrap_or_default();
    let id_raw = json_get_id_raw(body);

    // JSON-RPC notifications have no `id` and expect 202 Accepted with empty body.
    if id_raw.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id_raw.unwrap();

    match method.as_str() {
        "initialize" => Some(format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"agent-voice-van-ban\",\"version\":\"{BETA_VERSION}\"}}}}}}"
        )),
        "ping" => Some(format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}")),
        "tools/list" => Some(format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{MCP_TOOLS_LIST_JSON}}}"
        )),
        "tools/call" => {
            let tool = json_get_str(body, "name").unwrap_or_default();
            let args_slice = body
                .find("\"arguments\"")
                .map(|i| &body[i..])
                .unwrap_or(body);
            let room = json_get_str(args_slice, "room").unwrap_or_else(|| "default".into());

            match tool.as_str() {
                "meeting_delta" => {
                    let opts = CompactOptions {
                        since_seq: json_get_u64(args_slice, "since_seq").unwrap_or(0),
                        max_tokens: json_get_u64(args_slice, "max_tokens").unwrap_or(280) as usize,
                        include_partial: json_get_bool(args_slice, "include_partial").unwrap_or(false),
                        watch_keywords: json_get_str(args_slice, "watch")
                            .map(|s| split_csv(&s))
                            .unwrap_or_default(),
                        ..Default::default()
                    };
                    let (tx, rx) = mpsc::channel();
                    if engine_tx.send(EngineCmd::GetCompactDelta { room, opts, reply: tx }).is_ok() {
                        if let Ok(res) = rx.recv() {
                            return Some(mcp_text_result(&id, &res.to_mcp_text(), false));
                        }
                    }
                    Some(mcp_text_result(&id, "Engine offline", true))
                }
                "meeting_summary_input" => {
                    let opts = CompactOptions {
                        since_seq: 0,
                        max_tokens: json_get_u64(args_slice, "max_tokens").unwrap_or(800) as usize,
                        include_partial: false,
                        speakers: json_get_str(args_slice, "speakers")
                            .map(|s| split_csv(&s))
                            .unwrap_or_default(),
                        ..Default::default()
                    };
                    let (tx, rx) = mpsc::channel();
                    if engine_tx.send(EngineCmd::GetCompactDelta { room, opts, reply: tx }).is_ok() {
                        if let Ok(res) = rx.recv() {
                            return Some(mcp_text_result(&id, &res.to_mcp_text(), false));
                        }
                    }
                    Some(mcp_text_result(&id, "Engine offline", true))
                }
                "meeting_context" => {
                    let mut ctx = parse_context_json(args_slice);
                    if ctx.hotwords.is_empty() {
                        if let Some(hw_csv) = json_get_str(args_slice, "hotwords") {
                            ctx.hotwords = split_csv(&hw_csv);
                        }
                    }
                    let (tx, rx) = mpsc::channel();
                    if engine_tx.send(EngineCmd::UpdateContext { room: room.clone(), ctx, reply: tx }).is_ok() {
                        if rx.recv().is_ok() {
                            return Some(mcp_text_result(&id, &format!("ok room={room}"), false));
                        }
                    }
                    Some(mcp_text_result(&id, "Engine offline", true))
                }
                "meeting_status" => {
                    let (tx, rx) = mpsc::channel();
                    if engine_tx.send(EngineCmd::GetRoomStatus { room, reply: tx }).is_ok() {
                        if let Ok(status) = rx.recv() {
                            return Some(mcp_text_result(&id, &status, false));
                        }
                    }
                    Some(mcp_text_result(&id, "Engine offline", true))
                }
                _ => Some(mcp_text_result(&id, &format!("Unknown tool: {tool}"), true)),
            }
        }
        _ => Some(format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32601,\"message\":\"Method not found\"}}}}"
        )),
    }
}

// ---------------------------------------------------------------------------
// HTTP & WebSocket Connection Handlers
// ---------------------------------------------------------------------------

struct ServerMeta {
    supported_langs: Vec<String>,
    has_lid: bool,
}

fn send_http(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization, Accept, Mcp-Session-Id\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(hdr.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn handle_client(
    mut raw_stream: TcpStream,
    engine_tx: Sender<EngineCmd>,
    pool: &'static ModelPool,
    subs: SubscriberList,
    hooks: HookList,
    meta: Arc<ServerMeta>,
) {
    let _ = raw_stream.set_nodelay(true);
    let cloned = match raw_stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::new(cloned);

    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let full_target = parts[1];
    let (path, query_str) = match full_target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (full_target, ""),
    };
    let query = parse_query(query_str);

    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    if method == "OPTIONS" {
        let _ = send_http(&mut raw_stream, "204 No Content", "text/plain", b"");
        return;
    }

    let is_ws = headers
        .get("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

    if is_ws {
        let Some(ws_key) = headers.get("sec-websocket-key") else {
            let _ = send_http(&mut raw_stream, "400 Bad Request", "text/plain", b"Missing Sec-WebSocket-Key");
            return;
        };
        let accept = ws_accept_key(ws_key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        if raw_stream.write_all(resp.as_bytes()).is_err() {
            return;
        }
        let _ = raw_stream.flush();

        if path == "/ws/audio" {
            handle_ws_audio(reader, raw_stream, query, engine_tx, pool);
        } else if path == "/ws/events" {
            handle_ws_events(reader, raw_stream, query, engine_tx, subs);
        } else {
            let _ = write_ws_frame(&mut raw_stream, 0x8, b"");
        }
        return;
    }

    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(25 * 1024 * 1024);
    let mut body = vec![0u8; content_len];
    if content_len > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            let _ = send_http(
                &mut raw_stream,
                "200 OK",
                "text/html; charset=utf-8",
                READER_HTML.as_bytes(),
            );
        }
        ("GET", "/api/health") => {
            let mut o = String::from("{\"status\":\"ok\",\"beta\":true,\"version\":");
            json_escape(BETA_VERSION, &mut o);
            o.push_str(",\"edition\":");
            json_escape(BETA_LABEL, &mut o);
            o.push_str(",\"github_repo\":");
            json_escape(GITHUB_REPO_URL, &mut o);
            o.push_str(",\"tinyasr_version\":");
            o.push_str(&tinyasr::version().to_string());
            o.push_str(",\"has_lid\":");
            o.push_str(if meta.has_lid { "true" } else { "false" });
            o.push_str(",\"supported_langs\":[");
            for (i, l) in meta.supported_langs.iter().enumerate() {
                if i > 0 {
                    o.push(',');
                }
                json_escape(l, &mut o);
            }
            o.push_str("]}");
            let _ = send_http(&mut raw_stream, "200 OK", "application/json; charset=utf-8", o.as_bytes());
        }
        ("GET", "/api/rooms") => {
            let (tx, rx) = mpsc::channel();
            if engine_tx.send(EngineCmd::ListRooms { reply: tx }).is_ok() {
                if let Ok(json) = rx.recv() {
                    let _ = send_http(&mut raw_stream, "200 OK", "application/json; charset=utf-8", json.as_bytes());
                    return;
                }
            }
            let _ = send_http(&mut raw_stream, "500 Internal Server Error", "text/plain", b"Engine offline");
        }
        ("GET", "/api/transcript") => {
            let room = query.get("room").cloned().unwrap_or_else(|| "default".into());
            let limit = query.get("limit").and_then(|s| s.parse::<usize>().ok());
            let fmt_str = query.get("format").map_or("json", |s| s.as_str());
            let (fmt, ctype) = match fmt_str {
                "markdown" | "md" => (TranscriptFormat::Markdown, "text/markdown; charset=utf-8"),
                "llm" | "prompt" | "text" => (TranscriptFormat::Llm, "text/plain; charset=utf-8"),
                "srt" => (TranscriptFormat::Srt, "text/plain; charset=utf-8"),
                _ => (TranscriptFormat::Json, "application/json; charset=utf-8"),
            };
            let (tx, rx) = mpsc::channel();
            if engine_tx
                .send(EngineCmd::GetSnapshot { room, format: fmt, limit, reply: tx })
                .is_ok()
            {
                if let Ok(payload) = rx.recv() {
                    let _ = send_http(&mut raw_stream, "200 OK", ctype, payload.as_bytes());
                    return;
                }
            }
            let _ = send_http(&mut raw_stream, "500 Internal Server Error", "text/plain", b"Engine offline");
        }
        ("GET", "/api/agent/delta") => {
            let room = query.get("room").cloned().unwrap_or_else(|| "default".into());
            let opts = CompactOptions {
                since_seq: query.get("since_seq").and_then(|s| s.parse().ok()).unwrap_or(0),
                max_tokens: query.get("max_tokens").and_then(|s| s.parse().ok()).unwrap_or(320),
                merge_gap_ms: query.get("merge_gap_ms").and_then(|s| s.parse().ok()).unwrap_or(15_000),
                drop_fillers: query.get("drop_fillers").map_or(true, |v| v != "0" && v != "false"),
                dedup: query.get("dedup").map_or(true, |v| v != "0" && v != "false"),
                include_timestamps: query.get("timestamps").map_or(true, |v| v != "0" && v != "false"),
                include_partial: query
                    .get("include_partial")
                    .map_or(true, |v| v != "0" && v != "false"),
                watch_keywords: query.get("watch").map(|s| split_csv(s)).unwrap_or_default(),
                speakers: query.get("speakers").map(|s| split_csv(s)).unwrap_or_default(),
            };
            let fmt = query.get("format").map_or("json", |s| s.as_str());
            let (tx, rx) = mpsc::channel();
            if engine_tx.send(EngineCmd::GetCompactDelta { room, opts, reply: tx }).is_ok() {
                if let Ok(res) = rx.recv() {
                    if fmt == "text" || fmt == "plain" || fmt == "mcp" {
                        let out = res.to_mcp_text();
                        let _ = send_http(&mut raw_stream, "200 OK", "text/plain; charset=utf-8", out.as_bytes());
                    } else {
                        let out = res.to_json();
                        let _ = send_http(&mut raw_stream, "200 OK", "application/json; charset=utf-8", out.as_bytes());
                    }
                    return;
                }
            }
            let _ = send_http(&mut raw_stream, "500 Internal Server Error", "text/plain", b"Engine offline");
        }
        ("GET", "/api/agent/wait") => {
            // Event-driven long-polling HTTP API: blocks with 0% CPU until new speech arrives (or timeout),
            // so external bots/scripts NEVER waste LLM tokens polling on idle silence!
            let room = query.get("room").cloned().unwrap_or_else(|| "default".into());
            let timeout_sec = query
                .get("timeout")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(25)
                .min(120);
            let opts = CompactOptions {
                since_seq: query.get("since_seq").and_then(|s| s.parse().ok()).unwrap_or(0),
                max_tokens: query.get("max_tokens").and_then(|s| s.parse().ok()).unwrap_or(320),
                merge_gap_ms: query.get("merge_gap_ms").and_then(|s| s.parse().ok()).unwrap_or(15_000),
                drop_fillers: query.get("drop_fillers").map_or(true, |v| v != "0" && v != "false"),
                dedup: query.get("dedup").map_or(true, |v| v != "0" && v != "false"),
                include_timestamps: query.get("timestamps").map_or(true, |v| v != "0" && v != "false"),
                include_partial: false,
                watch_keywords: query.get("watch").map(|s| split_csv(s)).unwrap_or_default(),
                speakers: query.get("speakers").map(|s| split_csv(s)).unwrap_or_default(),
            };
            let fmt = query.get("format").map_or("json", |s| s.as_str());

            // 1. Check immediately if matching new speech already exists
            let fetch_now = || -> Option<CompactResult> {
                let (tx, rx) = mpsc::channel();
                engine_tx
                    .send(EngineCmd::GetCompactDelta {
                        room: room.clone(),
                        opts: opts.clone(),
                        reply: tx,
                    })
                    .ok()?;
                rx.recv().ok()
            };

            let mut result = match fetch_now() {
                Some(r) => r,
                None => {
                    let _ = send_http(&mut raw_stream, "500 Internal Server Error", "text/plain", b"Engine offline");
                    return;
                }
            };

            // 2. If nothing new yet, subscribe and wait for a commit event up to `timeout_sec`
            if result.text.is_empty() && timeout_sec > 0 {
                let (sub_tx, sub_rx) = mpsc::channel::<String>();
                if let Ok(mut g) = subs.lock() {
                    g.push((room.clone(), sub_tx));
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_sec);
                while let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) {
                    match sub_rx.recv_timeout(rem) {
                        Ok(ev_json) => {
                            if ev_json.contains("\"type\":\"commit\"") {
                                if let Some(r) = fetch_now() {
                                    result = r;
                                    if !result.text.is_empty() {
                                        break;
                                    }
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
            }

            if fmt == "text" || fmt == "plain" || fmt == "mcp" {
                let out = result.to_mcp_text();
                let _ = send_http(&mut raw_stream, "200 OK", "text/plain; charset=utf-8", out.as_bytes());
            } else {
                let out = result.to_json();
                let _ = send_http(&mut raw_stream, "200 OK", "application/json; charset=utf-8", out.as_bytes());
            }
        }
        ("GET", "/api/hooks") => {
            let mut o = String::from("{\"hooks\":[");
            if let Ok(guard) = hooks.lock() {
                for (i, h) in guard.iter().enumerate() {
                    if i > 0 {
                        o.push(',');
                    }
                    o.push_str("{\"id\":");
                    o.push_str(&h.id.to_string());
                    o.push_str(",\"room\":");
                    json_escape(&h.room, &mut o);
                    o.push_str(",\"url\":");
                    json_escape(&h.url, &mut o);
                    o.push_str(",\"max_tokens\":");
                    o.push_str(&h.max_tokens.to_string());
                    o.push_str(",\"cooldown_ms\":");
                    o.push_str(&h.cooldown_ms.to_string());
                    o.push_str(",\"watch\":[");
                    for (j, w) in h.watch.iter().enumerate() {
                        if j > 0 {
                            o.push(',');
                        }
                        json_escape(w, &mut o);
                    }
                    o.push_str("]}");
                }
            }
            o.push_str("]}");
            let _ = send_http(&mut raw_stream, "200 OK", "application/json; charset=utf-8", o.as_bytes());
        }
        ("POST", "/api/hooks") => {
            let body_str = String::from_utf8_lossy(&body);
            let url = json_get_str(&body_str, "url").unwrap_or_default();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                let _ = send_http(
                    &mut raw_stream,
                    "400 Bad Request",
                    "application/json; charset=utf-8",
                    br#"{"error":"Missing valid http(s) 'url' field"}"#,
                );
                return;
            }
            let room = json_get_str(&body_str, "room").unwrap_or_else(|| "default".into());
            let mut watch: Vec<String> = json_get_str_array(&body_str, "watch")
                .into_iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if watch.is_empty() {
                if let Some(csv) = json_get_str(&body_str, "watch") {
                    watch = split_csv(&csv).into_iter().map(|s| s.to_lowercase()).collect();
                }
            }
            let max_tokens = json_get_u64(&body_str, "max_tokens").unwrap_or(250) as usize;
            let cooldown_ms = json_get_u64(&body_str, "cooldown_ms").unwrap_or(5_000);
            let id = now_wall_ms();
            if let Ok(mut guard) = hooks.lock() {
                guard.push(WebhookRule {
                    id,
                    room: room.clone(),
                    url: url.clone(),
                    watch,
                    max_tokens,
                    cooldown_ms,
                    last_fired_ms: 0,
                    last_seq: 0,
                });
            }
            let resp = format!("{{\"ok\":true,\"id\":{id},\"room\":\"{room}\"}}");
            let _ = send_http(&mut raw_stream, "200 OK", "application/json; charset=utf-8", resp.as_bytes());
        }
        ("DELETE", "/api/hooks") => {
            let id = query.get("id").and_then(|s| s.parse::<u64>().ok());
            let mut removed = 0usize;
            if let Ok(mut guard) = hooks.lock() {
                let before = guard.len();
                match id {
                    Some(target) => guard.retain(|h| h.id != target),
                    None => guard.clear(),
                }
                removed = before - guard.len();
            }
            let resp = format!("{{\"ok\":true,\"removed\":{removed}}}");
            let _ = send_http(&mut raw_stream, "200 OK", "application/json; charset=utf-8", resp.as_bytes());
        }
        ("POST", "/mcp") => {
            let body_str = String::from_utf8_lossy(&body);
            match handle_mcp_rpc(&body_str, &engine_tx) {
                Some(resp) => {
                    let _ = send_http(
                        &mut raw_stream,
                        "200 OK",
                        "application/json; charset=utf-8",
                        resp.as_bytes(),
                    );
                }
                None => {
                    let _ = send_http(&mut raw_stream, "202 Accepted", "application/json; charset=utf-8", b"");
                }
            }
        }
        ("GET", "/mcp") => {
            let info = format!(
                "{{\"name\":\"agent-voice-van-ban\",\"version\":\"{BETA_VERSION}\",\"transport\":\"streamable-http\",\"tools\":[\"meeting_delta\",\"meeting_context\",\"meeting_summary_input\",\"meeting_status\"]}}"
            );
            let _ = send_http(&mut raw_stream, "200 OK", "application/json; charset=utf-8", info.as_bytes());
        }
        ("DELETE", "/mcp") => {
            let _ = send_http(&mut raw_stream, "200 OK", "application/json; charset=utf-8", b"{\"ok\":true}");
        }
        ("GET", "/v1/models") | ("GET", "/models") => {
            let models_json = r#"{"object":"list","data":[{"id":"whisper-1","object":"model","owned_by":"agent-voice-van-ban"},{"id":"tinyasr-auto","object":"model","owned_by":"agent-voice-van-ban"},{"id":"tinyasr-vi","object":"model","owned_by":"agent-voice-van-ban"},{"id":"tinyasr-en","object":"model","owned_by":"agent-voice-van-ban"}]}"#;
            let _ = send_http(
                &mut raw_stream,
                "200 OK",
                "application/json; charset=utf-8",
                models_json.as_bytes(),
            );
        }
        ("POST", "/v1/audio/transcriptions") | ("POST", "/audio/transcriptions") => {
            let ctype = headers.get("content-type").map_or("", |s| s.as_str());
            let mut audio_bytes: Option<Vec<u8>> = None;
            let mut lang: Option<String> = query.get("language").cloned();
            let mut prompt: Option<String> = query.get("prompt").cloned();
            let mut response_format = query
                .get("response_format")
                .cloned()
                .unwrap_or_else(|| "json".into());

            if let Some(boundary) = extract_boundary(ctype) {
                for p in parse_multipart_form(&body, &boundary) {
                    match p.name.as_str() {
                        "file" => audio_bytes = Some(p.data),
                        "language" => {
                            let v = String::from_utf8_lossy(&p.data).trim().to_string();
                            if !v.is_empty() {
                                lang = Some(v);
                            }
                        }
                        "prompt" => {
                            let v = String::from_utf8_lossy(&p.data).trim().to_string();
                            if !v.is_empty() {
                                prompt = Some(v);
                            }
                        }
                        "response_format" => {
                            let v = String::from_utf8_lossy(&p.data).trim().to_string();
                            if !v.is_empty() {
                                response_format = v;
                            }
                        }
                        "model" => {
                            let m = String::from_utf8_lossy(&p.data).trim().to_ascii_lowercase();
                            if lang.is_none() {
                                if let Some(code) = m.strip_prefix("tinyasr-") {
                                    if code != "auto" {
                                        lang = Some(code.to_string());
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            } else if !body.is_empty() {
                // Also accept raw WAV body directly for minimal-overhead local scripts
                audio_bytes = Some(body);
            }

            let Some(raw_audio) = audio_bytes else {
                let _ = send_http(
                    &mut raw_stream,
                    "400 Bad Request",
                    "application/json; charset=utf-8",
                    br#"{"error":{"message":"Missing audio 'file' field in multipart/form-data"}}"#,
                );
                return;
            };

            let samples = match decode_audio_upload_to_16k(&raw_audio) {
                Ok(s) => s,
                Err(e) => {
                    let mut err = String::from("{\"error\":{\"message\":");
                    json_escape(&e, &mut err);
                    err.push_str("}}");
                    let _ = send_http(
                        &mut raw_stream,
                        "400 Bad Request",
                        "application/json; charset=utf-8",
                        err.as_bytes(),
                    );
                    return;
                }
            };

            match pool.transcribe_16k(&samples, lang.as_deref(), prompt.as_deref()) {
                Ok((text, detected_lang)) => {
                    if response_format == "text" {
                        let _ = send_http(
                            &mut raw_stream,
                            "200 OK",
                            "text/plain; charset=utf-8",
                            text.as_bytes(),
                        );
                    } else {
                        let mut out = String::from("{\"text\":");
                        json_escape(&text, &mut out);
                        if response_format == "verbose_json" {
                            out.push_str(",\"language\":");
                            json_escape(&detected_lang, &mut out);
                        }
                        out.push('}');
                        let _ = send_http(
                            &mut raw_stream,
                            "200 OK",
                            "application/json; charset=utf-8",
                            out.as_bytes(),
                        );
                    }
                }
                Err(e) => {
                    let mut err = String::from("{\"error\":{\"message\":");
                    json_escape(&e, &mut err);
                    err.push_str("}}");
                    let _ = send_http(
                        &mut raw_stream,
                        "500 Internal Server Error",
                        "application/json; charset=utf-8",
                        err.as_bytes(),
                    );
                }
            }
        }
        ("POST", "/api/context") => {
            let room = query.get("room").cloned().unwrap_or_else(|| "default".into());
            let body_str = String::from_utf8_lossy(&body);
            let ctx = parse_context_json(&body_str);
            let (tx, rx) = mpsc::channel();
            if engine_tx.send(EngineCmd::UpdateContext { room, ctx, reply: tx }).is_ok() {
                if let Ok(ev) = rx.recv() {
                    let out = ev.to_json();
                    let _ = send_http(&mut raw_stream, "200 OK", "application/json; charset=utf-8", out.as_bytes());
                    return;
                }
            }
            let _ = send_http(&mut raw_stream, "500 Internal Server Error", "text/plain", b"Engine offline");
        }
        ("POST", "/api/flush") => {
            let room = query.get("room").cloned().unwrap_or_else(|| "default".into());
            let speaker_id = query.get("speaker").cloned();
            let (tx, rx) = mpsc::channel();
            if engine_tx
                .send(EngineCmd::FlushSpeaker { room, speaker_id, reply: tx })
                .is_ok()
            {
                if let Ok(evs) = rx.recv() {
                    let mut out = String::from("[");
                    for (i, e) in evs.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        out.push_str(&e.to_json());
                    }
                    out.push(']');
                    let _ = send_http(&mut raw_stream, "200 OK", "application/json; charset=utf-8", out.as_bytes());
                    return;
                }
            }
            let _ = send_http(&mut raw_stream, "500 Internal Server Error", "text/plain", b"Engine offline");
        }
        ("GET", "/api/events") => {
            let room = query.get("room").cloned().unwrap_or_else(|| "default".into());
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nAccess-Control-Allow-Origin: *\r\n\r\n";
            if raw_stream.write_all(hdr.as_bytes()).is_err() {
                return;
            }
            let (sub_tx, sub_rx) = mpsc::channel::<String>();
            if let Ok(mut g) = subs.lock() {
                g.push((room.clone(), sub_tx));
            }
            // Send initial room snapshot
            let (stx, srx) = mpsc::channel();
            if engine_tx
                .send(EngineCmd::GetSnapshot {
                    room,
                    format: TranscriptFormat::Json,
                    limit: Some(200),
                    reply: stx,
                })
                .is_ok()
            {
                if let Ok(snap) = srx.recv() {
                    let msg = format!("data: {{\"type\":\"snapshot\",\"data\":{snap}}}\n\n");
                    if raw_stream.write_all(msg.as_bytes()).is_err() {
                        return;
                    }
                    let _ = raw_stream.flush();
                }
            }
            while let Ok(ev_json) = sub_rx.recv() {
                let msg = format!("data: {ev_json}\n\n");
                if raw_stream.write_all(msg.as_bytes()).is_err() || raw_stream.flush().is_err() {
                    break;
                }
            }
        }
        _ => {
            let _ = send_http(&mut raw_stream, "404 Not Found", "text/plain", b"Not Found");
        }
    }
}

fn handle_ws_audio(
    mut reader: BufReader<TcpStream>,
    mut writer: TcpStream,
    query: BTreeMap<String, String>,
    engine_tx: Sender<EngineCmd>,
    pool: &'static ModelPool,
) {
    let mut room = query.get("room").cloned().unwrap_or_else(|| "default".into());
    let mut speaker_id = query.get("speaker").cloned().unwrap_or_else(|| "speaker-1".into());
    let mut speaker_name = query
        .get("name")
        .cloned()
        .unwrap_or_else(|| speaker_id.clone());
    let mut lang = query
        .get("lang")
        .cloned()
        .unwrap_or_else(|| pool.default_lang().to_string());
    let mut rate = query
        .get("rate")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(16_000);
    let mut channels = query
        .get("channels")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(1);
    let mut format = query
        .get("format")
        .and_then(|s| PcmFormat::from_str_name(s))
        .unwrap_or(PcmFormat::S16Le);

    loop {
        match read_ws_message(&mut reader) {
            Ok(WsFrame::Binary(pcm)) => {
                let (tx, rx) = mpsc::channel();
                let sent = engine_tx.send(EngineCmd::PushAudio {
                    room: room.clone(),
                    speaker_id: speaker_id.clone(),
                    speaker_name: speaker_name.clone(),
                    lang: lang.clone(),
                    pcm,
                    rate,
                    channels,
                    format,
                    reply: tx,
                });
                if sent.is_err() {
                    break;
                }
                match rx.recv() {
                    Ok(Ok(evs)) => {
                        for ev in evs {
                            let j = ev.to_json();
                            if write_ws_frame(&mut writer, 0x1, j.as_bytes()).is_err() {
                                return;
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        let mut o = String::from("{\"type\":\"error\",\"message\":");
                        json_escape(&err, &mut o);
                        o.push('}');
                        let _ = write_ws_frame(&mut writer, 0x1, o.as_bytes());
                    }
                    Err(_) => break,
                }
            }
            Ok(WsFrame::Text(txt)) => {
                let cmd_type = json_get_str(&txt, "type").unwrap_or_default();
                match cmd_type.as_str() {
                    "config" => {
                        if let Some(r) = json_get_str(&txt, "room") {
                            room = r;
                        }
                        if let Some(s) = json_get_str(&txt, "speaker") {
                            speaker_id = s;
                        }
                        if let Some(n) = json_get_str(&txt, "name") {
                            speaker_name = n;
                        }
                        if let Some(r) = json_get_u32(&txt, "rate") {
                            rate = r;
                        }
                        if let Some(ch) = json_get_u32(&txt, "channels") {
                            channels = ch.max(1) as u16;
                        }
                        if let Some(f) = json_get_str(&txt, "format").and_then(|s| PcmFormat::from_str_name(&s)) {
                            format = f;
                        }
                        if let Some(new_lang) = json_get_str(&txt, "lang") {
                            lang = new_lang.clone();
                            let (tx, rx) = mpsc::channel();
                            if engine_tx
                                .send(EngineCmd::SetSpeakerLang {
                                    room: room.clone(),
                                    speaker_id: speaker_id.clone(),
                                    lang: new_lang,
                                    reply: tx,
                                })
                                .is_ok()
                            {
                                if let Ok(Ok(evs)) = rx.recv() {
                                    for ev in evs {
                                        let _ = write_ws_frame(&mut writer, 0x1, ev.to_json().as_bytes());
                                    }
                                }
                            }
                        }
                    }
                    "context" => {
                        let ctx = parse_context_json(&txt);
                        let (tx, rx) = mpsc::channel();
                        if engine_tx
                            .send(EngineCmd::UpdateContext { room: room.clone(), ctx, reply: tx })
                            .is_ok()
                        {
                            if let Ok(ev) = rx.recv() {
                                let _ = write_ws_frame(&mut writer, 0x1, ev.to_json().as_bytes());
                            }
                        }
                    }
                    "flush" => {
                        let (tx, rx) = mpsc::channel();
                        if engine_tx
                            .send(EngineCmd::FlushSpeaker {
                                room: room.clone(),
                                speaker_id: Some(speaker_id.clone()),
                                reply: tx,
                            })
                            .is_ok()
                        {
                            if let Ok(evs) = rx.recv() {
                                for ev in evs {
                                    let _ = write_ws_frame(&mut writer, 0x1, ev.to_json().as_bytes());
                                }
                            }
                        }
                        let _ = write_ws_frame(&mut writer, 0x1, b"{\"type\":\"flushed\"}");
                    }
                    "ping" => {
                        let _ = write_ws_frame(&mut writer, 0x1, b"{\"type\":\"pong\"}");
                    }
                    _ => {}
                }
            }
            Ok(WsFrame::Ping(p)) => {
                if write_ws_frame(&mut writer, 0xA, &p).is_err() {
                    break;
                }
            }
            Ok(WsFrame::Pong) => {}
            Ok(WsFrame::Close) | Err(_) => break,
        }
    }

    // Auto-flush speaker's open phrase on disconnect so no words are lost!
    let (tx, rx) = mpsc::channel();
    if engine_tx
        .send(EngineCmd::FlushSpeaker {
            room,
            speaker_id: Some(speaker_id),
            reply: tx,
        })
        .is_ok()
    {
        let _ = rx.recv();
    }
    let _ = write_ws_frame(&mut writer, 0x8, b"");
}

fn handle_ws_events(
    mut reader: BufReader<TcpStream>,
    mut writer: TcpStream,
    query: BTreeMap<String, String>,
    engine_tx: Sender<EngineCmd>,
    subs: SubscriberList,
) {
    let room = query.get("room").cloned().unwrap_or_else(|| "default".into());
    let (sub_tx, sub_rx) = mpsc::channel::<String>();
    if let Ok(mut g) = subs.lock() {
        g.push((room.clone(), sub_tx.clone()));
    }

    // Send initial snapshot immediately
    let (stx, srx) = mpsc::channel();
    if engine_tx
        .send(EngineCmd::GetSnapshot {
            room,
            format: TranscriptFormat::Json,
            limit: Some(200),
            reply: stx,
        })
        .is_ok()
    {
        if let Ok(snap) = srx.recv() {
            let msg = format!("{{\"type\":\"snapshot\",\"data\":{snap}}}");
            if write_ws_frame(&mut writer, 0x1, msg.as_bytes()).is_err() {
                return;
            }
        }
    }

    // Spawn reader thread to handle client pings/close and wake writer
    let close_tx = sub_tx;
    thread::spawn(move || {
        while let Ok(frame) = read_ws_message(&mut reader) {
            match frame {
                WsFrame::Close => break,
                WsFrame::Ping(_) => {
                    let _ = close_tx.send("__WS_PING__".into());
                }
                _ => {}
            }
        }
        let _ = close_tx.send("__WS_CLOSE__".into());
    });

    while let Ok(payload) = sub_rx.recv() {
        if payload == "__WS_CLOSE__" {
            break;
        }
        if payload == "__WS_PING__" {
            if write_ws_frame(&mut writer, 0xA, b"").is_err() {
                break;
            }
            continue;
        }
        if write_ws_frame(&mut writer, 0x1, payload.as_bytes()).is_err() {
            break;
        }
    }
    let _ = write_ws_frame(&mut writer, 0x8, b"");
}

// ---------------------------------------------------------------------------
// CLI Entrypoint
// ---------------------------------------------------------------------------

struct CliConfig {
    host: String,
    port: u16,
    models_dir: PathBuf,
    models: Vec<String>,
    threads: usize,
    default_lang: Option<String>,
}

fn parse_cli() -> CliConfig {
    let mut host = String::from("127.0.0.1");
    let mut port = 8787u16;
    let mut models_dir = PathBuf::from("models");
    let mut models: Vec<String> = Vec::new();
    let mut threads = 4usize;
    let mut default_lang: Option<String> = None;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" if i + 1 < args.len() => {
                host = args[i + 1].clone();
                i += 2;
            }
            "--port" | "-p" if i + 1 < args.len() => {
                port = args[i + 1].parse().unwrap_or(8787);
                i += 2;
            }
            "--models-dir" if i + 1 < args.len() => {
                models_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--models" | "-m" if i + 1 < args.len() => {
                models = args[i + 1]
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                i += 2;
            }
            "--threads" | "-t" if i + 1 < args.len() => {
                threads = args[i + 1].parse().unwrap_or(4);
                i += 2;
            }
            "--default-lang" if i + 1 < args.len() => {
                default_lang = Some(args[i + 1].clone());
                i += 2;
            }
            "--version" | "-V" => {
                println!("agent-voice-van-ban (tinyasr-meeting) {BETA_VERSION} — {BETA_LABEL}");
                println!("GitHub: {GITHUB_REPO_URL}");
                std::process::exit(0);
            }
            "--help" | "-h" => {
                println!(
                    "agent-voice-van-ban (tinyasr-meeting) {BETA_VERSION} — {BETA_LABEL}\n\
                     GitHub: {GITHUB_REPO_URL}\n\n\
                     Usage:\n  tinyasr-meeting [OPTIONS]\n\n\
                     Options:\n\
                     \x20 --host <ADDR>          Bind address (default: 127.0.0.1)\n\
                     \x20 --port, -p <PORT>      HTTP/WebSocket port (default: 8787)\n\
                     \x20 --models-dir <DIR>     Directory containing .tzf(.gz) & silero_vad.onnx(.gz) (default: models)\n\
                     \x20 --models, -m <LIST>    Preloaded models, or 'all' (other models in dir auto-load on demand!)\n\
                     \x20 --threads, -t <N>      Inference worker threads (default: 4)\n\
                     \x20 --default-lang <CODE>  Fallback language code (default: vi if loaded, else en)"
                );
                std::process::exit(0);
            }
            _ => i += 1,
        }
    }

    if models.is_empty() {
        for candidate in ["vi.tzf.gz", "en-ru-uk.tzf.gz", "en-es-it-pt.tzf.gz"] {
            if models_dir.join(candidate).exists() {
                models.push(candidate.to_string());
            }
        }
        if models.is_empty() {
            if let Ok(entries) = std::fs::read_dir(&models_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.ends_with(".tzf") || name.ends_with(".tzf.gz") {
                        models.push(name);
                        break;
                    }
                }
            }
        }
    }

    CliConfig {
        host,
        port,
        models_dir,
        models,
        threads,
        default_lang,
    }
}

fn main() {
    let cfg = parse_cli();
    eprintln!("[agent-voice-van-ban] {BETA_LABEL} v{BETA_VERSION} — {GITHUB_REPO_URL}");
    if cfg.models.is_empty() {
        eprintln!(
            "Error: no .tzf / .tzf.gz models found in {}",
            Path::new(&cfg.models_dir).display()
        );
        std::process::exit(1);
    }

    eprintln!(
        "[tinyasr-meeting] Preloading hot models {:?} + indexing all models in '{}' (threads={})...",
        cfg.models,
        cfg.models_dir.display(),
        cfg.threads
    );
    let model_refs: Vec<&str> = cfg.models.iter().map(|s| s.as_str()).collect();
    let mut pool = match ModelPool::load_from_dir(&cfg.models_dir, &model_refs, cfg.threads) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[tinyasr-meeting] Failed to load ModelPool: {e}");
            std::process::exit(1);
        }
    };
    if let Some(ref dl) = cfg.default_lang {
        if let Err(e) = pool.set_default_lang(dl) {
            eprintln!("[tinyasr-meeting] Warning: {e}");
        }
    }

    let meta = Arc::new(ServerMeta {
        supported_langs: pool.supported_langs().to_vec(),
        has_lid: pool.has_lid(),
    });
    eprintln!(
        "[tinyasr-meeting] Ready! {} languages active ({} hot models in RAM + on-demand lazy loader) | Auto-LID: {} | Default: {}",
        meta.supported_langs.len(),
        pool.preloaded_model_count(),
        meta.has_lid,
        pool.default_lang()
    );

    let bind_addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = match TcpListener::bind(&bind_addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[tinyasr-meeting] Cannot bind to {bind_addr}: {e}");
            std::process::exit(1);
        }
    };

    let leaked_pool: &'static ModelPool = Box::leak(Box::new(pool));
    let (engine_tx, engine_rx) = mpsc::channel::<EngineCmd>();
    let subs: SubscriberList = Arc::new(Mutex::new(Vec::new()));
    let hooks: HookList = Arc::new(Mutex::new(Vec::new()));

    let subs_actor = Arc::clone(&subs);
    let hooks_actor = Arc::clone(&hooks);
    thread::spawn(move || run_engine_actor(leaked_pool, engine_rx, subs_actor, hooks_actor));

    eprintln!("[tinyasr-meeting] Listening on http://{bind_addr}");
    eprintln!("  • Live Reader UI:   http://{bind_addr}/");
    eprintln!("  • VNBot OpenAI STT: http://{bind_addr}/v1/audio/transcriptions  (GET /v1/models)");
    eprintln!("  • Zero-Token Push:  POST http://{bind_addr}/api/hooks  (Rust pushes ONLY on keyword match)");
    eprintln!("  • Long-Poll Wait:   GET  http://{bind_addr}/api/agent/wait?room=default&watch=VNBot&timeout=25");
    eprintln!("  • On-Demand REST:   GET  http://{bind_addr}/api/agent/delta?room=default&max_tokens=300&format=text");
    eprintln!("  • VNBot MCP Server: http://{bind_addr}/mcp  (Streamable HTTP)");
    eprintln!("  • Audio WebSocket:  ws://{bind_addr}/ws/audio?room=default&speaker=bot&lang=auto-turn&rate=48000&format=s16le");

    for incoming in listener.incoming() {
        if let Ok(stream) = incoming {
            let tx = engine_tx.clone();
            let s = Arc::clone(&subs);
            let h = Arc::clone(&hooks);
            let m = Arc::clone(&meta);
            thread::spawn(move || handle_client(stream, tx, leaked_pool, s, h, m));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_websocket_handshake_vector() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn parses_context_json_and_query() {
        let q = parse_query("room=sprint%20review&speaker=minh&rate=48000");
        assert_eq!(q.get("room").unwrap(), "sprint review");
        assert_eq!(q.get("speaker").unwrap(), "minh");

        let ctx = parse_context_json(
            r#"{"title":"Họp Kiến Trúc","agenda":"Review TinyASR","hotwords":["TinyASR","Kubernetes"]}"#,
        );
        assert_eq!(ctx.title, "Họp Kiến Trúc");
        assert_eq!(ctx.hotwords, vec!["TinyASR", "Kubernetes"]);
    }

    #[test]
    fn parses_multipart_audio_upload() {
        let ct = "multipart/form-data; boundary=----VNBotTest123";
        let b = extract_boundary(ct).unwrap();
        assert_eq!(b, "----VNBotTest123");
        let payload = b"------VNBotTest123\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n------VNBotTest123\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nvi\r\n------VNBotTest123\r\nContent-Disposition: form-data; name=\"file\"; filename=\"clip.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFFDATA\r\n------VNBotTest123--\r\n";
        let parts = parse_multipart_form(payload, &b);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].name, "model");
        assert_eq!(parts[0].data, b"whisper-1");
        assert_eq!(parts[2].name, "file");
        assert_eq!(parts[2].filename.as_deref(), Some("clip.wav"));
        assert_eq!(parts[2].data, b"RIFFDATA");
    }

    #[test]
    fn mcp_initialize_and_tools_list_compact() {
        let (tx, _rx) = mpsc::channel::<EngineCmd>();
        let init = handle_mcp_rpc(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            &tx,
        )
        .unwrap();
        assert!(init.contains("\"protocolVersion\""));
        assert!(init.contains("\"agent-voice-van-ban\""));

        let list = handle_mcp_rpc(
            r#"{"jsonrpc":"2.0","id":"t2","method":"tools/list"}"#,
            &tx,
        )
        .unwrap();
        assert!(list.contains("meeting_delta"));
        assert!(list.contains("meeting_context"));
        assert!(list.contains("meeting_summary_input"));
        assert!(list.contains("meeting_status"));
        // Verify tool definitions stay ultra-compact (<1.2 KB total -> minimal per-turn token overhead!)
        assert!(list.len() < 1200, "MCP tools/list too verbose: {} bytes", list.len());

        // Notifications return None (HTTP 202 Accepted)
        assert!(
            handle_mcp_rpc(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, &tx).is_none()
        );
    }
}
