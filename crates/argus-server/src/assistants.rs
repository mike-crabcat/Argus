//! Assistants: other people's agents that use this house through Argus
//! (say, an agent that answers its owner on WhatsApp). Each one has its own
//! key and may do only what it was allowed to; it talks to Argus over MCP
//! (see [`crate::mcp`]).
//!
//! A key opens `/api/mcp` and nothing else: the rest of the API doesn't
//! know assistants exist, so nothing added there is ever theirs by
//! accident. The garage, settings and faces have no tools at all.
//!
//! Kept in `assistants.json` in the storage root, with only a SHA-256 of
//! each key. What each one changed or looked at goes in `household.sqlite`.
//!
//! HTTP (main token only):
//! * `GET /api/assistants`: each with what it may do and what it did last,
//!   and the address to give it.
//! * `POST /api/assistants` `{name}`: adds one; the answer is the only
//!   place its key appears.
//! * `PUT /api/assistants/{id}` `{name, can}`, `DELETE /api/assistants/{id}`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::devices::{hash, random_hex, same};

/// At most this many assistants.
const MAX: usize = 20;
/// Log lines kept for each assistant.
const KEEP_LOG: i64 = 500;
/// Log lines sent with each assistant.
const SHOW_LOG: i64 = 20;

/// What an assistant may do. Anything missing from the file is off, so a
/// permission added later starts off for those already here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Can {
    pub calendar: bool,
    pub calendar_change: bool,
    /// Lists and reminders.
    pub lists: bool,
    pub lists_change: bool,
    /// Events, their pictures and summaries, who was seen, the brief.
    pub activity: bool,
    /// A picture from any camera, now.
    pub cameras: bool,
    /// Sensors, the garage door's state, the weather.
    pub house: bool,
}

impl Can {
    pub fn everything() -> Self {
        Can {
            calendar: true,
            calendar_change: true,
            lists: true,
            lists_change: true,
            activity: true,
            cameras: true,
            house: true,
        }
    }

    /// Changing needs seeing.
    fn tidy(mut self) -> Self {
        self.calendar_change &= self.calendar;
        self.lists_change &= self.lists;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assistant {
    pub id: String,
    pub name: String,
    pub created_ms: i64,
    #[serde(default)]
    pub last_used_ms: Option<i64>,
    #[serde(default)]
    pub can: Can,
    /// SHA-256 of the key, hex. Not sent to clients.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    hash: String,
}

impl Assistant {
    fn public(&self) -> Assistant {
        Assistant {
            hash: String::new(),
            ..self.clone()
        }
    }
}

/// Changes to an assistant; missing fields stay.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Edit {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub can: Option<Can>,
}

/// One thing an assistant did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LogLine {
    pub at_ms: i64,
    /// "Added Dentist to Family".
    pub text: String,
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    assistants: Vec<Assistant>,
}

pub struct Assistants {
    path: PathBuf,
    list: Mutex<Vec<Assistant>>,
    db: Mutex<Connection>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS assistant_log (
    id INTEGER PRIMARY KEY,
    assistant TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    text TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS assistant_log_who ON assistant_log(assistant, id);
";

impl Assistants {
    pub fn open(root: &Path) -> Result<Self> {
        let path = root.join("assistants.json");
        let list = match std::fs::read(&path) {
            Ok(b) => {
                serde_json::from_slice::<File>(&b)
                    .with_context(|| format!("reading {}", path.display()))?
                    .assistants
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let db = crate::lists::open_db(root)?;
        db.execute_batch(SCHEMA)?;
        Ok(Self {
            path,
            list: Mutex::new(list),
            db: Mutex::new(db),
        })
    }

    fn save(&self, list: &[Assistant]) -> Result<()> {
        let body = serde_json::to_vec_pretty(&File {
            assistants: list.to_vec(),
        })?;
        let tmp = self.path.with_extension("json.partial");
        std::fs::write(&tmp, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// Changes the list; it stays as it was if it can't be saved.
    fn change<T>(&self, f: impl FnOnce(&mut Vec<Assistant>) -> Result<T>) -> Result<T> {
        let mut list = self.list.lock().unwrap();
        let mut new = list.clone();
        let out = f(&mut new)?;
        self.save(&new)?;
        *list = new;
        Ok(out)
    }

    /// Adds an assistant that may do everything on offer; returns it and
    /// its key (the only time the key is available).
    pub fn create(&self, name: &str, now_ms: i64) -> Result<(Assistant, String)> {
        let name = clean_name(name)?;
        let key = random_hex(32)?;
        let a = Assistant {
            id: random_hex(8)?,
            name,
            created_ms: now_ms,
            last_used_ms: None,
            can: Can::everything(),
            hash: hash(&key),
        };
        self.change(|l| {
            anyhow::ensure!(l.len() < MAX, "that's as many assistants as Argus keeps");
            free_name(l, &a.name, "")?;
            l.push(a.clone());
            Ok(())
        })?;
        Ok((a.public(), key))
    }

    pub fn list(&self) -> Vec<Assistant> {
        self.list
            .lock()
            .unwrap()
            .iter()
            .map(Assistant::public)
            .collect()
    }

    pub fn edit(&self, id: &str, e: &Edit) -> Result<Option<Assistant>> {
        let name = e.name.as_deref().map(clean_name).transpose()?;
        self.change(|l| {
            if let Some(n) = &name {
                free_name(l, n, id)?;
            }
            let Some(a) = l.iter_mut().find(|a| a.id == id) else {
                return Ok(None);
            };
            if let Some(n) = name {
                a.name = n;
            }
            if let Some(c) = e.can {
                a.can = c.tidy();
            }
            Ok(Some(a.public()))
        })
    }

    /// Removes an assistant and its log; its key stops working at once.
    pub fn remove(&self, id: &str) -> Result<bool> {
        let gone = self.change(|l| {
            let before = l.len();
            l.retain(|a| a.id != id);
            Ok(l.len() < before)
        })?;
        if gone {
            self.db
                .lock()
                .unwrap()
                .execute("DELETE FROM assistant_log WHERE assistant = ?1", [id])?;
        }
        Ok(gone)
    }

    /// The assistant this key belongs to, noting when it was used.
    pub fn verify(&self, key: &str, now_ms: i64) -> Option<Assistant> {
        if key.is_empty() {
            return None;
        }
        let h = hash(key);
        let mut list = self.list.lock().unwrap();
        let mut found = None;
        for (i, a) in list.iter().enumerate() {
            if same(&a.hash, &h) {
                found = Some(i);
            }
        }
        let i = found?;
        // Minute-level, to keep writes rare.
        if list[i].last_used_ms.is_none_or(|t| now_ms - t > 60_000) {
            list[i].last_used_ms = Some(now_ms);
            if let Err(e) = self.save(&list) {
                tracing::warn!("saving assistants: {e:#}");
            }
        }
        Some(list[i].public())
    }

    /// Notes something `id` did. Trouble writing it is only logged: the
    /// thing is done either way.
    pub fn note(&self, id: &str, text: &str, now_ms: i64) {
        let db = self.db.lock().unwrap();
        let r = db
            .execute(
                "INSERT INTO assistant_log (assistant, at_ms, text) VALUES (?1, ?2, ?3)",
                params![id, now_ms, text],
            )
            .and_then(|_| {
                db.execute(
                    "DELETE FROM assistant_log WHERE assistant = ?1 AND id NOT IN
                     (SELECT id FROM assistant_log WHERE assistant = ?1 ORDER BY id DESC LIMIT ?2)",
                    params![id, KEEP_LOG],
                )
            });
        if let Err(e) = r {
            tracing::warn!("assistant log: {e}");
        }
    }

    /// What `id` did last, newest first.
    pub fn log(&self, id: &str) -> Vec<LogLine> {
        let db = self.db.lock().unwrap();
        let read = || -> rusqlite::Result<Vec<LogLine>> {
            db.prepare(
                "SELECT at_ms, text FROM assistant_log WHERE assistant = ?1
                 ORDER BY id DESC LIMIT ?2",
            )?
            .query_map(params![id, SHOW_LOG], |r| {
                Ok(LogLine {
                    at_ms: r.get(0)?,
                    text: r.get(1)?,
                })
            })?
            .collect()
        };
        read().unwrap_or_else(|e| {
            tracing::warn!("assistant log: {e}");
            Vec::new()
        })
    }

    /// Ids and names, to show who put things on the lists.
    pub fn names(&self) -> Value {
        json!(
            self.list
                .lock()
                .unwrap()
                .iter()
                .map(|a| json!({ "id": a.id, "name": a.name }))
                .collect::<Vec<_>>()
        )
    }
}

fn clean_name(name: &str) -> Result<String> {
    let n = name.split_whitespace().collect::<Vec<_>>().join(" ");
    anyhow::ensure!(!n.is_empty(), "an assistant needs a name");
    anyhow::ensure!(n.chars().count() <= 40, "names are at most 40 characters");
    Ok(n)
}

fn free_name(l: &[Assistant], name: &str, except: &str) -> Result<()> {
    let taken = l
        .iter()
        .any(|a| a.id != except && a.name.to_lowercase() == name.to_lowercase());
    anyhow::ensure!(!taken, "there's already an assistant called {name}");
    Ok(())
}

pub mod http {
    //! The routes in Settings (see the module docs).

    use std::sync::Arc;

    use axum::extract::{Path, State};
    use axum::http::{StatusCode, header};
    use axum::response::{IntoResponse, Json, Response};
    use serde_json::json;

    use super::{Assistants, Edit};
    use crate::http::{AppState, Role};

    fn store(st: &AppState, role: Role) -> Result<&Arc<Assistants>, (StatusCode, &'static str)> {
        if role != Role::Admin {
            return Err((
                StatusCode::FORBIDDEN,
                "only the main token can manage assistants",
            ));
        }
        st.assistants
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "assistants are not enabled"))
    }

    pub async fn list(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
    ) -> Response {
        let s = match store(&st, role) {
            Ok(s) => s,
            Err(r) => return r.into_response(),
        };
        let all: Vec<_> = s
            .list()
            .into_iter()
            .map(|a| {
                let mut v = json!(a);
                v["log"] = json!(s.log(&a.id));
                v
            })
            .collect();
        Json(json!({
            "assistants": all,
            "path": crate::mcp::PATH,
            "public_url": st.public_url.as_deref(),
        }))
        .into_response()
    }

    #[derive(serde::Deserialize)]
    pub struct New {
        name: String,
    }

    pub async fn create(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Json(n): Json<New>,
    ) -> Response {
        let s = match store(&st, role) {
            Ok(s) => s,
            Err(r) => return r.into_response(),
        };
        match s.create(&n.name, crate::now_ms()) {
            Ok((a, key)) => {
                tracing::info!(id = %a.id, name = %a.name, "assistant added");
                (
                    StatusCode::CREATED,
                    [(header::CACHE_CONTROL, "no-store")],
                    Json(json!({ "assistant": a, "key": key })),
                )
                    .into_response()
            }
            Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    }

    pub async fn edit(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(id): Path<String>,
        Json(e): Json<Edit>,
    ) -> Response {
        let s = match store(&st, role) {
            Ok(s) => s,
            Err(r) => return r.into_response(),
        };
        match s.edit(&id, &e) {
            Ok(Some(a)) => Json(json!({ "assistant": a })).into_response(),
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    }

    pub async fn remove(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(id): Path<String>,
    ) -> Response {
        let s = match store(&st, role) {
            Ok(s) => s,
            Err(r) => return r.into_response(),
        };
        match s.remove(&id) {
            Ok(true) => {
                tracing::info!(%id, "assistant removed");
                StatusCode::NO_CONTENT.into_response()
            }
            Ok(false) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_work_until_removed_and_are_stored_hashed() {
        let dir = tempfile::tempdir().unwrap();
        let s = Assistants::open(dir.path()).unwrap();
        let (bob, key) = s.create(" Bob ", 1).unwrap();
        assert_eq!(bob.name, "Bob");
        assert_eq!(bob.can, Can::everything());
        assert!(s.create("bob", 2).is_err(), "names are unique");
        assert_eq!(s.verify(&key, 5).unwrap().id, bob.id);
        assert!(s.verify("", 5).is_none());
        assert!(s.verify("nope", 5).is_none());
        let file = std::fs::read_to_string(dir.path().join("assistants.json")).unwrap();
        assert!(!file.contains(&key));
        assert!(!serde_json::to_string(&s.list()).unwrap().contains("hash"));
        // Survives a restart, then goes for good.
        let s = Assistants::open(dir.path()).unwrap();
        assert_eq!(s.verify(&key, 6).unwrap().last_used_ms, Some(5));
        s.note(&bob.id, "Added milk", 7);
        assert_eq!(s.log(&bob.id)[0].text, "Added milk");
        assert!(s.remove(&bob.id).unwrap());
        assert!(s.verify(&key, 8).is_none());
        assert!(s.log(&bob.id).is_empty());
    }

    #[test]
    fn changing_needs_seeing_and_new_permissions_start_off() {
        let dir = tempfile::tempdir().unwrap();
        let s = Assistants::open(dir.path()).unwrap();
        let (bob, _) = s.create("Bob", 1).unwrap();
        let can: Can =
            serde_json::from_value(json!({"calendar_change": true, "lists": true})).unwrap();
        let e = Edit {
            can: Some(can),
            ..Default::default()
        };
        let got = s.edit(&bob.id, &e).unwrap().unwrap().can;
        assert_eq!(
            got,
            Can {
                lists: true,
                ..Default::default()
            }
        );
        assert!(s.edit("nobody", &e).unwrap().is_none());
    }
}
