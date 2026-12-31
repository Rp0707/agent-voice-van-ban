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
    MeetingContext, MeetingEvent, MeetingRoom, ModelPool, PcmFormat, json_escape,
};

const READER_HTML: &str = include_str!("../../web/meeting_reader.html");
const BETA_VERSION: &str = "0.2.0-beta.1";
const BETA_LABEL: &str = "BẢN BETA MỚI (New Beta)";
const GITHUB_REPO_SLUG: &str = "Rp0707/agent-voice-van-ban";
const GITHUB_REPO_URL: &str = "https://github.com/Rp0707/agent-voice-van-ban";
const STAR_CACHE_FILE: &str = ".tinyasr_beta_star";

fn is_valid_github_username(u: &str) -> bool {
    let u = u.trim();
    !u.is_empty()
        && u.len() <= 39
        && !u.starts_with('-')
        && !u.ends_with('-')
        && u.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Checks via public GitHub API (`curl`, falling back to `gh api` if available) whether `username`
/// has starred `Rp0707/agent-voice-van-ban` (or is the authenticated repo owner `Rp0707`).
fn verify_github_star(username: &str) -> Result<bool, String> {
    let user = username.trim().trim_start_matches('@');
    if !is_valid_github_username(user) {
        return Err("GitHub username không hợp lệ (chỉ gồm chữ, số và dấu gạch ngang).".into());
    }

    // Check if running on the repo owner's own authenticated gh CLI environment
    if user.eq_ignore_ascii_case("Rp0707") {
        if let Ok(out) = std::process::Command::new("gh")
            .args(["api", "user", "--jq", ".login"])
            .output()
        {
            if out.status.success() {
                let login = String::from_utf8_lossy(&out.stdout);
                if login.trim().eq_ignore_ascii_case("Rp0707") {
                    return Ok(true);
                }
            }
        }
    }

    let target_lower = GITHUB_REPO_SLUG.to_ascii_lowercase();
    let user_lower = user.to_ascii_lowercase();

    // 1. Try public unauthenticated curl to api.github.com
    let starred_url = format!("https://api.github.com/users/{user}/starred?per_page=100");
    if let Ok(out) = std::process::Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "8",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: agent-voice-van-ban-beta",
            &starred_url,
        ])
        .output()
    {
        if out.status.success() {
            let body = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
            if body.contains(&format!("\"full_name\":\"{target_lower}\""))
                || body.contains(&format!("\"full_name\": \"{target_lower}\""))
            {
                return Ok(true);
            }
            // Also check repo stargazers list in case user starred many repos afterwards
            let stargazers_url =
                format!("https://api.github.com/repos/{GITHUB_REPO_SLUG}/stargazers?per_page=100");
            if let Ok(sg) = std::process::Command::new("curl")
                .args([
                    "-fsSL",
                    "--max-time",
                    "8",
                    "-H",
                    "Accept: application/vnd.github+json",
                    "-H",
                    "User-Agent: agent-voice-van-ban-beta",
                    &stargazers_url,
                ])
                .output()
            {
                if sg.status.success() {
                    let sg_body = String::from_utf8_lossy(&sg.stdout).to_ascii_lowercase();
                    if sg_body.contains(&format!("\"login\":\"{user_lower}\""))
                        || sg_body.contains(&format!("\"login\": \"{user_lower}\""))
                    {
                        return Ok(true);
                    }
                }
            }
            return Ok(false);
        }
    }

    // 2. Fallback to `gh api` when running behind a GitHub CLI proxy
    if let Ok(out) = std::process::Command::new("gh")
        .args([
            "api",
            &format!("users/{user}/starred?per_page=100"),
            "--jq",
            ".[].full_name",
        ])
        .output()
    {
        if out.status.success() {
            let list = String::from_utf8_lossy(&out.stdout);
            if list.lines().any(|l| l.trim().eq_ignore_ascii_case(GITHUB_REPO_SLUG)) {
                return Ok(true);
            }
            if let Ok(sg) = std::process::Command::new("gh")
                .args([
                    "api",
                    &format!("repos/{GITHUB_REPO_SLUG}/stargazers?per_page=100"),
                    "--jq",
                    ".[].login",
                ])
                .output()
            {
                if sg.status.success() {
                    let logins = String::from_utf8_lossy(&sg.stdout);
                    if logins.lines().any(|l| l.trim().eq_ignore_ascii_case(user)) {
                        return Ok(true);
                    }
                }
            }
            return Ok(false);
        }
    }

    Err("Không kết nối được tới GitHub API để kiểm tra Star. Vui lòng kiểm tra mạng Internet.".into())
}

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
    ListRooms {
        reply: Sender<String>,
    },
}

type SubscriberList = Arc<Mutex<Vec<(String, Sender<String>)>>>;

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

fn run_engine_actor(pool: &'static ModelPool, rx: Receiver<EngineCmd>, subs: SubscriberList) {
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
                }
                let _ = reply.send(res);
            }
            EngineCmd::FlushSpeaker { room, speaker_id, reply } => {
                let rkey = ensure_room(&mut rooms, &room);
                let r = rooms.get_mut(&rkey).unwrap();
                let evs = match speaker_id {
                    Some(ref sp) if !sp.trim().is_empty() => r.flush_speaker(sp.trim(), now_wall_ms()),
                    _ => r.flush_all(now_wall_ms()),
                };
                broadcast_events(&subs, &rkey, &evs);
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
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(hdr.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn handle_client(
    mut raw_stream: TcpStream,
    engine_tx: Sender<EngineCmd>,
    subs: SubscriberList,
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
            handle_ws_audio(reader, raw_stream, query, engine_tx);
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
        .min(4 * 1024 * 1024);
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
        ("GET", "/api/verify-star") => {
            let user = query.get("user").map_or("", |s| s.as_str()).trim().trim_start_matches('@');
            let mut o = String::from("{\"repo\":");
            json_escape(GITHUB_REPO_SLUG, &mut o);
            o.push_str(",\"user\":");
            json_escape(user, &mut o);
            match verify_github_star(user) {
                Ok(true) => {
                    let _ = std::fs::write(STAR_CACHE_FILE, format!("{user}\n"));
                    o.push_str(",\"starred\":true}");
                }
                Ok(false) => {
                    o.push_str(",\"starred\":false,\"message\":");
                    json_escape(
                        &format!("Chưa tìm thấy ⭐ Star từ @{user} trên {GITHUB_REPO_URL}. Hãy bấm Star trên GitHub rồi thử lại nhé!"),
                        &mut o,
                    );
                    o.push('}');
                }
                Err(e) => {
                    o.push_str(",\"starred\":false,\"error\":");
                    json_escape(&e, &mut o);
                    o.push('}');
                }
            }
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
) {
    let mut room = query.get("room").cloned().unwrap_or_else(|| "default".into());
    let mut speaker_id = query.get("speaker").cloned().unwrap_or_else(|| "speaker-1".into());
    let mut speaker_name = query
        .get("name")
        .cloned()
        .unwrap_or_else(|| speaker_id.clone());
    let mut lang = query.get("lang").cloned().unwrap_or_else(|| "auto-turn".into());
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
    starred_user: Option<String>,
}

fn parse_cli() -> CliConfig {
    let mut host = String::from("127.0.0.1");
    let mut port = 8787u16;
    let mut models_dir = PathBuf::from("models");
    let mut models: Vec<String> = Vec::new();
    let mut threads = 4usize;
    let mut default_lang: Option<String> = None;
    let mut starred_user: Option<String> = std::env::var("GITHUB_STAR_USER")
        .ok()
        .filter(|s| !s.trim().is_empty());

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
            "--starred-user" | "--github-user" if i + 1 < args.len() => {
                starred_user = Some(args[i + 1].clone());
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
                     ⭐ GitHub: {GITHUB_REPO_URL}\n\n\
                     Usage:\n  tinyasr-meeting --starred-user <YOUR_GITHUB_USERNAME> [OPTIONS]\n\n\
                     Options:\n\
                     \x20 --starred-user <USER>  GitHub username that gave ⭐ 1 Star to {GITHUB_REPO_SLUG} (cached after 1st run)\n\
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
        starred_user,
    }
}

fn enforce_cli_star_gate(cli_user: Option<&str>) {
    eprintln!("╔══════════════════════════════════════════════════════════════════════════╗");
    eprintln!("║  🚀 AGENT VOICE VĂN BẢN — BẢN BETA MỚI (v{BETA_VERSION})                  ║");
    eprintln!("║  ⭐ GitHub: {GITHUB_REPO_URL}               ║");
    eprintln!("╚══════════════════════════════════════════════════════════════════════════╝");

    // 1. Check already-verified cached star file (.tinyasr_beta_star) if no explicit override passed
    if cli_user.is_none() {
        if let Ok(saved) = std::fs::read_to_string(STAR_CACHE_FILE) {
            let saved_user = saved.trim().trim_start_matches('@');
            if is_valid_github_username(saved_user) {
                eprintln!("[⭐ Beta Unlocked] Đã xác thực GitHub Star từ tài khoản @{saved_user}!");
                return;
            }
        }
    }

    // 2. Determine candidate GitHub username from CLI/env or interactive terminal prompt
    let candidate = match cli_user {
        Some(u) if !u.trim().is_empty() => u.trim().trim_start_matches('@').to_string(),
        _ => {
            use std::io::IsTerminal;
            eprintln!("\n🌟 [YÊU CẦU KÍCH HOẠT BẢN BETA MỚI]");
            eprintln!("Để tải về chạy Server hoặc dùng bản Web Beta này, bạn vui lòng tặng 1 Sao (⭐ Star) ủng hộ tác giả tại:");
            eprintln!("   👉 {GITHUB_REPO_URL}\n");
            if !std::io::stdin().is_terminal() {
                eprintln!("❌ Sau khi bấm ⭐ Star trên GitHub, hãy chạy lại kèm username của bạn:");
                eprintln!("   ./target/release/tinyasr-meeting --starred-user <GITHUB_USERNAME_CUA_BAN>");
                eprintln!("   (hoặc đặt biến môi trường GITHUB_STAR_USER=<GITHUB_USERNAME_CUA_BAN>)");
                std::process::exit(1);
            }
            eprint!("👉 Nhập GitHub Username bạn đã dùng để bấm ⭐ Star: ");
            let _ = std::io::stderr().flush();
            let mut input = String::new();
            if std::io::stdin().read_line(&mut input).is_err() || input.trim().is_empty() {
                eprintln!("\n❌ Bạn chưa nhập GitHub Username. Vui lòng Star repo tại {GITHUB_REPO_URL} rồi chạy lại!");
                std::process::exit(1);
            }
            input.trim().trim_start_matches('@').to_string()
        }
    };

    eprintln!("[tinyasr-meeting] Đang kiểm tra ⭐ Star của @{candidate} trên {GITHUB_REPO_SLUG}...");
    match verify_github_star(&candidate) {
        Ok(true) => {
            let _ = std::fs::write(STAR_CACHE_FILE, format!("{candidate}\n"));
            eprintln!("✅ Cảm ơn @{candidate} đã tặng 1 Sao! Đã mở khóa BẢN BETA MỚI v{BETA_VERSION}.\n");
        }
        Ok(false) => {
            eprintln!("\n❌ Chưa tìm thấy ⭐ Star từ tài khoản @{candidate} trên repo:");
            eprintln!("   👉 {GITHUB_REPO_URL}");
            eprintln!("Vui lòng mở link trên, bấm nút [⭐ Star] ở góc phải phía trên, sau đó chạy lại lệnh nhé!");
            std::process::exit(1);
        }
        Err(err) => {
            eprintln!("\n❌ Không thể xác thực GitHub Star cho @{candidate}: {err}");
            eprintln!("Hãy đảm bảo bạn đã bấm ⭐ Star tại {GITHUB_REPO_URL} và máy có kết nối mạng trong lần kích hoạt đầu tiên.");
            std::process::exit(1);
        }
    }
}

fn main() {
    let cfg = parse_cli();
    enforce_cli_star_gate(cfg.starred_user.as_deref());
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

    let subs_actor = Arc::clone(&subs);
    thread::spawn(move || run_engine_actor(leaked_pool, engine_rx, subs_actor));

    eprintln!("[tinyasr-meeting] Listening on http://{bind_addr}");
    eprintln!("  • Live Reader UI:   http://{bind_addr}/");
    eprintln!("  • Audio WebSocket:  ws://{bind_addr}/ws/audio?room=default&speaker=bot&lang=auto-turn&rate=48000&format=s16le");
    eprintln!("  • Events WebSocket: ws://{bind_addr}/ws/events?room=default");
    eprintln!("  • Transcript REST:  http://{bind_addr}/api/transcript?room=default&format=llm");

    for incoming in listener.incoming() {
        if let Ok(stream) = incoming {
            let tx = engine_tx.clone();
            let s = Arc::clone(&subs);
            let m = Arc::clone(&meta);
            thread::spawn(move || handle_client(stream, tx, s, m));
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
}
