//! A small MQTT 3.1.1 broker inside Argus, for Zigbee2MQTT.
//!
//! Zigbee2MQTT only talks MQTT, so Argus speaks it itself rather than
//! running a separate broker. It listens on loopback only, with no login.
//! What it supports is what Zigbee2MQTT and `argus zigbee` use:
//!
//! * CONNECT (a second connection with the same client id replaces the
//!   first), keep-alive, PINGREQ, DISCONNECT and last wills;
//! * PUBLISH at QoS 0, 1 and 2 from clients (acknowledged as the QoS asks).
//!   Delivery to subscribers is always QoS 0, which SUBACK grants;
//! * SUBSCRIBE and UNSUBSCRIBE with `+` and `#` wildcards;
//! * retained messages, kept on disk so Argus knows the device list and
//!   last states again after a restart.
//!
//! Argus itself subscribes in-process ([`Broker::subscribe_local`]) and
//! publishes with [`Broker::publish`].

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use bytes::{Bytes, BytesMut};
use rumqttc::mqttbytes::v4::{
    ConnAck, ConnectReturnCode, Packet, PubAck, PubComp, PubRec, Publish, SubAck,
    SubscribeReasonCode, UnsubAck,
};
use rumqttc::mqttbytes::{Error as MqttError, QoS};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// The largest packet accepted or sent. Zigbee2MQTT's device list, with
/// every model's exposes, can run to a few MB.
pub const MAX_PACKET: usize = 32 << 20;

/// Packets a client may have waiting before new ones are dropped.
const CLIENT_QUEUE: usize = 4096;

type LocalFn = Box<dyn Fn(&str, &[u8]) + Send + Sync>;

struct Client {
    client_id: String,
    filters: Vec<String>,
    tx: mpsc::Sender<Packet>,
    /// Ends the connection (when the same client id connects again).
    kick: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
struct Inner {
    clients: HashMap<u64, Client>,
    next_id: u64,
    retained: BTreeMap<String, Bytes>,
    dirty: bool,
}

pub struct Broker {
    inner: Mutex<Inner>,
    local: Mutex<Vec<(String, Arc<LocalFn>)>>,
    store: Option<PathBuf>,
}

/// Does `topic` match the subscription `filter`?
pub fn matches(filter: &str, topic: &str) -> bool {
    // Wildcards at the first level don't match $SYS-style topics.
    if topic.starts_with('$') && (filter.starts_with('+') || filter.starts_with('#')) {
        return false;
    }
    let mut f = filter.split('/');
    let mut t = topic.split('/');
    loop {
        match (f.next(), t.next()) {
            (Some("#"), _) => return true,
            (Some("+"), Some(_)) => {}
            (Some(a), Some(b)) if a == b => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn valid_filter(f: &str) -> bool {
    let levels: Vec<&str> = f.split('/').collect();
    !f.is_empty()
        && levels.iter().enumerate().all(|(i, l)| match *l {
            "#" => i == levels.len() - 1,
            "+" => true,
            l => !l.contains(['#', '+']),
        })
}

fn valid_topic(t: &str) -> bool {
    !t.is_empty() && !t.contains(['#', '+', '\0'])
}

impl Broker {
    /// A broker whose retained messages live in `store` (a JSON file), if given.
    pub fn open(store: Option<PathBuf>) -> Result<Arc<Broker>> {
        let mut inner = Inner::default();
        if let Some(path) = &store {
            match std::fs::read(path) {
                Ok(b) => {
                    let m: BTreeMap<String, String> = serde_json::from_slice(&b)
                        .with_context(|| format!("reading {}", path.display()))?;
                    let b64 = base64::engine::general_purpose::STANDARD;
                    for (topic, v) in m {
                        if let Ok(p) = b64.decode(v) {
                            inner.retained.insert(topic, Bytes::from(p));
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            }
        }
        Ok(Arc::new(Broker {
            inner: Mutex::new(inner),
            local: Mutex::new(Vec::new()),
            store,
        }))
    }

    /// Calls `f` for every message on topics matching `filter`, starting
    /// with the retained ones.
    pub fn subscribe_local(&self, filter: &str, f: impl Fn(&str, &[u8]) + Send + Sync + 'static) {
        let f: Arc<LocalFn> = Arc::new(Box::new(f));
        let retained: Vec<(String, Bytes)> = {
            let inner = self.inner.lock().unwrap();
            inner
                .retained
                .iter()
                .filter(|(t, _)| matches(filter, t))
                .map(|(t, p)| (t.clone(), p.clone()))
                .collect()
        };
        for (t, p) in retained {
            f(&t, &p);
        }
        self.local.lock().unwrap().push((filter.to_owned(), f));
    }

    /// Publishes a message to every matching subscriber.
    pub fn publish(&self, topic: &str, payload: Bytes, retain: bool) {
        {
            let mut inner = self.inner.lock().unwrap();
            if retain {
                if payload.is_empty() {
                    inner.retained.remove(topic);
                } else {
                    inner.retained.insert(topic.to_owned(), payload.clone());
                }
                inner.dirty = true;
            }
            for c in inner.clients.values() {
                if c.filters.iter().any(|f| matches(f, topic)) {
                    let p = Publish::new(topic, QoS::AtMostOnce, payload.to_vec());
                    if c.tx.try_send(Packet::Publish(p)).is_err() {
                        debug!(client = %c.client_id, %topic, "mqtt: client queue full, dropped");
                    }
                }
            }
        }
        let local: Vec<Arc<LocalFn>> = self
            .local
            .lock()
            .unwrap()
            .iter()
            .filter(|(f, _)| matches(f, topic))
            .map(|(_, f)| f.clone())
            .collect();
        for f in local {
            f(topic, &payload);
        }
    }

    /// Writes retained messages out if they changed.
    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.store else {
            return Ok(());
        };
        let map: BTreeMap<String, String> = {
            let mut inner = self.inner.lock().unwrap();
            if !inner.dirty {
                return Ok(());
            }
            inner.dirty = false;
            let b64 = base64::engine::general_purpose::STANDARD;
            inner
                .retained
                .iter()
                .map(|(t, p)| (t.clone(), b64.encode(p)))
                .collect()
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&map)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
    }

    pub fn clients(&self) -> usize {
        self.inner.lock().unwrap().clients.len()
    }

    /// Accepts connections until the task is dropped; saves retained
    /// messages every few seconds.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        let saver = {
            let b = self.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    if let Err(e) = b.save() {
                        warn!("mqtt: saving retained messages: {e:#}");
                    }
                }
            })
        };
        let _saver = AbortOnDrop(saver);
        loop {
            match listener.accept().await {
                Ok((sock, peer)) => {
                    let b = self.clone();
                    tokio::spawn(async move {
                        if let Err(e) = b.session(sock, peer).await {
                            debug!(%peer, "mqtt: session ended: {e:#}");
                        }
                    });
                }
                Err(e) => {
                    warn!("mqtt: accept: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    fn add_client(
        &self,
        client_id: &str,
        tx: mpsc::Sender<Packet>,
        kick: Arc<tokio::sync::Notify>,
    ) -> u64 {
        let mut inner = self.inner.lock().unwrap();
        // A client connecting again replaces its old connection.
        inner.clients.retain(|_, c| {
            let same = c.client_id == client_id;
            if same {
                c.kick.notify_one();
            }
            !same
        });
        inner.next_id += 1;
        let id = inner.next_id;
        inner.clients.insert(
            id,
            Client {
                client_id: client_id.to_owned(),
                filters: Vec::new(),
                tx,
                kick,
            },
        );
        id
    }

    async fn session(self: Arc<Self>, sock: TcpStream, peer: SocketAddr) -> Result<()> {
        sock.set_nodelay(true).ok();
        let (mut rd, mut wr) = sock.into_split();
        let mut buf = BytesMut::with_capacity(4096);
        let connect =
            match tokio::time::timeout(Duration::from_secs(10), read_packet(&mut rd, &mut buf))
                .await
            {
                Ok(Ok(Packet::Connect(c))) => c,
                Ok(Ok(other)) => anyhow::bail!("expected CONNECT, got {other:?}"),
                Ok(Err(e)) => return Err(e),
                Err(_) => anyhow::bail!("no CONNECT within 10 s"),
            };
        let (tx, mut rx) = mpsc::channel::<Packet>(CLIENT_QUEUE);
        let client_id = if connect.client_id.is_empty() {
            format!("anon-{peer}")
        } else {
            connect.client_id.clone()
        };
        let kick = Arc::new(tokio::sync::Notify::new());
        let id = self.add_client(&client_id, tx.clone(), kick.clone());
        info!(client = %client_id, "mqtt: client connected");
        tx.send(Packet::ConnAck(ConnAck::new(
            ConnectReturnCode::Success,
            false,
        )))
        .await
        .ok();

        let writer = tokio::spawn(async move {
            let mut out = BytesMut::new();
            while let Some(p) = rx.recv().await {
                out.clear();
                if let Err(e) = p.write(&mut out, MAX_PACKET) {
                    warn!("mqtt: not sending a packet: {e}");
                    continue;
                }
                if wr.write_all(&out).await.is_err() {
                    break;
                }
            }
        });
        let _writer = AbortOnDrop(writer);

        // Clients ping within their keep-alive; allow half as long again.
        let idle = match connect.keep_alive {
            0 => Duration::from_secs(24 * 3600),
            k => Duration::from_secs(k as u64 * 3 / 2 + 1),
        };
        let mut clean = false;
        loop {
            let read = tokio::time::timeout(idle, read_packet(&mut rd, &mut buf));
            let p = match tokio::select! {
                r = read => r,
                _ = kick.notified() => {
                    debug!(client = %client_id, "mqtt: replaced by a new connection");
                    break;
                }
            } {
                Ok(Ok(p)) => p,
                Ok(Err(e)) => {
                    debug!(client = %client_id, "mqtt: {e:#}");
                    break;
                }
                Err(_) => {
                    debug!(client = %client_id, "mqtt: keep-alive expired");
                    break;
                }
            };
            match p {
                Packet::Publish(p) => {
                    if !valid_topic(&p.topic) {
                        break;
                    }
                    match p.qos {
                        QoS::AtMostOnce => {}
                        QoS::AtLeastOnce => {
                            let _ = tx.send(Packet::PubAck(PubAck::new(p.pkid))).await;
                        }
                        QoS::ExactlyOnce => {
                            let _ = tx.send(Packet::PubRec(PubRec::new(p.pkid))).await;
                        }
                    }
                    self.publish(&p.topic, p.payload, p.retain);
                }
                Packet::PubRel(r) => {
                    let _ = tx.send(Packet::PubComp(PubComp::new(r.pkid))).await;
                }
                Packet::Subscribe(s) => {
                    let mut codes = Vec::new();
                    let mut added = Vec::new();
                    for f in &s.filters {
                        if valid_filter(&f.path) {
                            codes.push(SubscribeReasonCode::Success(QoS::AtMostOnce));
                            added.push(f.path.clone());
                        } else {
                            codes.push(SubscribeReasonCode::Failure);
                        }
                    }
                    let retained: Vec<(String, Bytes)> = {
                        let mut inner = self.inner.lock().unwrap();
                        if let Some(c) = inner.clients.get_mut(&id) {
                            for f in &added {
                                if !c.filters.contains(f) {
                                    c.filters.push(f.clone());
                                }
                            }
                        }
                        inner
                            .retained
                            .iter()
                            .filter(|(t, _)| added.iter().any(|f| matches(f, t)))
                            .map(|(t, p)| (t.clone(), p.clone()))
                            .collect()
                    };
                    let _ = tx.send(Packet::SubAck(SubAck::new(s.pkid, codes))).await;
                    for (t, payload) in retained {
                        let mut p = Publish::new(t, QoS::AtMostOnce, payload.to_vec());
                        p.retain = true;
                        let _ = tx.send(Packet::Publish(p)).await;
                    }
                }
                Packet::Unsubscribe(u) => {
                    if let Some(c) = self.inner.lock().unwrap().clients.get_mut(&id) {
                        c.filters.retain(|f| !u.topics.contains(f));
                    }
                    let _ = tx.send(Packet::UnsubAck(UnsubAck::new(u.pkid))).await;
                }
                Packet::PingReq => {
                    let _ = tx.send(Packet::PingResp).await;
                }
                Packet::Disconnect => {
                    clean = true;
                    break;
                }
                Packet::PubAck(_) | Packet::PubRec(_) | Packet::PubComp(_) => {}
                other => {
                    debug!(client = %client_id, "mqtt: unexpected {other:?}");
                    break;
                }
            }
        }
        let was_current = {
            let mut inner = self.inner.lock().unwrap();
            inner.clients.remove(&id).is_some()
        };
        info!(client = %client_id, "mqtt: client disconnected");
        if !clean
            && was_current
            && let Some(w) = connect.last_will
        {
            self.publish(&w.topic, w.message, w.retain);
        }
        // Let queued packets (e.g. the last acks) go out.
        drop(tx);
        Ok(())
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn read_packet(
    rd: &mut tokio::net::tcp::OwnedReadHalf,
    buf: &mut BytesMut,
) -> Result<Packet> {
    loop {
        match Packet::read(buf, MAX_PACKET) {
            Ok(p) => return Ok(p),
            Err(MqttError::InsufficientBytes(n)) => {
                buf.reserve(n.max(4096));
                if rd.read_buf(buf).await? == 0 {
                    anyhow::bail!("connection closed");
                }
            }
            Err(e) => anyhow::bail!("bad packet: {e}"),
        }
    }
}

/// Where retained messages are kept for a storage root.
pub fn store_path(storage_root: &Path) -> PathBuf {
    storage_root.join("zigbee").join("retained.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_matching() {
        assert!(matches("zigbee2mqtt/#", "zigbee2mqtt/bridge/state"));
        assert!(matches("zigbee2mqtt/#", "zigbee2mqtt"));
        assert!(matches("a/+/c", "a/b/c"));
        assert!(!matches("a/+/c", "a/b/d"));
        assert!(!matches("a/+", "a/b/c"));
        assert!(matches("a/b", "a/b"));
        assert!(!matches("a/b", "a/b/c"));
        assert!(!matches("#", "$SYS/x"));
        assert!(valid_filter("a/+/#") && !valid_filter("a/#/b") && !valid_filter("a/b#"));
    }
}
