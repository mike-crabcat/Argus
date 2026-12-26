//! Per-device access tokens, for phones added by QR code.
//!
//! The main `[http] token` stays the admin credential: only it can add or
//! revoke devices. Each device gets its own random token, shown once (in the
//! QR code) and stored only as a SHA-256 hash in `devices.json` in the
//! storage root, so a revoked phone stops working without changing anything
//! else. Last-used times are kept in memory and written out now and then.
//!
//! Pairing by code: a signed-out app (say, one pinned to an iPhone's Home
//! Screen, which can't share Safari's storage) asks for a short code and
//! shows it. The admin types that code into a signed-in Argus; the new
//! device's token is then handed to the app the next time it asks, once.
//! Codes live in memory for [`PAIR_TTL_MS`]; the app proves it is the one
//! that asked with a long secret only it holds.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A device as stored and as listed (never with its token).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub created_ms: i64,
    pub last_used_ms: Option<i64>,
    /// What the device is: a phone (the default) or the fridge tablet,
    /// which opens on the Today screen.
    #[serde(default)]
    pub kind: DeviceKind,
    /// The person who carries it (see [`crate::home`]), if anyone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    /// SHA-256 of the token, hex. Not sent to clients.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    hash: String,
}

/// What a signed-in device is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    #[default]
    Phone,
    /// The always-on tablet in the kitchen: opens on the Today screen.
    Fridge,
}

/// A change to a device (`PUT /api/devices/{id}`); missing fields stay.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct DeviceEdit {
    pub name: Option<String>,
    pub kind: Option<DeviceKind>,
    /// `""` (or null) clears it.
    #[serde(default, deserialize_with = "some_or_clear")]
    pub person: Option<Option<String>>,
}

/// `"id"` → `Some(Some(id))`, `""` or `null` → `Some(None)`; a missing
/// field stays `None` (serde's default).
fn some_or_clear<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Option<String>>, D::Error> {
    let v: Option<String> = Option::deserialize(d)?;
    Ok(Some(v.filter(|s| !s.trim().is_empty())))
}

fn check_name(name: &str) -> Result<()> {
    anyhow::ensure!(!name.is_empty(), "a device needs a name");
    anyhow::ensure!(
        name.chars().count() <= 60,
        "device names are at most 60 characters"
    );
    Ok(())
}

impl Device {
    /// The same device without its hash, for API responses.
    pub fn public(&self) -> Device {
        Device {
            hash: String::new(),
            ..self.clone()
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    devices: Vec<Device>,
}

pub struct Devices {
    path: PathBuf,
    state: Mutex<(Vec<Device>, bool)>, // (devices, last-used changed since save)
    /// Bumped on every revoke, so open streams can check they still may.
    revocations: tokio::sync::watch::Sender<u64>,
    /// Apps showing a pairing code, oldest first.
    pending: Mutex<Vec<Pending>>,
}

/// How long a pairing code works.
pub const PAIR_TTL_MS: i64 = 10 * 60 * 1000;
/// How long an approved app has to collect its token.
const COLLECT_MS: i64 = 2 * 60 * 1000;
/// At most this many codes at once; the oldest goes first.
const MAX_PENDING: usize = 32;
/// Code letters: no 0/O, 1/I/L, so it reads and types unambiguously.
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 8;

/// A signed-out app waiting for its code to be approved.
struct Pending {
    code: String,
    /// SHA-256 of the app's secret, hex.
    secret_hash: String,
    /// What the app calls itself ("iPhone"), the default device name.
    hint: String,
    expires_ms: i64,
    /// Set once approved: the new device's token, until collected.
    token: Option<String>,
}

/// A new pairing code for an app to show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PairStart {
    /// For people: `ABCD-EFGH`.
    pub code: String,
    /// For the app only: how it asks whether it was approved.
    pub secret: String,
    pub expires_ms: i64,
}

/// Where an app's pairing stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairState {
    Waiting {
        expires_ms: i64,
    },
    /// Approved: the device token, handed out this once.
    Approved {
        token: String,
    },
    /// Expired, collected or never existed: ask for a new code.
    Gone,
}

/// `abcd efgh`, `ABCD-EFGH` → `ABCDEFGH`.
fn normalize_code(code: &str) -> String {
    code.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// `ABCDEFGH` → `ABCD-EFGH`.
fn display_code(code: &str) -> String {
    let (a, b) = code.split_at(code.len() / 2);
    format!("{a}-{b}")
}

fn random_code() -> Result<String> {
    let mut code = String::with_capacity(CODE_LEN);
    let n = CODE_ALPHABET.len();
    // Reject bytes past the last whole multiple of the alphabet: no bias.
    let limit = (256 / n * n) as u8;
    while code.len() < CODE_LEN {
        let mut buf = [0u8; 16];
        getrandom::fill(&mut buf).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
        for b in buf {
            if b < limit && code.len() < CODE_LEN {
                code.push(CODE_ALPHABET[b as usize % n] as char);
            }
        }
    }
    Ok(code)
}

/// The app's name for itself, tidied; "Phone" if it gave none.
fn clean_hint(hint: &str) -> String {
    let h: String = hint
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_owned();
    if h.is_empty() { "Phone".into() } else { h }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

pub(crate) fn random_hex(n: usize) -> Result<String> {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    Ok(hex(&buf))
}

/// Compares two equal-length strings without an early exit.
pub(crate) fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

impl Devices {
    /// Loads `devices.json` in `root` (or starts empty).
    pub fn open(root: &Path) -> Result<Self> {
        let path = root.join("devices.json");
        let devices = match std::fs::read(&path) {
            Ok(b) => {
                serde_json::from_slice::<File>(&b)
                    .with_context(|| format!("reading {}", path.display()))?
                    .devices
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self {
            path,
            state: Mutex::new((devices, false)),
            revocations: tokio::sync::watch::channel(0).0,
            pending: Mutex::new(Vec::new()),
        })
    }

    fn save(&self, devices: &[Device]) -> Result<()> {
        let body = serde_json::to_vec_pretty(&File {
            devices: devices.to_vec(),
        })?;
        let tmp = self.path.with_extension("json.partial");
        std::fs::write(&tmp, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// Adds a device; returns it and its token (the only time the token is
    /// available).
    pub fn create(&self, name: &str, now_ms: i64) -> Result<(Device, String)> {
        let name = name.trim();
        check_name(name)?;
        let token = random_hex(32)?;
        let device = Device {
            id: random_hex(8)?,
            name: name.to_owned(),
            created_ms: now_ms,
            last_used_ms: None,
            kind: DeviceKind::Phone,
            person: None,
            hash: hash(&token),
        };
        let mut st = self.state.lock().unwrap();
        st.0.push(device.clone());
        self.save(&st.0)?;
        Ok((device.public(), token))
    }

    pub fn list(&self) -> Vec<Device> {
        self.state
            .lock()
            .unwrap()
            .0
            .iter()
            .map(Device::public)
            .collect()
    }

    /// One device, without its hash.
    pub fn get(&self, id: &str) -> Option<Device> {
        self.state
            .lock()
            .unwrap()
            .0
            .iter()
            .find(|d| d.id == id)
            .map(Device::public)
    }

    /// Renames a device, marks it as the fridge or gives it to a person.
    /// `None` if there is no such device. Checking that the person exists
    /// is the caller's job.
    pub fn edit(&self, id: &str, edit: &DeviceEdit) -> Result<Option<Device>> {
        let mut st = self.state.lock().unwrap();
        let Some(d) = st.0.iter_mut().find(|d| d.id == id) else {
            return Ok(None);
        };
        if let Some(name) = &edit.name {
            let name = name.trim();
            check_name(name)?;
            d.name = name.to_owned();
        }
        if let Some(kind) = edit.kind {
            d.kind = kind;
        }
        if let Some(person) = &edit.person {
            d.person = person.clone();
        }
        let out = d.public();
        self.save(&st.0)?;
        Ok(Some(out))
    }

    /// Takes a removed person off every device they had.
    pub fn forget_person(&self, person: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        let mut changed = false;
        for d in st.0.iter_mut() {
            if d.person.as_deref() == Some(person) {
                d.person = None;
                changed = true;
            }
        }
        if changed {
            self.save(&st.0)?;
        }
        Ok(())
    }

    /// Removes a device; false if there was none with that id.
    pub fn revoke(&self, id: &str) -> Result<bool> {
        let mut st = self.state.lock().unwrap();
        let before = st.0.len();
        st.0.retain(|d| d.id != id);
        if st.0.len() == before {
            return Ok(false);
        }
        self.save(&st.0)?;
        drop(st);
        self.revocations.send_modify(|n| *n += 1);
        Ok(true)
    }

    fn exists(&self, id: &str) -> bool {
        self.state.lock().unwrap().0.iter().any(|d| d.id == id)
    }

    /// Resolves once device `id` is revoked (at once if it already is), so
    /// a phone's open streams end with it.
    pub async fn revoked(&self, id: &str) {
        let mut rx = self.revocations.subscribe();
        while self.exists(id) {
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// The device this token belongs to, noting when it was used.
    pub fn verify(&self, token: &str, now_ms: i64) -> Option<String> {
        if token.is_empty() {
            return None;
        }
        let h = hash(token);
        let mut st = self.state.lock().unwrap();
        let mut found = None;
        for d in st.0.iter_mut() {
            if same(&d.hash, &h) {
                // Only record minute-level changes, to keep writes rare.
                if d.last_used_ms.is_none_or(|t| now_ms - t > 60_000) {
                    d.last_used_ms = Some(now_ms);
                    found = Some((d.id.clone(), true));
                } else {
                    found = Some((d.id.clone(), false));
                }
            }
        }
        let (id, changed) = found?;
        st.1 |= changed;
        Some(id)
    }

    /// A new pairing code for a signed-out app calling itself `hint`.
    pub fn start_pairing(&self, hint: &str, now_ms: i64) -> Result<PairStart> {
        let secret = random_hex(32)?;
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|p| p.expires_ms > now_ms);
        let code = loop {
            let c = random_code()?;
            if !pending.iter().any(|p| p.code == c) {
                break c;
            }
        };
        while pending.len() >= MAX_PENDING {
            pending.remove(0);
        }
        let expires_ms = now_ms + PAIR_TTL_MS;
        pending.push(Pending {
            code: code.clone(),
            secret_hash: hash(&secret),
            hint: clean_hint(hint),
            expires_ms,
            token: None,
        });
        Ok(PairStart {
            code: display_code(&code),
            secret,
            expires_ms,
        })
    }

    /// What the app holding `secret` should do now. An approved token is
    /// given out once, then forgotten.
    pub fn poll_pairing(&self, secret: &str, now_ms: i64) -> PairState {
        let h = hash(secret);
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|p| p.expires_ms > now_ms);
        let Some(i) = pending.iter().position(|p| same(&p.secret_hash, &h)) else {
            return PairState::Gone;
        };
        match pending[i].token.is_some() {
            true => PairState::Approved {
                token: pending.remove(i).token.unwrap_or_default(),
            },
            false => PairState::Waiting {
                expires_ms: pending[i].expires_ms,
            },
        }
    }

    /// Approves the app showing `code`: adds a device named `name` (or what
    /// the app calls itself) and keeps its token for the app to collect.
    /// None if no app is showing that code.
    pub fn approve_pairing(&self, code: &str, name: &str, now_ms: i64) -> Result<Option<Device>> {
        let code = normalize_code(code);
        let hint = {
            let mut pending = self.pending.lock().unwrap();
            pending.retain(|p| p.expires_ms > now_ms);
            match pending
                .iter()
                .find(|p| p.token.is_none() && same(&p.code, &code))
            {
                Some(p) => p.hint.clone(),
                None => return Ok(None),
            }
        };
        let name = if name.trim().is_empty() {
            hint.as_str()
        } else {
            name
        };
        let (device, token) = self.create(name, now_ms)?;
        let mut pending = self.pending.lock().unwrap();
        match pending
            .iter_mut()
            .find(|p| p.token.is_none() && same(&p.code, &code))
        {
            Some(p) => {
                p.token = Some(token);
                p.expires_ms = p.expires_ms.max(now_ms + COLLECT_MS);
                Ok(Some(device))
            }
            None => {
                // Approved twice at once, or it just expired: undo.
                drop(pending);
                self.revoke(&device.id)?;
                Ok(None)
            }
        }
    }

    /// Writes last-used times if they changed since the last write.
    pub fn flush(&self) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if st.1 {
            self.save(&st.0)?;
            st.1 = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_verify_revoke() {
        let dir = tempfile::tempdir().unwrap();
        let d = Devices::open(dir.path()).unwrap();
        let (phone, token) = d.create(" Mike's iPhone ", 1_000).unwrap();
        assert_eq!(phone.name, "Mike's iPhone");
        assert_eq!(token.len(), 64);
        assert_eq!(d.verify(&token, 2_000), Some(phone.id.clone()));
        assert_eq!(d.verify("wrong", 2_000), None);
        assert_eq!(d.verify("", 2_000), None);
        let (_, other) = d.create("iPad", 1_000).unwrap();
        assert_ne!(token, other);
        assert!(d.revoke(&phone.id).unwrap());
        assert!(!d.revoke(&phone.id).unwrap());
        assert_eq!(d.verify(&token, 3_000), None, "revoked token refused");
        assert!(d.verify(&other, 3_000).is_some());
        assert!(d.create("  ", 1).is_err());
    }

    #[tokio::test]
    async fn revoked_wakes_waiters() {
        let dir = tempfile::tempdir().unwrap();
        let d = std::sync::Arc::new(Devices::open(dir.path()).unwrap());
        let (a, _) = d.create("a", 1).unwrap();
        let (b, _) = d.create("b", 1).unwrap();
        let waiter = {
            let (d, id) = (d.clone(), a.id.clone());
            tokio::spawn(async move { d.revoked(&id).await })
        };
        d.revoke(&b.id).unwrap();
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "another device's revoke");
        d.revoke(&a.id).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        d.revoked(&a.id).await; // already gone: returns at once
    }

    #[test]
    fn pairing_by_code() {
        let dir = tempfile::tempdir().unwrap();
        let d = Devices::open(dir.path()).unwrap();
        let start = d.start_pairing(" iPhone ", 1_000).unwrap();
        assert_eq!(start.code.len(), 9);
        assert_eq!(&start.code[4..5], "-");
        assert!(
            normalize_code(&start.code)
                .bytes()
                .all(|b| CODE_ALPHABET.contains(&b))
        );
        assert_eq!(start.expires_ms, 1_000 + PAIR_TTL_MS);
        assert_eq!(
            d.poll_pairing(&start.secret, 2_000),
            PairState::Waiting {
                expires_ms: start.expires_ms
            }
        );
        assert_eq!(d.poll_pairing("not-the-secret", 2_000), PairState::Gone);
        // Wrong code: nothing happens.
        assert_eq!(d.approve_pairing("AAAA-AAAA", "x", 2_000).unwrap(), None);
        assert!(d.list().is_empty());
        // Typed loosely, with no name: named after the app's hint.
        let typed = start.code.to_lowercase().replace('-', " ");
        let dev = d.approve_pairing(&typed, " ", 3_000).unwrap().unwrap();
        assert_eq!(dev.name, "iPhone");
        // Can't approve the same code twice.
        assert_eq!(d.approve_pairing(&start.code, "y", 3_000).unwrap(), None);
        let PairState::Approved { token } = d.poll_pairing(&start.secret, 4_000) else {
            panic!("not approved");
        };
        assert_eq!(d.verify(&token, 5_000), Some(dev.id));
        // Handed out once only.
        assert_eq!(d.poll_pairing(&start.secret, 5_000), PairState::Gone);
    }

    #[test]
    fn pairing_codes_expire_and_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let d = Devices::open(dir.path()).unwrap();
        let old = d.start_pairing("", 0).unwrap();
        assert_eq!(
            d.approve_pairing(&old.code, "late", PAIR_TTL_MS + 1)
                .unwrap(),
            None
        );
        assert_eq!(
            d.poll_pairing(&old.secret, PAIR_TTL_MS + 1),
            PairState::Gone
        );
        assert!(d.list().is_empty());
        let first = d.start_pairing("", 10).unwrap();
        for _ in 0..MAX_PENDING {
            d.start_pairing("", 10).unwrap();
        }
        assert_eq!(d.poll_pairing(&first.secret, 11), PairState::Gone);
        assert_eq!(d.pending.lock().unwrap().len(), MAX_PENDING);
        // Unnamed apps default to "Phone".
        let p = d.start_pairing("\u{7}", 20).unwrap();
        let dev = d.approve_pairing(&p.code, "", 21).unwrap().unwrap();
        assert_eq!(dev.name, "Phone");
    }

    #[test]
    fn stores_only_hashes_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let d = Devices::open(dir.path()).unwrap();
        let (phone, token) = d.create("phone", 1_000).unwrap();
        let file = std::fs::read_to_string(dir.path().join("devices.json")).unwrap();
        assert!(!file.contains(&token), "plaintext token on disk");
        assert!(file.contains(&hash(&token)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("devices.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Listing never includes the hash.
        let listed = serde_json::to_string(&d.list()).unwrap();
        assert!(!listed.contains(&hash(&token)), "{listed}");
        // Last use is remembered after a flush and reopen.
        d.verify(&token, 500_000).unwrap();
        d.flush().unwrap();
        let again = Devices::open(dir.path()).unwrap();
        assert_eq!(again.verify(&token, 500_001), Some(phone.id));
        assert_eq!(again.list()[0].last_used_ms, Some(500_000));
    }
}
