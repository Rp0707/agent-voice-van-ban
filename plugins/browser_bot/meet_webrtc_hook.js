/**
 * High-Performance Google Meet / Zoom / Teams Remote Audio Hook (v6)
 *
 * Architectural upgrades for high-accuracy Vietnamese + Bilingual ASR:
 *   1. Active-Voice-Gated SFU Multi-Track Mixer (`mixRemoteTracks: true` default):
 *      Google Meet's SFU dynamically routes speakers across 3-6 reusable audio recv tracks.
 *      Instead of splitting them into 6 fragmented ASR sessions (or summing silent noise floors),
 *      v6 gates out silent tracks (<-58 dBFS) and equal-power mixes active speakers (`1/sqrt(K)`)
 *      into one continuous, context-rich 16 kHz stream (`meet-remote`).
 *   2. Duplicate, UI-Chime & Local-Mic Isolation:
 *      - Hooks `getUserMedia` to tag local microphone track IDs so `AudioContext.createMediaStreamSource`
 *        (used by Meet for avatar speaking rings) never leaks un-attenuated 0 dBFS self-mic into remote ASR.
 *      - Deduplicates by `MediaStreamTrack.id` and `WeakSet` DOM tracking; ignores short UI notification
 *        `<audio>` chimes (`join/chat ding`) that previously caused `maxPeak=32674` spikes.
 *   3. Studio Speech DSP Chain (Float32 before Int16 quantization):
 *      - 70 Hz 1-pole High-Pass DC/Hum blocker + 7-tap Hamming-windowed Sinc Low-Pass (`fc ≈ 7.2 kHz`)
 *        anti-aliased resampler to 16 kHz mono.
 *      - Deadband Voice-Gated AGC (`[-25, -17] dBFS` unity deadband, lifts quiet `-42 dBFS` speech up to
 *        `+15.6 dB`, attenuates hot `0 dBFS` inputs) + C1 Soft-Knee `tanh` Limiter (`knee = 0.82`, 0 hard clips).
 *   4. 320 ms Pre-Roll Ring Buffer (`4 x 80 ms`) + 1.76 s Trailing Hangover:
 *      Preserves soft initial Vietnamese consonants (`h, kh, ph, th, s, nh, ng`) before speech gate trigger,
 *      and lets `tinyasr` Silero VAD + Neural EOU head commit sentences naturally without context loss.
 */
(() => {
  const HOOK_VER = 6;
  const prevHook = window.TinyASRBotHook || null;
  const prevTracks =
    prevHook && prevHook.activeTracks instanceof Map
      ? Array.from(prevHook.activeTracks.values())
      : [];
  const needHotUpgrade = window.__TINYASR_HOOK_VERSION__ !== HOOK_VER && prevHook !== null;
  if (needHotUpgrade && prevHook && typeof prevHook.stopAll === "function") {
    try {
      prevHook.stopAll();
    } catch {}
  }
  window.__TINYASR_HOOK_VERSION__ = HOOK_VER;

  const activeTracks = new Map();
  const localMicTrackIds =
    window.__TINYASR_LOCAL_MIC_IDS__ instanceof Set ? window.__TINYASR_LOCAL_MIC_IDS__ : new Set();
  window.__TINYASR_LOCAL_MIC_IDS__ = localMicTrackIds;
  const capturedDomElements = new WeakSet();

  let trackSeq = 1;
  let totalFramesSent = 0;
  let nonZeroFrames = 0;
  let rawMaxPeakSeen = 0;
  let conditionedMaxPeakSeen = 0;
  let rawClippedSamples = 0;
  let totalSamplesProcessed = 0;
  let lastRmsDbfs = -100.0;
  let speechRmsAccum = 0;
  let speechRmsCount = 0;
  let lastError = null;
  let hookedSources = { rtc: 0, srcObject: 0, webAudio: 0, domScan: 0, localMic: 0 };
  let droppedTracks = { localMic: 0, duplicateId: 0, nonLiveDom: 0, endedOrInvalid: 0 };
  let sharedAudioCtx = null;

  function getConfig() {
    const raw = window.__TINYASR_CONFIG__ || {};
    const wsBase = raw.wsBase || (raw.wsUrl ? raw.wsUrl.replace(/\/ws\/audio.*$/, "") : "ws://127.0.0.1:8787");
    return {
      wsBase,
      room: raw.room || "default",
      // `vi.tzf` (TZF7 Zapformer c6) natively supports full Vietnamese diacritics + inline English code-switching!
      lang: raw.lang || "vi",
      mixRemoteTracks: raw.mixRemoteTracks !== false,
      includeLocalMic: raw.includeLocalMic === true,
      enableAgc: raw.enableAgc !== false,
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

  function linToDbfs(v) {
    return v > 1e-6 ? Number((20 * Math.log10(v)).toFixed(1)) : -100.0;
  }

  /**
   * 70 Hz High-Pass DC/Hum Blocker + 7-Tap Hamming-Windowed Low-Pass (`fc ≈ 7.2 kHz`)
   * Anti-Aliased Resampler (any input rate -> 16 kHz mono Float32 in 640-sample / 40 ms frames).
   */
  class Resampler16kFloat {
    constructor(inRate) {
      this.inRate = Math.max(8000, inRate || 48000);
      this.r = this.inRate / 16000;
      this.t = 0;
      // 1-pole High-Pass Filter @ ~70 Hz: y[n] = a * (y[n-1] + x[n] - x[n-1])
      this.hpAlpha = Math.exp((-2 * Math.PI * 70) / this.inRate);
      this.hpPrevX = 0;
      this.hpPrevY = 0;
      // 6-sample history for 7-tap symmetric FIR filter [-0.016, 0.068, 0.242, 0.412, 0.242, 0.068, -0.016]
      this.h = new Float32Array(6);
      this.prevFiltered = 0;
      this.out = [];
    }

    pushFloat32(c) {
      const n = c.length;
      if (!n) return [];
      const r = this.r;
      const hpA = this.hpAlpha;
      let px = this.hpPrevX;
      let py = this.hpPrevY;

      // Step 1: High-pass filter (removes DC offset & 50/60 Hz rumble)
      const hp = new Float32Array(n);
      for (let i = 0; i < n; i++) {
        const s = Number.isFinite(c[i]) ? c[i] : 0;
        py = hpA * (py + s - px);
        px = s;
        hp[i] = py;
      }
      this.hpPrevX = px;
      this.hpPrevY = py;

      // Step 2: 7-tap anti-aliasing low-pass filter when downsampling >= 2x (e.g. 44.1k / 48k -> 16k)
      let x;
      if (r >= 1.8) {
        x = new Float32Array(n);
        const h = this.h;
        const get = (idx) => (idx < 0 ? h[6 + idx] : hp[idx]);
        for (let i = 0; i < n; i++) {
          const x0 = get(i - 6);
          const x1 = get(i - 5);
          const x2 = get(i - 4);
          const x3 = get(i - 3);
          const x4 = get(i - 2);
          const x5 = get(i - 1);
          const x6 = hp[i];
          x[i] = -0.016 * (x0 + x6) + 0.068 * (x1 + x5) + 0.242 * (x2 + x4) + 0.412 * x3;
        }
        if (n >= 6) {
          for (let k = 0; k < 6; k++) h[k] = hp[n - 6 + k];
        } else {
          h.copyWithin(0, n);
          for (let k = 0; k < n; k++) h[6 - n + k] = hp[k];
        }
      } else {
        x = hp;
      }

      // Step 3: Fractional linear interpolation onto 16 kHz grid
      let t = this.t;
      while (t < n - 1) {
        const k = Math.floor(t);
        const f = t - k;
        const a = k < 0 ? this.prevFiltered : x[k];
        this.out.push(a + (x[k + 1] - a) * f);
        t += r;
      }
      this.t = t - n;
      this.prevFiltered = x[n - 1];

      // Emit exact 40 ms frames (640 samples @ 16 kHz) matching tinyasr's internal FR=640
      const frames = [];
      while (this.out.length >= 640) {
        frames.push(Float32Array.from(this.out.slice(0, 640)));
        this.out.splice(0, 640);
      }
      return frames;
    }
  }

  /**
   * Deadband Voice-Gated AGC + Soft-Knee Limiter + 320 ms Pre-Roll Speech Gate.
   * Converts conditioned 16 kHz Float32 frames into 80 ms (1280-sample) Int16 PCM packets.
   */
  class SpeechChannelPipeline {
    constructor(speakerId, speakerName, enableAgc = true) {
      this.speakerId = speakerId;
      this.speakerName = speakerName;
      this.enableAgc = enableAgc;
      this.gain = 1.0;
      this.halfFrame = null; // buffers one 40 ms frame to emit 80 ms (1280-sample) packets
      this.preRoll = []; // up to 4 x 80 ms chunks = 320 ms pre-speech ring buffer
      this.awake = false;
      this.quietChunksAfterSpeech = 0;
      this.ws = null;
    }

    _conditionAndQuantize(samples1280) {
      const n = samples1280.length;
      let rawSumSq = 0;
      let rawPeak = 0;
      for (let i = 0; i < n; i++) {
        const v = samples1280[i];
        const av = v < 0 ? -v : v;
        rawSumSq += v * v;
        if (av > rawPeak) rawPeak = av;
        if (av >= 0.999) rawClippedSamples++;
      }
      totalSamplesProcessed += n;
      const rawPeakI16 = Math.min(32767, Math.round(rawPeak * 32767));
      if (rawPeakI16 > rawMaxPeakSeen) rawMaxPeakSeen = rawPeakI16;

      const rawRms = Math.sqrt(rawSumSq / n);
      if (this.enableAgc) {
        // Voice-gated deadband AGC:
        // - Silence / background floor (rawRms < 0.0022 ~ -53 dBFS): gently relax gain toward 1.0 (never amplify hiss!)
        // - Quiet speech (0.0022 <= rawRms < 0.056 ~ -25 dBFS): smoothly boost toward target 0.085 (-21.4 dBFS), max +15.6 dB (6.0x)
        // - Healthy speech deadband (0.056 .. 0.16 ~ -25..-16 dBFS): hold gain steady
        // - Hot speech (rawRms > 0.16 or rawPeak * gain > 0.88): fast attack attenuation down to 0.35x (-9.1 dB)
        if (rawRms < 0.0022) {
          this.gain += (1.0 - this.gain) * 0.03;
        } else {
          let desired = this.gain;
          if (rawRms < 0.056) {
            desired = Math.min(6.0, 0.085 / Math.max(rawRms, 0.0022));
          } else if (rawRms > 0.16) {
            desired = Math.max(0.35, 0.12 / rawRms);
          }
          if (rawPeak * desired > 0.88) {
            desired = Math.max(0.35, 0.85 / Math.max(rawPeak, 1e-4));
          }
          const alpha = desired < this.gain ? 0.40 : 0.10; // fast attack on spikes, smooth lift on quiet voices
          this.gain += (desired - this.gain) * alpha;
        }
      } else {
        this.gain = 1.0;
      }

      const g = this.gain;
      const pcm16 = new Int16Array(n);
      let condSumSq = 0;
      let condPeak = 0;
      const KNEE = 0.82;
      const HEADROOM = 0.175;

      for (let i = 0; i < n; i++) {
        let y = samples1280[i] * g;
        const ay = y < 0 ? -y : y;
        // C1-continuous soft-knee tanh limiter above 0.82 (-1.7 dBFS) -> strictly < 0.995 (zero hard digital clipping)
        if (ay > KNEE) {
          const soft = KNEE + HEADROOM * Math.tanh((ay - KNEE) / HEADROOM);
          y = y < 0 ? -soft : soft;
        }
        condSumSq += y * y;
        const outAbs = y < 0 ? -y : y;
        if (outAbs > condPeak) condPeak = outAbs;
        pcm16[i] = y < 0 ? Math.round(y * 0x8000) : Math.round(y * 0x7fff);
      }

      const condRms = Math.sqrt(condSumSq / n);
      const condPeakI16 = Math.min(32767, Math.round(condPeak * 32767));
      if (condPeakI16 > conditionedMaxPeakSeen) conditionedMaxPeakSeen = condPeakI16;
      lastRmsDbfs = linToDbfs(condRms);

      return { pcm16, condRms, condPeakI16, rawRms };
    }

    pushFrame640(frame640) {
      if (!this.halfFrame) {
        this.halfFrame = frame640;
        return;
      }
      const chunk1280 = new Float32Array(1280);
      chunk1280.set(this.halfFrame, 0);
      chunk1280.set(frame640, 640);
      this.halfFrame = null;

      const { pcm16, condRms, condPeakI16, rawRms } = this._conditionAndQuantize(chunk1280);
      // Wake gate when conditioned speech exceeds -49.5 dBFS RMS or peak > 130 (and raw signal wasn't dead zero)
      const hasVoice = rawRms >= 0.0014 && (condRms >= 0.0033 || condPeakI16 > 130);

      if (hasVoice) {
        speechRmsAccum += condRms;
        speechRmsCount++;
        nonZeroFrames++;
        if (!this.awake) {
          this.awake = true;
          // Flush 320 ms pre-roll ring buffer FIRST so initial Vietnamese consonants are 100% intact!
          while (this.preRoll.length > 0) {
            this._sendPcm16(this.preRoll.shift());
          }
        }
        this.quietChunksAfterSpeech = 0;
        this._sendPcm16(pcm16);
      } else if (this.awake) {
        this.quietChunksAfterSpeech++;
        this._sendPcm16(pcm16);
        // Send 22 chunks (1.76 s) of natural trailing silence so Silero VAD + EOU head commit cleanly, then sleep
        if (this.quietChunksAfterSpeech >= 22) {
          this.awake = false;
          this.quietChunksAfterSpeech = 0;
          this.preRoll.length = 0;
        }
      } else {
        this.preRoll.push(pcm16);
        if (this.preRoll.length > 4) this.preRoll.shift(); // keep latest 320 ms (4 x 80 ms)
      }
    }

    _ensureDirectWs(cfg) {
      if (this.ws || typeof window.__tinyasrSendPcm === "function") return;
      const params = new URLSearchParams({
        room: cfg.room,
        speaker: this.speakerId,
        name: this.speakerName,
        lang: cfg.lang,
        rate: "16000",
        channels: "1",
        format: "s16le",
      });
      try {
        this.ws = new WebSocket(`${cfg.wsBase}/ws/audio?${params.toString()}`);
        this.ws.binaryType = "arraybuffer";
        this.ws.onerror = () => {
          lastError = `WebSocket blocked by CSP on ${location.origin}. Run scripts/vnbot-cdp-bridge.mjs.`;
        };
      } catch (err) {
        lastError = String(err);
      }
    }

    _sendPcm16(pcm16) {
      const cfg = getConfig();
      const cdpNow = typeof window.__tinyasrSendPcm === "function";
      if (cdpNow) {
        try {
          window.__tinyasrSendPcm(
            {
              room: cfg.room,
              speaker: this.speakerId,
              name: this.speakerName,
              lang: cfg.lang,
              rate: 16000,
            },
            arrayBufferToBase64(pcm16.buffer)
          );
          totalFramesSent++;
          lastError = null;
        } catch (err) {
          lastError = String(err);
        }
      } else {
        this._ensureDirectWs(cfg);
        if (this.ws && this.ws.readyState === WebSocket.OPEN) {
          this.ws.send(pcm16.buffer);
          totalFramesSent++;
        }
      }
    }

    close() {
      try {
        if (this.ws && this.ws.readyState === WebSocket.OPEN) {
          this.ws.send(JSON.stringify({ type: "flush" }));
          const w = this.ws;
          setTimeout(() => w.close(), 150);
        }
      } catch {}
      this.ws = null;
    }
  }

  /**
   * Active-Voice-Gated SFU Multi-Track Mixer (`meet-remote`).
   * Drains 40 ms (640-sample) frames from all live remote WebRTC tracks, gates out silent SFU channels,
   * and mixes active speakers with `1 / sqrt(activeCount)` equal-power scaling.
   */
  class RemoteSfuMixer {
    constructor() {
      this.queues = new Map(); // trackId -> { frames: Float32Array[], lastActiveMs: number, lastRms: number }
      this.pipeline = new SpeechChannelPipeline("meet-remote", "Cuộc họp (Remote)", getConfig().enableAgc);
      this.soundingTracks = 0;
      this.timer = setInterval(() => this._tick(), 20);
    }

    pushTrackFrame(trackId, frame640) {
      let q = this.queues.get(trackId);
      if (!q) {
        q = { frames: [], lastActiveMs: 0, lastRms: 0 };
        this.queues.set(trackId, q);
      }
      if (q.frames.length < 12) {
        q.frames.push(frame640);
      } else {
        // Drop oldest if tab timer was throttled so latency never drifts
        q.frames.shift();
        q.frames.push(frame640);
      }
      this._drainAvailable(false);
    }

    removeTrack(trackId) {
      this.queues.delete(trackId);
    }

    _tick() {
      this._drainAvailable(true);
    }

    _drainAvailable(allowPartialTracks) {
      if (this.queues.size === 0) return;
      this.pipeline.enableAgc = getConfig().enableAgc;

      while (true) {
        let readyCount = 0;
        let maxQueueLen = 0;
        for (const q of this.queues.values()) {
          if (q.frames.length > 0) readyCount++;
          if (q.frames.length > maxQueueLen) maxQueueLen = q.frames.length;
        }
        if (readyCount === 0) break;
        // Wait briefly for sibling WebRTC tracks to deliver their concurrent 40 ms frame unless queue >= 2 or timer tick
        if (!allowPartialTracks && readyCount < this.queues.size && maxQueueLen < 2) {
          break;
        }

        const mixed = new Float32Array(640);
        let activeVoices = 0;
        const activeFrames = [];
        const now = Date.now();

        for (const q of this.queues.values()) {
          if (q.frames.length === 0) continue;
          const fr = q.frames.shift();
          let sumSq = 0;
          for (let i = 0; i < 640; i++) sumSq += fr[i] * fr[i];
          const rms = Math.sqrt(sumSq / 640);
          q.lastRms = rms;
          // Active voice threshold: ~ -58 dBFS (silent SFU channels contribute 0 noise floor!)
          if (rms >= 0.00125) {
            q.lastActiveMs = now;
            activeFrames.push(fr);
            activeVoices++;
          }
        }

        this.soundingTracks = activeVoices;
        if (activeVoices === 1) {
          mixed.set(activeFrames[0]);
        } else if (activeVoices > 1) {
          // Equal-power summing prevents clipping when 2+ participants overlap
          const scale = 1.0 / Math.sqrt(activeVoices);
          for (let k = 0; k < activeVoices; k++) {
            const fr = activeFrames[k];
            for (let i = 0; i < 640; i++) mixed[i] += fr[i] * scale;
          }
        }

        this.pipeline.pushFrame640(mixed);
        if (allowPartialTracks) break;
      }
    }

    stop() {
      if (this.timer) clearInterval(this.timer);
      this.timer = null;
      this.queues.clear();
      this.pipeline.close();
    }
  }

  const remoteMixer = new RemoteSfuMixer();
  const localMicPipeline = new SpeechChannelPipeline("local-mic", "Tôi (Mic)", getConfig().enableAgc);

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
      if (ch === 1) {
        const plane0 = new Float32Array(frames);
        ad.copyTo(plane0, { planeIndex: 0, format: "f32-planar" });
        return plane0;
      }
      const mono = new Float32Array(frames);
      const tmp = new Float32Array(frames);
      const inv = 1 / ch;
      for (let c = 0; c < ch; c++) {
        ad.copyTo(tmp, { planeIndex: c, format: "f32-planar" });
        for (let i = 0; i < frames; i++) mono[i] += tmp[i] * inv;
      }
      return mono;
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
      if (isPlanar && ch > 1) {
        const mono = new Float32Array(frames);
        const tmp = new Int16Array(frames);
        const scale = 1 / (ch * 32768);
        for (let c = 0; c < ch; c++) {
          ad.copyTo(tmp, { planeIndex: c });
          for (let i = 0; i < frames; i++) mono[i] += tmp[i] * scale;
        }
        return mono;
      }
      const raw = new Int16Array(isPlanar ? frames : frames * ch);
      ad.copyTo(raw, { planeIndex: 0 });
      const mono = new Float32Array(frames);
      if (ch === 1) {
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

  function isLikelyLocalMicTrack(mediaTrack) {
    if (localMicTrackIds.has(mediaTrack.id)) return true;
    const lbl = String(mediaTrack.label || "").toLowerCase();
    // Remote WebRTC tracks in Chromium have generic/empty labels ("", "remote audio", stream UUID),
    // whereas hardware getUserMedia tracks expose physical device names ("microphone", "realtek", "airpods", "default - ...").
    if (
      lbl.includes("microphone") ||
      lbl.includes("headset") ||
      lbl.includes("realtek") ||
      lbl.includes("airpods") ||
      lbl.startsWith("default -") ||
      lbl.startsWith("communications -")
    ) {
      localMicTrackIds.add(mediaTrack.id);
      return true;
    }
    return false;
  }

  function attachRemoteAudioTrack(mediaTrack, labelHint, sourceTag) {
    if (!mediaTrack || mediaTrack.kind !== "audio" || mediaTrack.readyState === "ended") {
      droppedTracks.endedOrInvalid++;
      return false;
    }
    if (activeTracks.has(mediaTrack.id)) {
      droppedTracks.duplicateId++;
      return false;
    }

    const cfg = getConfig();
    const isLocalMic = sourceTag !== "rtc" && isLikelyLocalMicTrack(mediaTrack);
    if (isLocalMic && !cfg.includeLocalMic) {
      droppedTracks.localMic++;
      return false;
    }

    // If we already captured canonical WebRTC (`rtc`) or `srcObject` tracks, don't double-capture
    // synthetic downstream WebAudio / DOM clones unless no WebRTC tracks exist (e.g. Zoom Web SDK custom player).
    if ((sourceTag === "domCapture" || sourceTag === "webAudio") && hookedSources.rtc > 0 && !isLocalMic) {
      // Allow `webAudio` only if its track.id wasn't already seen; `activeTracks.has` above checked ID,
      // and for `domCapture` (`el.captureStream()`) it always fabricates a new ID, so block `domCapture` when `rtc > 0`!
      if (sourceTag === "domCapture") {
        droppedTracks.nonLiveDom++;
        return false;
      }
    }

    if (isLocalMic) {
      hookedSources.localMic++;
    } else if (sourceTag && hookedSources[sourceTag] !== undefined) {
      hookedSources[sourceTag]++;
    }

    const idx = trackSeq++;
    const speakerId = isLocalMic ? "local-mic" : `webrtc-track-${idx}`;
    const speakerName = isLocalMic
      ? "Tôi (Mic)"
      : labelHint || mediaTrack.label || `Participant ${idx}`;
    const stream = new MediaStream([mediaTrack]);
    const driverAudio = isLocalMic ? null : createMutedDriver(stream);
    const dedicatedPipeline =
      !isLocalMic && !cfg.mixRemoteTracks
        ? new SpeechChannelPipeline(speakerId, speakerName, cfg.enableAgc)
        : null;

    let resampler = null;

    const handleFloat32 = (monoF32, inRate) => {
      if (!resampler || resampler.inRate !== inRate) {
        resampler = new Resampler16kFloat(inRate);
      }
      const frames640 = resampler.pushFloat32(monoF32);
      for (let i = 0; i < frames640.length; i++) {
        if (isLocalMic) {
          localMicPipeline.pushFrame640(frames640[i]);
        } else if (dedicatedPipeline) {
          dedicatedPipeline.pushFrame640(frames640[i]);
        } else {
          remoteMixer.pushTrackFrame(mediaTrack.id, frames640[i]);
        }
      }
    };

    let stopped = false;
    let captureMode = "none";
    let stopReader = () => {};

    if (typeof window.MediaStreamTrackProcessor === "function") {
      try {
        captureMode = "track-processor-16k-v6";
        const processor = new window.MediaStreamTrackProcessor({ track: mediaTrack });
        const reader = processor.readable.getReader();
        stopReader = () => {
          stopped = true;
          try {
            reader.cancel().catch(() => {});
          } catch {}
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
                try {
                  audioData.close();
                } catch {}
              }
            }
          } catch (err) {
            if (!stopped) {
              lastError = `TrackProcessor read error: ${err && err.message ? err.message : err}`;
            }
          }
        })();
      } catch (err) {
        captureMode = "none";
        lastError = `TrackProcessor init failed: ${err}`;
      }
    }

    if (captureMode === "none") {
      captureMode = "web-audio-16k-v6";
      const audioCtx = getSharedAudioContext();
      const rate = Math.round(audioCtx.sampleRate || 48000);
      const origCreateMSS =
        window.__TINYASR_ORIG_CREATE_MSS__ || audioCtx.createMediaStreamSource.bind(audioCtx);
      const src = origCreateMSS.call(audioCtx, stream);
      const gainSilent = audioCtx.createGain();
      gainSilent.gain.value = 0.0;
      const proc = audioCtx.createScriptProcessor(2048, 1, 1);
      proc.onaudioprocess = (ev) => {
        if (!stopped) handleFloat32(ev.inputBuffer.getChannelData(0), rate);
      };
      src.connect(proc);
      proc.connect(gainSilent);
      gainSilent.connect(audioCtx.destination);
      stopReader = () => {
        stopped = true;
        try {
          proc.disconnect();
        } catch {}
        try {
          src.disconnect();
        } catch {}
        try {
          gainSilent.disconnect();
        } catch {}
      };
    }

    const cleanup = () => {
      if (!activeTracks.has(mediaTrack.id)) return;
      activeTracks.delete(mediaTrack.id);
      remoteMixer.removeTrack(mediaTrack.id);
      stopReader();
      if (dedicatedPipeline) dedicatedPipeline.close();
      try {
        if (driverAudio) {
          driverAudio.pause();
          const origSet = window.__TINYASR_ORIG_SRCOBJ_SET__;
          if (origSet) origSet.call(driverAudio, null);
        }
      } catch {}
    };

    mediaTrack.addEventListener("ended", cleanup);
    activeTracks.set(mediaTrack.id, {
      speakerId,
      speakerName,
      sourceTag: sourceTag || "unknown",
      isLocalMic,
      captureMode,
      mediaTrack,
      cleanup,
    });
    return true;
  }

  function attachStream(stream, labelPrefix, sourceTag) {
    if (!stream || typeof stream.getAudioTracks !== "function") return 0;
    let count = 0;
    for (const t of stream.getAudioTracks()) {
      if (
        attachRemoteAudioTrack(
          t,
          `${labelPrefix} (${(stream.id || "live").slice(0, 6)})`,
          sourceTag
        )
      ) {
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
        if (el.srcObject instanceof MediaStream) {
          attached += attachStream(el.srcObject, "Meet DOM", "domScan");
          continue;
        }
        // Only fall back to `captureStream()` when ZERO WebRTC/srcObject tracks exist, element was not already
        // captured, is actively playing a live infinite stream (NOT a short UI notification chime!), and is unmuted.
        if (
          activeTracks.size === 0 &&
          !capturedDomElements.has(el) &&
          !el.paused &&
          !el.muted &&
          (!Number.isFinite(el.duration) || el.duration > 300)
        ) {
          const capFn = el.captureStream || el.mozCaptureStream;
          if (typeof capFn === "function") {
            capturedDomElements.add(el);
            const stream = capFn.call(el);
            if (stream) attached += attachStream(stream, "Live Media", "domCapture");
          }
        }
      } catch {}
    }
    return attached;
  }

  if (!window.__TINYASR_WEBRTC_HOOKED__) {
    window.__TINYASR_WEBRTC_HOOKED__ = true;

    // Tag local microphone tracks acquired via getUserMedia so WebAudio hooks never confuse self-mic with remote peers
    if (navigator.mediaDevices && typeof navigator.mediaDevices.getUserMedia === "function") {
      const origGum = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
      navigator.mediaDevices.getUserMedia = async function (...args) {
        const stream = await origGum(...args);
        if (stream && typeof stream.getAudioTracks === "function") {
          for (const t of stream.getAudioTracks()) {
            localMicTrackIds.add(t.id);
          }
        }
        return stream;
      };
    }

    const OrigPC = window.RTCPeerConnection || window.webkitRTCPeerConnection;
    if (OrigPC) {
      function HookedRTCPeerConnection(...args) {
        const pc = new OrigPC(...args);
        pc.addEventListener("track", (event) => {
          if (event.track && event.track.kind === "audio") {
            const sid = (event.streams && event.streams[0] && event.streams[0].id) || "";
            attachRemoteAudioTrack(
              event.track,
              sid ? `Remote (${sid.slice(0, 6)})` : "",
              "rtc"
            );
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
            try {
              attachStream(val, "Meet Audio", "srcObject");
            } catch {}
          }
          return desc.set.call(this, val);
        },
      });
    }

    const BaseCtx = window.AudioContext || window.webkitAudioContext;
    if (
      BaseCtx &&
      BaseCtx.prototype &&
      typeof BaseCtx.prototype.createMediaStreamSource === "function"
    ) {
      const origCreate = BaseCtx.prototype.createMediaStreamSource;
      window.__TINYASR_ORIG_CREATE_MSS__ = origCreate;
      BaseCtx.prototype.createMediaStreamSource = function (stream) {
        try {
          attachStream(stream, "Meet WebAudio", "webAudio");
        } catch {}
        return origCreate.call(this, stream);
      };
    }

    if (typeof MutationObserver === "function" && document.documentElement) {
      let scanScheduled = false;
      const obs = new MutationObserver(() => {
        if (scanScheduled) return;
        scanScheduled = true;
        setTimeout(() => {
          scanScheduled = false;
          scanLiveMediaElements();
        }, 400);
      });
      obs.observe(document.documentElement, { childList: true, subtree: true });
    }
    setInterval(scanLiveMediaElements, 2500);
  }

  if (needHotUpgrade) {
    for (const prev of prevTracks) {
      if (prev && prev.mediaTrack) {
        attachRemoteAudioTrack(prev.mediaTrack, prev.speakerName, prev.sourceTag || "rtc");
      }
    }
  }
  const newlyAttached = scanLiveMediaElements();

  window.__TINYASR_HOOK_STATUS__ = () => {
    const cdpNow = typeof window.__tinyasrSendPcm === "function";
    const cfg = getConfig();
    const modes = {};
    for (const v of activeTracks.values()) {
      modes[v.captureMode] = (modes[v.captureMode] || 0) + 1;
    }
    const avgSpeechDbfs =
      speechRmsCount > 0 ? linToDbfs(speechRmsAccum / speechRmsCount) : -100.0;
    const rawClipRatio =
      totalSamplesProcessed > 0
        ? Number(((rawClippedSamples * 100) / totalSamplesProcessed).toFixed(4))
        : 0;
    const agcGainDb = Number((20 * Math.log10(remoteMixer.pipeline.gain || 1)).toFixed(1));

    return {
      hooked: true,
      version: HOOK_VER,
      activeTracks: activeTracks.size,
      soundingTracks: remoteMixer.soundingTracks,
      mixMode: cfg.mixRemoteTracks ? "sfu-active-gated-mix" : "per-track",
      captureModes: modes,
      wsOpen: cdpNow ? (activeTracks.size > 0 ? 1 : 0) : remoteMixer.pipeline.ws ? 1 : 0,
      framesSent: totalFramesSent,
      nonZeroFrames,
      maxPeak: conditionedMaxPeakSeen,
      rawMaxPeak: rawMaxPeakSeen,
      rawClippedSamples,
      rawClipPct: rawClipRatio,
      lastRmsDbfs,
      avgSpeechRmsDbfs: avgSpeechDbfs,
      agcGainDb,
      transport: cdpNow ? "cdp-bridge" : "websocket",
      hookedSources,
      droppedTracks,
      lastError: cdpNow ? null : lastError,
      config: cfg,
    };
  };

  window.TinyASRBotHook = {
    attachRemoteAudioTrack,
    attachStream,
    scanLiveMediaElements,
    activeTracks,
    status: window.__TINYASR_HOOK_STATUS__,
    stopAll() {
      for (const entry of Array.from(activeTracks.values())) entry.cleanup();
      remoteMixer.stop();
      localMicPipeline.close();
    },
  };

  console.info(
    "[TinyASR Hook v6] Ready! Live tracks:",
    newlyAttached,
    window.__TINYASR_HOOK_STATUS__()
  );
})();
