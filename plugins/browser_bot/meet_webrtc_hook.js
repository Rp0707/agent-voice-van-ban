/**
 * Browser WebRTC + Live DOM Audio Hook for Meeting Agent Bots (Playwright / Puppeteer / DevTools).
 *
 * Works BOTH:
 *   1. Before joining (via `page.addInitScript`) — intercepts new `RTCPeerConnection` remote audio tracks.
 *   2. AFTER already joining a room (via `page.evaluate` / DevTools Console) — immediately scans all live
 *      `<audio>` and `<video>` elements (`srcObject` / `captureStream`) so you do NOT need to leave/rejoin!
 *
 * Zero OS sound card (`/dev/snd`), PulseAudio, or PipeWire required.
 *
 * Optional config via `window.__TINYASR_CONFIG__`:
 *   window.__TINYASR_CONFIG__ = {
 *     wsBase: "ws://127.0.0.1:8787",
 *     room: "default",
 *     lang: "auto-turn"
 *   };
 */
(() => {
  const activeTracks = (window.TinyASRBotHook && window.TinyASRBotHook.activeTracks) || new Map();
  let trackSeq = 1;
  let totalFramesSent = 0;

  function getConfig() {
    const raw = window.__TINYASR_CONFIG__ || {};
    const wsBase = raw.wsBase || (raw.wsUrl ? raw.wsUrl.replace(/\/ws\/audio.*$/, "") : "ws://127.0.0.1:8787");
    return {
      wsBase,
      room: raw.room || "default",
      lang: raw.lang || "auto-turn",
    };
  }

  function attachRemoteAudioTrack(mediaTrack, labelHint) {
    if (!mediaTrack || mediaTrack.kind !== "audio" || mediaTrack.readyState === "ended") {
      return false;
    }
    if (activeTracks.has(mediaTrack.id)) {
      return false;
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
    const params = new URLSearchParams({
      room: cfg.room,
      speaker: speakerId,
      name: speakerName,
      lang: cfg.lang,
      rate: String(rate),
      channels: "1",
      format: "s16le",
    });

    const ws = new WebSocket(`${cfg.wsBase}/ws/audio?${params.toString()}`);
    ws.binaryType = "arraybuffer";

    const stream = new MediaStream([mediaTrack]);
    const src = audioCtx.createMediaStreamSource(stream);
    const gainSilent = audioCtx.createGain();
    gainSilent.gain.value = 0.0; // prevent echo double-playback
    const proc = audioCtx.createScriptProcessor(4096, 1, 1);

    proc.onaudioprocess = (ev) => {
      if (ws.readyState !== WebSocket.OPEN) return;
      const input = ev.inputBuffer.getChannelData(0);
      let energy = 0;
      for (let i = 0; i < input.length; i += 8) energy += Math.abs(input[i]);
      if (energy === 0 && !ws._sentNonZero) return;
      ws._sentNonZero = true;

      const pcm16 = new Int16Array(input.length);
      for (let i = 0; i < input.length; i++) {
        const s = Math.max(-1, Math.min(1, input[i]));
        pcm16[i] = s < 0 ? s * 0x8000 : s * 0x7fff;
      }
      ws.send(pcm16.buffer);
      totalFramesSent++;
    };

    src.connect(proc);
    proc.connect(gainSilent);
    gainSilent.connect(audioCtx.destination);

    const cleanup = () => {
      if (!activeTracks.has(mediaTrack.id)) return;
      activeTracks.delete(mediaTrack.id);
      try {
        if (ws.readyState === WebSocket.OPEN) {
          ws.send(JSON.stringify({ type: "flush" }));
          setTimeout(() => ws.close(), 150);
        }
      } catch (_) {}
      try { proc.disconnect(); } catch (_) {}
      try { src.disconnect(); } catch (_) {}
      try { audioCtx.close(); } catch (_) {}
    };

    mediaTrack.addEventListener("ended", cleanup);
    activeTracks.set(mediaTrack.id, { speakerId, speakerName, ws, audioCtx, cleanup });
    return true;
  }

  /**
   * Scans all live `<audio>` and `<video>` DOM elements (works even when injected AFTER joining Meet!).
   */
  function scanLiveMediaElements() {
    let attached = 0;
    const els = document.querySelectorAll("audio, video");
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
        if (!stream) continue;
        for (const t of stream.getAudioTracks()) {
          if (attachRemoteAudioTrack(t, `Meet (${(stream.id || "live").slice(0, 6)})`)) {
            attached++;
          }
        }
      } catch (_) {}
    }
    return attached;
  }

  if (!window.__TINYASR_WEBRTC_HOOKED__) {
    window.__TINYASR_WEBRTC_HOOKED__ = true;

    // 1. Hook RTCPeerConnection for any new incoming remote audio tracks
    const OrigPeerConnection = window.RTCPeerConnection || window.webkitRTCPeerConnection;
    if (OrigPeerConnection) {
      function HookedRTCPeerConnection(...args) {
        const pc = new OrigPeerConnection(...args);
        pc.addEventListener("track", (event) => {
          if (event.track && event.track.kind === "audio") {
            const streamId = (event.streams && event.streams[0] && event.streams[0].id) || "";
            attachRemoteAudioTrack(event.track, streamId ? `Remote (${streamId.slice(0, 6)})` : "");
          }
        });
        return pc;
      }
      HookedRTCPeerConnection.prototype = OrigPeerConnection.prototype;
      Object.setPrototypeOf(HookedRTCPeerConnection, OrigPeerConnection);
      window.RTCPeerConnection = HookedRTCPeerConnection;
    }

    // 2. Watch DOM for newly added <audio>/<video> elements & periodically rescan
    if (typeof MutationObserver === "function" && document.documentElement) {
      const obs = new MutationObserver(() => scanLiveMediaElements());
      obs.observe(document.documentElement, { childList: true, subtree: true });
    }
    setInterval(scanLiveMediaElements, 2000);
  }

  // Immediately scan existing <audio>/<video> elements right now (no leave/rejoin needed!)
  const newlyAttached = scanLiveMediaElements();

  window.__TINYASR_HOOK_STATUS__ = () => ({
    hooked: true,
    activeTracks: activeTracks.size,
    wsOpen: Array.from(activeTracks.values()).filter((x) => x.ws.readyState === WebSocket.OPEN).length,
    framesSent: totalFramesSent,
    config: getConfig(),
  });

  window.TinyASRBotHook = {
    attachRemoteAudioTrack,
    scanLiveMediaElements,
    activeTracks,
    status: window.__TINYASR_HOOK_STATUS__,
    stopAll() {
      for (const entry of activeTracks.values()) entry.cleanup();
    },
  };

  console.info("[TinyASR Hook] Ready! Live tracks attached:", newlyAttached, window.__TINYASR_HOOK_STATUS__());
})();
