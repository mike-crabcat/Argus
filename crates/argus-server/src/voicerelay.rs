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
    let mut tick = tokio::time::interval(Duration::from_millis(500));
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
                up.send_sound(&c.samples).await?;
            }
            s = up.sound.recv() => {
                let Some(s) = s else { break };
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
                    _ => { let _ = dc.send_text(&e.to_string()).await; }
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
    info!(
        echo_delay_ms = canceller.delay_us.lock().unwrap().map(|d| d / 1000),
        "voice relay: call over"
    );
    up.close().await;
    let _ = pc.close().await;
    Ok(())
}
