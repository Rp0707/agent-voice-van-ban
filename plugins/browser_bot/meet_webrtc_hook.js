/**
 * Optimal Google Meet / Zoom / Teams Remote Audio Hook (Zero `/dev/snd` or PulseAudio needed).
 *
 * Fixes ALL 4 known Chromium headless/container audio bugs:
 *   1. Uses `MediaStreamTrackProcessor` (WebCodecs API, Chrome 94+) as PRIMARY reader — pulls raw
 *      `AudioData` directly from the WebRTC track in RAM without needing `/dev/snd` or `AudioContext.destination`.
 *   2. Workaround for Chromium Bug #933677 (#121673): attaches a muted `<audio>` driver element so
 *      Chrome's WebRTC jitter-buffer actually decodes remote packets instead of outputting all-zeros.
 *   3. Fallback uses ONE single shared `AudioContext` (never hits Chrome's 6-AudioContext/tab limit).
 *   4. Supports live CSP-safe CDP bridge (`window.__tinyasrSendPcm`) that switches dynamically without reloading Meet.
 */
(() => {
  const HOOK_VER = 4;
  const prevTracks =
    window.TinyASRBotHook && window.TinyASRBotHook.activeTracks instanceof Map
      ? Array.from(window.TinyASRBotHook.activeTracks.values())
      : [];
  const needHotUpgrade = window.__TINYASR_HOOK_VERSION__ !== HOOK_VER && prevTracks.length > 0;
  if (needHotUpgrade && window.TinyASRBotHook && typeof window.TinyASRBotHook.stopAll === "function") {
    try { window.TinyASRBotHook.stopAll(); } catch {}
  }
  window.__TINYASR_HOOK_VERSION__ = HOOK_VER;

  const activeTracks = (window.TinyASRBotHook && window.TinyASRBotHook.activeTracks) || new Map();
  let trackSeq = 1;
  let totalFramesSent = 0;
  let nonZeroFrames = 0;
  let lastError = null;
  let hookedSources = { rtc: 0, srcObject: 0, webAudio: 0, domScan: 0 };
  let sharedAudioCtx = null;

  function getConfig() {
    const raw = window.__TINYASR_CONFIG__ || {};
    const wsBase = raw.wsBase || (raw.wsUrl ? raw.wsUrl.replace(/\/ws\/audio.*$/, "") : "ws://127.0.0.1:8787");
    return {
      wsBase,
      room: raw.room || "default",
      lang: raw.lang || "auto-turn",
    };
  }

  function getSharedAudioContext() {
    if (!sharedAudioCtx || sharedAudioCtx.state === "closed") {
      const AudioCtx = window.AudioContext || window.webkitAudioContext;
      sharedAudioCtx = new AudioCtx();
    }
    if (sharedAudioCtx.state === "suspended") {
      sharedAudioCtx.resume().catch(() => {});
    }
    return sharedAudioCtx;
  }

  function arrayBufferToBase64(buf) {
    const bytes = new Uint8Array(buf);
    let bin = "";
    for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
    return btoa(bin);
  }

  /**
   * Chromium Bug #933677 / #121673 workaround:
   * Chrome's WebRTC remote audio tracks output all-zeros unless driven by a muted `<audio>` sink.
   * Uses the saved original `srcObject` setter to avoid re-triggering our own hook!
   */
  function createMutedDriver(stream) {
    try {
      const a = document.createElement("audio");
      a.muted = true;
      a.autoplay = true;
      const origSet = window.__TINYASR_ORIG_SRCOBJ_SET__;
      if (origSet) origSet.call(a, stream);
      else a.srcObject = stream;
      a.play().catch(() => {});
      return a;
    } catch {
      return null;
    }
  }

  /** Extracts mono Int16Array from a WebCodecs `AudioData` frame (supports f32-planar, f32, s16-planar, s16). */
  function audioDataToMonoPcm16(ad) {
    const frames = ad.numberOfFrames;
    const ch = Math.max(1, ad.numberOfChannels || 1);
    const fmt = ad.format || "f32-planar";
    const pcm16 = new Int16Array(frames);

    if (fmt === "f32-planar") {
      const plane0 = new Float32Array(frames);
      ad.copyTo(plane0, { planeIndex: 0, format: "f32-planar" });
      for (let i = 0; i < frames; i++) {
        const s = Math.max(-1, Math.min(1, plane0[i]));
        pcm16[i] = s < 0 ? s * 0x8000 : s * 0x7fff;
      }
    } else if (fmt === "f32") {
      const interleaved = new Float32Array(frames * ch);
      ad.copyTo(interleaved, { planeIndex: 0 });
      for (let i = 0; i < frames; i++) {
        let sum = 0;
        for (let c = 0; c < ch; c++) sum += interleaved[i * ch + c];
        const s = Math.max(-1, Math.min(1, sum / ch));
        pcm16[i] = s < 0 ? s * 0x8000 : s * 0x7fff;
      }
    } else if (fmt === "s16-planar") {
      ad.copyTo(pcm16, { planeIndex: 0, format: "s16-planar" });
    } else if (fmt === "s16") {
      const interleaved = new Int16Array(frames * ch);
      ad.copyTo(interleaved, { planeIndex: 0 });
      for (let i = 0; i < frames; i++) {
        let sum = 0;
        for (let c = 0; c < ch; c++) sum += interleaved[i * ch + c];
        pcm16[i] = (sum / ch) | 0;
      }
    } else {
      // Fallback: request f32-planar conversion if supported
      const plane0 = new Float32Array(frames);
      ad.copyTo(plane0, { planeIndex: 0, format: "f32-planar" });
      for (let i = 0; i < frames; i++) {
        const s = Math.max(-1, Math.min(1, plane0[i]));
        pcm16[i] = s < 0 ? s * 0x8000 : s * 0x7fff;
      }
    }
    return pcm16;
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
    const stream = new MediaStream([mediaTrack]);
    const driverAudio = createMutedDriver(stream);

    // Optional fallback direct WebSocket (only opened if CDP bridge is not present)
    let ws = null;
    const ensureDirectWs = (rate) => {
      if (ws || typeof window.__tinyasrSendPcm === "function") return;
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
          lastError = `WebSocket blocked by CSP on ${location.origin}. Run scripts/vnbot-cdp-bridge.mjs.`;
        };
      } catch (err) {
        lastError = String(err);
      }
    };

    // Batch small 10ms/20ms WebRTC frames into ~80ms chunks (e.g. 3840 samples @ 48kHz) to keep CDP light
    let batchChunks = [];
    let batchSamples = 0;
    let sentNonZero = false;

    const emitPcm16 = (pcm16, rate) => {
      let maxAbs = 0;
      for (let i = 0; i < pcm16.length; i += 4) {
        const v = pcm16[i] < 0 ? -pcm16[i] : pcm16[i];
        if (v > maxAbs) maxAbs = v;
      }
      if (maxAbs > 8) {
        sentNonZero = true;
        nonZeroFrames++;
      } else if (!sentNonZero) {
        return; // Don't spam silence before speech begins
      }

      batchChunks.push(pcm16);
      batchSamples += pcm16.length;
      const targetSamples = Math.max(1600, Math.round(rate * 0.08)); // ~80ms
      if (batchSamples < targetSamples) return;

      const merged = new Int16Array(batchSamples);
      let off = 0;
      for (const c of batchChunks) {
        merged.set(c, off);
        off += c.length;
      }
      batchChunks = [];
      batchSamples = 0;

      const cdpNow = typeof window.__tinyasrSendPcm === "function";
      if (cdpNow) {
        try {
          window.__tinyasrSendPcm(
            { room: cfg.room, speaker: speakerId, name: speakerName, lang: cfg.lang, rate },
            arrayBufferToBase64(merged.buffer)
          );
          totalFramesSent++;
          lastError = null;
        } catch (err) {
          lastError = String(err);
        }
      } else {
        ensureDirectWs(rate);
        if (ws && ws.readyState === WebSocket.OPEN) {
          ws.send(merged.buffer);
          totalFramesSent++;
        }
      }
    };

    let stopped = false;
    let captureMode = "none";
    let stopReader = () => {};

    // PRIMARY PATH: MediaStreamTrackProcessor (Chrome 94+ — works on headless Linux with ZERO /dev/snd!)
    if (typeof window.MediaStreamTrackProcessor === "function") {
      try {
        captureMode = "track-processor";
        const processor = new window.MediaStreamTrackProcessor({ track: mediaTrack });
        const reader = processor.readable.getReader();
        stopReader = () => {
          stopped = true;
          try { reader.cancel().catch(() => {}); } catch {}
        };
        (async () => {
          try {
            while (!stopped) {
              const { value: audioData, done } = await reader.read();
              if (done || !audioData) break;
              try {
                const rate = Math.round(audioData.sampleRate || 48000);
                const pcm16 = audioDataToMonoPcm16(audioData);
                emitPcm16(pcm16, rate);
              } finally {
                try { audioData.close(); } catch {}
              }
            }
          } catch (err) {
            if (!stopped) lastError = `TrackProcessor read error: ${err && err.message ? err.message : err}`;
          }
        })();
      } catch (err) {
        captureMode = "none";
        lastError = `TrackProcessor init failed, falling back to WebAudio: ${err}`;
      }
    }

    // FALLBACK PATH: Single shared AudioContext (never exceeds Chrome's 6-context limit)
    if (captureMode === "none") {
      captureMode = "web-audio";
      const audioCtx = getSharedAudioContext();
      const rate = Math.round(audioCtx.sampleRate || 48000);
      const origCreateMSS = window.__TINYASR_ORIG_CREATE_MSS__ || audioCtx.createMediaStreamSource.bind(audioCtx);
      const src = origCreateMSS.call(audioCtx, stream);
      const gainSilent = audioCtx.createGain();
      gainSilent.gain.value = 0.0;
      const proc = audioCtx.createScriptProcessor(4096, 1, 1);

      proc.onaudioprocess = (ev) => {
        if (stopped) return;
        const input = ev.inputBuffer.getChannelData(0);
        const pcm16 = new Int16Array(input.length);
        for (let i = 0; i < input.length; i++) {
          const s = Math.max(-1, Math.min(1, input[i]));
          pcm16[i] = s < 0 ? s * 0x8000 : s * 0x7fff;
        }
        emitPcm16(pcm16, rate);
      };

      src.connect(proc);
      proc.connect(gainSilent);
      gainSilent.connect(audioCtx.destination);
      stopReader = () => {
        stopped = true;
        try { proc.disconnect(); } catch {}
        try { src.disconnect(); } catch {}
        try { gainSilent.disconnect(); } catch {}
      };
    }

    const cleanup = () => {
      if (!activeTracks.has(mediaTrack.id)) return;
      activeTracks.delete(mediaTrack.id);
      stopReader();
      try {
        if (driverAudio) {
          driverAudio.pause();
          const origSet = window.__TINYASR_ORIG_SRCOBJ_SET__;
          if (origSet) origSet.call(driverAudio, null);
        }
      } catch {}
      try {
        if (ws && ws.readyState === WebSocket.OPEN) {
          ws.send(JSON.stringify({ type: "flush" }));
          setTimeout(() => ws.close(), 150);
        }
      } catch {}
    };

    mediaTrack.addEventListener("ended", cleanup);
    activeTracks.set(mediaTrack.id, { speakerId, speakerName, captureMode, mediaTrack, ws, cleanup });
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
      } catch {}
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
      window.__TINYASR_ORIG_SRCOBJ_SET__ = desc.set;
      Object.defineProperty(HTMLMediaElement.prototype, "srcObject", {
        configurable: true,
        enumerable: desc.enumerable,
        get: desc.get,
        set(val) {
          if (val instanceof MediaStream) {
            try { attachStream(val, "Meet Audio", "srcObject"); } catch {}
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
        try { attachStream(stream, "Meet WebAudio", "webAudio"); } catch {}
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

  if (needHotUpgrade) {
    for (const prev of prevTracks) {
      if (prev && prev.mediaTrack) {
        attachRemoteAudioTrack(prev.mediaTrack, prev.speakerName, "rtc");
      }
    }
  }
  const newlyAttached = scanLiveMediaElements();

  window.__TINYASR_HOOK_STATUS__ = () => {
    const cdpNow = typeof window.__tinyasrSendPcm === "function";
    const modes = {};
    for (const v of activeTracks.values()) {
      modes[v.captureMode] = (modes[v.captureMode] || 0) + 1;
    }
    return {
      hooked: true,
      activeTracks: activeTracks.size,
      captureModes: modes,
      wsOpen: cdpNow
        ? activeTracks.size
        : Array.from(activeTracks.values()).filter((x) => x.ws && x.ws.readyState === WebSocket.OPEN).length,
      framesSent: totalFramesSent,
      nonZeroFrames,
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
