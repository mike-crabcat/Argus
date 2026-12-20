// Teaching Argus a voice, for the wasm app (window.argusVoiceprint). The
// person reads three sentences aloud; each one is heard on the microphone
// (16 kHz), cut where they stop talking, and sent to Argus
// (POST /api/voices/enrol/{person}), which says whether it was clear and
// what to read next. Audio goes only to Argus.
//
// The wasm app reads argusVoiceprint.state, .step, .sentence, .level and
// .error each frame.
(function () {
  // Loud enough to be speech (RMS of a 80 ms chunk, 0..1).
  const SPEECH = 0.02;
  // Silence that ends a sentence, and the most one may take.
  const END_MS = 900;
  const MAX_MS = 12000;
  // Kept from just before the first word.
  const PRE_CHUNKS = 4;
  const CHUNK_MS = 80;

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
    registerProcessor("argus-voiceprint-pcm16", Pcm16);`;

  function rms(a) {
    let s = 0;
    for (let i = 0; i < a.length; i++) s += a[i] * a[i];
    return Math.sqrt(s / Math.max(1, a.length)) / 32768;
  }

  const f = {
    // "idle", "starting", "preparing" (Argus is fetching its voice
    // model), "ready" (waiting for them to speak), "recording",
    // "checking", "saving", "saved" or "error".
    state: "idle",
    // Argus's answer to the last sentence (see EnrolStep on the server).
    step: null,
    // What to read now.
    sentence: "",
    // How loud the microphone is now (0..1, for the meter).
    level: 0,
    error: "",
    // What went wrong: "mic" (the microphone) or "argus" (the server).
    errorKind: "",
    _person: "",
    _token: "",
    _mic: null,
    _ctx: null,
    _pre: [],
    _rec: null,
    _voiced: 0,
    _quiet: 0,

    _auth() {
      return this._token ? { Authorization: "Bearer " + this._token } : {};
    },

    _url(tail) {
      return "/api/voices/enrol/" + encodeURIComponent(this._person) + (tail || "");
    },

    async start(person, token) {
      this.stop(false);
      this._person = person;
      this._token = token || "";
      this.state = "starting";
      this.step = null;
      this.error = "";
      this.errorKind = "";
      let st;
      try {
        st = await (await fetch("/api/voices", { headers: this._auth() })).json();
      } catch (e) {
        return this._fail("argus", "Argus didn't answer: " + String((e && e.message) || e));
      }
      try {
        this.sentence = (st.sentences && st.sentences[0]) || "";
        if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) {
          throw new Error("This browser can't use the microphone here (it needs https).");
        }
        this._mic = await navigator.mediaDevices.getUserMedia({
          audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true, channelCount: 1 },
        });
        const ctx = new AudioContext({ sampleRate: 16000 });
        this._ctx = ctx;
        const url = URL.createObjectURL(new Blob([worklet], { type: "text/javascript" }));
        await ctx.audioWorklet.addModule(url);
        URL.revokeObjectURL(url);
        const node = new AudioWorkletNode(ctx, "argus-voiceprint-pcm16");
        ctx.createMediaStreamSource(this._mic).connect(node);
        node.port.onmessage = (e) => this._chunk(new Int16Array(e.data));
      } catch (e) {
        return this._fail("mic", e && e.name === "NotAllowedError"
          ? "Argus wasn't allowed to use the microphone."
          : String((e && e.message) || e));
      }
      // The first time, Argus fetches its voice model (30 MB): wait here
      // rather than fail on the first sentence. (If voices are switched
      // off, the first sentence fetches it instead.)
      const who = this._person;
      const until = Date.now() + 5 * 60 * 1000;
      while (st && st.enabled && !st.ready) {
        this.state = "preparing";
        if (st.fetching && st.fetching !== "downloading") {
          return this._fail("argus", "Argus couldn't download its voice model: " + st.fetching);
        }
        if (Date.now() > until) {
          return this._fail("argus", "Argus is still downloading its voice model. Try again in a few minutes.");
        }
        await new Promise((r) => setTimeout(r, 2000));
        if (this._person !== who || this.state !== "preparing") return;
        try {
          st = await (await fetch("/api/voices", { headers: this._auth() })).json();
        } catch (e) { /* try again */ }
      }
      if (this.state === "starting" || this.state === "preparing") this.state = "ready";
    },

    _fail(kind, msg) {
      this.state = "error";
      this.errorKind = kind;
      this.error = msg;
      this._release();
    },

    // Every 80 ms of sound: find where a sentence starts and ends.
    _chunk(a) {
      const loud = rms(a);
      this.level = this.level * 0.6 + Math.min(1, loud * 8) * 0.4;
      if (this.state === "ready") {
        this._pre.push(a);
        if (this._pre.length > PRE_CHUNKS) this._pre.shift();
        if (loud > SPEECH) {
          this._rec = this._pre.slice();
          this._pre = [];
          this._voiced = 1;
          this._quiet = 0;
          this.state = "recording";
        }
        return;
      }
      if (this.state !== "recording") return;
      this._rec.push(a);
      if (loud > SPEECH) {
        this._voiced++;
        this._quiet = 0;
      } else {
        this._quiet++;
      }
      const ms = this._rec.length * CHUNK_MS;
      if (this._quiet * CHUNK_MS >= END_MS || ms >= MAX_MS) {
        // A cough or a word: wait for the sentence.
        if (this._voiced * CHUNK_MS < 1000 && ms < MAX_MS) {
          this._rec = null;
          this.state = "ready";
          return;
        }
        this._send(this._rec);
        this._rec = null;
      }
    },

    async _send(chunks) {
      this.state = "checking";
      let n = 0;
      chunks.forEach((c) => (n += c.length));
      const pcm = new Int16Array(n);
      let at = 0;
      chunks.forEach((c) => { pcm.set(c, at); at += c.length; });
      try {
        const r = await fetch(this._url(), {
          method: "POST",
          headers: Object.assign({ "Content-Type": "application/octet-stream" }, this._auth()),
          body: pcm.buffer,
        });
        if (!r.ok) throw new Error((await r.text()) || "Argus said " + r.status);
        this.step = await r.json();
        if (this.step.sentence) this.sentence = this.step.sentence;
        if (this.step.done) return this.save();
        if (this.state === "checking") this.state = "ready";
      } catch (e) {
        this._fail("argus", String((e && e.message) || e));
      }
    },

    async save() {
      this.state = "saving";
      this._release();
      try {
        const r = await fetch(this._url("/save"), { method: "POST", headers: this._auth() });
        if (!r.ok) throw new Error((await r.text()) || "Argus said " + r.status);
        this.state = "saved";
      } catch (e) {
        this._fail("argus", String((e && e.message) || e));
      }
    },

    _release() {
      if (this._mic) this._mic.getTracks().forEach((t) => t.stop());
      this._mic = null;
      if (this._ctx) this._ctx.close().catch(() => {});
      this._ctx = null;
      this._pre = [];
      this._rec = null;
      this.level = 0;
    },

    // Stops the microphone; `cancel` also tells Argus to drop what it has.
    stop(cancel) {
      const was = ["starting", "preparing", "ready", "recording", "checking"].includes(this.state);
      this._release();
      if (cancel !== false && was && this._person) {
        fetch(this._url(), { method: "DELETE", headers: this._auth() }).catch(() => {});
      }
      this.state = "idle";
      this.step = null;
      this.error = "";
      this.errorKind = "";
    },
  };
  window.argusVoiceprint = f;
})();
