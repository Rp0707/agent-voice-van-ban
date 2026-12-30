/**
 * Browser WebRTC Audio Hook for Headless/Headed Meeting Agent Bots (Playwright / Puppeteer).
 *
 * Inject via `page.addInitScript({ path: "plugins/browser_bot/meet_webrtc_hook.js" })` BEFORE
 * your bot navigates to Google Meet, Zoom Web Client, Microsoft Teams Web, or Jitsi.
 *
 * Configure via `window.__TINYASR_CONFIG__` prior to or after load:
 *   window.__TINYASR_CONFIG__ = {
 *     wsBase: "ws://127.0.0.1:8787",
 *     room: "google-meet-sync",
 *     lang: "auto-turn"
 *   };
 *
 * Automatically intercepts every incoming remote WebRTC audio MediaStreamTrack and streams
 * 16-bit PCM frames directly to `tinyasr-meeting`!
 */
(() => {
  if (window.__TINYASR_WEBRTC_HOOKED__) return;
  window.__TINYASR_WEBRTC_HOOKED__ = true;

  const activeTracks = new Map();
  let trackSeq = 1;

  function getConfig() {
    return Object.assign(
      {
        wsBase: "ws://127.0.0.1:8787",
        room: "default",
        lang: "auto-turn",
      },
      window.__TINYASR_CONFIG__ || {}
    );
  }

  function attachRemoteAudioTrack(mediaTrack, labelHint) {
    if (!mediaTrack || mediaTrack.kind !== "audio" || activeTracks.has(mediaTrack.id)) {
      return;
    }
    const cfg = getConfig();
    const idx = trackSeq++;
    const speakerId = `webrtc-track-${idx}`;
    const speakerName = labelHint || mediaTrack.label || `Participant ${idx}`;

    const audioCtx = new (window.AudioContext || window.webkitAudioContext)();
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
      // Skip completely silent digital zero buffers to save bandwidth before speech starts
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
    activeTracks.set(mediaTrack.id, { speakerId, speakerName, ws, cleanup });
  }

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

  window.TinyASRBotHook = {
    attachRemoteAudioTrack,
    activeTracks,
    stopAll() {
      for (const entry of activeTracks.values()) entry.cleanup();
    },
  };
})();
