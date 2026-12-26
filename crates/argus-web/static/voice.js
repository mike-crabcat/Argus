// Push-to-talk voice for the Argus viewer (called from the wasm app as
// window.argusVoice). The browser talks to the speech model over WebRTC;
// Argus starts the call (it holds the API key) and runs every tool the model
// asks for, as the device that's talking.
//
// The wasm app reads argusVoice.state, .lines and .error each frame.
(function () {
  const QUIET_MS = 30000; // hang up after this long with nobody talking
  const MAX_LINES = 6;
  const WARM_MS = 60000; // a warmed-up call nobody used hangs up after this
  // A waiting call is swapped for a fresh one this often, so what the model
  // was told at the start (the time, the lists) is never stale. Calls also
  // can't last much over an hour.
  const FRESH_MS = 10 * 60000;
  const RETRY_MS = 60000; // after a failed warm-up, wait this long
  const MUTE_MAX_MS = 20000; // the mic comes back on if Argus goes quiet this long
  // GPT-Live doesn't say when it has finished speaking: Argus listens to
  // its own output, and counts it done after this long below SPEAK_LEVEL.
  const LIVE_QUIET_MS = 700;
  const SPEAK_LEVEL = 0.01; // RMS of the call's sound, 0..1
  const LIVE_MAX_MS = 10 * 60000; // a GPT-Live call never runs longer

  const v = {
    // "idle", "warming" / "warm" (connecting / connected in the background,
    // not talking yet), "connecting", "listening", "thinking", "speaking"
    // or "error".
    state: "idle",
    // Recent captions, oldest first: { who: "you" | "argus", text }.
    lines: [],
    error: "",
    _pc: null,
    _dc: null,
    _mic: null,
    _audio: null,
    _token: "",
    _last: 0,
    _timer: null,
    _partial: null,
    // While Argus talks the mic is off (half duplex), so its own voice from
    // the speaker can't reach the model and cut it off. Phones' echo
    // cancellation often lets it through. A tap on the card interrupts.
    _muted: false,
    _mutedAt: 0,
    _tools: 0,
    // Warmed up but not talking yet: the mic stays off.
    _held: false,
    _stoppedAt: 0,
    _failedAt: 0,
    // The call is on GPT-Live (the server says so), and its state: when
    // Argus was last heard, the level meter on its sound, and tool calls
    // waiting per piece of helper work.
    _live: false,
    // The call goes through Argus, whose echo filter cleans the mic: the
    // mic stays on while Argus talks, so people can talk over it.
    _relay: false,
    _heardAt: 0,
    _meter: null,
    _jobs: {},
    _keep: false,
    _since: 0,
    // How long each step of the last connect took, ms from the start.
    timings: {},

    // Connects in the background with the mic held off, so a tap a moment
    // later is answered at once (the call setup takes a second or two).
    // Only once the microphone is already allowed: a warm-up never asks.
    // Unused, it hangs up after WARM_MS.
    //
    // With `keep` (the fridge) it stays connected, renewed every FRESH_MS;
    // call it again whenever voice is idle.
    async warm(token, keep) {
      if (this._pc || this.state !== "idle") return this.state;
      // GPT-Live bills a waiting call: no warm-ups.
      if (this._live) return this.state;
      // Not straight after a call (the tap on Done would warm up another),
      // nor soon after a warm-up failed.
      if (Date.now() - this._stoppedAt < 5000) return this.state;
      if (Date.now() - this._failedAt < RETRY_MS) return this.state;
      this._keep = !!keep;
      try {
        const p = navigator.permissions && (await navigator.permissions.query({ name: "microphone" }));
        if (!p || p.state !== "granted") return this.state;
      } catch (_) {
        return this.state;
      }
      if (this._pc || this.state !== "idle") return this.state;
      await this._connect(token, true);
      return this.state;
    },

    // Starts talking: at once if warmed up, else connects first.
    async start(token) {
      if (this.state === "warm") {
        this._held = false;
        this._apply();
        this.state = "listening";
        this._touch();
        return this.state;
      }
      if (this.state === "warming") {
        // Still connecting in the background: talk as soon as it's up.
        this._held = false;
        this._apply();
        this.state = "connecting";
        return this.state;
      }
      if (this._pc) return this.state;
      this.error = "";
      this.lines = [];
      await this._connect(token, false);
      return this.state;
    },

    async _connect(token, warm) {
      this._token = token || "";
      this._held = warm;
      this.state = warm ? "warming" : "connecting";
      const t0 = performance.now();
      const mark = (what) => { this.timings[what] = Math.round(performance.now() - t0); };
      this.timings = {};
      try {
        if (!navigator.mediaDevices || !window.RTCPeerConnection) {
          throw new Error("This browser can't do voice (needs HTTPS and a microphone).");
        }
        // Calls through Argus's echo filter take the mic raw: the
        // browser's own echo cancelling turns the mic right down while
        // Argus plays, which also drowns out someone talking over it.
        let filtered = false;
        try {
          const auth0 = this._token ? { Authorization: "Bearer " + this._token } : {};
          filtered = !!(await (await fetch("/api/voice", { headers: auth0 })).json()).relay;
        } catch (_) {}
        this._mic = await navigator.mediaDevices.getUserMedia({
          audio: { echoCancellation: !filtered, noiseSuppression: true, autoGainControl: true },
        });
        mark("mic");
        this._apply();
        const pc = new RTCPeerConnection();
        this._pc = pc;
        const audio = document.createElement("audio");
        audio.autoplay = true;
        audio.style.display = "none";
        document.body.appendChild(audio);
        this._audio = audio;
        pc.ontrack = (e) => {
          audio.srcObject = e.streams[0];
          this._listen_to(e.streams[0]);
        };
        pc.onconnectionstatechange = () => {
          if (["failed", "closed"].includes(pc.connectionState) && this._pc === pc) {
            if (this.state === "warming" || this.state === "warm") this._quiet_stop();
            else this._fail("The voice call dropped.");
          }
        };
        pc.addTrack(this._mic.getTracks()[0], this._mic);
        const dc = pc.createDataChannel("oai-events");
        this._dc = dc;
        dc.onmessage = (e) => this._event(JSON.parse(e.data));
        dc.onopen = () => {
          mark("open");
          this._since = Date.now();
          this.state = this._held ? "warm" : "listening";
          this._touch();
        };

        const offer = await pc.createOffer();
        await pc.setLocalDescription(offer);
        const auth = this._token ? { Authorization: "Bearer " + this._token } : {};
        const r = await fetch("/api/voice/call" + (warm ? "?warm=1" : ""), {
          method: "POST",
          headers: { ...auth, "Content-Type": "application/sdp" },
          body: offer.sdp,
        });
        const text = await r.text();
        mark("answer");
        this._live = r.headers.get("x-argus-voice") === "live";
        this._relay = r.headers.get("x-argus-relay") === "1";
        if (!r.ok && this._live && warm) {
          // GPT-Live: no warm-up. The next tap connects.
          this._quiet_stop();
          return;
        }
        if (!r.ok) throw new Error(text || "Argus couldn't start the voice call.");
        await pc.setRemoteDescription({ type: "answer", sdp: text });
        this._touch();
        this._timer = setInterval(() => {
          const idle = Date.now() - this._last;
          if (this._live) this._live_tick();
          // A missed "stopped" event mustn't leave the mic off.
          if (this._muted && idle > MUTE_MAX_MS) this._mic_on();
          if (this.state === "warm") {
            if (!this._keep && idle > WARM_MS) this._quiet_stop();
            else if (Date.now() - this._since > FRESH_MS) {
              this._quiet_stop();
              this._stoppedAt = 0; // renew at once
            }
          }
          if (idle > QUIET_MS && this.state === "listening") this.stop();
          // GPT-Live: a call stuck "thinking" (a helper turn that never
          // finished) or one that just runs on still ends.
          if (this._live && this._pc && !this._held) {
            if (idle > QUIET_MS && this.state === "thinking") this.stop();
            if (Date.now() - this._since > LIVE_MAX_MS) this.stop();
          }
        }, 1000);
      } catch (e) {
        if (this._held) {
          // A warm-up that fails is forgotten; a tap tries again.
          this._quiet_stop();
          this._failedAt = Date.now();
          return;
        }
        this._fail(e && e.name === "NotAllowedError"
          ? "Argus needs the microphone. Allow it in the browser's site settings."
          : (e && e.message) || String(e));
      }
    },

    _quiet_stop() {
      this.stop();
      this.state = "idle";
      this.error = "";
    },

    stop() {
      clearInterval(this._timer);
      this._timer = null;
      if (this._live) this._send({ type: "session.close" });
      if (this._meter) {
        clearInterval(this._meter.timer);
        try { this._meter.ctx.close(); } catch (_) {}
        this._meter = null;
      }
      this._jobs = {};
      if (this._dc) try { this._dc.close(); } catch (_) {}
      if (this._pc) try { this._pc.close(); } catch (_) {}
      if (this._mic) this._mic.getTracks().forEach((t) => t.stop());
      if (this._audio) this._audio.remove();
      this._pc = this._dc = this._mic = this._audio = null;
      this._partial = null;
      this._muted = false;
      this._held = false;
      this._stoppedAt = Date.now();
      if (this.state !== "error") this.state = "idle";
      return this.state;
    },

    // Stops Argus mid-sentence and listens again.
    interrupt() {
      if (this.state !== "speaking" && !this._muted) return;
      if (this._live) {
        // GPT-Live has no cancel: told to stop, it stops.
        this._send({
          type: "session.instructions.append",
          event_id: "argus-stop-" + Date.now(),
          delegation_id: null,
          content: "The person tapped to cut you off: stop talking now and listen.",
        });
      } else {
        this._send({ type: "response.cancel" });
        this._send({ type: "output_audio_buffer.clear" });
      }
      this._partial = null;
      this._mic_on();
      this.state = "listening";
    },

    _mic_off() {
      if (!this._muted) {
        this._muted = true;
        this._mutedAt = Date.now();
      }
      this._apply();
    },

    _mic_on() {
      this._muted = false;
      this._apply();
    },

    // The mic is live only when talking and Argus isn't.
    _apply() {
      const on = !this._held && (!this._muted || this._relay);
      if (this._mic) this._mic.getAudioTracks().forEach((t) => { t.enabled = on; });
    },

    // Clears an error so the button reads "Talk" again.
    reset() {
      if (this.state === "error") { this.state = "idle"; this.error = ""; }
    },

    _fail(msg) {
      this.error = msg;
      this.state = "error";
      this.stop();
    },

    _touch() { this._last = Date.now(); },

    _say(who, text, partial) {
      if (partial && this._partial && this._partial.who === who) {
        this._partial.text += text;
      } else {
        const line = { who, text };
        this.lines.push(line);
        this._partial = partial ? line : null;
      }
      while (this.lines.length > MAX_LINES) this.lines.shift();
    },

    _send(msg) {
      if (this._dc && this._dc.readyState === "open") this._dc.send(JSON.stringify(msg));
    },

    async _tool(ev) {
      this.state = "thinking";
      this._tools++;
      let output;
      try {
        const auth = this._token ? { Authorization: "Bearer " + this._token } : {};
        const r = await fetch("/api/voice/tool", {
          method: "POST",
          headers: { ...auth, "Content-Type": "application/json" },
          body: JSON.stringify({ name: ev.name, arguments: ev.arguments || "{}" }),
        });
        output = r.ok ? (await r.json()).output : JSON.stringify({ error: await r.text() });
      } catch (e) {
        output = JSON.stringify({ error: "Argus didn't answer: " + e });
      }
      this._tools--;
      this._send({ type: "conversation.item.create", item: { type: "function_call_output", call_id: ev.call_id, output } });
      this._send({ type: "response.create" });
    },

    // A level meter on the call's sound (GPT-Live): how Argus knows it is
    // speaking, to keep the mic off meanwhile.
    _listen_to(stream) {
      if (this._meter) return;
      try {
        const Ctx = window.AudioContext || window.webkitAudioContext;
        const ctx = new Ctx();
        const src = ctx.createMediaStreamSource(stream);
        const an = ctx.createAnalyser();
        an.fftSize = 1024;
        src.connect(an);
        const buf = new Float32Array(an.fftSize);
        const meter = { ctx, an, buf, level: 0, timer: null };
        meter.timer = setInterval(() => {
          if (ctx.state === "suspended") ctx.resume().catch(() => {});
          an.getFloatTimeDomainData(buf);
          let sum = 0;
          for (let i = 0; i < buf.length; i++) sum += buf[i] * buf[i];
          meter.level = Math.sqrt(sum / buf.length);
          if (this._live && meter.level > SPEAK_LEVEL) this._heard();
          if (this._live) this._live_tick();
        }, 100);
        this._meter = meter;
      } catch (_) {
        // No meter: the captions alone mark Argus speaking.
      }
    },

    // Argus is speaking (GPT-Live): mic off.
    _heard() {
      this._heardAt = Date.now();
      this._touch();
      this._mic_off();
      if (this.state !== "speaking") this.state = "speaking";
    },

    // Argus has gone quiet for a moment: listen again.
    _live_tick() {
      if (this.state === "speaking" && Date.now() - this._heardAt > LIVE_QUIET_MS) {
        this._mic_on();
        this._partial = null;
        this.state = Object.keys(this._jobs).length ? "thinking" : "listening";
      }
    },

    // A tool the helper model asked for (GPT-Live): run it, send back the
    // answer, and once the helper's turn is over and every answer is in,
    // let it carry on.
    async _live_tool(id, item) {
      const job = this._jobs[id] || (this._jobs[id] = { waiting: 0, done: false });
      job.waiting++;
      this.state = "thinking";
      let output;
      try {
        const auth = this._token ? { Authorization: "Bearer " + this._token } : {};
        const r = await fetch("/api/voice/tool", {
          method: "POST",
          headers: { ...auth, "Content-Type": "application/json" },
          body: JSON.stringify({ name: item.name, arguments: item.arguments || "{}" }),
        });
        output = r.ok ? (await r.json()).output : JSON.stringify({ error: await r.text() });
      } catch (e) {
        output = JSON.stringify({ error: "Argus didn't answer: " + e });
      }
      this._send({
        type: "response.item.create",
        event_id: "argus-out-" + item.call_id,
        item: { type: "function_call_output", call_id: item.call_id, output },
      });
      job.waiting--;
      this._live_resume(id);
    },

    _live_resume(id) {
      const job = this._jobs[id];
      if (!job || job.waiting > 0 || !job.done) return;
      delete this._jobs[id];
      this._send({ type: "response.create", event_id: "argus-go-" + Date.now() });
    },

    _live_event(ev) {
      // Only talk and work count as activity: GPT-Live also sends usage
      // updates every few seconds, which kept quiet calls open for good.
      if (/transcript|delegation|response\.event/.test(ev.type || "")) this._touch();
      switch (ev.type) {
        case "session.input_transcript.delta":
          if (ev.delta) this._say("you", ev.delta, true);
          if (this.state !== "speaking") this.state = "listening";
          break;
        case "session.output_transcript.delta":
          this._heard();
          this._say("argus", ev.delta || "", true);
          break;
        case "session.delegation.created":
          this.state = "thinking";
          break;
        case "response.event": {
          const e = ev.event || {};
          const id = ev.delegation_id || "?";
          if (e.type === "response.output_item.done" && e.item && e.item.type === "function_call") {
            this._live_tool(id, e.item);
          } else if (e.type === "response.completed" || e.type === "response.done") {
            const job = this._jobs[id];
            if (job) {
              job.done = true;
              this._live_resume(id);
            }
          }
          break;
        }
        case "session.closed":
          if (this._pc) this._quiet_stop();
          break;
        case "error":
          this.error = (ev.error && ev.error.message) || "The voice model reported an error.";
          break;
      }
    },

    _event(ev) {
      if (this._live) return this._live_event(ev);
      this._touch();
      switch (ev.type) {
        case "input_audio_buffer.speech_started":
          this.state = "listening";
          break;
        case "input_audio_buffer.speech_stopped":
          this.state = "thinking";
          break;
        case "conversation.item.input_audio_transcription.completed":
          if (ev.transcript && ev.transcript.trim()) {
            // Put the speaker's words before Argus's reply if that started first.
            const line = { who: "you", text: ev.transcript.trim() };
            const at = this._partial ? this.lines.indexOf(this._partial) : -1;
            if (at >= 0) this.lines.splice(at, 0, line); else this.lines.push(line);
            while (this.lines.length > MAX_LINES) this.lines.shift();
          }
          break;
        case "output_audio_buffer.started":
          this._mic_off();
          this.state = "speaking";
          break;
        case "response.output_audio_transcript.delta":
          this._mic_off();
          this.state = "speaking";
          this._say("argus", ev.delta || "", true);
          break;
        case "response.output_audio_transcript.done":
          this._partial = null;
          break;
        case "output_audio_buffer.stopped":
        case "output_audio_buffer.cleared":
          // Argus has finished playing: listen again.
          this._mic_on();
          this.state = "listening";
          break;
        case "response.done":
          // A reply with no sound (or one that failed): listen again.
          if (!this._muted && this._tools === 0 && this.state === "thinking") this.state = "listening";
          break;
        case "response.function_call_arguments.done":
          this._tool(ev);
          break;
        case "error":
          this.error = (ev.error && ev.error.message) || "The voice model reported an error.";
          break;
      }
    },
  };
  // The wake word ("Hi Argus"). The fridge and computers stream their mic
  // to Argus (on the house network, never further) at 16 kHz; Argus says
  // when it hears the wake word, and that starts a call (or cuts Argus off
  // mid-sentence). See crates/argus-server/src/wake.rs.
  const WAKE_RETRY_MS = 30000;
  const worklet = `
    class Pcm16 extends AudioWorkletProcessor {
      constructor() { super(); this.buf = new Int16Array(1280); this.n = 0; }
      process(inputs) {
        const ch = inputs[0] && inputs[0][0];
        if (ch) for (let i = 0; i < ch.length; i++) {
          const x = Math.max(-1, Math.min(1, ch[i]));
          this.buf[this.n++] = x < 0 ? x * 32768 : x * 32767;
          if (this.n === this.buf.length) { this.port.postMessage(this.buf.slice().buffer, []); this.n = 0; }
        }
        return true;
      }
    }
    registerProcessor("argus-pcm16", Pcm16);`;

  v.wake = {
    // "off", "starting", "listening" or "error".
    state: "off",
    phrase: "",
    error: "",
    heard: 0,
    // Who Argus recognised by voice in this call ({person, name, level}),
    // or null.
    speaker: null,
    _talking: false,
    _tell: null,
    _want: false,
    _token: "",
    _ctx: null,
    _mic: null,
    _ws: null,
    _retry: null,
  };

  // Starts listening for the wake word (if it's on in Set up); keeps trying
  // while it's off and reconnects when the settings change. Idempotent.
  v.listen = function (token) {
    const w = v.wake;
    w._token = token || "";
    if (w._want) return w.state;
    w._want = true;
    // Browsers keep audio stopped until the page is touched once.
    const resume = () => { if (w._ctx && w._ctx.state === "suspended") w._ctx.resume(); };
    document.addEventListener("pointerdown", resume, true);
    document.addEventListener("keydown", resume, true);
    wakeConnect();
    return w.state;
  };

  v.unlisten = function () {
    const w = v.wake;
    w._want = false;
    clearTimeout(w._retry);
    wakeClose();
    w.state = "off";
  };

  function wakeClose() {
    const w = v.wake;
    if (w._ws) { try { w._ws.onclose = null; w._ws.close(); } catch (_) {} }
    if (w._mic) w._mic.getTracks().forEach((t) => t.stop());
    if (w._ctx) { try { w._ctx.close(); } catch (_) {} }
    clearInterval(w._tell);
    w._ws = w._mic = w._ctx = w._tell = null;
    w.speaker = null;
  }

  function wakeLater() {
    const w = v.wake;
    wakeClose();
    clearTimeout(w._retry);
    if (w._want) w._retry = setTimeout(wakeConnect, WAKE_RETRY_MS);
  }

  function chime(ctx) {
    try {
      const o = ctx.createOscillator(), g = ctx.createGain();
      o.frequency.value = 880;
      g.gain.setValueAtTime(0.0001, ctx.currentTime);
      g.gain.exponentialRampToValueAtTime(0.25, ctx.currentTime + 0.02);
      g.gain.exponentialRampToValueAtTime(0.0001, ctx.currentTime + 0.18);
      o.connect(g).connect(ctx.destination);
      o.start();
      o.stop(ctx.currentTime + 0.2);
    } catch (_) {}
  }

  function onWake() {
    const w = v.wake;
    w.heard++;
    if (w._ctx) chime(w._ctx);
    if (v.state === "speaking" || v.state === "thinking") v.interrupt();
    else if (["idle", "warm", "warming", "error"].includes(v.state)) {
      v.reset();
      v.start(w._token);
    }
  }

  async function wakeConnect() {
    const w = v.wake;
    if (!w._want || w._ws) return;
    const auth = w._token ? { Authorization: "Bearer " + w._token } : {};
    try {
      const st = await (await fetch("/api/wake", { headers: auth })).json();
      w.phrase = st.phrase || "";
      if (!st.ready) { w.state = "off"; return wakeLater(); }
    } catch (_) {
      w.state = "off";
      return wakeLater();
    }
    w.state = "starting";
    try {
      w._mic = await navigator.mediaDevices.getUserMedia({
        audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true, channelCount: 1 },
      });
      const ctx = new AudioContext({ sampleRate: 16000 });
      w._ctx = ctx;
      const url = URL.createObjectURL(new Blob([worklet], { type: "text/javascript" }));
      await ctx.audioWorklet.addModule(url);
      URL.revokeObjectURL(url);
      const node = new AudioWorkletNode(ctx, "argus-pcm16");
      ctx.createMediaStreamSource(w._mic).connect(node);
      const proto = location.protocol === "https:" ? "wss:" : "ws:";
      const q = w._token ? "?token=" + encodeURIComponent(w._token) : "";
      const ws = new WebSocket(proto + "//" + location.host + "/api/wake/listen" + q);
      ws.binaryType = "arraybuffer";
      w._ws = ws;
      node.port.onmessage = (e) => { if (ws.readyState === 1) ws.send(e.data); };
      ws.onopen = () => {
        w.state = "listening";
        w.error = "";
        // Tell Argus when a call starts and ends: while someone is
        // talking, it works out who (see crates/argus-server/src/voices.rs).
        w._talking = null;
        clearInterval(w._tell);
        w._tell = setInterval(() => {
          const talking = !["idle", "warm", "warming", "error"].includes(v.state);
          if (talking === w._talking || ws.readyState !== 1) return;
          w._talking = talking;
          if (!talking) w.speaker = null;
          ws.send(JSON.stringify({ talking }));
        }, 250);
      };
      ws.onmessage = (e) => {
        let m = {};
        try { m = JSON.parse(e.data); } catch (_) { return; }
        if (m.wake) onWake();
        if (m.speaker) w.speaker = m.speaker.person ? m.speaker : null;
        // Settings changed (or it's off): look again soon.
        if (m.off) { w.state = "off"; w._ws = null; wakeClose(); clearTimeout(w._retry); if (w._want) w._retry = setTimeout(wakeConnect, 2000); }
      };
      ws.onclose = () => { if (w._ws === ws) { w.state = "off"; wakeLater(); } };
    } catch (e) {
      w.state = "error";
      w.error = e && e.name === "NotAllowedError"
        ? "Argus needs the microphone for the wake word. Allow it in the browser's site settings."
        : (e && e.message) || String(e);
      wakeLater();
    }
  }

  // The doorbell's ding-dong: two soft bell tones, a major third apart.
  v.ding = function () {
    try {
      const ctx = v._dingCtx || (v._dingCtx = new AudioContext());
      if (ctx.state === "suspended") ctx.resume();
      [[659.25, 0], [523.25, 0.45]].forEach(([f, at]) => {
        const t = ctx.currentTime + at;
        [1, 2.76].forEach((h, i) => {
          const o = ctx.createOscillator(), g = ctx.createGain();
          o.type = "sine";
          o.frequency.value = f * h;
          const peak = i ? 0.05 : 0.3;
          g.gain.setValueAtTime(0.0001, t);
          g.gain.exponentialRampToValueAtTime(peak, t + 0.01);
          g.gain.exponentialRampToValueAtTime(0.0001, t + 1.4);
          o.connect(g).connect(ctx.destination);
          o.start(t);
          o.stop(t + 1.5);
        });
      });
    } catch (_) {}
  };

  // Says who's at the door (the greeter's news), after the ding-dong,
  // in the browser's own voice.
  v.announce = function (text) {
    try {
      v.ding();
      const synth = window.speechSynthesis;
      if (!synth || !text) return;
      const u = new SpeechSynthesisUtterance(text);
      u.rate = 1.0;
      setTimeout(() => synth.speak(u), 1200);
    } catch (_) {}
  };

  window.argusVoice = v;
})();
