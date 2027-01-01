/**
 * High-Performance Google Meet / Zoom / Teams Remote Audio Hook
 * Inspired directly by `dkaraush/tinyasr/web/index.html` + WebCodecs `MediaStreamTrackProcessor`.
 *
 * Optimizations:
 *   1. In-browser 3-tap anti-aliased downsampler to 16 kHz mono (exact `dkaraush/tinyasr` algorithm)
 *      -> 3x less CDP bandwidth (1,280 B / 40ms instead of 7,680 B @ 48kHz), 0 server resampling cost!
 *   2. Adaptive dBFS speech gate (-52 dBFS / int16 peak > 80) -> Google Meet's silent tracks send 0 bytes.
 *   3. `MediaStreamTrackProcessor` primary (zero `/dev/snd` needed) + Chromium Bug #933677 muted `<audio>` driver.
 *   4. Single shared `AudioContext` fallback (never hits Chrome's 6-AudioContext/tab limit).
 */
(() => {
  const HOOK_VER = 5;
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
  let maxPeakSeen = 0;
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
   * Exact `dkaraush/tinyasr/web` 3-tap anti-aliased linear resampler (any input rate -> 16 kHz mono).
   */
  class Resampler16k {
    constructor(inRate) {
      this.r = Math.max(1, inRate || 48000) / 16000;
      this.t = 0;
      this.p = 0;
      this.q = 0;
      this.out = [];
    }
    pushFloat32(c) {
      const n = c.length;
      if (!n) return null;
      const r = this.r;
      const x = new Float32Array(n);
      if (r >= 2) {
        for (let j = 0; j < n; j++) {
          const a = j > 0 ? c[j - 1] : this.p;
          const b = c[j];
          const d = j + 1 < n ? c[j + 1] : c[j];
          x[j] = (a + b + d) / 3;
        }
      } else {
        x.set(c);
      }
      let t = this.t;
      while (t < n - 1) {
        const k = Math.floor(t);
        const f = t - k;
        const a = k < 0 ? this.q : x[k];
        this.out.push(a + (x[k + 1] - a) * f);
        t += r;
      }
      this.t = t - n;
      this.p = c[n - 1];
      this.q = x[n - 1];

      // Emit 80ms chunks @ 16kHz = 1280 samples (2560 bytes PCM16) for ultra-low CDP overhead
      if (this.out.length >= 1280) {
        const pcm16 = new Int16Array(this.out.length);
        for (let i = 0; i < this.out.length; i++) {
          const s = Math.max(-1, Math.min(1, this.out[i]));
          pcm16[i] = s < 0 ? s * 0x8000 : s * 0x7fff;
        }
        this.out = [];
        return pcm16;
      }
      return null;
    }
  }

  /** Chromium Bug #933677 workaround: muted <audio> sink forces WebRTC packet decoding. */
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

  /** Extracts mono Float32Array from a WebCodecs `AudioData` frame. */
  function audioDataToMonoFloat32(ad) {
    const frames = ad.numberOfFrames;
    const ch = Math.max(1, ad.numberOfChannels || 1);
    const fmt = ad.format || "f32-planar";
    if (fmt === "f32-planar") {
      const plane0 = new Float32Array(frames);
      ad.copyTo(plane0, { planeIndex: 0, format: "f32-planar" });
      return plane0;
    }
    if (fmt === "f32") {
      const inter = new Float32Array(frames * ch);
      ad.copyTo(inter, { planeIndex: 0 });
      if (ch === 1) return inter;
      const mono = new Float32Array(frames);
      for (let i = 0; i < frames; i++) {
        let sum = 0;
        for (let c = 0; c < ch; c++) sum += inter[i * ch + c];
        mono[i] = sum / ch;
      }
      return mono;
    }
    if (fmt === "s16-planar" || fmt === "s16") {
      const isPlanar = fmt === "s16-planar";
      const raw = new Int16Array(isPlanar ? frames : frames * ch);
      ad.copyTo(raw, { planeIndex: 0 });
      const mono = new Float32Array(frames);
      if (isPlanar || ch === 1) {
        for (let i = 0; i < frames; i++) mono[i] = raw[i] / 32768;
      } else {
        for (let i = 0; i < frames; i++) {
          let sum = 0;
          for (let c = 0; c < ch; c++) sum += raw[i * ch + c];
          mono[i] = sum / (ch * 32768);
        }
      }
      return mono;
    }
    const plane0 = new Float32Array(frames);
    ad.copyTo(plane0, { planeIndex: 0, format: "f32-planar" });
    return plane0;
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

    let ws = null;
    let resampler = null;
    let trackAwake = false;
    let quietChunksAfterSpeech = 0;

    const ensureDirectWs = () => {
      if (ws || typeof window.__tinyasrSendPcm === "function") return;
      const params = new URLSearchParams({
        room: cfg.room,
        speaker: speakerId,
        name: speakerName,
        lang: cfg.lang,
        rate: "16000",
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

    const handleFloat32 = (monoF32, inRate) => {
      if (!resampler) resampler = new Resampler16k(inRate);
      const pcm16 = resampler.pushFloat32(monoF32);
      if (!pcm16) return;

      let peak = 0;
      for (let i = 0; i < pcm16.length; i += 2) {
        const v = pcm16[i] < 0 ? -pcm16[i] : pcm16[i];
        if (v > peak) peak = v;
      }
      if (peak > maxPeakSeen) maxPeakSeen = peak;

      // -52 dBFS speech gate (peak > 80 / 32767): silent Meet tracks never flood CDP!
      if (peak > 80) {
        trackAwake = true;
        quietChunksAfterSpeech = 0;
        nonZeroFrames++;
      } else {
        if (!trackAwake) return;
        quietChunksAfterSpeech++;
        // Send up to 1.6s (20 chunks * 80ms) of trailing silence so VAD/EOU commits cleanly, then sleep
        if (quietChunksAfterSpeech > 20) return;
      }

      const cdpNow = typeof window.__tinyasrSendPcm === "function";
      if (cdpNow) {
        try {
          window.__tinyasrSendPcm(
            { room: cfg.room, speaker: speakerId, name: speakerName, lang: cfg.lang, rate: 16000 },
            arrayBufferToBase64(pcm16.buffer)
          );
          totalFramesSent++;
          lastError = null;
        } catch (err) {
          lastError = String(err);
        }
      } else {
        ensureDirectWs();
        if (ws && ws.readyState === WebSocket.OPEN) {
          ws.send(pcm16.buffer);
          totalFramesSent++;
        }
      }
    };

    let stopped = false;
    let captureMode = "none";
    let stopReader = () => {};

    if (typeof window.MediaStreamTrackProcessor === "function") {
      try {
        captureMode = "track-processor-16k";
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
                handleFloat32(audioDataToMonoFloat32(audioData), rate);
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
        lastError = `TrackProcessor init failed: ${err}`;
      }
    }

    if (captureMode === "none") {
      captureMode = "web-audio-16k";
      const audioCtx = getSharedAudioContext();
      const rate = Math.round(audioCtx.sampleRate || 48000);
      const origCreateMSS = window.__TINYASR_ORIG_CREATE_MSS__ || audioCtx.createMediaStreamSource.bind(audioCtx);
      const src = origCreateMSS.call(audioCtx, stream);
      const gainSilent = audioCtx.createGain();
      gainSilent.gain.value = 0.0;
      const proc = audioCtx.createScriptProcessor(4096, 1, 1);
      proc.onaudioprocess = (ev) => {
        if (!stopped) handleFloat32(ev.inputBuffer.getChannelData(0), rate);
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

    const BaseCtx = window.AudioContext || window.webkitAudioContext;
    if (BaseCtx && BaseCtx.prototype && typeof BaseCtx.prototype.createMediaStreamSource === "function") {
      const origCreate = BaseCtx.prototype.createMediaStreamSource;
      window.__TINYASR_ORIG_CREATE_MSS__ = origCreate;
      BaseCtx.prototype.createMediaStreamSource = function (stream) {
        try { attachStream(stream, "Meet WebAudio", "webAudio"); } catch {}
        return origCreate.call(this, stream);
      };
    }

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
      version: HOOK_VER,
      activeTracks: activeTracks.size,
      captureModes: modes,
      wsOpen: cdpNow
        ? activeTracks.size
        : Array.from(activeTracks.values()).filter((x) => x.ws && x.ws.readyState === WebSocket.OPEN).length,
      framesSent: totalFramesSent,
      nonZeroFrames,
      maxPeak: maxPeakSeen,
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

  console.info("[TinyASR Hook v5] Ready! Live tracks:", newlyAttached, window.__TINYASR_HOOK_STATUS__());
})();
