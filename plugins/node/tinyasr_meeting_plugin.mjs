/**
 * TinyASR Real-Time Meeting Plugin SDK for Node.js / TypeScript Agent Bots.
 *
 * Uses built-in `WebSocket` and `fetch` (Node.js 22+, Deno, Bun) — zero npm dependencies.
 *
 * Example:
 *   import { TinyASRMeetingPlugin } from "./tinyasr_meeting_plugin.mjs";
 *
 *   const plugin = new TinyASRMeetingPlugin("http://127.0.0.1:8787", "sprint-room");
 *   await plugin.updateContext({
 *     title: "Architecture Sync",
 *     hotwords: ["TinyASR", "WebRTC", "Kubernetes"]
 *   });
 *   plugin.on("partial", (ev) => console.log("[LIVE]", ev.speaker_name, ev.full_text));
 *   plugin.on("commit", (utt) => console.log("[FINAL]", utt.timestamp, utt.speaker_name, utt.text));
 *   await plugin.connectEvents();
 *
 *   const track = await plugin.openSpeakerTrack({ speakerId: "alice", speakerName: "Alice", sampleRate: 48000 });
 *   track.pushPcm(pcmInt16Buffer);
 */

import { EventEmitter } from "node:events";

export class SpeakerTrackStream {
  constructor(ws) {
    this.ws = ws;
  }

  /** Push raw PCM Buffer / Uint8Array / Int16Array (e.g. 20ms @ 48kHz s16le). */
  pushPcm(chunk) {
    if (this.ws.readyState !== WebSocket.OPEN) return;
    const view = ArrayBuffer.isView(chunk)
      ? new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength)
      : chunk;
    this.ws.send(view);
  }

  /** Switch language dynamically: "vi" | "en" | "auto" | "auto-turn". */
  switchLanguage(lang) {
    if (this.ws.readyState === WebSocket.OPEN) {
      this.ws.send(JSON.stringify({ type: "config", lang }));
    }
  }

  /** Force-finalize current open sentence for this speaker and resolve once flushed. */
  flush(timeoutMs = 15000) {
    if (this.ws.readyState !== WebSocket.OPEN) return Promise.resolve();
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        this.ws.removeEventListener("message", onMsg);
        resolve();
      }, timeoutMs);
      const onMsg = (msg) => {
        try {
          const ev = JSON.parse(msg.data);
          if (ev && ev.type === "flushed") {
            clearTimeout(timer);
            this.ws.removeEventListener("message", onMsg);
            resolve();
          }
        } catch (_) {}
      };
      this.ws.addEventListener("message", onMsg);
      this.ws.send(JSON.stringify({ type: "flush" }));
    });
  }

  async close() {
    await this.flush();
    this.ws.close();
  }
}

export class TinyASRMeetingPlugin extends EventEmitter {
  static BETA_VERSION = "0.2.0-beta.1";
  static GITHUB_REPO = "https://github.com/Rp0707/agent-voice-van-ban";

  constructor(serverUrl = "http://127.0.0.1:8787", room = "default") {
    super();
    this.httpBase = serverUrl.replace(/\/+$/, "");
    const u = new URL(this.httpBase);
    const wsProto = u.protocol === "https:" ? "wss:" : "ws:";
    this.wsBase = `${wsProto}//${u.host}`;
    this.room = room;
    this.eventWs = null;
    console.info(
      `[Agent Voice Văn Bản — BẢN BETA MỚI v${TinyASRMeetingPlugin.BETA_VERSION}] ⭐ Ủng hộ 1 Sao trên GitHub để kích hoạt: ${TinyASRMeetingPlugin.GITHUB_REPO}`
    );
  }

  _dispatchEvent(raw) {
    try {
      const ev = typeof raw === "string" ? JSON.parse(raw) : raw;
      if (!ev || !ev.type) return;
      if (ev.type === "commit" && ev.utterance) {
        this.emit("commit", ev.utterance);
      } else {
        this.emit(ev.type, ev);
      }
    } catch (_) {}
  }

  /** Connect live subscriber stream for all speakers in `this.room`. */
  connectEvents() {
    return new Promise((resolve, reject) => {
      const params = new URLSearchParams({ room: this.room });
      const ws = new WebSocket(`${this.wsBase}/ws/events?${params}`);
      this.eventWs = ws;
      ws.addEventListener("open", () => resolve(ws), { once: true });
      ws.addEventListener("error", (err) => reject(err), { once: true });
      ws.addEventListener("message", (msg) => this._dispatchEvent(msg.data));
    });
  }

  /** Open a dedicated streaming audio WebSocket for one meeting participant. */
  openSpeakerTrack({
    speakerId = "speaker-1",
    speakerName = speakerId,
    lang = "auto-turn",
    sampleRate = 48000,
    channels = 1,
    format = "s16le",
    emitDirectEvents = false,
  } = {}) {
    return new Promise((resolve, reject) => {
      const params = new URLSearchParams({
        room: this.room,
        speaker: speakerId,
        name: speakerName,
        lang,
        rate: String(sampleRate),
        channels: String(channels),
        format,
      });
      const ws = new WebSocket(`${this.wsBase}/ws/audio?${params}`);
      ws.addEventListener("open", () => resolve(new SpeakerTrackStream(ws)), { once: true });
      ws.addEventListener("error", (err) => reject(err), { once: true });
      if (emitDirectEvents) {
        ws.addEventListener("message", (msg) => this._dispatchEvent(msg.data));
      }
    });
  }

  /** Update meeting agenda, participant names, and hotword biasing live. */
  async updateContext({ title = "", agenda = "", hotwords = [], participants = [] } = {}) {
    const params = new URLSearchParams({ room: this.room });
    const res = await fetch(`${this.httpBase}/api/context?${params}`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ title, agenda, hotwords, participants }),
    });
    return res.json();
  }

  /** Fetch `<meeting_live_context>` rolling window formatted for LLM Agent prompts. */
  async getLlmContext(limit = 50) {
    const params = new URLSearchParams({ room: this.room, format: "llm", limit: String(limit) });
    const res = await fetch(`${this.httpBase}/api/transcript?${params}`);
    return res.text();
  }

  /** Fetch transcript in "json", "markdown", "llm", or "srt". */
  async getTranscript(format = "json", limit = 200) {
    const params = new URLSearchParams({ room: this.room, format, limit: String(limit) });
    const res = await fetch(`${this.httpBase}/api/transcript?${params}`);
    return format === "json" ? res.json() : res.text();
  }
}
