//! Zigbee, through Zigbee2MQTT.
//!
//! Argus owns its own Zigbee network: a network coordinator (an SMLIGHT
//! SLZB-06MG26U on Ethernet) driven by a Zigbee2MQTT sidecar (see
//! `deploy/compose.yaml`), which connects to the MQTT broker inside Argus
//! ([`crate::mqtt`]) on loopback. Argus:
//!
//! * writes Zigbee2MQTT's `configuration.yaml` from `[zigbee]`, so the
//!   coordinator's address lives in `argus.toml` only ([`prepare_z2m`]);
//! * keeps a live list of devices, their state and availability from what
//!   Zigbee2MQTT publishes ([`Zigbee`]);
//! * sends pairing, rename, remove and set requests back.
//!
//! Nothing here talks to any other Zigbee network or to Home Assistant:
//! Zigbee2MQTT's Home Assistant discovery is off.
//!
//! HTTP (see [`http`]): `GET /api/zigbee` lists the bridge, devices,
//! recent joins and the last failed request (`?after=V` waits up to 25 s
//! for something newer than version `V`, for the app's live panel);
//! `POST /api/zigbee/permit_join` (`{"seconds": N}`, 0 to stop),
//! `PUT /api/zigbee/devices/{ieee}` (`{"name": ...}`),
//! `DELETE /api/zigbee/devices/{ieee}` (`?force=1`) and
//! `POST /api/zigbee/devices/{ieee}/set` (a JSON object such as
//! `{"state": "ON"}`) need the main token.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// `[zigbee]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZigbeeConfig {
    /// The coordinator's Zigbee socket, `tcp://IP:6638`. When set, Argus
    /// writes Zigbee2MQTT's configuration for it. Without it, Argus only
    /// reads the broker (Zigbee2MQTT set up by hand).
    pub coordinator: Option<String>,
    /// Where Argus's MQTT broker listens, for Zigbee2MQTT. Loopback only:
    /// it has no login.
    #[serde(default = "default_broker")]
    pub broker: std::net::SocketAddr,
    #[serde(default = "default_base_topic")]
    pub base_topic: String,
    /// The Zigbee channel (11-26) for a new network. Keep it clear of any
    /// other Zigbee network nearby. Changing it later means re-pairing.
    #[serde(default = "default_channel")]
    pub channel: u8,
    /// Zigbee2MQTT's data directory, as Argus sees it. Default:
    /// `<storage root>/zigbee2mqtt`.
    pub z2m_dir: Option<PathBuf>,
    /// Where Zigbee2MQTT's own web page listens. Not 8080: that's Argus.
    #[serde(default = "default_frontend")]
    pub frontend: std::net::SocketAddr,
}

fn default_broker() -> std::net::SocketAddr {
    ([127, 0, 0, 1], 1884).into()
}
fn default_base_topic() -> String {
    "zigbee2mqtt".into()
}
fn default_channel() -> u8 {
    25
}
fn default_frontend() -> std::net::SocketAddr {
    ([127, 0, 0, 1], 8099).into()
}

impl ZigbeeConfig {
    pub fn validate(&self) -> Result<()> {
        if let Some(c) = &self.coordinator {
            coordinator_addr(c)?;
        }
        if !self.broker.ip().is_loopback() {
            bail!("[zigbee] broker must listen on loopback (127.0.0.1): it has no login");
        }
        if !(11..=26).contains(&self.channel) {
            bail!("[zigbee] channel must be 11 to 26");
        }
        let b = &self.base_topic;
        if b.is_empty() || b.contains(['#', '+']) || b.starts_with('/') || b.ends_with('/') {
            bail!("[zigbee] base_topic {b:?} must be a plain MQTT topic");
        }
        if self.frontend.port() == 8080 {
            bail!("[zigbee] frontend can't use port 8080 (Argus uses it); the default is 8099");
        }
        Ok(())
    }

    pub fn base_topic(&self) -> &str {
        &self.base_topic
    }

    pub fn z2m_dir(&self, storage_root: &Path) -> PathBuf {
        self.z2m_dir
            .clone()
            .unwrap_or_else(|| storage_root.join("zigbee2mqtt"))
    }
}

/// `tcp://host:port` checked, as given.
fn coordinator_addr(c: &str) -> Result<&str> {
    let ok = c.strip_prefix("tcp://").and_then(|rest| {
        let (host, port) = rest.rsplit_once(':')?;
        (!host.is_empty() && !host.contains('/') && port.parse::<u16>().is_ok()).then_some(())
    });
    if ok.is_none() {
        bail!("[zigbee] coordinator {c:?} must look like tcp://192.168.1.60:6638");
    }
    Ok(c)
}

// ---------------------------------------------------------------------------
// Zigbee2MQTT's configuration.yaml

/// What [`prepare_z2m`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Prepared {
    Written,
    /// The coordinator address changed and was updated.
    Updated,
    Unchanged,
}

/// Writes `configuration.yaml` in `dir` for a new network, or updates the
/// coordinator address in an existing one. Everything else in an existing
/// file is Zigbee2MQTT's (it adds the network keys on first start), so it
/// is left alone; a different channel there only gets a warning, because
/// changing it means re-pairing every device.
pub fn prepare_z2m(dir: &Path, cfg: &ZigbeeConfig) -> Result<Prepared> {
    let coordinator = cfg
        .coordinator
        .as_deref()
        .context("[zigbee] has no coordinator")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join("configuration.yaml");
    let existing = match std::fs::read_to_string(&path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let Some(text) = existing else {
        write_atomic(&path, &z2m_yaml(cfg, coordinator)?)?;
        return Ok(Prepared::Written);
    };
    if let Some((_, ch)) = yaml_value(&text, "advanced", "channel")
        && ch.parse::<u8>().ok() != Some(cfg.channel)
    {
        warn!(
            file = %path.display(),
            "Zigbee2MQTT is on channel {ch}, [zigbee] says {}; keeping {ch} (changing it means re-pairing every device)",
            cfg.channel
        );
    }
    let ours = format!("mqtt://{}:{}", cfg.broker.ip(), cfg.broker.port());
    let server = yaml_value(&text, "mqtt", "server").map(|v| v.1);
    let adapter = yaml_value(&text, "serial", "adapter").map(|v| v.1);
    if server.as_deref() != Some(ours.as_str()) || adapter.as_deref() != Some("ember") {
        warn!(
            file = %path.display(),
            server = server.as_deref().unwrap_or("(none)"),
            adapter = adapter.as_deref().unwrap_or("(none)"),
            "Zigbee2MQTT's configuration.yaml wasn't written by Argus (wrong broker or adapter); \
             move it aside and restart Argus to write a fresh one"
        );
    }
    let mut text = text;
    let mut changed = false;
    if let Some(new) = set_yaml_value(&text, "serial", "port", coordinator) {
        text = new;
        changed = true;
    }
    // Sensor readings carry the time the device was heard, so a state
    // replayed at start-up keeps its real age (see crate::sensors).
    if let Some(new) = add_yaml_value(&text, "advanced", "last_seen", "epoch") {
        text = new;
        changed = true;
    }
    if changed {
        write_atomic(&path, &text)?;
        Ok(Prepared::Updated)
    } else {
        Ok(Prepared::Unchanged)
    }
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("yaml.tmp");
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

/// A new Zigbee2MQTT configuration for Argus's network.
pub fn z2m_yaml(cfg: &ZigbeeConfig, coordinator: &str) -> Result<String> {
    Ok(format!(
        "# Written by Argus from [zigbee] in argus.toml. Zigbee2MQTT adds the
# network keys below on its first start: back this file up after that.
# Argus only ever changes serial.port here, and adds advanced.last_seen.
homeassistant:
  enabled: false
mqtt:
  base_topic: {base}
  server: mqtt://{mhost}:{mport}
serial:
  port: {coordinator}
  adapter: ember
advanced:
  channel: {channel}
  network_key: GENERATE
  pan_id: GENERATE
  ext_pan_id: GENERATE
  log_level: info
  cache_state: true
  last_seen: epoch
device_options:
  retain: true
availability:
  enabled: true
frontend:
  enabled: true
  host: {fhost}
  port: {fport}
",
        base = cfg.base_topic,
        mhost = cfg.broker.ip(),
        mport = cfg.broker.port(),
        channel = cfg.channel,
        fhost = cfg.frontend.ip(),
        fport = cfg.frontend.port(),
    ))
}

/// The value of `key` directly under the top-level `section` of a simple
/// block-style YAML file, with its line number.
fn yaml_value(text: &str, section: &str, key: &str) -> Option<(usize, String)> {
    let mut inside = false;
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indented = line.starts_with([' ', '\t']);
        if !indented {
            inside = line.trim_end() == format!("{section}:");
            continue;
        }
        if inside {
            let t = line.trim_start();
            // Only the section's own keys, not ones nested deeper.
            let depth = line.len() - t.len();
            if let Some(v) = t.strip_prefix(key).and_then(|r| r.strip_prefix(':'))
                && depth <= 4
            {
                let v = v.trim();
                let v = v
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .or_else(|| v.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                    .unwrap_or(v);
                return Some((i, v.to_owned()));
            }
        }
    }
    None
}

/// `text` with `section.key` set to `value`, or None if it already is (or
/// the key isn't there, which leaves the file to Zigbee2MQTT).
fn set_yaml_value(text: &str, section: &str, key: &str, value: &str) -> Option<String> {
    let (line_no, old) = yaml_value(text, section, key)?;
    if old == value {
        return None;
    }
    let mut out = String::with_capacity(text.len() + value.len());
    for (i, line) in text.split_inclusive('\n').enumerate() {
        if i == line_no {
            let indent = &line[..line.len() - line.trim_start().len()];
            let nl = if line.ends_with('\n') { "\n" } else { "" };
            out.push_str(&format!("{indent}{key}: {value}{nl}"));
        } else {
            out.push_str(line);
        }
    }
    Some(out)
}

/// `text` with `key: value` added at the top of the top-level `section`,
/// or None if the key is already there (whatever its value) or there is
/// no such section.
fn add_yaml_value(text: &str, section: &str, key: &str, value: &str) -> Option<String> {
    if yaml_value(text, section, key).is_some() {
        return None;
    }
    let header = format!("{section}:");
    let mut out = String::with_capacity(text.len() + key.len() + value.len() + 8);
    let mut done = false;
    for line in text.split_inclusive('\n') {
        out.push_str(line);
        if !done && line.trim_end() == header {
            if !line.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!("  {key}: {value}\n"));
            done = true;
        }
    }
    done.then_some(out)
}

// ---------------------------------------------------------------------------
// Live state

/// The Zigbee2MQTT bridge.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Bridge {
    /// Zigbee2MQTT says it's running (`bridge/state`).
    pub online: bool,
    pub permit_join: bool,
    /// When pairing ends, as Zigbee2MQTT reports it.
    pub permit_join_end: Option<i64>,
    pub version: Option<String>,
    /// Coordinator type and firmware, as Zigbee2MQTT reports them.
    pub coordinator: Option<Value>,
    pub channel: Option<u64>,
}

/// One device on Argus's network.
#[derive(Clone, Debug, Serialize)]
pub struct Device {
    pub ieee: String,
    pub name: String,
    /// "Coordinator", "Router" or "EndDevice".
    #[serde(rename = "type")]
    pub kind: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub description: Option<String>,
    /// Zigbee2MQTT knows this model.
    pub supported: bool,
    pub interview_completed: bool,
    pub power_source: Option<String>,
    /// What the device can report and be set to (Zigbee2MQTT's exposes).
    pub exposes: Value,
    /// Its latest state (e.g. `{"state": "ON", "linkquality": 120}`).
    pub state: Option<Value>,
    pub state_ms: Option<i64>,
    pub available: Option<bool>,
}

/// A device that joined recently, followed through its interview, so the
/// app can show new devices as they arrive.
#[derive(Clone, Debug, Serialize)]
pub struct Join {
    pub ieee: String,
    pub name: String,
    /// "joined", "interviewing", "paired", "failed" or "left".
    pub status: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub description: Option<String>,
    pub supported: Option<bool>,
    /// When it first joined, Unix ms.
    pub joined_ms: i64,
    /// When the status last changed, Unix ms.
    pub updated_ms: i64,
}

/// A request Zigbee2MQTT refused, e.g. removing a device that didn't
/// answer.
#[derive(Clone, Debug, Serialize)]
pub struct Failure {
    /// "device/remove", "device/rename", "permit_join", ...
    pub request: String,
    pub error: String,
    pub at_ms: i64,
}

/// How many recent joins are kept.
const JOINS_KEPT: usize = 32;

#[derive(Default)]
struct State {
    bridge: Bridge,
    /// Newest first.
    joins: Vec<Join>,
    last_failure: Option<Failure>,
    devices: BTreeMap<String, Device>, // by IEEE address
    /// States for names not in the device list yet (retained messages
    /// can arrive before `bridge/devices`).
    early: HashMap<String, (Value, i64)>,
    early_available: HashMap<String, bool>,
}

/// A message for the broker.
#[derive(Debug, Clone, PartialEq)]
pub struct Outgoing {
    pub topic: String,
    pub payload: String,
}

/// Argus's view of its Zigbee network, kept up to date from the broker.
pub struct Zigbee {
    base: String,
    state: Mutex<State>,
    out: mpsc::UnboundedSender<Outgoing>,
    changes: tokio::sync::watch::Sender<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("no such device")]
    NoDevice,
    #[error("{0}")]
    Invalid(String),
    #[error("not connected to the broker")]
    Closed,
}

/// The time now, Unix ms.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

impl Zigbee {
    /// A network view with no connection: messages go in with
    /// [`Zigbee::handle`], requests come out of the receiver.
    pub fn detached(base_topic: &str) -> (Arc<Zigbee>, mpsc::UnboundedReceiver<Outgoing>) {
        let (out, rx) = mpsc::unbounded_channel();
        let z = Arc::new(Zigbee {
            base: base_topic.to_owned(),
            state: Mutex::new(State::default()),
            out,
            changes: tokio::sync::watch::channel(0).0,
        });
        (z, rx)
    }

    /// Starts Argus's MQTT broker for Zigbee2MQTT and follows it.
    ///
    /// The broker and the requests to Zigbee2MQTT run on a thread and
    /// runtime of their own, so nothing else in Argus can hold them up: on
    /// a busy machine, the main runtime once kept Zigbee2MQTT's CONNECT
    /// waiting for minutes after a restart, and Zigbee2MQTT gives up after
    /// 30 seconds.
    pub fn serve(cfg: &ZigbeeConfig, storage_root: &Path) -> Result<Arc<Zigbee>> {
        let broker = crate::mqtt::Broker::open(Some(crate::mqtt::store_path(storage_root)))?;
        let (z, mut rx) = Zigbee::detached(&cfg.base_topic);
        {
            let z = z.clone();
            broker.subscribe_local(&format!("{}/#", cfg.base_topic), move |t, p| z.handle(t, p));
        }
        let addr = cfg.broker;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<std::io::Result<()>>();
        std::thread::Builder::new()
            .name("mqtt-broker".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                rt.block_on(async move {
                    let listener = match tokio::net::TcpListener::bind(addr).await {
                        Ok(l) => {
                            let _ = ready_tx.send(Ok(()));
                            l
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let b = broker.clone();
                    tokio::spawn(async move {
                        while let Some(m) = rx.recv().await {
                            b.publish(&m.topic, bytes::Bytes::from(m.payload), false);
                        }
                    });
                    broker.serve(listener).await;
                });
            })
            .context("starting the MQTT broker thread")?;
        ready_rx
            .recv()
            .context("the MQTT broker thread stopped")?
            .with_context(|| {
                format!(
                    "[zigbee] MQTT broker on {addr} (is another broker, e.g. Mosquitto, still running?)"
                )
            })?;
        info!(listen = %addr, "zigbee: MQTT broker for Zigbee2MQTT");
        Ok(z)
    }

    /// Follows a running Argus's broker as an MQTT client (for the CLI).
    pub fn connect(cfg: &ZigbeeConfig) -> (Arc<Zigbee>, tokio::task::JoinHandle<()>) {
        let (z, rx) = Zigbee::detached(&cfg.base_topic);
        let task = tokio::spawn(run_mqtt(z.clone(), cfg.broker, rx));
        (z, task)
    }

    pub fn base_topic(&self) -> &str {
        &self.base
    }

    /// Bumped on every change, for anything that wants to follow along.
    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub fn bridge(&self) -> Bridge {
        self.state.lock().unwrap().bridge.clone()
    }

    /// Every device but the coordinator itself.
    pub fn devices(&self) -> Vec<Device> {
        self.state
            .lock()
            .unwrap()
            .devices
            .values()
            .filter(|d| d.kind != "Coordinator")
            .cloned()
            .collect()
    }

    pub fn device(&self, ieee: &str) -> Option<Device> {
        self.state.lock().unwrap().devices.get(ieee).cloned()
    }

    /// Devices that joined recently, newest first.
    pub fn joins(&self) -> Vec<Join> {
        self.state.lock().unwrap().joins.clone()
    }

    /// The last request Zigbee2MQTT refused.
    pub fn last_failure(&self) -> Option<Failure> {
        self.state.lock().unwrap().last_failure.clone()
    }

    /// The change counter now (see [`Zigbee::changes`]).
    pub fn version(&self) -> u64 {
        *self.changes.borrow()
    }

    /// Waits until the change counter isn't `after`, or `limit` passes.
    /// Returns the counter then.
    pub async fn wait_change(&self, after: u64, limit: Duration) -> u64 {
        let mut rx = self.changes.subscribe();
        let _ = tokio::time::timeout(limit, rx.wait_for(|v| *v != after)).await;
        self.version()
    }

    /// One message from the broker.
    pub fn handle(&self, topic: &str, payload: &[u8]) {
        let Some(rest) = topic
            .strip_prefix(self.base.as_str())
            .and_then(|r| r.strip_prefix('/'))
        else {
            return;
        };
        let changed = {
            let mut st = self.state.lock().unwrap();
            if let Some(b) = rest.strip_prefix("bridge/") {
                handle_bridge(&mut st, b, payload)
            } else if let Some(name) = rest.strip_suffix("/availability") {
                let Some(online) = parse_online(payload) else {
                    return;
                };
                match st.devices.values_mut().find(|d| d.name == name) {
                    Some(d) => d.available = Some(online),
                    None => {
                        cap(&mut st.early_available);
                        st.early_available.insert(name.to_owned(), online);
                    }
                }
                true
            } else if rest.ends_with("/set") || rest.ends_with("/get") {
                false
            } else {
                let Ok(v @ Value::Object(_)) = serde_json::from_slice::<Value>(payload) else {
                    return;
                };
                let now = now_ms();
                match st.devices.values_mut().find(|d| d.name == rest) {
                    Some(d) => {
                        d.state = Some(v);
                        d.state_ms = Some(now);
                    }
                    None => {
                        cap(&mut st.early);
                        st.early.insert(rest.to_owned(), (v, now));
                    }
                }
                true
            }
        };
        if changed {
            self.changes.send_modify(|n| *n += 1);
        }
    }

    fn send(&self, topic: String, payload: Value) -> Result<(), CommandError> {
        self.out
            .send(Outgoing {
                topic,
                payload: payload.to_string(),
            })
            .map_err(|_| CommandError::Closed)
    }

    /// Lets new devices join for `seconds` (at most 254; 0 stops).
    pub fn permit_join(&self, seconds: u32) -> Result<(), CommandError> {
        let time = seconds.min(254);
        info!(seconds = time, "zigbee: permit join");
        self.send(
            format!("{}/bridge/request/permit_join", self.base),
            json!({ "time": time }),
        )
    }

    pub fn rename(&self, ieee: &str, name: &str) -> Result<(), CommandError> {
        let name = name.trim();
        let bad = name.is_empty()
            || name.len() > 64
            || name.contains(['#', '+', '/'])
            || name.chars().any(char::is_control)
            || name.eq_ignore_ascii_case("bridge")
            || name.starts_with("0x");
        if bad {
            return Err(CommandError::Invalid(
                "a name must be 1-64 characters, without / # + and not \"bridge\" or 0x...".into(),
            ));
        }
        let d = self.device(ieee).ok_or(CommandError::NoDevice)?;
        if self
            .devices()
            .iter()
            .any(|o| o.name == name && o.ieee != ieee)
        {
            return Err(CommandError::Invalid(format!(
                "another device is called {name:?}"
            )));
        }
        info!(%ieee, from = %d.name, to = %name, "zigbee: rename");
        self.send(
            format!("{}/bridge/request/device/rename", self.base),
            json!({ "from": d.ieee, "to": name }),
        )
    }

    pub fn remove(&self, ieee: &str, force: bool) -> Result<(), CommandError> {
        self.device(ieee).ok_or(CommandError::NoDevice)?;
        info!(%ieee, force, "zigbee: remove");
        self.send(
            format!("{}/bridge/request/device/remove", self.base),
            json!({ "id": ieee, "force": force }),
        )
    }

    /// Sends a device new settings, e.g. `{"state": "ON"}`.
    pub fn set(&self, ieee: &str, values: Value) -> Result<(), CommandError> {
        if !values.is_object() {
            return Err(CommandError::Invalid("send a JSON object".into()));
        }
        let d = self.device(ieee).ok_or(CommandError::NoDevice)?;
        debug!(%ieee, %values, "zigbee: set");
        // By IEEE address, so a rename in flight can't send it elsewhere.
        self.send(format!("{}/{}/set", self.base, d.ieee), values)
    }
}

/// Keeps the early-message maps from growing without bound.
fn cap<V>(m: &mut HashMap<String, V>) {
    if m.len() >= 512 {
        m.clear();
    }
}

/// `{"state": "online"}`, or a bare `online` / `offline`.
fn parse_online(payload: &[u8]) -> Option<bool> {
    let s = match serde_json::from_slice::<Value>(payload) {
        Ok(Value::Object(o)) => o.get("state")?.as_str()?.to_owned(),
        _ => std::str::from_utf8(payload).ok()?.trim().to_owned(),
    };
    match s.as_str() {
        "online" => Some(true),
        "offline" => Some(false),
        _ => None,
    }
}

fn handle_bridge(st: &mut State, topic: &str, payload: &[u8]) -> bool {
    match topic {
        "state" => {
            let Some(online) = parse_online(payload) else {
                return false;
            };
            if online != st.bridge.online {
                info!(online, "zigbee: Zigbee2MQTT");
            }
            st.bridge.online = online;
            true
        }
        "info" => {
            let Ok(v) = serde_json::from_slice::<Value>(payload) else {
                return false;
            };
            let b = &mut st.bridge;
            b.permit_join = v["permit_join"].as_bool().unwrap_or(false);
            b.permit_join_end = v["permit_join_end"].as_i64();
            b.version = v["version"].as_str().map(String::from);
            b.coordinator = v.get("coordinator").cloned();
            b.channel = v["network"]["channel"].as_u64();
            true
        }
        "devices" => {
            let Ok(Value::Array(list)) = serde_json::from_slice::<Value>(payload) else {
                return false;
            };
            let old = std::mem::take(&mut st.devices);
            for d in list {
                let Some(ieee) = d["ieee_address"].as_str() else {
                    continue;
                };
                let name = d["friendly_name"].as_str().unwrap_or(ieee).to_owned();
                let def = &d["definition"];
                let prev = old.get(ieee);
                let early = st.early.remove(&name);
                let early_av = st.early_available.remove(&name);
                let s = |v: &Value| v.as_str().map(String::from);
                st.devices.insert(
                    ieee.to_owned(),
                    Device {
                        ieee: ieee.to_owned(),
                        kind: d["type"].as_str().unwrap_or("Unknown").to_owned(),
                        model: s(&def["model"]).or_else(|| s(&d["model_id"])),
                        vendor: s(&def["vendor"]).or_else(|| s(&d["manufacturer"])),
                        description: s(&def["description"]),
                        supported: d["supported"].as_bool().unwrap_or(false),
                        interview_completed: d["interview_completed"].as_bool().unwrap_or(false),
                        power_source: s(&d["power_source"]),
                        exposes: def.get("exposes").cloned().unwrap_or(Value::Array(vec![])),
                        state: early
                            .as_ref()
                            .map(|e| e.0.clone())
                            .or_else(|| prev.and_then(|p| p.state.clone())),
                        state_ms: early.map(|e| e.1).or_else(|| prev.and_then(|p| p.state_ms)),
                        available: early_av.or_else(|| prev.and_then(|p| p.available)),
                        name,
                    },
                );
            }
            true
        }
        "event" => {
            let Ok(v) = serde_json::from_slice::<Value>(payload) else {
                return false;
            };
            let data = &v["data"];
            let kind = v["type"].as_str().unwrap_or("?");
            info!(
                event = kind,
                device = data["friendly_name"].as_str().unwrap_or(""),
                status = data["status"].as_str().unwrap_or(""),
                "zigbee"
            );
            track_join(st, kind, data, now_ms())
        }
        t if t.starts_with("response/") => {
            let Ok(v) = serde_json::from_slice::<Value>(payload) else {
                return false;
            };
            let request = t["response/".len()..].to_owned();
            if v["status"] != "error" {
                // The same request worked this time: the failure is over.
                let over = st
                    .last_failure
                    .as_ref()
                    .is_some_and(|f| f.request == request);
                if over {
                    st.last_failure = None;
                }
                return over;
            }
            let error = match &v["error"] {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            warn!(%request, %error, "zigbee: request failed");
            st.last_failure = Some(Failure {
                request,
                error,
                at_ms: now_ms(),
            });
            true
        }
        _ => false,
    }
}

/// Follows a device through `bridge/event`: joined, interviewed, left.
fn track_join(st: &mut State, kind: &str, data: &Value, now: i64) -> bool {
    let Some(ieee) = data["ieee_address"].as_str() else {
        return false;
    };
    let status = match (kind, data["status"].as_str()) {
        ("device_joined", _) => "joined",
        ("device_interview", Some("started")) => "interviewing",
        ("device_interview", Some("successful")) => "paired",
        ("device_interview", Some("failed")) => "failed",
        ("device_leave", _) => "left",
        // device_announce: a known device waking up; not news.
        _ => return false,
    };
    let name = data["friendly_name"].as_str().unwrap_or(ieee).to_owned();
    let i = match st.joins.iter().position(|j| j.ieee == ieee) {
        Some(i) => i,
        // Only a join (or an interview) starts a new entry; a known device
        // leaving isn't a new device.
        None if status == "left" => return false,
        None => {
            st.joins.insert(
                0,
                Join {
                    ieee: ieee.to_owned(),
                    name: name.clone(),
                    status: String::new(),
                    model: None,
                    vendor: None,
                    description: None,
                    supported: None,
                    joined_ms: now,
                    updated_ms: now,
                },
            );
            st.joins.truncate(JOINS_KEPT);
            0
        }
    };
    let j = &mut st.joins[i];
    // A rejoin during an interview doesn't set it back.
    if !(status == "joined" && j.status == "interviewing") {
        j.status = status.to_owned();
    }
    j.name = name;
    j.updated_ms = now;
    let def = &data["definition"];
    let s = |v: &Value| v.as_str().map(String::from);
    if def.is_object() {
        j.model = s(&def["model"]).or(j.model.take());
        j.vendor = s(&def["vendor"]).or(j.vendor.take());
        j.description = s(&def["description"]).or(j.description.take());
    }
    if let Some(b) = data["supported"].as_bool() {
        j.supported = Some(b);
    }
    true
}

async fn run_mqtt(
    z: Arc<Zigbee>,
    broker: std::net::SocketAddr,
    mut out: mpsc::UnboundedReceiver<Outgoing>,
) {
    use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
    let id = format!("argus-{}", std::process::id());
    let mut opts = MqttOptions::new(id, broker.ip().to_string(), broker.port());
    opts.set_keep_alive(Duration::from_secs(30));
    // The device list (with every model's exposes) can be large.
    opts.set_max_packet_size(16 << 20, 1 << 20);
    let (client, mut events) = AsyncClient::new(opts, 64);
    let sub = format!("{}/#", z.base);
    let sender = client.clone();
    let forward = tokio::spawn(async move {
        while let Some(m) = out.recv().await {
            if let Err(e) = sender
                .publish(m.topic, QoS::AtLeastOnce, false, m.payload)
                .await
            {
                warn!("zigbee: sending to the broker: {e}");
            }
        }
    });
    let mut connected = false;
    loop {
        match events.poll().await {
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                debug!(%broker, "zigbee: connected to MQTT");
                connected = true;
                if let Err(e) = client.subscribe(&sub, QoS::AtLeastOnce).await {
                    warn!("zigbee: subscribing: {e}");
                }
            }
            Ok(Event::Incoming(Packet::Publish(p))) => z.handle(&p.topic, &p.payload),
            Ok(_) => {}
            Err(e) => {
                if connected {
                    warn!("zigbee: MQTT connection lost: {e}");
                    z.state.lock().unwrap().bridge.online = false;
                    z.changes.send_modify(|n| *n += 1);
                } else {
                    debug!("zigbee: MQTT: {e}");
                }
                connected = false;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
        if forward.is_finished() {
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP

pub mod http {
    use axum::Json;
    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::{CommandError, Zigbee};
    use crate::http::{AppState, Role};

    type Refused = (StatusCode, &'static str);

    fn zigbee(st: &AppState) -> Result<&std::sync::Arc<Zigbee>, Refused> {
        st.zigbee
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "zigbee is not set up"))
    }

    fn admin(st: &AppState, role: Role) -> Result<&std::sync::Arc<Zigbee>, Refused> {
        let z = zigbee(st)?;
        if role != Role::Admin {
            return Err((
                StatusCode::FORBIDDEN,
                "only the main token can change zigbee devices",
            ));
        }
        Ok(z)
    }

    fn done(r: Result<(), CommandError>) -> Response {
        match r {
            Ok(()) => (StatusCode::ACCEPTED, Json(json!({ "ok": true }))).into_response(),
            Err(CommandError::NoDevice) => {
                (StatusCode::NOT_FOUND, "no such device").into_response()
            }
            Err(e @ CommandError::Invalid(_)) => {
                (StatusCode::BAD_REQUEST, e.to_string()).into_response()
            }
            Err(e @ CommandError::Closed) => {
                (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response()
            }
        }
    }

    #[derive(Deserialize)]
    pub struct StatusQuery {
        /// Wait for a version newer than this one.
        after: Option<u64>,
    }

    /// The longest `?after=` waits before answering anyway.
    const LONG_POLL: std::time::Duration = std::time::Duration::from_secs(25);

    pub async fn status(State(st): State<AppState>, Query(q): Query<StatusQuery>) -> Response {
        let z = match zigbee(&st) {
            Ok(z) => z.clone(),
            Err(r) => return r.into_response(),
        };
        let version = match q.after {
            Some(after) => z.wait_change(after, LONG_POLL).await,
            None => z.version(),
        };
        Json(json!({
            "version": version,
            "now_ms": super::now_ms(),
            "bridge": z.bridge(),
            "devices": z.devices(),
            "joins": z.joins(),
            "last_failure": z.last_failure(),
        }))
        .into_response()
    }

    #[derive(Deserialize)]
    pub struct PermitJoin {
        seconds: u32,
    }

    pub async fn permit_join(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Json(body): Json<PermitJoin>,
    ) -> Response {
        match admin(&st, role) {
            Ok(z) => done(z.permit_join(body.seconds)),
            Err(r) => r.into_response(),
        }
    }

    #[derive(Deserialize)]
    pub struct Rename {
        name: String,
    }

    pub async fn rename(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(ieee): Path<String>,
        Json(body): Json<Rename>,
    ) -> Response {
        match admin(&st, role) {
            Ok(z) => done(z.rename(&ieee, &body.name)),
            Err(r) => r.into_response(),
        }
    }

    #[derive(Deserialize)]
    pub struct RemoveQuery {
        #[serde(default)]
        force: Option<String>,
    }

    pub async fn remove(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(ieee): Path<String>,
        Query(q): Query<RemoveQuery>,
    ) -> Response {
        let force = matches!(q.force.as_deref(), Some("1" | "true"));
        match admin(&st, role) {
            Ok(z) => done(z.remove(&ieee, force)),
            Err(r) => r.into_response(),
        }
    }

    pub async fn set(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(ieee): Path<String>,
        Json(body): Json<Value>,
    ) -> Response {
        if st.garage.as_ref().is_some_and(|g| g.owns(&ieee, &body)) {
            return (
                StatusCode::CONFLICT,
                "This switch runs the garage door. Use the Garage panel, which checks the doorway first.",
            )
                .into_response();
        }
        match admin(&st, role) {
            Ok(z) => done(z.set(&ieee, body)),
            Err(r) => r.into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(toml_text: &str) -> ZigbeeConfig {
        toml::from_str(toml_text).unwrap()
    }

    #[test]
    fn config_defaults_and_checks() {
        let c = cfg(r#"coordinator = "tcp://192.168.100.60:6638""#);
        c.validate().unwrap();
        assert_eq!(c.channel, 25);
        assert_eq!(c.broker.port(), 1884);
        for bad in [
            r#"coordinator = "192.168.100.60:6638""#,
            r#"coordinator = "tcp://192.168.100.60""#,
            "channel = 27",
            r#"base_topic = "z2m/#""#,
            r#"broker = "0.0.0.0:1884""#,
            r#"frontend = "127.0.0.1:8080""#,
        ] {
            assert!(cfg(bad).validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn writes_then_updates_z2m_config() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = cfg(r#"coordinator = "tcp://192.168.100.60:6638""#);
        assert_eq!(prepare_z2m(dir.path(), &c).unwrap(), Prepared::Written);
        let path = dir.path().join("configuration.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("  port: tcp://192.168.100.60:6638\n"));
        assert!(text.contains("adapter: ember"));
        assert!(text.contains("port: 8099"));
        assert_eq!(prepare_z2m(dir.path(), &c).unwrap(), Prepared::Unchanged);

        // Zigbee2MQTT rewrites the file with its keys; a new address
        // changes only serial.port.
        let z2m = text.replace("network_key: GENERATE", "network_key:\n    - 1\n    - 2")
            + "devices:\n  '0x01':\n    friendly_name: lamp\n    port: 3\n";
        std::fs::write(&path, &z2m).unwrap();
        c.coordinator = Some("tcp://192.168.100.61:6638".into());
        assert_eq!(prepare_z2m(dir.path(), &c).unwrap(), Prepared::Updated);
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            after,
            z2m.replace("tcp://192.168.100.60:6638", "tcp://192.168.100.61:6638")
        );
        assert_eq!(
            yaml_value(&after, "frontend", "port").unwrap().1,
            "8099",
            "frontend's port, not serial's"
        );
    }

    #[test]
    fn adds_last_seen_to_an_older_config() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(r#"coordinator = "tcp://192.168.100.60:6638""#);
        let path = dir.path().join("configuration.yaml");
        let old = z2m_yaml(&c, "tcp://192.168.100.60:6638")
            .unwrap()
            .replace("  last_seen: epoch\n", "");
        std::fs::write(&path, &old).unwrap();
        assert_eq!(prepare_z2m(dir.path(), &c).unwrap(), Prepared::Updated);
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            yaml_value(&after, "advanced", "last_seen").unwrap().1,
            "epoch"
        );
        assert_eq!(yaml_value(&after, "advanced", "channel").unwrap().1, "25");
        assert_eq!(prepare_z2m(dir.path(), &c).unwrap(), Prepared::Unchanged);
        // A value someone chose is left alone.
        let iso = after.replace("last_seen: epoch", "last_seen: ISO_8601");
        assert_eq!(add_yaml_value(&iso, "advanced", "last_seen", "epoch"), None);
    }

    #[test]
    fn follows_the_broker() {
        let (z, mut out) = Zigbee::detached("zigbee2mqtt");
        z.handle("zigbee2mqtt/bridge/state", br#"{"state":"online"}"#);
        // A retained state before the device list.
        z.handle("zigbee2mqtt/kitchen/light", br#"{"state":"ON"}"#);
        z.handle(
            "zigbee2mqtt/bridge/devices",
            br#"[{"ieee_address":"0x00","type":"Coordinator","friendly_name":"Coordinator"},
                {"ieee_address":"0xa1","type":"Router","friendly_name":"kitchen/light",
                 "supported":true,"interview_completed":true,
                 "definition":{"model":"LED1","vendor":"IKEA","description":"bulb",
                               "exposes":[{"type":"light"}]}}]"#,
        );
        z.handle(
            "zigbee2mqtt/kitchen/light/availability",
            br#"{"state":"online"}"#,
        );
        z.handle(
            "zigbee2mqtt/bridge/info",
            br#"{"permit_join":true,"permit_join_end":123,"version":"2.6.0","network":{"channel":25}}"#,
        );
        z.handle("zigbee2mqtt/kitchen/light/set", br#"{"state":"OFF"}"#);
        z.handle("other/kitchen/light", br#"{"state":"OFF"}"#);

        let b = z.bridge();
        assert!(b.online && b.permit_join);
        assert_eq!(b.channel, Some(25));
        let devs = z.devices();
        assert_eq!(devs.len(), 1, "the coordinator is left out");
        let d = &devs[0];
        assert_eq!(d.name, "kitchen/light");
        assert_eq!(d.vendor.as_deref(), Some("IKEA"));
        assert_eq!(d.state.as_ref().unwrap()["state"], "ON");
        assert_eq!(d.available, Some(true));

        z.handle(
            "zigbee2mqtt/kitchen/light",
            br#"{"state":"OFF","brightness":3}"#,
        );
        assert_eq!(z.device("0xa1").unwrap().state.unwrap()["brightness"], 3);

        z.set("0xa1", json!({"state": "ON"})).unwrap();
        assert_eq!(
            out.try_recv().unwrap(),
            Outgoing {
                topic: "zigbee2mqtt/0xa1/set".into(),
                payload: r#"{"state":"ON"}"#.into()
            }
        );
        z.permit_join(600).unwrap();
        assert_eq!(out.try_recv().unwrap().payload, r#"{"time":254}"#);
        assert!(matches!(
            z.rename("0xa1", "a/b"),
            Err(CommandError::Invalid(_))
        ));
        assert!(matches!(
            z.remove("0xff", false),
            Err(CommandError::NoDevice)
        ));
        z.rename("0xa1", "Kitchen light").unwrap();
        assert_eq!(
            out.try_recv().unwrap().payload,
            r#"{"from":"0xa1","to":"Kitchen light"}"#
        );
    }

    #[test]
    fn follows_new_devices_through_pairing() {
        let (z, _out) = Zigbee::detached("zigbee2mqtt");
        let v0 = z.version();
        let ev = |kind: &str, data: &str| {
            z.handle(
                "zigbee2mqtt/bridge/event",
                format!(r#"{{"type":"{kind}","data":{data}}}"#).as_bytes(),
            );
        };
        // A known device waking up isn't news.
        ev(
            "device_announce",
            r#"{"ieee_address":"0xa1","friendly_name":"door"}"#,
        );
        ev(
            "device_leave",
            r#"{"ieee_address":"0xa1","friendly_name":"door"}"#,
        );
        assert!(z.joins().is_empty());

        ev(
            "device_joined",
            r#"{"ieee_address":"0xb2","friendly_name":"0xb2"}"#,
        );
        assert!(z.version() > v0);
        assert_eq!(z.joins()[0].status, "joined");
        ev(
            "device_interview",
            r#"{"ieee_address":"0xb2","friendly_name":"0xb2","status":"started"}"#,
        );
        // Devices often rejoin mid-interview.
        ev(
            "device_joined",
            r#"{"ieee_address":"0xb2","friendly_name":"0xb2"}"#,
        );
        assert_eq!(z.joins()[0].status, "interviewing");
        ev(
            "device_interview",
            r#"{"ieee_address":"0xb2","friendly_name":"0xb2","status":"successful",
                "supported":true,"definition":{"model":"SNZB-02","vendor":"SONOFF",
                "description":"Temperature and humidity sensor"}}"#,
        );
        ev(
            "device_joined",
            r#"{"ieee_address":"0xc3","friendly_name":"0xc3"}"#,
        );
        let j = z.joins();
        assert_eq!(j.len(), 2);
        assert_eq!(j[0].ieee, "0xc3", "newest first");
        assert_eq!(j[1].status, "paired");
        assert_eq!(j[1].vendor.as_deref(), Some("SONOFF"));
        assert_eq!(j[1].supported, Some(true));

        z.handle(
            "zigbee2mqtt/bridge/response/device/remove",
            br#"{"status":"error","error":"Failed to remove 0xc3 (timeout)","data":{}}"#,
        );
        let f = z.last_failure().unwrap();
        assert_eq!(f.request, "device/remove");
        assert!(f.error.contains("timeout"));
        z.handle(
            "zigbee2mqtt/bridge/response/permit_join",
            br#"{"status":"ok","data":{"time":0}}"#,
        );
        assert!(z.last_failure().is_some(), "a different request");
        z.handle(
            "zigbee2mqtt/bridge/response/device/remove",
            br#"{"status":"ok","data":{"id":"0xc3","force":true}}"#,
        );
        assert!(z.last_failure().is_none());
    }

    #[tokio::test]
    async fn waits_for_a_change() {
        let (z, _out) = Zigbee::detached("zigbee2mqtt");
        let v = z.version();
        assert_eq!(z.wait_change(v, Duration::from_millis(20)).await, v);
        let z2 = z.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            z2.handle("zigbee2mqtt/bridge/state", br#"{"state":"online"}"#);
        });
        assert!(z.wait_change(v, Duration::from_secs(5)).await > v);
    }
}
