// Push-to-talk voice for the Argus viewer (called from the wasm app as
// window.argusVoice). The browser talks to the speech model over WebRTC;
// Argus starts the call (it holds the API key) and runs every tool the model
// asks for, as the device that's talking.
//
// The wasm app reads argusVoice.state, .lines and .error each frame.
(function () {
  const QUIET_MS = 30000; // hang up after this long with nobody talking
  const MAX_LINES = 6;

  const v = {
    // "idle", "connecting", "listening", "thinking", "speaking" or "error".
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

    async start(token) {
      if (this._pc) return this.state;
      this._token = token || "";
      this.error = "";
      this.lines = [];
      this.state = "connecting";
      try {
        if (!navigator.mediaDevices || !window.RTCPeerConnection) {
          throw new Error("This browser can't do voice (needs HTTPS and a microphone).");
        }
        this._mic = await navigator.mediaDevices.getUserMedia({
          audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true },
        });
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
            this._fail("The voice call dropped.");
          }
        };
        pc.addTrack(this._mic.getTracks()[0], this._mic);
        const dc = pc.createDataChannel("oai-events");
        this._dc = dc;
        dc.onmessage = (e) => this._event(JSON.parse(e.data));
        dc.onopen = () => { this.state = "listening"; this._touch(); };

        const offer = await pc.createOffer();
        await pc.setLocalDescription(offer);
        const auth = this._token ? { Authorization: "Bearer " + this._token } : {};
        const r = await fetch("/api/voice/call", {
          method: "POST",
          headers: { ...auth, "Content-Type": "application/sdp" },
          body: offer.sdp,
        });
        const text = await r.text();
        if (!r.ok) throw new Error(text || "Argus couldn't start the voice call.");
        await pc.setRemoteDescription({ type: "answer", sdp: text });
        this._timer = setInterval(() => {
          if (Date.now() - this._last > QUIET_MS && this.state === "listening") this.stop();
        }, 1000);
      } catch (e) {
        this._fail(e && e.name === "NotAllowedError"
          ? "Argus needs the microphone. Allow it in the browser's site settings."
          : (e && e.message) || String(e));
      }
      return this.state;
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
      if (this.state !== "error") this.state = "idle";
      return this.state;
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
        case "response.output_audio_transcript.delta":
          this.state = "speaking";
          this._say("argus", ev.delta || "", true);
          break;
        case "response.output_audio_transcript.done":
          this._partial = null;
          break;
        case "output_audio_buffer.stopped":
        case "response.done":
          if (this.state === "speaking" || ev.type === "output_audio_buffer.stopped") this.state = "listening";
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
