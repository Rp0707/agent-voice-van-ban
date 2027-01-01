/**
 * Browser WebRTC + Detached Audio + WebAudio Hook for Google Meet / Zoom / Teams.
 *
 * Captures remote meeting audio across ALL 4 browser paths (zero `/dev/snd` or PulseAudio needed):
 *   1. `RTCPeerConnection` `track` events (when injected via `addInitScript` before join).
 *   2. `HTMLMediaElement.prototype.srcObject` setter (catches Google Meet's detached `new Audio()`!).
 *   3. `AudioContext.prototype.createMediaStreamSource` (catches WebAudio-routed meeting streams!).
 *   4. Deep DOM + Shadow-DOM `<audio>`/`<video>` scan (works even if injected AFTER joining!).
 *
 * Transport (CSP-safe!):
 *   - If Playwright/Puppeteer exposed `window.__tinyasrSendPcm(meta, base64Pcm16)`, streams via CDP
 *     (100% immune to `meet.google.com` Content-Security-Policy blocking `ws://127.0.0.1`).
 *   - Otherwise connects directly to `ws://127.0.0.1:8787/ws/audio` and records any CSP/WS error in
 *     `window.__TINYASR_HOOK_STATUS__().lastError`.
 */
(() => {
  const activeTracks = (window.TinyASRBotHook && window.TinyASRBotHook.activeTracks) || new Map();
  let trackSeq = 1;
  let totalFramesSent = 0;
  let lastError = null;
  let hookedSources = { rtc: 0, srcObject: 0, webAudio: 0, domScan: 0 };

  function getConfig() {
    const raw = window.__TINYASR_CONFIG__ || {};
    const wsBase = raw.wsBase || (raw.wsUrl ? raw.wsUrl.replace(/\/ws\/audio.*$/, "") : "ws://127.0.0.1:8787");
    return {
      wsBase,
      room: raw.room || "default",
      lang: raw.lang || "auto-turn",
    };
  }

  function arrayBufferToBase64(buf) {
    const bytes = new Uint8Array(buf);
    let bin = "";
    for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
    return btoa(bin);
  }

  function attachRemoteAudioTrack(mediaTrack, labelHint, sourceTag) {
    if (!mediaTrack || mediaTrack.kind !== "audio" || mediaTrack.readyState === "ended") {
      return false;
    }
    if (activeTracks.has(mediaTrack.id)) {
      return false;
    }
    if (sourceTag && hookedSources[sourceTag] !== undefined) {
      hookedSources[sourceTag]++;
    }

    const cfg = getConfig();
    const idx = trackSeq++;
    const speakerId = `webrtc-track-${idx}`;
    const speakerName = labelHint || mediaTrack.label || `Participant ${idx}`;

    const AudioCtx = window.AudioContext || window.webkitAudioContext;
    const audioCtx = new AudioCtx();
    if (audioCtx.state === "suspended") {
      audioCtx.resume().catch(() => {});
    }
    const rate = Math.round(audioCtx.sampleRate);
    const useCdpBridge = typeof window.__tinyasrSendPcm === "function";

    let ws = null;
    if (!useCdpBridge) {
      const params = new URLSearchParams({
        room: cfg.room,
        speaker: speakerId,
        name: speakerName,
        lang: cfg.lang,
        rate: String(rate),
        channels: "1",
        format: "s16le",
      });
      try {
        ws = new WebSocket(`${cfg.wsBase}/ws/audio?${params.toString()}`);
        ws.binaryType = "arraybuffer";
        ws.onerror = () => {
          lastError = `WebSocket error (likely CSP or mixed-content block on ${location.origin} -> ${cfg.wsBase}). Use Playwright exposeFunction('__tinyasrSendPcm') or http://127.0.0.1:8787/ Live Reader.`;
        };
        ws.onclose = (e) => {
          if (!e.wasClean && !lastError) {
            lastError = `WebSocket closed (code=${e.code})`;
          }
        };
      } catch (err) {
        lastError = `WebSocket blocked: ${err && err.message ? err.message : String(err)}`;
      }
    }

    const stream = new MediaStream([mediaTrack]);
    const origCreateMSS = window.__TINYASR_ORIG_CREATE_MSS__ || audioCtx.createMediaStreamSource.bind(audioCtx);
    const src = origCreateMSS.call(audioCtx, stream);
    const gainSilent = audioCtx.createGain();
    gainSilent.gain.value = 0.0;
    const proc = audioCtx.createScriptProcessor(4096, 1, 1);

    let sentNonZero = false;
    proc.onaudioprocess = (ev) => {
      const cdpNow = typeof window.__tinyasrSendPcm === "function";
      if (!cdpNow && (!ws || ws.readyState !== WebSocket.OPEN)) return;
      const input = ev.inputBuffer.getChannelData(0);
      let energy = 0;
      for (let i = 0; i < input.length; i += 8) energy += Math.abs(input[i]);
      if (energy === 0 && !sentNonZero) return;
      sentNonZero = true;

      const pcm16 = new Int16Array(input.length);
      for (let i = 0; i < input.length; i++) {
        const s = Math.max(-1, Math.min(1, input[i]));
        pcm16[i] = s < 0 ? s * 0x8000 : s * 0x7fff;
      }
      if (cdpNow) {
        try {
          window.__tinyasrSendPcm(
            { room: cfg.room, speaker: speakerId, name: speakerName, lang: cfg.lang, rate },
            arrayBufferToBase64(pcm16.buffer)
          );
          totalFramesSent++;
          lastError = null;
        } catch (err) {
          lastError = String(err);
        }
      } else {
        ws.send(pcm16.buffer);
        totalFramesSent++;
      }
    };

    src.connect(proc);
    proc.connect(gainSilent);
    gainSilent.connect(audioCtx.destination);

    const cleanup = () => {
      if (!activeTracks.has(mediaTrack.id)) return;
      activeTracks.delete(mediaTrack.id);
      try {
        if (ws && ws.readyState === WebSocket.OPEN) {
          ws.send(JSON.stringify({ type: "flush" }));
          setTimeout(() => ws.close(), 150);
        }
      } catch (_) {}
      try { proc.disconnect(); } catch (_) {}
      try { src.disconnect(); } catch (_) {}
      try { audioCtx.close(); } catch (_) {}
    };

    mediaTrack.addEventListener("ended", cleanup);
    activeTracks.set(mediaTrack.id, { speakerId, speakerName, ws, audioCtx, useCdpBridge, cleanup });
    return true;
  }

  function attachStream(stream, labelPrefix, sourceTag) {
    if (!stream || typeof stream.getAudioTracks !== "function") return 0;
    let count = 0;
    for (const t of stream.getAudioTracks()) {
      if (attachRemoteAudioTrack(t, `${labelPrefix} (${(stream.id || "live").slice(0, 6)})`, sourceTag)) {
        count++;
      }
    }
    return count;
  }

  function collectMediaElements(root, out) {
    if (!root || typeof root.querySelectorAll !== "function") return;
    for (const el of root.querySelectorAll("audio, video")) out.push(el);
    for (const el of root.querySelectorAll("*")) {
      if (el.shadowRoot) collectMediaElements(el.shadowRoot, out);
    }
  }

  function scanLiveMediaElements() {
    let attached = 0;
    const els = [];
    collectMediaElements(document, els);
    for (const el of els) {
      try {
        const stream =
          el.srcObject instanceof MediaStream
            ? el.srcObject
            : typeof el.captureStream === "function"
              ? el.captureStream()
              : typeof el.mozCaptureStream === "function"
                ? el.mozCaptureStream()
                : null;
        if (stream) attached += attachStream(stream, "Meet DOM", "domScan");
      } catch (_) {}
    }
    return attached;
  }

  if (!window.__TINYASR_WEBRTC_HOOKED__) {
    window.__TINYASR_WEBRTC_HOOKED__ = true;

    // 1. Hook RTCPeerConnection
    const OrigPC = window.RTCPeerConnection || window.webkitRTCPeerConnection;
    if (OrigPC) {
      function HookedRTCPeerConnection(...args) {
        const pc = new OrigPC(...args);
        pc.addEventListener("track", (event) => {
          if (event.track && event.track.kind === "audio") {
            const sid = (event.streams && event.streams[0] && event.streams[0].id) || "";
            attachRemoteAudioTrack(event.track, sid ? `Remote (${sid.slice(0, 6)})` : "", "rtc");
          }
        });
        return pc;
      }
      HookedRTCPeerConnection.prototype = OrigPC.prototype;
      Object.setPrototypeOf(HookedRTCPeerConnection, OrigPC);
      window.RTCPeerConnection = HookedRTCPeerConnection;
    }

    // 2. Hook HTMLMediaElement.prototype.srcObject (catches Google Meet's detached `new Audio()`!)
    const desc = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, "srcObject");
    if (desc && desc.set) {
      Object.defineProperty(HTMLMediaElement.prototype, "srcObject", {
        configurable: true,
        enumerable: desc.enumerable,
        get: desc.get,
        set(val) {
          if (val instanceof MediaStream) {
            try { attachStream(val, "Meet Audio", "srcObject"); } catch (_) {}
          }
          return desc.set.call(this, val);
        },
      });
    }

    // 3. Hook AudioContext.prototype.createMediaStreamSource (catches WebAudio-routed streams!)
    const BaseCtx = window.AudioContext || window.webkitAudioContext;
    if (BaseCtx && BaseCtx.prototype && typeof BaseCtx.prototype.createMediaStreamSource === "function") {
      const origCreate = BaseCtx.prototype.createMediaStreamSource;
      window.__TINYASR_ORIG_CREATE_MSS__ = origCreate;
      BaseCtx.prototype.createMediaStreamSource = function (stream) {
        try { attachStream(stream, "Meet WebAudio", "webAudio"); } catch (_) {}
        return origCreate.call(this, stream);
      };
    }

    // 4. Watch DOM for newly added <audio>/<video> elements & periodically rescan
    if (typeof MutationObserver === "function" && document.documentElement) {
      const obs = new MutationObserver(() => scanLiveMediaElements());
      obs.observe(document.documentElement, { childList: true, subtree: true });
    }
    setInterval(scanLiveMediaElements, 2000);
  }

  const newlyAttached = scanLiveMediaElements();

  window.__TINYASR_HOOK_STATUS__ = () => {
    const cdpNow = typeof window.__tinyasrSendPcm === "function";
    return {
      hooked: true,
      activeTracks: activeTracks.size,
      wsOpen: cdpNow
        ? activeTracks.size
        : Array.from(activeTracks.values()).filter((x) => x.ws && x.ws.readyState === WebSocket.OPEN).length,
      framesSent: totalFramesSent,
      transport: cdpNow ? "cdp-bridge" : "websocket",
      hookedSources,
      lastError: cdpNow ? null : lastError,
      config: getConfig(),
    };
  };

  window.TinyASRBotHook = {
    attachRemoteAudioTrack,
    attachStream,
    scanLiveMediaElements,
    activeTracks,
    status: window.__TINYASR_HOOK_STATUS__,
    stopAll() {
      for (const entry of activeTracks.values()) entry.cleanup();
    },
  };

  console.info("[TinyASR Hook] Ready! Live tracks attached:", newlyAttached, window.__TINYASR_HOOK_STATUS__());
})();
