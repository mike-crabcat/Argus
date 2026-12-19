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
        this._mic = await navigator.mediaDevices.getUserMedia({
          audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true },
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
        pc.ontrack = (e) => { audio.srcObject = e.streams[0]; };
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
        const r = await fetch("/api/voice/call", {
          method: "POST",
          headers: { ...auth, "Content-Type": "application/sdp" },
          body: offer.sdp,
        });
        const text = await r.text();
        mark("answer");
        if (!r.ok) throw new Error(text || "Argus couldn't start the voice call.");
        await pc.setRemoteDescription({ type: "answer", sdp: text });
        this._touch();
        this._timer = setInterval(() => {
          const idle = Date.now() - this._last;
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
      this._send({ type: "response.cancel" });
      this._send({ type: "output_audio_buffer.clear" });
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
      const on = !this._held && !this._muted;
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

    _event(ev) {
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
  window.argusVoice = v;
})();
