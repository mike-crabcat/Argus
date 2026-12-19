// Face enrolment for the Argus viewer (called from the wasm app as
// window.argusFace). The front camera's picture is shown in a <video> laid
// over the app where the app asks (place), and a few times a second a
// still goes to Argus (POST /api/faces/enrol/{person}), which says what it
// saw and which angles it still needs. Pictures go only to Argus.
//
// The wasm app reads argusFace.state, .step and .error each frame.
(function () {
  const EVERY_MS = 400;

  const f = {
    // "idle", "starting", "running", "saving", "saved" or "error".
    state: "idle",
    // Argus's answer to the last picture (see EnrolStep on the server).
    step: null,
    error: "",
    _person: "",
    _token: "",
    _stream: null,
    _video: null,
    _canvas: null,
    _timer: null,
    _busy: false,

    _auth() {
      return this._token ? { Authorization: "Bearer " + this._token } : {};
    },

    _url(tail) {
      return "/api/faces/enrol/" + encodeURIComponent(this._person) + (tail || "");
    },

    async start(person, token) {
      this.stop(false);
      this._person = person;
      this._token = token || "";
      this.state = "starting";
      this.step = null;
      this.error = "";
      try {
        if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) {
          throw new Error("This browser can't use the camera here (it needs https).");
        }
        this._stream = await navigator.mediaDevices.getUserMedia({
          video: { facingMode: "user", width: { ideal: 1280 }, height: { ideal: 720 } },
          audio: false,
        });
      } catch (e) {
        this.state = "error";
        this.error = e && e.name === "NotAllowedError"
          ? "Argus wasn't allowed to use the camera."
          : String((e && e.message) || e);
        return;
      }
      const v = document.createElement("video");
      v.muted = true;
      v.playsInline = true;
      v.autoplay = true;
      v.setAttribute("playsinline", "");
      // Mirrored, like a mirror; the pictures sent are not.
      v.style.cssText =
        "position:absolute;object-fit:cover;transform:scaleX(-1);border-radius:24px;" +
        "pointer-events:none;background:#141418;z-index:5;display:none";
      v.srcObject = this._stream;
      document.body.appendChild(v);
      this._video = v;
      this._canvas = document.createElement("canvas");
      try {
        await v.play();
      } catch (_) {}
      this.state = "running";
      this._timer = setInterval(() => this._tick(), EVERY_MS);
    },

    // Where the picture goes, in CSS pixels (from the app's layout).
    place(x, y, w, h) {
      const v = this._video;
      if (!v) return;
      v.style.left = x + "px";
      v.style.top = y + "px";
      v.style.width = w + "px";
      v.style.height = h + "px";
      v.style.display = w > 0 && h > 0 ? "block" : "none";
    },

    async _tick() {
      const v = this._video;
      if (this._busy || !v || this.state !== "running" || !v.videoWidth) return;
      this._busy = true;
      try {
        const c = this._canvas;
        c.width = v.videoWidth;
        c.height = v.videoHeight;
        c.getContext("2d").drawImage(v, 0, 0);
        const blob = await new Promise((ok) => c.toBlob(ok, "image/jpeg", 0.85));
        if (!blob || this.state !== "running") return;
        const r = await fetch(this._url(), {
          method: "POST",
          headers: Object.assign({ "Content-Type": "image/jpeg" }, this._auth()),
          body: blob,
        });
        if (!r.ok) throw new Error((await r.text()) || "Argus said " + r.status);
        this.step = await r.json();
        if (this.step.done) this.save();
      } catch (e) {
        this.error = String((e && e.message) || e);
      } finally {
        this._busy = false;
      }
    },

    async save() {
      if (this.state !== "running") return;
      this.state = "saving";
      this._release();
      try {
        const r = await fetch(this._url("/save"), { method: "POST", headers: this._auth() });
        if (!r.ok) throw new Error((await r.text()) || "Argus said " + r.status);
        this.state = "saved";
      } catch (e) {
        this.state = "error";
        this.error = String((e && e.message) || e);
      }
    },

    _release() {
      if (this._timer) clearInterval(this._timer);
      this._timer = null;
      if (this._stream) this._stream.getTracks().forEach((t) => t.stop());
      this._stream = null;
      if (this._video) this._video.remove();
      this._video = null;
    },

    // Stops the camera; `cancel` also tells Argus to drop what it has.
    stop(cancel) {
      const was = this.state === "running" || this.state === "starting";
      this._release();
      if (cancel !== false && was && this._person) {
        fetch(this._url(), { method: "DELETE", headers: this._auth() }).catch(() => {});
      }
      this.state = "idle";
      this.step = null;
      this.error = "";
    },
  };
  window.argusFace = f;
})();
