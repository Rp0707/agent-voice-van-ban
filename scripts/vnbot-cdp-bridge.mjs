#!/usr/bin/env node
/**
 * Zero-Dependency CDP Audio Bridge for Google Meet / Zoom / Teams (bypasses Meet CSP 100%!).
 *
 * Connects to the running Chromium DevTools Protocol (CDP) on Máy bot / Linux / Windows,
 * binds `window.__tinyasrSendPcm` via `Runtime.addBinding`, injects `meet_webrtc_hook.js`,
 * and forwards decoded PCM16 audio directly to `ws://127.0.0.1:8787/ws/audio`.
 *
 * Usage:
 *   node scripts/vnbot-cdp-bridge.mjs [--cdp http://127.0.0.1:9222] [--server ws://127.0.0.1:8787] [--room default] [--lang auto-turn]
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const HOOK_PATH = path.resolve(__dirname, "../plugins/browser_bot/meet_webrtc_hook.js");

function parseArgs() {
  const out = {
    cdp: process.env.CDP_URL || "",
    server: process.env.TINYASR_WS || "ws://127.0.0.1:8787",
    room: "default",
    lang: "auto-turn",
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
  // On Linux, also inspect running Chromium processes for --remote-debugging-port=XXXX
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
      const r = await fetch(`http://127.0.0.1:${p}/json/list`, { signal: AbortSignal.timeout(1500) });
      if (r.ok) return `http://127.0.0.1:${p}`;
    } catch {}
  }
  throw new Error("Could not find Chromium CDP port (tried 9222, 9223, 9224 and /proc). Pass --cdp http://127.0.0.1:<PORT>.");
}

async function main() {
  const cfg = parseArgs();
  const cdpBase = await discoverCdpUrl(cfg.cdp);
  console.log(`[cdp-bridge] Found Chromium CDP at ${cdpBase}`);

  const targets = await (await fetch(`${cdpBase}/json/list`)).json();
  const page =
    targets.find((t) => t.type === "page" && String(t.url || "").includes(cfg.match)) ||
    targets.find((t) => t.type === "page" && /meet\.google|zoom\.us|teams\.microsoft/i.test(String(t.url || "")));

  if (!page || !page.webSocketDebuggerUrl) {
    throw new Error(`No open meeting tab matching '${cfg.match}' found in CDP targets.`);
  }
  console.log(`[cdp-bridge] Attaching to tab: ${page.title || page.url} (${page.url})`);

  const cdpWs = new WebSocket(page.webSocketDebuggerUrl);
  let nextId = 1;
  const sendCdp = (method, params = {}) => {
    const id = nextId++;
    cdpWs.send(JSON.stringify({ id, method, params }));
    return id;
  };

  // One tinyasr-meeting WebSocket per speakerId
  const audioSockets = new Map();
  let forwardedFrames = 0;

  function getOrOpenAudioWs(meta) {
    const key = `${meta.room || cfg.room}::${meta.speaker}`;
    const existing = audioSockets.get(key);
    if (existing && (existing.readyState === WebSocket.OPEN || existing.readyState === WebSocket.CONNECTING)) {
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
    const ws = new WebSocket(`${cfg.server.replace(/\/+$/, "")}/ws/audio?${qs.toString()}`);
    ws.binaryType = "arraybuffer";
    ws._queue = [];
    ws.addEventListener("open", () => {
      console.log(`[cdp-bridge] Connected audio track ${meta.speaker} (${meta.rate}Hz) -> ${cfg.server}`);
      for (const buf of ws._queue) ws.send(buf);
      ws._queue = [];
    });
    ws.addEventListener("error", (e) => console.error(`[cdp-bridge] tinyasr WS error:`, e.message || e));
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

  cdpWs.addEventListener("open", () => {
    sendCdp("Runtime.enable");
    sendCdp("Page.enable");
    sendCdp("Runtime.addBinding", { name: "__tinyasrCdpSend" });
    sendCdp("Page.addScriptToEvaluateOnNewDocument", { source: bootstrapJs });
    sendCdp("Runtime.evaluate", { expression: bootstrapJs, returnByValue: false });
    console.log("[cdp-bridge] CSP-safe CDP audio bridge active! Listening for Meet audio frames...");
  });

  cdpWs.addEventListener("message", (ev) => {
    let msg;
    try {
      msg = JSON.parse(String(ev.data));
    } catch {
      return;
    }
    if (msg.method === "Runtime.bindingCalled" && msg.params?.name === "__tinyasrCdpSend") {
      try {
        const { meta, b64 } = JSON.parse(msg.params.payload);
        const pcm = Buffer.from(b64, "base64");
        const ws = getOrOpenAudioWs(meta);
        if (ws.readyState === WebSocket.OPEN) {
          ws.send(pcm);
        } else if (ws.readyState === WebSocket.CONNECTING && ws._queue.length < 32) {
          ws._queue.push(pcm);
        }
        forwardedFrames++;
        if (forwardedFrames === 1 || forwardedFrames % 50 === 0) {
          console.log(`[cdp-bridge] Forwarded ${forwardedFrames} PCM frames to tinyasr-meeting (room=${meta.room || cfg.room})`);
        }
      } catch (err) {
        console.error("[cdp-bridge] Bad frame:", err.message);
      }
    }
  });

  cdpWs.addEventListener("close", () => {
    console.log("[cdp-bridge] CDP connection closed.");
    for (const ws of audioSockets.values()) {
      try { ws.close(); } catch {}
    }
    process.exit(0);
  });
}

main().catch((err) => {
  console.error("[cdp-bridge] ERROR:", err.message);
  process.exit(1);
});
