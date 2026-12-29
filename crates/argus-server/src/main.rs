use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use argus_server::config::Config;
use argus_server::live::{Live, LiveStream};
use argus_server::recorder;
use argus_server::{http, reolink, s3, timearg, triggers};
use argus_store::{ChunkWriter, Index, Uploader, upload};
use clap::{Parser, Subcommand};
use tracing::{info, warn};

#[derive(Parser)]
#[command(version, about = "Argus NVR server")]
struct Args {
    /// Path to argus.toml.
    #[arg(short, long, default_value = "argus.toml", global = true)]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Record, upload and manage local disk (the default).
    Run,
    /// Manage events (periods worth keeping at full resolution).
    #[command(subcommand)]
    Event(EventCommand),
    /// Argus's Zigbee network: see who's on it, or let new devices join.
    #[command(subcommand)]
    Zigbee(ZigbeeCommand),
    /// The doorbell's speaker, over Reolink's own protocol (port 9000).
    #[command(subcommand)]
    Doorbell(DoorbellCommand),
    /// Exit 0 if the server from this config answers /healthz (for Docker's
    /// HEALTHCHECK; the image has no curl).
    Healthcheck,
}

#[derive(Subcommand)]
enum EventCommand {
    /// Mark a period on one camera as an event.
    Add {
        #[arg(long)]
        camera: String,
        /// Start: RFC 3339 (2026-11-16T21:30:00Z), Unix ms, or now[-+]N[smh].
        #[arg(long, allow_hyphen_values = true)]
        from: String,
        /// End, in the same formats.
        #[arg(long, allow_hyphen_values = true)]
        to: String,
        #[arg(long, default_value = "manual")]
        label: String,
    },
    /// Read each camera's motion/AI detections for a while and print what
    /// they report, without recording or storing anything.
    Watch {
        #[arg(long, default_value_t = 10)]
        seconds: u64,
    },
}

#[derive(Subcommand)]
enum DoorbellCommand {
    /// Log in and ask what audio the speaker takes. Plays nothing.
    Ability {
        #[arg(long, default_value = "doorbell")]
        camera: String,
    },
    /// Record the doorbell's mic for a while and print its level. Plays
    /// nothing.
    Listen {
        #[arg(long, default_value = "doorbell")]
        camera: String,
        #[arg(long, default_value_t = 4)]
        seconds: u64,
        /// Save the recording here (WAV).
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Open a GPT-Live call with the doorbell's video (and its mic), ask
    /// the model something, and print what it says. Plays nothing at the
    /// door; the video goes to OpenAI for the length of the call.
    LiveTest {
        #[arg(long, default_value = "doorbell")]
        camera: String,
        #[arg(long, default_value_t = 20)]
        seconds: u64,
        #[arg(
            long,
            default_value = "Describe briefly what you can see in the video."
        )]
        ask: String,
        /// Send no video.
        #[arg(long)]
        no_video: bool,
        /// Use the door greeter's own session (greeting, tools), answering
        /// its tool calls with a plain "done".
        #[arg(long)]
        greeter: bool,
    },
    /// Play a sound out of the doorbell while recording its mic, and say
    /// how the mic behaved. MAKES A SOUND AT THE DOOR.
    TalkTest {
        #[arg(long, default_value = "doorbell")]
        camera: String,
        /// Say this (OpenAI speech, with the key from Set up) instead of
        /// the beeps and sweep.
        #[arg(long)]
        say: Option<String>,
        /// Set the speaker's volume (0-100) for the test, then put it back.
        #[arg(long)]
        volume: Option<u32>,
        /// Where the recordings go (default ~/argus-captures/DATE/talk-test-TIME).
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ZigbeeCommand {
    /// The bridge and every device, from the broker.
    Status,
    /// Let new devices join for a while (put them in pairing mode now).
    Pair {
        #[arg(long, default_value_t = 120)]
        seconds: u32,
    },
    /// Stop new devices joining.
    StopPairing,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,retina=warn".into()),
        )
        .init();
    let args = Args::parse();
    let cfg = Config::load(&args.config)?;
    match args.command.unwrap_or(Command::Run) {
        Command::Run => run(cfg).await,
        Command::Healthcheck => healthcheck(&cfg).await,
        Command::Event(EventCommand::Add {
            camera,
            from,
            to,
            label,
        }) => {
            if !cfg.cameras.iter().any(|c| c.name == camera) {
                warn!("camera {camera:?} is not in the config");
            }
            let now = upload::now_ms();
            let (from, to) = (timearg::parse(&from, now)?, timearg::parse(&to, now)?);
            let index = Index::open(&cfg.storage.root.join("index.sqlite"))?;
            let id = index.add_event(&camera, from, to, "cli", &label)?;
            println!("event {id}: {camera} {from}..{to} ms ({label})");
            Ok(())
        }
        Command::Event(EventCommand::Watch { seconds }) => watch(&cfg, seconds).await,
        Command::Zigbee(c) => zigbee_cli(&cfg, c).await,
        Command::Doorbell(c) => doorbell_cli(&cfg, c).await,
    }
}

/// The host, user and password of a Reolink camera in the config.
fn reolink_login(cfg: &Config, camera: &str) -> Result<(String, String, String)> {
    let cam = cfg
        .cameras
        .iter()
        .find(|c| c.name == camera)
        .with_context(|| format!("no camera {camera:?} in the config"))?;
    let ev = cam
        .reolink_events()?
        .with_context(|| format!("{camera} isn't a Reolink camera"))?;
    let host = ev
        .base
        .host_str()
        .context("the camera has no host")?
        .to_owned();
    Ok((host, ev.user, ev.password))
}

async fn doorbell_cli(cfg: &Config, cmd: DoorbellCommand) -> Result<()> {
    use argus_server::baichuan::Conn;
    match cmd {
        DoorbellCommand::Ability { camera } => {
            let (host, user, password) = reolink_login(cfg, &camera)?;
            let mut c = Conn::login(&host, &user, &password).await?;
            println!(
                "logged in to {camera} ({host}), encryption {:?}",
                match c.crypto() {
                    argus_server::baichuan::Crypto::Aes(_) => "AES",
                    argus_server::baichuan::Crypto::Xor => "XOR",
                    argus_server::baichuan::Crypto::None => "none",
                }
            );
            let f = c.talk_ability().await?;
            println!("{f:#?}");
            Ok(())
        }
        DoorbellCommand::LiveTest {
            camera,
            seconds,
            ask,
            no_video,
            greeter,
        } => {
            let cam = cfg
                .cameras
                .iter()
                .find(|c| c.name == camera)
                .with_context(|| format!("no camera {camera:?}"))?;
            let url = cam
                .streams
                .get("sub")
                .or_else(|| cam.streams.get("main"))
                .context("the camera has no stream")?
                .clone();
            let voice =
                argus_server::voice::Voice::open(&cfg.storage.root, argus_server::voice::API_URL)?;
            let key = voice
                .settings()
                .api_key
                .context("no OpenAI key in Set up")?;
            // The stream's video config first, for the SDP.
            let (tx, mut src) = tokio::sync::mpsc::channel(256);
            let ingest = tokio::spawn(async move { argus_ingest::run(&url, tx).await });
            let mut vcfg = None;
            let mut early = Vec::new();
            while vcfg.is_none() {
                match tokio::time::timeout(Duration::from_secs(10), src.recv()).await {
                    Ok(Some(argus_ingest::SourceEvent::Config(c))) => vcfg = Some(c),
                    Ok(Some(e)) => early.push(e),
                    _ => bail!("no video from {camera}"),
                }
            }
            let vcfg = vcfg.unwrap();
            let video = (!no_video).then(|| argus_server::livecall::VideoIn {
                profile_level_id: argus_server::livecall::H264Feed::profile_level_id(&vcfg),
            });
            let session = if greeter {
                let g = argus_server::greeter::Settings::default();
                argus_server::greeter::live_session(
                    &g,
                    &voice.settings(),
                    argus_server::greeter::instructions(&g, None, false),
                    false,
                )
            } else {
                serde_json::json!({
                    "model": argus_server::voice::LIVE_MODEL,
                    "instructions": "You are testing a doorbell camera link. Answer in one or two short sentences.",
                    "input": [{"role": "developer", "content": [{"type": "input_text", "text": ask}]}],
                })
            };
            let http = reqwest::Client::new();
            let mut call = argus_server::livecall::LiveCall::open(
                &http,
                argus_server::voice::API_URL,
                &key,
                &session,
                video,
            )
            .await?;
            println!("session {} (video: {})", call.id, call.has_video());
            let mut feed = argus_server::livecall::H264Feed::new(&vcfg).context("no avcC")?;
            let end = tokio::time::Instant::now() + Duration::from_secs(seconds);
            let mut said = String::new();
            let mut frames = 0u32;
            let mut heard = 0usize;
            let silence = vec![0f32; 320];
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(end) => break,
                    _ = tick.tick() => { call.send_sound(&silence).await?; }
                    e = src.recv() => match e {
                        Some(argus_ingest::SourceEvent::Frame(f)) => {
                            if let Some((b, d)) = feed.frame(f.pts_90k, f.keyframe, &f.data) {
                                call.send_video(b, d).await?;
                                frames += 1;
                            }
                        }
                        Some(_) => {}
                        None => bail!("the camera stream ended"),
                    },
                    s = call.sound.recv() => { heard += s.map_or(0, |s| s.len()); }
                    e = call.events.recv() => {
                        let Some(e) = e else { break };
                        let t = e["type"].as_str().unwrap_or("");
                        match t {
                            "session.output_transcript.delta" => said.push_str(e["delta"].as_str().unwrap_or("")),
                            "error" => println!("error: {}", e["error"]),
                            "response.event" => {
                                let ev = &e["event"];
                                if ev["type"] == "response.output_item.done" && ev["item"]["type"] == "function_call" {
                                    println!("tool {} {}", ev["item"]["name"], ev["item"]["arguments"]);
                                    call.send(&serde_json::json!({"type": "response.item.create", "event_id": format!("o-{}", ev["item"]["call_id"].as_str().unwrap_or("")),
                                        "item": {"type": "function_call_output", "call_id": ev["item"]["call_id"], "output": "{\"face\":\"clear\",\"advice\":\"Their face is clearly in view: no need to ask.\"}"}})).await?;
                                } else if ev["type"] == "response.completed" {
                                    call.send(&serde_json::json!({"type": "response.create", "event_id": format!("g-{}", frames)})).await?;
                                }
                            }
                            "session.input_transcript.delta" | "session.usage.updated" => {}
                            _ => println!("event {t}"),
                        }
                    }
                }
            }
            drop(early);
            println!(
                "sent {frames} video frames; heard {:.1} s of its voice",
                heard as f32 / 16_000.0
            );
            println!("it said: {}", said.trim());
            call.close().await;
            ingest.abort();
            Ok(())
        }
        DoorbellCommand::Listen {
            camera,
            seconds,
            out,
        } => {
            let cam = cfg
                .cameras
                .iter()
                .find(|c| c.name == camera)
                .with_context(|| format!("no camera {camera:?}"))?;
            let url = cam
                .streams
                .get("sub")
                .or_else(|| cam.streams.get("main"))
                .context("the camera has no stream")?
                .clone();
            let mut rx = argus_server::doortest::listen(url);
            let end = tokio::time::Instant::now() + Duration::from_secs(seconds);
            let mut all = Vec::new();
            while let Ok(Some((_, s))) = tokio::time::timeout_at(end, rx.recv()).await {
                all.extend(s);
            }
            println!(
                "{:.1} s of audio at 16 kHz, level {:.1} dB",
                all.len() as f32 / 16_000.0,
                argus_server::dooraudio::db(&all)
            );
            if let Some(p) = out {
                argus_server::doortest::write_wav(&p, 16_000, &all)?;
            }
            Ok(())
        }
        DoorbellCommand::TalkTest {
            camera,
            say,
            volume,
            out,
        } => {
            let (host, user, password) = reolink_login(cfg, &camera)?;
            let cam = cfg
                .cameras
                .iter()
                .find(|c| c.name == camera)
                .expect("found above");
            let stream_url = cam
                .streams
                .get("sub")
                .or_else(|| cam.streams.get("main"))
                .context("the camera has no stream")?
                .clone();
            let sound = match &say {
                Some(text) => {
                    let v = argus_server::voice::Voice::open(
                        &cfg.storage.root,
                        argus_server::voice::API_URL,
                    )?;
                    let s = v.settings();
                    let key = s.api_key.context("no OpenAI key in Set up")?;
                    argus_server::doortest::speech(
                        argus_server::voice::API_URL,
                        &key,
                        &s.voice,
                        text,
                    )
                    .await?
                }
                None => argus_server::doortest::test_sound(),
            };
            let out = out.unwrap_or_else(|| {
                let now = chrono::Local::now();
                PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
                    .join("argus-captures")
                    .join(now.format("%Y-%m-%d").to_string())
                    .join(format!("talk-test-{}", now.format("%H%M%S")))
            });
            let ev = cam.reolink_events()?.context("not a Reolink camera")?;
            let mut api = argus_server::reolink::Client::new(&ev.base, &ev.user, &ev.password)?;
            let before = match volume {
                Some(v) => {
                    let b = api.volume().await?;
                    api.set_volume(v).await?;
                    println!("speaker volume {b} -> {v} for the test");
                    Some(b)
                }
                None => None,
            };
            let r = argus_server::doortest::run(argus_server::doortest::TalkTest {
                host: &host,
                user: &user,
                password: &password,
                stream_url,
                sound,
                out: &out,
            })
            .await;
            if let Some(b) = before {
                api.set_volume(b).await?;
                println!("speaker volume back to {b}");
            }
            let report = r?;
            std::fs::write(out.join("report.txt"), &report)?;
            print!("{report}");
            println!("recordings in {}", out.display());
            Ok(())
        }
    }
}

async fn zigbee_cli(cfg: &Config, cmd: ZigbeeCommand) -> Result<()> {
    use argus_server::zigbee::Zigbee;
    let zc = cfg.zigbee.as_ref().context("no [zigbee] section")?;
    let (z, task) = Zigbee::connect(zc);
    // Retained messages (bridge state, devices) arrive right after connecting.
    let mut changes = z.changes();
    let wait = async {
        loop {
            if changes.changed().await.is_err() {
                return;
            }
            let b = z.bridge();
            if b.online && b.version.is_some() {
                tokio::time::sleep(Duration::from_millis(500)).await;
                return;
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .is_err()
    {
        anyhow::bail!(
            "no answer from Zigbee2MQTT through Argus's broker on {} (are Argus and Zigbee2MQTT running?)",
            zc.broker
        );
    }
    match cmd {
        ZigbeeCommand::Status => {
            let b = z.bridge();
            println!(
                "Zigbee2MQTT {} on channel {}, pairing {}",
                b.version.as_deref().unwrap_or("?"),
                b.channel.map_or("?".into(), |c| c.to_string()),
                if b.permit_join { "on" } else { "off" },
            );
            let devices = z.devices();
            if devices.is_empty() {
                println!("no devices yet: run `argus zigbee pair`, then put one in pairing mode");
            }
            for d in devices {
                println!(
                    "{}  {:<24} {} {} ({}){}",
                    d.ieee,
                    d.name,
                    d.vendor.as_deref().unwrap_or("?"),
                    d.model.as_deref().unwrap_or("?"),
                    match d.available {
                        Some(true) => "online",
                        Some(false) => "offline",
                        None => "unknown",
                    },
                    if d.interview_completed {
                        ""
                    } else {
                        ", still pairing"
                    },
                );
            }
        }
        ZigbeeCommand::Pair { seconds } => {
            z.permit_join(seconds)?;
            println!(
                "pairing on for {}s; watch with `argus zigbee status`",
                seconds.min(254)
            );
        }
        ZigbeeCommand::StopPairing => {
            z.permit_join(0)?;
            println!("pairing off");
        }
    }
    // Let the request go out before the connection drops.
    tokio::time::sleep(Duration::from_millis(500)).await;
    task.abort();
    Ok(())
}

async fn watch(cfg: &Config, seconds: u64) -> Result<()> {
    let mut tasks = Vec::new();
    for cam in &cfg.cameras {
        let Some(ev) = cam.reolink_events()? else {
            println!("{}: no camera events configured", cam.name);
            continue;
        };
        let name = cam.name.clone();
        let mut client = reolink::Client::new(&ev.base, &ev.user, &ev.password)?;
        tasks.push(tokio::spawn(async move {
            let end = tokio::time::Instant::now() + Duration::from_secs(seconds);
            let mut polls = 0;
            let mut seen = std::collections::BTreeSet::new();
            let mut supported = Vec::new();
            let mut error = None;
            while tokio::time::Instant::now() < end {
                match client.detections().await {
                    Ok(d) => {
                        polls += 1;
                        supported = d.supported.clone();
                        seen.extend(d.active());
                    }
                    Err(e) => {
                        error = Some(format!("{e:#}"));
                        break;
                    }
                }
                tokio::time::sleep(ev.poll).await;
            }
            client.logout().await;
            match error {
                Some(e) => println!("{name}: unavailable: {e}"),
                None => println!(
                    "{name}: {polls} polls, AI types supported: {supported:?}, active during watch: {seen:?}"
                ),
            }
        }));
    }
    for t in tasks {
        t.await?;
    }
    Ok(())
}

async fn healthcheck(cfg: &Config) -> Result<()> {
    let h = cfg.http.as_ref().context("no [http] section to check")?;
    let mut addr = h.listen;
    if addr.ip().is_unspecified() {
        addr.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
    }
    let resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()?
        .get(format!("http://{addr}/healthz"))
        .send()
        .await?;
    anyhow::ensure!(resp.status().is_success(), "healthz: {}", resp.status());
    Ok(())
}

async fn run(cfg: Config) -> Result<()> {
    std::fs::create_dir_all(&cfg.storage.root)
        .with_context(|| format!("creating {}", cfg.storage.root.display()))?;
    let index = Arc::new(Mutex::new(Index::open(
        &cfg.storage.root.join("index.sqlite"),
    )?));

    let mut ingest = Vec::new();
    let mut recorders = Vec::new();
    let mut live = Live::default();
    for cam in &cfg.cameras {
        for (stream, source) in &cam.streams {
            let out = live.add(LiveStream::new(&cam.name, stream, 1024));
            let rx = out.subscribe();
            let writer = ChunkWriter::new(
                &cfg.storage.root,
                &cam.name,
                stream,
                cfg.storage.chunk_seconds,
                index.clone(),
            );
            recorders.push(tokio::task::spawn_blocking(move || {
                recorder::record(rx, writer)
            }));
            ingest.push(tokio::spawn(recorder::supervise(
                cam.name.clone(),
                stream.clone(),
                source.clone(),
                out,
            )));
        }
    }
    let keep = Arc::new(argus_server::storage::Keep::open(&cfg.storage.root)?);
    info!(streams = ingest.len(), root = %cfg.storage.root.display(), "recording");
    let live = Arc::new(live);
    // The floor plan: served over HTTP, and where detections are placed.
    let plan_store = Some(Arc::new(argus_server::plan::PlanStore::open(
        &cfg.storage.root,
    )?));
    // What counts as an event on each camera (kinds, zones, limits), set
    // in the app.
    let zones = Arc::new(argus_server::zones::Zones::open(&cfg.storage.root)?);
    // Stills when an event starts, from the camera's Snap API (or its video,
    // while that fails) on a session of its own: for the camera's events and for Argus's.
    let mut still_starters: std::collections::HashMap<String, argus_server::detect::OnEvent> =
        Default::default();
    let rt = tokio::runtime::Handle::current();
    for cam in &cfg.cameras {
        let Some(ev) = cam.reolink_events()? else {
            continue;
        };
        if !ev.stills {
            continue;
        }
        let snaps: Arc<dyn argus_server::stills::StillSource> =
            Arc::new(argus_server::stills::VideoBacked::new(
                &cam.name,
                Arc::new(argus_server::stills::ReolinkSnaps::new(
                    reolink::Client::new(&ev.base, &ev.user, &ev.password)?,
                )),
                live.clone(),
            ));
        let store = argus_server::stills::StillStore::new(&cfg.storage.root);
        let name = cam.name.clone();
        let rt = rt.clone();
        still_starters.insert(
            cam.name.clone(),
            Arc::new(move |id| {
                rt.spawn(argus_server::stills::capture(
                    store.clone(),
                    snaps.clone(),
                    name.clone(),
                    id,
                    &argus_server::stills::OFFSETS_MS,
                ));
            }),
        );
    }
    // Snapshots on request (calibration), on a session of their own.
    let mut snapshots: std::collections::HashMap<
        String,
        Arc<dyn argus_server::stills::StillSource>,
    > = Default::default();
    for cam in &cfg.cameras {
        if let Some(ev) = cam.reolink_events()? {
            snapshots.insert(
                cam.name.clone(),
                Arc::new(argus_server::stills::VideoBacked::new(
                    &cam.name,
                    Arc::new(argus_server::stills::ReolinkSnaps::new(
                        reolink::Client::new(&ev.base, &ev.user, &ev.password)?,
                    )),
                    live.clone(),
                )),
            );
        }
    }
    // Faces: the library, and a look at who it is when something happens
    // at a face camera (on the detection GPU, or the CPU without one).
    let face_device = match &cfg.detect {
        Some(d) => d.device()?,
        None => argus_detect::model::Device::Cpu,
    };
    let faces = argus_server::faces::Faces::open(&cfg.storage.root, face_device)?;
    let voices = argus_server::voices::Voices::open(&cfg.storage.root)?;
    for (name, source) in &snapshots {
        faces.add_source(name, source.clone());
        // The main stream's last seconds, so a face check can look back
        // (a few MB a camera; which cameras look for faces can change).
        if let Some(stream) = live.get(name, "main").or_else(|| live.get(name, "sub")) {
            faces.add_recent(name, argus_server::recent::RecentVideo::spawn(stream));
        }
        let faces = faces.clone();
        let name = name.clone();
        let stills = still_starters.remove(&name);
        still_starters.insert(
            name.clone(),
            Arc::new(move |id| {
                if let Some(f) = &stills {
                    f(id);
                }
                faces.on_event(&name, id);
            }),
        );
    }
    let mut detect_events = std::collections::HashSet::new();
    let latest_finds = Arc::new(argus_server::detect::Latest::default());
    let mut detector = None;
    if let Some(d) = &cfg.detect {
        let mut tracking = argus_server::detect::Tracking::new(index.clone(), plan_store.clone())
            .with_zones(zones.clone());
        for c in &cfg.cameras {
            if d.cameras.is_empty() || d.cameras.contains(&c.name) {
                let mode = c.detect_mode()?;
                if mode == argus_server::detect::Mode::Events && d.model.is_some() {
                    detect_events.insert(c.name.clone());
                }
                tracking.camera(
                    &c.name,
                    mode,
                    c.hold(),
                    still_starters.get(&c.name).cloned(),
                );
            }
        }
        let cameras: Vec<String> = cfg
            .cameras
            .iter()
            .filter(|c| d.cameras.is_empty() || d.cameras.contains(&c.name))
            .filter(|c| live.get(&c.name, &d.stream).is_some())
            .map(|c| c.name.clone())
            .collect();
        if d.model.is_some() {
            // A zone drawn on one of these hands its events to Argus.
            zones.set_detecting(cameras.iter().cloned());
        }
        info!(cameras = cameras.len(), stream = %d.stream, fps = d.fps, "detection: decoding");
        let model = match &d.model {
            Some(path) => Some(argus_server::detect::ModelSpec {
                path: path.clone(),
                device: d.device()?,
                threshold: d.threshold,
                pose: d.pose.clone(),
            }),
            None => None,
        };
        argus_server::detect::set_report_every(d.log_seconds);
        detector = Some(argus_server::detect::spawn(
            live.clone(),
            &d.stream,
            &cameras,
            d.fps,
            model,
            tracking,
            latest_finds.clone(),
        ));
    }

    let mut background = Vec::new();
    let zigbee = match &cfg.zigbee {
        Some(zc) => {
            if zc.coordinator.is_some() {
                let dir = zc.z2m_dir(&cfg.storage.root);
                match argus_server::zigbee::prepare_z2m(&dir, zc)? {
                    argus_server::zigbee::Prepared::Written => {
                        info!(dir = %dir.display(), "zigbee: wrote Zigbee2MQTT's configuration")
                    }
                    argus_server::zigbee::Prepared::Updated => warn!(
                        dir = %dir.display(),
                        "zigbee: updated Zigbee2MQTT's configuration; restart Zigbee2MQTT to use it"
                    ),
                    argus_server::zigbee::Prepared::Unchanged => {}
                }
            }
            let z = argus_server::zigbee::Zigbee::serve(zc, &cfg.storage.root)?;
            info!(
                coordinator = zc.coordinator.as_deref().unwrap_or("(set up by hand)"),
                "zigbee: following Zigbee2MQTT"
            );
            Some(z)
        }
        None => None,
    };
    let sensors = match &zigbee {
        Some(z) => {
            let scfg = cfg.sensors.clone().unwrap_or_default();
            let s = argus_server::sensors::Sensors::open(z.clone(), &cfg.storage.root, scfg)?;
            background.push(s.spawn());
            Some(s)
        }
        None => None,
    };
    if let Some(h) = &cfg.http {
        let listener = tokio::net::TcpListener::bind(h.listen)
            .await
            .with_context(|| format!("listening on {}", h.listen))?;
        let devices = Arc::new(argus_server::devices::Devices::open(&cfg.storage.root)?);
        {
            // Last-used times are kept in memory; write them out now and then.
            let devices = devices.clone();
            background.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(300));
                loop {
                    tick.tick().await;
                    if let Err(e) = devices.flush() {
                        warn!("saving devices: {e:#}");
                    }
                }
            }));
        }
        // Notifications, alert rules and the daily brief.
        let default_alerts = argus_server::config::AlertsConfig::default();
        let acfg = cfg.alerts.as_ref().unwrap_or(&default_alerts);
        let tz: chrono_tz::Tz = acfg
            .timezone
            .parse()
            .map_err(|e| anyhow::anyhow!("[alerts] timezone {:?}: {e}", acfg.timezone))?;
        let alerts = Arc::new(argus_server::alerts_api::AlertsState {
            rules: Arc::new(argus_server::alerts::RuleStore::open(&cfg.storage.root)?),
            notifier: Arc::new(argus_server::push::Notifier::new(
                &cfg.storage.root,
                acfg.ntfy.as_ref(),
                h.public_url.clone(),
                acfg.contact.clone(),
            )?),
            briefs: Arc::new(argus_server::brief::BriefStore::open(&cfg.storage.root)?),
            tz,
            brief_time: acfg.brief_time.clone(),
            brief_enabled: acfg.brief,
        });
        // The garage door (with Zigbee), set up in the app.
        let garage = match &zigbee {
            Some(z) => {
                let g = argus_server::garage::Garage::open(
                    argus_server::garage::Wiring {
                        zigbee: z.clone(),
                        latest: latest_finds.clone(),
                        detector: detector.clone(),
                        notifier: Some(alerts.notifier.clone()),
                        snapshots: snapshots.clone(),
                        cameras: cfg.cameras.iter().map(|c| c.name.clone()).collect(),
                        tz,
                    },
                    &cfg.storage.root,
                )?;
                background.push(g.spawn());
                Some(g)
            }
            None => None,
        };
        // The family calendar, kept in Google.
        let calendar = Arc::new(argus_server::calendar::Calendars::open(
            &cfg.storage.root,
            argus_server::calendar::Google::default(),
        )?);
        background.push(calendar.clone().spawn());
        // The household, its lists and reminders.
        let home = Arc::new(argus_server::home::Home::open(
            &cfg.storage.root,
            cfg.cameras.iter().map(|c| c.name.clone()).collect(),
            argus_server::weather::Client::default(),
        )?);
        faces.set_home(home.clone());
        voices.set_home(home.clone());
        // The voice model is small (30 MB): fetch it now, not when someone
        // first tries to teach their voice.
        voices.ensure_model();
        let lists = Arc::new(argus_server::lists::Lists::open(
            &cfg.storage.root,
            chrono::Utc::now().timestamp_millis(),
        )?);
        let reminders = Arc::new(argus_server::reminders::Reminders::open(
            &cfg.storage.root,
            tz,
        )?);
        background.push(reminders.clone().spawn(
            Some(alerts.notifier.clone()),
            Some(devices.clone()),
            Some(home.clone()),
        ));
        // Doorbell presses, straight from the doorbell camera.
        let doorbell = Arc::new(argus_server::doorbell::Doorbell::default());
        let voice = Arc::new(argus_server::voice::Voice::open(
            &cfg.storage.root,
            argus_server::voice::API_URL,
        )?);
        // Answering the door through the doorbell's speaker.
        let greeter = argus_server::greeter::Greeter::open(&cfg.storage.root)?;
        {
            let mut apis = std::collections::HashMap::new();
            for cam in &cfg.cameras {
                if let Some(ev) = cam.reolink_events()? {
                    apis.insert(cam.name.clone(), (ev.base, ev.user, ev.password));
                }
            }
            greeter.wire(argus_server::greeter::Wiring {
                live: live.clone(),
                voice: voice.clone(),
                faces: Some(faces.clone()),
                home: home.clone(),
                notifier: Some(alerts.notifier.clone()),
                snapshots: snapshots.clone(),
                apis: apis.clone(),
                events_dir: cfg.storage.root.join("events"),
                tz,
                api_url: argus_server::voice::API_URL.into(),
            });
            background.push(doorbell.clone().spawn(
                home.clone(),
                apis,
                argus_server::doorbell::Ring {
                    index: index.clone(),
                    notifier: Some(alerts.notifier.clone()),
                    stills: still_starters.clone(),
                    faces: Some(faces.clone()),
                    home: Some(home.clone()),
                    greeter: Some(greeter.clone()),
                },
            ));
        }
        let state = http::AppState {
            live: live.clone(),
            token: h.token.as_deref().map(Arc::from),
            web_root: h.web_root.clone().map(Arc::new),
            recordings: Some(http::Recordings {
                index: index.clone(),
                root: Arc::new(cfg.storage.root.clone()),
                remote: match &cfg.s3 {
                    Some(s3cfg) => Some(s3::connect(s3cfg)?),
                    None => None,
                },
                local_budget: cfg.storage.local_budget_bytes(),
                keep: Some(keep.clone()),
            }),
            devices: Some(devices),
            plan: plan_store.clone(),
            agent: cfg.agent.as_ref().map(|a| {
                Arc::new(argus_server::agent::AgentHandle::new(
                    a,
                    &cfg.storage.root,
                    tz,
                ))
            }),
            alerts: Some(alerts.clone()),
            snapshots: Some(Arc::new(snapshots.clone())),
            zigbee: zigbee.clone(),
            sensors: sensors.clone(),
            garage,
            home: Some(home),
            calendar: Some(calendar),
            lists: Some(lists),
            reminders: Some(reminders),
            voice: Some(voice),
            doorbell: Some(doorbell),
            greeter: Some(greeter),
            faces: Some(faces.clone()),
            voices: Some(voices.clone()),
            zones: Some(zones.clone()),
            assistants: Some(Arc::new(argus_server::assistants::Assistants::open(
                &cfg.storage.root,
            )?)),
            wake: Some(Arc::new(argus_server::wake::Wake::open(
                &cfg.storage.root,
                argus_server::wake::RELEASES_URL,
            )?)),
            public_url: h
                .public_url
                .as_deref()
                .map(|u| Arc::from(u.trim_end_matches('/'))),
        };
        // Stills as models see them, and what each camera looks at.
        let model_stills = argus_server::stills::StillStore::new(&cfg.storage.root)
            .with_model_edge(
                cfg.agent
                    .as_ref()
                    .map_or(argus_server::stills::MODEL_EDGE, |a| a.still_max_edge),
            );
        let contexts: std::collections::HashMap<String, String> = cfg
            .cameras
            .iter()
            .filter_map(|c| Some((c.name.clone(), c.context.clone()?.trim().to_owned())))
            .filter(|(_, c)| !c.is_empty())
            .collect();
        // Event summaries, if a model is set up.
        if let (Some(handle), Some(ac)) = (&state.agent, &cfg.agent)
            && handle.agent.is_ok()
            && ac.summaries
        {
            let worker = argus_server::summaries::Worker {
                agent: handle.clone(),
                index: index.clone(),
                plan: state.plan.clone(),
                stills: model_stills.clone(),
                opted_out: cfg
                    .cameras
                    .iter()
                    .filter(|c| !c.summarize())
                    .map(|c| c.name.clone())
                    .collect(),
                gap_ms: ac.summary_gap_seconds as i64 * 1000,
                camera_gap_ms: cfg
                    .cameras
                    .iter()
                    .filter_map(|c| Some((c.name.clone(), c.summary_gap_seconds()? as i64 * 1000)))
                    .collect(),
                contexts: contexts.clone(),
                paused_until: 0,
                tz,
            };
            info!(gap_s = ac.summary_gap_seconds, "summarising events");
            background.push(tokio::spawn(worker.run()));
        }
        let mut engine = argus_server::alerts::Engine::new(
            alerts.rules.clone(),
            index.clone(),
            alerts.notifier.clone(),
            state.agent.clone(),
            model_stills,
            tz,
        );
        engine.contexts = contexts;
        background.push(tokio::spawn(engine.run()));
        // Spend notices, if a model is set up.
        if let Some(h) = &state.agent
            && h.agent.is_ok()
        {
            background.push(tokio::spawn(argus_server::spend::watch(
                h.clone(),
                alerts.notifier.clone(),
            )));
        }
        if alerts.brief_enabled {
            info!(at = %alerts.brief_time, timezone = %tz.name(), "daily brief");
            background.push(tokio::spawn(argus_server::brief::schedule(
                state.agent.clone(),
                index.clone(),
                alerts.briefs.clone(),
                alerts.notifier.clone(),
                alerts.brief_time.clone(),
                tz,
            )));
        }
        info!(listen = %h.listen, auth = h.token.is_some(), version = http::VERSION,
          "HTTP API and live view");
        background.push(tokio::spawn(async move {
            if let Err(e) = http::serve(listener, state).await {
                warn!("HTTP server stopped: {e}");
            }
        }));
    }
    for cam in &cfg.cameras {
        let Some(ev) = cam.reolink_events()? else {
            continue;
        };
        if detect_events.contains(&cam.name) {
            info!(camera = %cam.name, "events from Argus's own detection");
            continue;
        }
        info!(camera = %cam.name, api = %ev.base, labels = ?ev.labels,
              "events from camera detections");
        let client = reolink::Client::new(&ev.base, &ev.user, &ev.password)?;
        let mut t =
            triggers::ReolinkTriggers::new(&cam.name, client, ev.hold, ev.labels, index.clone());
        if let Some(start) = still_starters.get(&cam.name).cloned() {
            t = t.on_start(move |id| start(id));
        }
        t = t.with_zones(zones.clone());
        background.push(tokio::spawn(t.run(ev.poll)));
    }

    if let Some(s3cfg) = &cfg.s3 {
        let store = s3::connect(s3cfg)?;
        let uploader = Uploader::new(
            store,
            index.clone(),
            &cfg.storage.root,
            &s3cfg.prefix,
            cfg.stream_policies(),
            s3cfg.max_upload_mbps,
        );
        info!(bucket = %s3cfg.bucket, prefix = %s3cfg.prefix,
              max_mbps = s3cfg.max_upload_mbps, "uploading");
        background.push(tokio::spawn(async move {
            if let Err(e) = uploader.run().await {
                warn!("uploader stopped: {e:#}");
            }
        }));
    }
    {
        let budget = cfg.storage.local_budget_bytes();
        let (index, root, cfg) = (index.clone(), cfg.storage.root.clone(), Arc::new(cfg));
        let cameras: Vec<String> = cfg.cameras.iter().map(|c| c.name.clone()).collect();
        let thinner = Arc::new(Mutex::new(upload::Thinner::default()));
        background.push(tokio::spawn(async move {
            loop {
                let (index, root, cfg) = (index.clone(), root.clone(), cfg.clone());
                let (cameras, thinner, days) = (cameras.clone(), thinner.clone(), keep.full_days());
                // Each step takes the index lock on its own, so recorders and
                // the web UI wait for one step at most, never the whole pass.
                let res = tokio::task::spawn_blocking(move || {
                    // Full resolution without events first: it may make
                    // enough room for everything else to stay longer.
                    match thinner.lock().unwrap().pass(
                        &index,
                        &root,
                        &cameras,
                        days,
                        |c, s| cfg.policy(c, s),
                        upload::now_ms(),
                    ) {
                        Ok(ev) if ev.chunks > 0 => info!(
                            chunks = ev.chunks,
                            mb = ev.bytes / 1_000_000,
                            "deleted full resolution footage without events"
                        ),
                        Ok(_) => {}
                        Err(e) => warn!("thinning out full resolution: {e:#}"),
                    }
                    let Some(budget) = budget else {
                        return Ok(upload::Evicted::default());
                    };
                    let ev = upload::evict(
                        &index.lock().unwrap(),
                        &root,
                        budget,
                        |c, s| cfg.policy(c, s),
                        upload::now_ms(),
                    );
                    // Event stills go with their recordings.
                    match argus_server::stills::StillStore::new(&root).expire(&index) {
                        Ok(n) if n > 0 => info!(events = n, "removed old event stills"),
                        Ok(_) => {}
                        Err(e) => warn!("expiring event stills: {e:#}"),
                    }
                    // Detection tracks: kept 30 days (they're small).
                    let month_ago = upload::now_ms() - 30 * 86_400_000;
                    if let Err(e) = index.lock().unwrap().expire_tracks(month_ago) {
                        warn!("expiring detection tracks: {e:#}");
                    }
                    ev
                })
                .await;
                match res {
                    Ok(Ok(ev)) => {
                        if ev.chunks > 0 {
                            info!(
                                chunks = ev.chunks,
                                mb = ev.bytes / 1_000_000,
                                "freed local disk"
                            );
                        }
                        if ev.over_budget > 0 {
                            warn!(
                                over_mb = ev.over_budget / 1_000_000,
                                "over local_budget_gb: the rest is waiting to upload or may still get an event"
                            );
                        }
                    }
                    Ok(Err(e)) => warn!("eviction failed: {e:#}"),
                    Err(e) => warn!("eviction task failed: {e}"),
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }));
    }

    tokio::signal::ctrl_c().await?;
    info!("shutting down, closing open chunks");
    for t in background.iter().chain(&ingest) {
        t.abort();
    }
    for s in live.all() {
        s.close(); // ends each recorder once it has written what it has
    }
    for r in recorders {
        r.await??;
    }
    Ok(())
}
