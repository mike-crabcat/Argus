//! Voice calls relayed through Argus, so its echo canceller can take
//! Argus's own voice out of the phone's mic (phones on loudspeaker,
//! iPhones above all, let it through, and it cut Argus off).
//!
//! The browser's offer is answered here instead of by OpenAI. Argus holds
//! two calls: the phone's, and its own to OpenAI ([`LiveCall`], on
//! Realtime or GPT-Live). The phone's mic is decoded, cleaned against what
//! Argus just sent the phone ([`Canceller`], the doorbell's), and sent on;
//! OpenAI's voice goes to the phone and is kept as the canceller's
//! reference. The data channel's events pass through unchanged both ways,
//! so the browser works as it does on a direct call.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use rtc::interceptor::Registry;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::MediaEngine;
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    RTCPeerConnectionState,
};

use crate::dooraudio::{Canceller, EchoSettings, SharedPlayed};
use crate::livecall::{LiveCall, OpusOut, decode_track, opus_codec, register_opus, track};
use crate::recorder::now_us;

struct Handler {
    gathered: mpsc::Sender<()>,
    state: watch::Sender<String>,
    mic: mpsc::UnboundedSender<Vec<f32>>,
    dc: mpsc::UnboundedSender<Arc<dyn DataChannel>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        debug!(%state, "voice relay: phone");
        let _ = self.state.send(state.to_string());
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        if track.kind().await == RtpCodecKind::Audio {
            decode_track(track, self.mic.clone());
        }
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let _ = self.dc.send(dc);
    }
}

/// Answers the phone's `offer`, relaying to `upstream` (already open);
/// returns the SDP answer for the phone. The relay runs until either
/// side hangs up.
pub async fn answer(offer: &str, upstream: LiveCall, echo: EchoSettings) -> Result<String> {
    let mut media = MediaEngine::default();
    register_opus(&mut media)?;
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let (gathered_tx, mut gathered) = mpsc::channel(1);
    let (state_tx, state) = watch::channel("new".to_owned());
    let (mic_tx, mic) = mpsc::unbounded_channel();
    let (dc_tx, dcs) = mpsc::unbounded_channel();
    let pc = PeerConnectionBuilder::new()
        .with_configuration(RTCConfigurationBuilder::new().build())
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_handler(Arc::new(Handler {
            gathered: gathered_tx,
            state: state_tx,
            mic: mic_tx,
            dc: dc_tx,
        }))
        .with_udp_addrs(vec!["0.0.0.0:0"])
        .build()
        .await?;
    let pc: Box<dyn PeerConnection> = Box::new(pc);
    let ssrc = rand::random::<u32>();
    let out_track = Arc::new(track(RtpCodecKind::Audio, &opus_codec(), ssrc)?);
    pc.add_track(out_track.clone() as Arc<dyn TrackLocal>)
        .await?;
    pc.set_remote_description(RTCSessionDescription::offer(offer.to_owned())?)
        .await?;
    let answer = pc.create_answer(None).await?;
    pc.set_local_description(answer).await?;
    let _ = tokio::time::timeout(Duration::from_secs(5), gathered.recv()).await;
    let sdp = pc
        .local_description()
        .await
        .context("no local description")?
        .sdp;
    let out = OpusOut::new(out_track, ssrc)?;
    tokio::spawn(async move {
        if let Err(e) = relay(pc, state, mic, dcs, out, upstream, echo).await {
            warn!("voice relay: {e:#}");
        }
    });
    Ok(sdp)
}

async fn relay(
    pc: Box<dyn PeerConnection>,
    mut state: watch::Receiver<String>,
    mut mic: mpsc::UnboundedReceiver<Vec<f32>>,
    mut dcs: mpsc::UnboundedReceiver<Arc<dyn DataChannel>>,
    out: OpusOut,
    mut up: LiveCall,
    echo: EchoSettings,
) -> Result<()> {
    let played: SharedPlayed = Default::default();
    let mut canceller = Canceller::start(echo, played.clone())?;
    let dc = tokio::time::timeout(Duration::from_secs(15), dcs.recv())
        .await
        .ok()
        .flatten()
        .context("the phone opened no data channel")?;
    let (phone_tx, mut phone) = mpsc::unbounded_channel::<String>();
    let dc2 = dc.clone();
    tokio::spawn(async move {
        while let Some(ev) = dc2.poll().await {
            match ev {
                DataChannelEvent::OnMessage(m) => {
                    if let Ok(t) = String::from_utf8(m.data.to_vec())
                        && phone_tx.send(t).is_err()
                    {
                        return;
                    }
                }
                DataChannelEvent::OnClose => return,
                _ => {}
            }
        }
    });
    info!("voice relay: a call through Argus's echo filter");
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    // When anyone last said or did anything (us), and when the call began:
    // Argus ends a call that has gone quiet or run long, whatever the
    // device does.
    let begun = now_us();
    let mut active = now_us();
    let mut stats = TalkOver::default();
    let mut up_open = false;
    let mut backlog: Vec<String> = Vec::new();
    loop {
        tokio::select! {
            m = mic.recv() => {
                let Some(m) = m else { break };
                canceller.push(now_us(), m);
            }
            c = canceller.out.recv() => {
                let Some(c) = c else { break };
                stats.mic(&c);
                up.send_sound(&c.samples).await?;
            }
            s = up.sound.recv() => {
                let Some(s) = s else { break };
                stats.voice(&s);
                played.lock().unwrap().push(now_us(), &s);
                out.send(&s).await?;
            }
            e = up.events.recv() => {
                let Some(e) = e else { break };
                match e["type"].as_str() {
                    // Argus's own markers, not OpenAI's: not for the phone.
                    Some("argus.open") => {
                        up_open = true;
                        for b in backlog.drain(..) {
                            if let Ok(v) = serde_json::from_str::<Value>(&b) {
                                up.send(&v).await?;
                            }
                        }
                    }
                    Some("argus.closed") => break,
                    _ => {
                        if is_activity(&e) {
                            active = now_us();
                        }
                        stats.event(&e);
                        let _ = dc.send_text(&e.to_string()).await;
                    }
                }
            }
            t = phone.recv() => {
                let Some(t) = t else { break };
                if !up_open {
                    backlog.push(t);
                } else if let Ok(v) = serde_json::from_str::<Value>(&t) {
                    up.send(&v).await?;
                }
            }
            _ = tick.tick() => {
                stats.tick();
                let now = now_us();
                // Only GPT-Live bills a waiting call; a Realtime one may
                // wait (the fridge keeps one ready).
                let live = up.endpoint == crate::livecall::Endpoint::Live;
                if live && now - active > QUIET_US {
                    info!("voice relay: nothing said for a while; hanging up");
                    break;
                }
                if live && now - begun > MAX_US {
                    info!("voice relay: the call ran out of time");
                    break;
                }
                let s = state.borrow_and_update().clone();
                let u = up.state.borrow().clone();
                if ["failed", "closed", "disconnected"].contains(&s.as_str())
                    || ["failed", "closed"].contains(&u.as_str())
                {
                    break;
                }
            }
        }
    }
    let (mic, clean) = stats.levels();
    info!(
        talked_over = stats.overlaps,
        argus_stopped = stats.stopped,
        mic_db_while_argus_talked = mic,
        cleaned_db_while_argus_talked = clean,
        echo_delay_ms = canceller.delay_us.lock().unwrap().map(|d| d / 1000),
        "voice relay: call over"
    );
    up.close().await;
    let _ = pc.close().await;
    Ok(())
}

/// A relayed call with nothing said for this long ends (us).
const QUIET_US: i64 = 90_000_000;
/// ...and none runs longer than this.
const MAX_US: i64 = 15 * 60_000_000;

/// Whether an event from OpenAI is someone talking or Argus working (not
/// usage, rate limits or acknowledgements, which come by themselves).
fn is_activity(e: &Value) -> bool {
    let t = e["type"].as_str().unwrap_or("");
    t.contains("transcript")
        || t.contains("speech_started")
        || t.starts_with("session.delegation")
        || t == "response.event"
        || t == "response.created"
        || t.starts_with("response.function_call")
}

/// What happened when the person talked while Argus did, for the logs:
/// levels in and out of the echo filter while Argus talked, how often the
/// model heard the person over it, and whether Argus stopped. No words
/// are kept.
#[derive(Default)]
struct TalkOver {
    /// When Argus's voice was last audible (us).
    voice_at: i64,
    /// Sums of mic and cleaned dB while Argus talked, and how many frames.
    mic_db: f64,
    clean_db: f64,
    frames: u32,
    overlaps: u32,
    stopped: u32,
    /// An overlap being watched: when, and the levels then.
    open: Option<(i64, f32, f32)>,
    last: (f32, f32),
}

impl TalkOver {
    fn talking(&self) -> bool {
        now_us() - self.voice_at < 300_000
    }

    fn voice(&mut self, s: &[f32]) {
        if s.iter().any(|x| x.abs() > 0.003) {
            self.voice_at = now_us();
        }
    }

    fn mic(&mut self, c: &crate::dooraudio::Cleaned) {
        self.last = (c.mic_db, c.clean_db);
        if self.talking() {
            self.mic_db += c.mic_db as f64;
            self.clean_db += c.clean_db as f64;
            self.frames += 1;
        }
    }

    fn levels(&self) -> (Option<f32>, Option<f32>) {
        if self.frames == 0 {
            return (None, None);
        }
        let n = self.frames as f64;
        (
            Some((self.mic_db / n) as f32),
            Some((self.clean_db / n) as f32),
        )
    }

    /// An event from OpenAI: speech heard while Argus talks is the person
    /// talking over it.
    fn event(&mut self, e: &Value) {
        let heard = match e["type"].as_str() {
            Some("input_audio_buffer.speech_started") => true,
            Some("session.input_transcript.delta") => {
                e["delta"].as_str().is_some_and(|d| !d.trim().is_empty())
            }
            _ => false,
        };
        if heard && self.talking() && self.open.is_none() {
            self.overlaps += 1;
            self.open = Some((now_us(), self.last.0, self.last.1));
            info!(
                mic_db = self.last.0,
                cleaned_db = self.last.1,
                "voice relay: heard the person while Argus talked"
            );
        }
    }

    fn tick(&mut self) {
        let Some((at, ..)) = self.open else { return };
        if !self.talking() {
            self.stopped += 1;
            self.open = None;
            info!(
                after_ms = (now_us() - at) / 1000,
                "voice relay: Argus stopped for them"
            );
        } else if now_us() - at > 3_000_000 {
            self.open = None;
            info!("voice relay: Argus kept talking over them");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_activity;
    use serde_json::json;

    #[test]
    fn usage_updates_dont_keep_a_call_open() {
        for t in [
            "session.usage.updated",
            "rate_limits.updated",
            "session.instructions.appended",
            "session.started",
        ] {
            assert!(!is_activity(&json!({"type": t})), "{t}");
        }
        for t in [
            "session.input_transcript.delta",
            "session.output_transcript.delta",
            "input_audio_buffer.speech_started",
            "conversation.item.input_audio_transcription.completed",
            "response.output_audio_transcript.delta",
            "session.delegation.created",
            "response.event",
        ] {
            assert!(is_activity(&json!({"type": t})), "{t}");
        }
    }
}
