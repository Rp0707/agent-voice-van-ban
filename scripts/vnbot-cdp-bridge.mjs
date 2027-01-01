#!/usr/bin/env node
/**
 * Zero-Dependency Browser-Level CDP Audio Bridge for Google Meet / Zoom / Teams.
 *
 * Key stability upgrades:
 *   1. Connects to Chromium's BROWSER-level WebSocket (`GET /json/version` -> `/devtools/browser/...`)
 *      and attaches via `Target.attachToTarget({ targetId, flatten: true })` with its own `sessionId`
 *      — runs concurrently alongside VNBot's Playwright without getting kicked off (`CDP connection closed`)!
 *   2. Automatic reconnect loop (every 2s) if the browser/tab reloads or disconnects.
 *   3. Pure built-in `node:net` + `node:http` + `node:crypto` RFC 6455 WebSocket — works on Node 16/18/20/22+
 *      with ZERO npm packages and ZERO global `WebSocket` dependency.
 *
 * Usage:
 *   node scripts/vnbot-cdp-bridge.mjs [--cdp http://127.0.0.1:9222] [--server ws://127.0.0.1:8787] [--room default] [--lang auto-turn]
 */
import crypto from "node:crypto";
import EventEmitter from "node:events";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const HOOK_PATH = path.resolve(__dirname, "../plugins/browser_bot/meet_webrtc_hook.js");

function httpGetJson(urlStr, timeoutMs = 2000) {
  return new Promise((resolve, reject) => {
    const req = http.get(urlStr, { timeout: timeoutMs }, (res) => {
      if (res.statusCode < 200 || res.statusCode >= 300) {
        res.resume();
        return reject(new Error(`HTTP ${res.statusCode}`));
      }
      const chunks = [];
      res.on("data", (c) => chunks.push(c));
      res.on("end", () => {
        try {
          resolve(JSON.parse(Buffer.concat(chunks).toString("utf8")));
        } catch (e) {
          reject(e);
        }
      });
    });
    req.on("timeout", () => req.destroy(new Error("timeout")));
    req.on("error", reject);
  });
}

/** Pure RFC 6455 WebSocket client using only `node:net` + `node:crypto` (Node 16+). */
class MiniWebSocket extends EventEmitter {
  constructor(urlStr) {
    super();
    this.readyState = 0; // 0=CONNECTING, 1=OPEN, 3=CLOSED
    this.closeCode = 0;
    this.closeReason = "";
    const u = new URL(urlStr);
    const host = u.hostname || "127.0.0.1";
    const port = Number(u.port) || 80;
    const reqPath = `${u.pathname}${u.search}`;
    const key = crypto.randomBytes(16).toString("base64");

    this._buf = Buffer.alloc(0);
    this._upgraded = false;
    this._fragOpcode = 0;
    this._fragChunks = [];

    this.sock = net.createConnection({ host, port }, () => {
      const req =
        `GET ${reqPath} HTTP/1.1\r\n` +
        `Host: ${host}:${port}\r\n` +
        `Upgrade: websocket\r\n` +
        `Connection: Upgrade\r\n` +
        `Sec-WebSocket-Key: ${key}\r\n` +
        `Sec-WebSocket-Version: 13\r\n\r\n`;
      this.sock.write(req);
    });
    this.sock.setNoDelay(true);
    this.sock.on("data", (chunk) => this._onData(chunk));
    this.sock.on("error", (err) => this.emit("error", err));
    this.sock.on("close", () => {
      this.readyState = 3;
      this.emit("close", this.closeCode, this.closeReason);
    });
  }

  _onData(chunk) {
    this._buf = Buffer.concat([this._buf, chunk]);
    if (!this._upgraded) {
      const idx = this._buf.indexOf("\r\n\r\n");
      if (idx === -1) return;
      const hdr = this._buf.subarray(0, idx).toString("utf8");
      this._buf = this._buf.subarray(idx + 4);
      if (!hdr.startsWith("HTTP/1.1 101")) {
        this.emit("error", new Error(`WS handshake failed: ${hdr.split("\r\n")[0]}`));
        this.close();
        return;
      }
      this._upgraded = true;
      this.readyState = 1;
      this.emit("open");
    }
    this._drainFrames();
  }

  _drainFrames() {
    while (this._buf.length >= 2) {
      const b0 = this._buf[0];
      const b1 = this._buf[1];
      const fin = (b0 & 0x80) !== 0;
      const opcode = b0 & 0x0f;
      const masked = (b1 & 0x80) !== 0;
      let len = b1 & 0x7f;
      let off = 2;
      if (len === 126) {
        if (this._buf.length < 4) return;
        len = this._buf.readUInt16BE(2);
        off = 4;
      } else if (len === 127) {
        if (this._buf.length < 10) return;
        len = Number(this._buf.readBigUInt64BE(2));
        off = 10;
      }
      const maskLen = masked ? 4 : 0;
      if (this._buf.length < off + maskLen + len) return;
      let payload = this._buf.subarray(off + maskLen, off + maskLen + len);
      if (masked) {
        const mask = this._buf.subarray(off, off + 4);
        payload = Buffer.from(payload);
        for (let i = 0; i < payload.length; i++) payload[i] ^= mask[i & 3];
      }
      this._buf = this._buf.subarray(off + maskLen + len);

      if (opcode === 0x8) {
        if (payload.length >= 2) {
          this.closeCode = payload.readUInt16BE(0);
          this.closeReason = payload.subarray(2).toString("utf8");
        }
        this.close();
        return;
      } else if (opcode === 0x9) {
        this._sendFrame(0xa, payload); // pong
      } else if (opcode === 0xa) {
        // ignore pong
      } else if (opcode === 0x0) {
        this._fragChunks.push(payload);
        if (fin) {
          const full = Buffer.concat(this._fragChunks);
          this._fragChunks = [];
          this.emit("message", this._fragOpcode === 0x1 ? full.toString("utf8") : full);
        }
      } else if (opcode === 0x1 || opcode === 0x2) {
        if (fin) {
          this.emit("message", opcode === 0x1 ? payload.toString("utf8") : payload);
        } else {
          this._fragOpcode = opcode;
          this._fragChunks = [payload];
        }
      }
    }
  }

  _sendFrame(opcode, buf) {
    if (this.readyState !== 1) return;
    const payload = Buffer.isBuffer(buf) ? buf : Buffer.from(buf);
    const mask = crypto.randomBytes(4);
    const n = payload.length;
    let hdr;
    if (n < 126) {
      hdr = Buffer.alloc(6);
      hdr[0] = 0x80 | opcode;
      hdr[1] = 0x80 | n;
      mask.copy(hdr, 2);
    } else if (n < 65536) {
      hdr = Buffer.alloc(8);
      hdr[0] = 0x80 | opcode;
      hdr[1] = 0x80 | 126;
      hdr.writeUInt16BE(n, 2);
      mask.copy(hdr, 4);
    } else {
      hdr = Buffer.alloc(14);
      hdr[0] = 0x80 | opcode;
      hdr[1] = 0x80 | 127;
      hdr.writeBigUInt64BE(BigInt(n), 2);
      mask.copy(hdr, 10);
    }
    const masked = Buffer.allocUnsafe(n);
    for (let i = 0; i < n; i++) masked[i] = payload[i] ^ mask[i & 3];
    this.sock.write(Buffer.concat([hdr, masked]));
  }

  sendText(str) {
    this._sendFrame(0x1, Buffer.from(str, "utf8"));
  }

  sendBinary(buf) {
    this._sendFrame(0x2, buf);
  }

  close() {
    this.readyState = 3;
    try {
      this.sock.destroy();
    } catch {}
  }
}

function parseArgs() {
  const out = {
    cdp: process.env.CDP_URL || "",
    server: process.env.TINYASR_WS || "ws://127.0.0.1:8787",
    room: "default",
    // Default to `vi` (TZF7 Zapformer c6 natively supports full Vietnamese diacritics + inline English code-switching!)
    lang: process.env.TINYASR_LANG || "vi",
    match: "meet.google.com",
  };
  const a = process.argv.slice(2);
  for (let i = 0; i < a.length; i++) {
    if (a[i] === "--cdp" && a[i + 1]) out.cdp = a[++i];
    else if (a[i] === "--server" && a[i + 1]) out.server = a[++i];
    else if (a[i] === "--room" && a[i + 1]) out.room = a[++i];
    else if (a[i] === "--lang" && a[i + 1]) out.lang = a[++i];
    else if (a[i] === "--match" && a[i + 1]) out.match = a[++i];
  }
  return out;
}

async function discoverCdpUrl(explicitUrl) {
  if (explicitUrl) return explicitUrl.replace(/\/+$/, "");
  const ports = new Set([9222, 9223, 9224, 9229]);
  try {
    for (const pid of fs.readdirSync("/proc")) {
      if (!/^\d+$/.test(pid)) continue;
      try {
        const cmd = fs.readFileSync(`/proc/${pid}/cmdline`, "utf8");
        const m = cmd.match(/--remote-debugging-port=(\d+)/);
        if (m) ports.add(Number(m[1]));
      } catch {}
    }
  } catch {}
  for (const p of ports) {
    try {
      await httpGetJson(`http://127.0.0.1:${p}/json/list`, 1500);
      return `http://127.0.0.1:${p}`;
    } catch {}
  }
  throw new Error("No Chromium CDP port found (checked 9222-9224 & /proc). Pass --cdp http://127.0.0.1:<PORT>.");
}

async function runOnce(cfg) {
  const cdpBase = await discoverCdpUrl(cfg.cdp);
  const targets = await httpGetJson(`${cdpBase}/json/list`, 3000);
  const page =
    targets.find((t) => t.type === "page" && String(t.url || "").includes(cfg.match)) ||
    targets.find((t) => t.type === "page" && /meet\.google|zoom\.us|teams\.microsoft/i.test(String(t.url || "")));

  if (!page) {
    throw new Error(`No open meeting tab matching '${cfg.match}' found.`);
  }

  // Prefer BROWSER-level WebSocket (/json/version -> /devtools/browser/...) + Target.attachToTarget(flatten:true)
  // so we NEVER collide with VNBot Playwright's page session!
  let browserWsUrl = null;
  try {
    const ver = await httpGetJson(`${cdpBase}/json/version`, 2000);
    if (ver && ver.webSocketDebuggerUrl) browserWsUrl = ver.webSocketDebuggerUrl;
  } catch {}

  const useBrowserFlatten = Boolean(browserWsUrl && page.id);
  const wsUrl = useBrowserFlatten ? browserWsUrl : page.webSocketDebuggerUrl;
  if (!wsUrl) throw new Error("No CDP webSocketDebuggerUrl available.");

  console.log(
    `[cdp-bridge] Connecting (${useBrowserFlatten ? "browser-flatten" : "page-direct"}, Node ${process.version}) -> tab: ${page.title || page.url}`
  );

  const audioSockets = new Map();
  let forwardedFrames = 0;

  function getOrOpenAudioWs(meta) {
    const key = `${meta.room || cfg.room}::${meta.speaker}`;
    const existing = audioSockets.get(key);
    if (existing && (existing.readyState === 1 || existing.readyState === 0)) {
      return existing;
    }
    const qs = new URLSearchParams({
      room: meta.room || cfg.room,
      speaker: meta.speaker || "meet",
      name: meta.name || "Meet",
      lang: meta.lang || cfg.lang,
      rate: String(meta.rate || 48000),
      channels: "1",
      format: "s16le",
    });
    const ws = new MiniWebSocket(`${cfg.server.replace(/\/+$/, "")}/ws/audio?${qs.toString()}`);
    ws._queue = [];
    ws.on("open", () => {
      console.log(`[cdp-bridge] Connected audio track ${meta.speaker} (${meta.rate}Hz) -> ${cfg.server}`);
      for (const buf of ws._queue) ws.sendBinary(buf);
      ws._queue = [];
    });
    ws.on("error", (e) => console.error(`[cdp-bridge] tinyasr WS error:`, e.message || e));
    audioSockets.set(key, ws);
    return ws;
  }

  const hookSource = fs.readFileSync(HOOK_PATH, "utf8");
  const bootstrapJs = `
    window.__TINYASR_CONFIG__ = ${JSON.stringify({ wsBase: cfg.server, room: cfg.room, lang: cfg.lang })};
    window.__tinyasrSendPcm = (meta, b64) => {
      if (typeof window.__tinyasrCdpSend === "function") {
        window.__tinyasrCdpSend(JSON.stringify({ meta, b64 }));
      }
    };
    ${hookSource}
  `;

  return new Promise((resolve) => {
    const cdpWs = new MiniWebSocket(wsUrl);
    let nextId = 1;
    let attachReqId = -1;
    let sessionId = null;

    const sendCdp = (method, params = {}, sid = sessionId) => {
      const id = nextId++;
      const frame = sid ? { id, sessionId: sid, method, params } : { id, method, params };
      cdpWs.sendText(JSON.stringify(frame));
      return id;
    };

    let statusReqId = -1;
    let heartbeatTimer = null;

    const initTargetSession = () => {
      sendCdp("Runtime.enable");
      sendCdp("Page.enable");
      sendCdp("Runtime.addBinding", { name: "__tinyasrCdpSend" });
      sendCdp("Page.addScriptToEvaluateOnNewDocument", { source: bootstrapJs });
      sendCdp("Runtime.evaluate", { expression: bootstrapJs, returnByValue: false });
      console.log(
        `[cdp-bridge] Active! (session=${sessionId || "direct"}) Listening for Meet audio frames...`
      );
      if (heartbeatTimer) clearInterval(heartbeatTimer);
      const pollStatus = () => {
        if (cdpWs.readyState !== 1) return;
        statusReqId = sendCdp("Runtime.evaluate", {
          expression: "typeof window.__TINYASR_HOOK_STATUS__==='function'?JSON.stringify(window.__TINYASR_HOOK_STATUS__()):'no-hook'",
          returnByValue: true,
        });
      };
      setTimeout(pollStatus, 1500);
      heartbeatTimer = setInterval(pollStatus, 5000);
    };

    cdpWs.on("open", () => {
      if (useBrowserFlatten) {
        attachReqId = sendCdp("Target.attachToTarget", { targetId: page.id, flatten: true }, null);
      } else {
        initTargetSession();
      }
    });

    cdpWs.on("message", (raw) => {
      let msg;
      try {
        msg = JSON.parse(String(raw));
      } catch {
        return;
      }
      if (msg.error) {
        console.error(`[cdp-bridge] CDP method error (id=${msg.id}):`, JSON.stringify(msg.error));
        return;
      }
      if (msg.result?.exceptionDetails) {
        console.error(
          `[cdp-bridge] Page JS exception (id=${msg.id}):`,
          msg.result.exceptionDetails.text || JSON.stringify(msg.result.exceptionDetails)
        );
        return;
      }
      if (useBrowserFlatten && msg.id === attachReqId && msg.result?.sessionId) {
        sessionId = msg.result.sessionId;
        initTargetSession();
        return;
      }
      if (msg.id === statusReqId && msg.result?.result?.value) {
        const val = String(msg.result.result.value);
        console.log(`[cdp-bridge] Hook status (forwarded=${forwardedFrames}): ${val}`);
        if (val.includes('"activeTracks":0')) {
          console.log("[cdp-bridge] TIP: activeTracks=0 -> reload the Meet tab ONCE while bridge is Active so addScriptToEvaluateOnNewDocument hooks RTCPeerConnection + WebAudio!");
        }
        return;
      }
      if (msg.method === "Runtime.bindingCalled" && msg.params?.name === "__tinyasrCdpSend") {
        try {
          const { meta, b64 } = JSON.parse(msg.params.payload);
          const pcm = Buffer.from(b64, "base64");
          const samples = Math.floor(pcm.length / 2);
          let peak = 0;
          let sumSq = 0;
          let clipped = 0;
          for (let i = 0; i + 1 < pcm.length; i += 2) {
            const s = pcm.readInt16LE(i);
            const v = s < 0 ? -s : s;
            if (v > peak) peak = v;
            if (v >= 32760) clipped++;
            const norm = s / 32768;
            sumSq += norm * norm;
          }
          const chunkRms = samples > 0 ? Math.sqrt(sumSq / samples) : 0;

          const ws = getOrOpenAudioWs(meta);
          if (!ws._stats) {
            ws._stats = { chunks: 0, maxPeak: 0, sumRms: 0, clippedSamples: 0, totalSamples: 0, silentChunks: 0 };
          }
          const st = ws._stats;
          st.chunks++;
          if (peak > st.maxPeak) st.maxPeak = peak;
          st.sumRms += chunkRms;
          st.clippedSamples += clipped;
          st.totalSamples += samples;
          if (chunkRms < 0.003) st.silentChunks++;

          if (ws.readyState === 1) {
            ws.sendBinary(pcm);
          } else if (ws.readyState === 0 && ws._queue.length < 32) {
            ws._queue.push(pcm);
          }
          // Non-destructive idle flush: tinyasr's Silero VAD + neural EOU head already commits sentences naturally
          // during the 1.76s trailing silence while preserving 4s left-context. Only flush after 4.5s of complete
          // stream inactivity (after browser speech gate went to sleep) so open tails never hang indefinitely.
          if (peak > 80) {
            ws._hadSpeech = true;
          }
          if (ws._flushTimer) clearTimeout(ws._flushTimer);
          ws._flushTimer = setTimeout(() => {
            if (ws._hadSpeech && ws.readyState === 1) {
              ws._hadSpeech = false;
              ws.sendText('{"type":"flush"}');
            }
          }, 4500);

          forwardedFrames++;
          if (forwardedFrames === 1 || forwardedFrames % 25 === 0) {
            const avgRms = st.chunks > 0 ? st.sumRms / st.chunks : 0;
            const rmsDbfs = avgRms > 1e-6 ? (20 * Math.log10(avgRms)).toFixed(1) : "-inf";
            const peakDbfs = st.maxPeak > 0 ? (20 * Math.log10(st.maxPeak / 32768)).toFixed(1) : "-inf";
            const clipPct = st.totalSamples > 0 ? ((st.clippedSamples * 100) / st.totalSamples).toFixed(3) : "0.000";
            console.log(
              `[cdp-bridge] Forwarded ${forwardedFrames} PCM chunks (${pcm.length}B, speaker=${meta.speaker || "meet"}, avgRms=${rmsDbfs}dBFS, winMaxPeak=${st.maxPeak} [${peakDbfs}dBFS], clip=${st.clippedSamples} [${clipPct}%], quietChunks=${st.silentChunks}/${st.chunks}, lang=${meta.lang || cfg.lang}) -> tinyasr-meeting (room=${meta.room || cfg.room})`
            );
            ws._stats = { chunks: 0, maxPeak: 0, sumRms: 0, clippedSamples: 0, totalSamples: 0, silentChunks: 0 };
          }
        } catch (err) {
          console.error("[cdp-bridge] Bad frame:", err.message);
        }
      }
    });

    cdpWs.on("error", (err) => {
      console.error("[cdp-bridge] CDP error:", err.message);
    });

    cdpWs.on("close", (code, reason) => {
      if (heartbeatTimer) clearInterval(heartbeatTimer);
      console.log(`[cdp-bridge] CDP closed (code=${code || 0}${reason ? `, reason=${reason}` : ""}). Will reconnect...`);
      for (const ws of audioSockets.values()) ws.close();
      resolve();
    });
  });
}

async function main() {
  const cfg = parseArgs();
  while (true) {
    try {
      await runOnce(cfg);
    } catch (err) {
      console.error("[cdp-bridge] Retryable error:", err.message);
    }
    await new Promise((r) => setTimeout(r, 2000));
  }
}

main();
