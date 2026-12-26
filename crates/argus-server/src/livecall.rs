//! A GPT-Live call that Argus itself joins, over WebRTC, for the door
//! greeter (and for calls Argus relays): sound both ways as Opus, events
//! on the `oai-events` data channel and, optionally, a camera's own H.264
//! sent as it is, with no re-encoding.
//!
//! Argus makes the offer, posts it to `POST /v1/live/sessions` with the
//! session, and sets OpenAI's answer. Sound goes in and comes out at
//! 16 kHz mono ([`crate::dooraudio::RATE`]): the Opus codec takes and gives
//! that rate directly.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use rtc::interceptor::Registry;
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine,
};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    RTCPeerConnectionState,
};

use crate::dooraudio::RATE;

const OPUS_PT: u8 = 111;
const H264_PT: u8 = 102;
/// Opus frames of 20 ms.
const FRAME: usize = RATE as usize / 50;

/// The camera's video for the call: its H.264 parameter sets, and frames
/// as they come (length-prefixed NAL units, as Argus stores them).
pub struct VideoIn {
    pub profile_level_id: String,
}

/// Which OpenAI API the call is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// GPT-Live: `POST /v1/live/sessions`, JSON.
    Live,
    /// Realtime: `POST /v1/realtime/calls`, the offer and the session as a
    /// multipart form.
    Realtime,
}

/// What the call delivers.
pub struct LiveCall {
    pc: Box<dyn PeerConnection>,
    dc: Arc<dyn DataChannel>,
    out: OpusOut,
    video: Option<(Arc<TrackLocalStaticSample>, u32)>,
    /// Data channel events from OpenAI, parsed.
    pub events: mpsc::UnboundedReceiver<Value>,
    /// OpenAI's voice, decoded, 16 kHz.
    pub sound: mpsc::UnboundedReceiver<Vec<f32>>,
    /// The connection's state ("connected", "failed", ...).
    pub state: watch::Receiver<String>,
    /// OpenAI's session id.
    pub id: String,
    /// The API the call is on.
    pub endpoint: Endpoint,
}

struct Handler {
    gathered: mpsc::Sender<()>,
    state: watch::Sender<String>,
    sound: mpsc::UnboundedSender<Vec<f32>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        debug!(%state, "live call: connection");
        let _ = self.state.send(state.to_string());
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        if track.kind().await == RtpCodecKind::Audio {
            decode_track(track, self.sound.clone());
        }
    }
}

pub(crate) fn track(
    kind: RtpCodecKind,
    codec: &RTCRtpCodec,
    ssrc: u32,
) -> Result<TrackLocalStaticSample> {
    Ok(TrackLocalStaticSample::new(
        Instant::now(),
        MediaStreamTrack::new(
            format!("argus-{kind}"),
            format!("argus-{kind}-track"),
            format!("argus-{kind}"),
            kind,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(ssrc),
                    ..Default::default()
                },
                codec: codec.clone(),
                ..Default::default()
            }],
        ),
    )?)
}

impl LiveCall {
    /// Starts a call: `session` as for `POST /v1/live/sessions`; with
    /// `video`, a send-only H.264 track for the camera.
    pub async fn open(
        http: &reqwest::Client,
        api: &str,
        key: &str,
        session: &Value,
        video: Option<VideoIn>,
    ) -> Result<LiveCall> {
        Self::open_on(Endpoint::Live, http, api, key, session, video).await
    }

    /// As [`open`](Self::open), on either API.
    pub async fn open_on(
        endpoint: Endpoint,
        http: &reqwest::Client,
        api: &str,
        key: &str,
        session: &Value,
        video: Option<VideoIn>,
    ) -> Result<LiveCall> {
        let mut media = MediaEngine::default();
        let opus_codec = opus_codec();
        register_opus(&mut media)?;
        let h264_codec = video.as_ref().map(|v| RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90000,
            channels: 0,
            sdp_fmtp_line: format!(
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={}",
                v.profile_level_id
            ),
            rtcp_feedback: vec![],
        });
        if let Some(c) = &h264_codec {
            media.register_codec(
                RTCRtpCodecParameters {
                    rtp_codec: c.clone(),
                    payload_type: H264_PT,
                },
                RtpCodecKind::Video,
            )?;
        }
        let registry = register_default_interceptors(Registry::new(), &mut media)?;
        let (gathered_tx, mut gathered) = mpsc::channel(1);
        let (state_tx, state) = watch::channel("new".to_owned());
        let (sound_tx, sound) = mpsc::unbounded_channel();
        let handler = Arc::new(Handler {
            gathered: gathered_tx,
            state: state_tx,
            sound: sound_tx,
        });
        let pc = PeerConnectionBuilder::new()
            .with_configuration(RTCConfigurationBuilder::new().build())
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .with_handler(handler)
            .with_udp_addrs(vec!["0.0.0.0:0"])
            .build()
            .await?;
        let pc: Box<dyn PeerConnection> = Box::new(pc);

        let audio_ssrc = rand::random::<u32>();
        let audio = Arc::new(track(RtpCodecKind::Audio, &opus_codec, audio_ssrc)?);
        pc.add_track(audio.clone() as Arc<dyn TrackLocal>).await?;
        let video_track = match &h264_codec {
            Some(c) => {
                let ssrc = rand::random::<u32>();
                let t = Arc::new(track(RtpCodecKind::Video, c, ssrc)?);
                pc.add_track(t.clone() as Arc<dyn TrackLocal>).await?;
                Some((t, ssrc))
            }
            None => None,
        };
        let dc = pc.create_data_channel("oai-events", None).await?;

        let offer = pc.create_offer(None).await?;
        pc.set_local_description(offer).await?;
        let _ = tokio::time::timeout(Duration::from_secs(5), gathered.recv()).await;
        let local = pc
            .local_description()
            .await
            .context("no local description")?;

        let api = api.trim_end_matches('/');
        let req = match endpoint {
            Endpoint::Live => {
                let body =
                    json!({"session": session, "transport": {"type": "webrtc", "sdp": local.sdp}});
                http.post(format!("{api}/live/sessions"))
                    .header("content-type", "application/json")
                    .body(body.to_string())
            }
            Endpoint::Realtime => {
                let boundary = "argus-relay-5c2e81a4";
                let mut body = String::new();
                for (name, kind, value) in [
                    ("sdp", "application/sdp", local.sdp.clone()),
                    ("session", "application/json", session.to_string()),
                ] {
                    body.push_str(&format!(
                        "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\
                         Content-Type: {kind}\r\n\r\n{value}\r\n"
                    ));
                }
                body.push_str(&format!("--{boundary}--\r\n"));
                http.post(format!("{api}/realtime/calls"))
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(body)
            }
        };
        let resp = req
            .bearer_auth(key)
            .send()
            .await
            .context("reaching OpenAI")?;
        let status = resp.status();
        let text = resp.text().await?;
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            let msg = v
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or(text.as_str());
            bail!("OpenAI said {status}: {}", &msg[..msg.len().min(300)]);
        }
        let (answer, id) = match endpoint {
            Endpoint::Live => (
                v.pointer("/transport/sdp")
                    .and_then(Value::as_str)
                    .context("OpenAI's answer had no SDP")?
                    .to_owned(),
                v.pointer("/session/id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ),
            Endpoint::Realtime => (text.clone(), String::new()),
        };
        debug!(answer, "live call: answer");
        pc.set_remote_description(RTCSessionDescription::answer(answer)?)
            .await?;

        let (ev_tx, events) = mpsc::unbounded_channel();
        let dc2 = dc.clone();
        tokio::spawn(async move {
            while let Some(ev) = dc2.poll().await {
                match ev {
                    DataChannelEvent::OnMessage(m) => {
                        if let Ok(v) = serde_json::from_slice::<Value>(&m.data)
                            && ev_tx.send(v).is_err()
                        {
                            return;
                        }
                    }
                    DataChannelEvent::OnOpen => {
                        let _ = ev_tx.send(json!({"type": "argus.open"}));
                    }
                    DataChannelEvent::OnClose => {
                        let _ = ev_tx.send(json!({"type": "argus.closed"}));
                        return;
                    }
                    _ => {}
                }
            }
        });

        Ok(LiveCall {
            pc,
            dc,
            out: OpusOut::new(audio, audio_ssrc)?,
            video: video_track,
            events,
            sound,
            state,
            id,
            endpoint,
        })
    }

    /// Sends an event on the data channel.
    pub async fn send(&self, v: &Value) -> Result<()> {
        self.dc.send_text(&v.to_string()).await?;
        Ok(())
    }

    /// Sends sound (16 kHz, -1..1), as 20 ms Opus frames. Call it at the
    /// pace the sound is captured.
    pub async fn send_sound(&self, samples: &[f32]) -> Result<()> {
        if !self.connected() {
            return Ok(()); // nothing can go out before the call is up
        }
        self.out.send(samples).await
    }

    /// Whether the call is up (media can flow).
    pub fn connected(&self) -> bool {
        self.state.borrow().as_str() == "connected"
    }

    /// Whether the call has a video track.
    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    /// Sends one video frame: Annex B (start codes), parameter sets in
    /// front of keyframes; `duration` since the last one.
    pub async fn send_video(&self, annex_b: Bytes, duration: Duration) -> Result<()> {
        let Some((t, ssrc)) = &self.video else {
            return Ok(());
        };
        if !self.connected() {
            return Ok(());
        }
        t.sample_writer(*ssrc, H264_PT)
            .write_sample(&Sample {
                data: annex_b,
                duration,
                ..Sample::new(Instant::now())
            })
            .await?;
        Ok(())
    }

    /// Ends the call: `session.close`, a moment for `session.closed`, then
    /// the connection.
    pub async fn close(mut self) {
        let _ = self
            .send(&json!({"type": "session.close", "event_id": "argus-close"}))
            .await;
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(e) = self.events.recv().await {
                if e["type"] == "session.closed" {
                    break;
                }
            }
        })
        .await;
        let _ = self.pc.close().await;
    }
}

/// Opus as both ends use it.
pub(crate) fn opus_codec() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_OPUS.to_owned(),
        clock_rate: 48000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
        rtcp_feedback: vec![],
    }
}

pub(crate) fn register_opus(media: &mut MediaEngine) -> Result<()> {
    media.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: opus_codec(),
            payload_type: OPUS_PT,
        },
        RtpCodecKind::Audio,
    )?;
    Ok(())
}

/// Sound out on an Opus track: 16 kHz in, 20 ms frames out.
pub(crate) struct OpusOut {
    track: Arc<TrackLocalStaticSample>,
    ssrc: u32,
    enc: Mutex<(opus::Encoder, Vec<i16>)>,
}

impl OpusOut {
    pub(crate) fn new(track: Arc<TrackLocalStaticSample>, ssrc: u32) -> Result<Self> {
        let enc = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Voip)?;
        Ok(OpusOut {
            track,
            ssrc,
            enc: Mutex::new((enc, Vec::new())),
        })
    }

    pub(crate) async fn send(&self, samples: &[f32]) -> Result<()> {
        let packets = {
            let mut g = self.enc.lock().unwrap();
            let (enc, pending) = &mut *g;
            pending.extend(samples.iter().map(|s| crate::dooraudio::to_i16(*s)));
            let mut out = Vec::new();
            let mut buf = [0u8; 1500];
            while pending.len() >= FRAME {
                let frame: Vec<i16> = pending.drain(..FRAME).collect();
                let n = enc.encode(&frame, &mut buf)?;
                out.push(Bytes::copy_from_slice(&buf[..n]));
            }
            out
        };
        for p in packets {
            self.track
                .sample_writer(self.ssrc, OPUS_PT)
                .write_sample(&Sample {
                    data: p,
                    duration: Duration::from_millis(20),
                    ..Sample::new(Instant::now())
                })
                .await?;
        }
        Ok(())
    }
}

/// Decodes a remote Opus track to 16 kHz chunks on `tx`, until it ends.
pub(crate) fn decode_track(track: Arc<dyn TrackRemote>, tx: mpsc::UnboundedSender<Vec<f32>>) {
    tokio::spawn(async move {
        let mut dec = match opus::Decoder::new(RATE, opus::Channels::Mono) {
            Ok(d) => d,
            Err(e) => {
                warn!("live call: Opus decoder: {e}");
                return;
            }
        };
        // Up to 120 ms a packet.
        let mut pcm = vec![0i16; RATE as usize / 1000 * 120];
        while let Some(ev) = track.poll().await {
            if let TrackRemoteEvent::OnRtpPacket(p) = ev {
                if p.payload.is_empty() {
                    continue;
                }
                match dec.decode(&p.payload, &mut pcm, false) {
                    Ok(n) => {
                        let s: Vec<f32> = pcm[..n]
                            .iter()
                            .map(|x| crate::dooraudio::from_i16(*x))
                            .collect();
                        if tx.send(s).is_err() {
                            return;
                        }
                    }
                    Err(e) => debug!("live call: Opus: {e}"),
                }
            }
        }
    });
}

/// Turns a camera's frames (length-prefixed NAL units) into what the
/// call's H.264 track takes: Annex B, with the parameter sets in front of
/// each keyframe, and how long since the frame before.
pub struct H264Feed {
    params: Vec<u8>,
    length_size: usize,
    last_pts: Option<i64>,
    started: bool,
    buf: Vec<u8>,
}

impl H264Feed {
    /// From the stream's `avcC` (inside its sample entry).
    pub fn new(cfg: &argus_media::VideoConfig) -> Option<H264Feed> {
        let avcc = argus_detect::decode::AvcC::find(&cfg.sample_entry)?;
        Some(H264Feed {
            params: avcc.annex_b(),
            length_size: avcc.length_size,
            last_pts: None,
            started: false,
            buf: Vec::new(),
        })
    }

    /// The SDP `profile-level-id` for `cfg` ("avc1.640033" → "640033").
    pub fn profile_level_id(cfg: &argus_media::VideoConfig) -> String {
        cfg.rfc6381
            .strip_prefix("avc1.")
            .filter(|p| p.len() == 6)
            .unwrap_or("42e01f")
            .to_lowercase()
    }

    /// One frame; None until the first keyframe, or if it doesn't parse.
    pub fn frame(
        &mut self,
        pts_90k: i64,
        keyframe: bool,
        data: &[u8],
    ) -> Option<(Bytes, Duration)> {
        if !self.started && !keyframe {
            return None;
        }
        self.started = true;
        argus_detect::decode::to_annex_b(data, self.length_size, &mut self.buf)?;
        let mut out = Vec::with_capacity(self.buf.len() + self.params.len());
        if keyframe {
            out.extend_from_slice(&self.params);
        }
        out.extend_from_slice(&self.buf);
        let d = match self.last_pts.replace(pts_90k) {
            Some(p) if pts_90k > p => {
                Duration::from_micros(((pts_90k - p) * 1_000_000 / 90_000) as u64)
            }
            _ => Duration::from_millis(66),
        };
        Some((Bytes::from(out), d))
    }
}
