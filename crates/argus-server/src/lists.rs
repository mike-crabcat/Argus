//! The family's lists: the shopping list first, and any others they make
//! (hardware, holiday packing). Anyone in the family can add to a list and
//! tick things off from the fridge or their phone; a phone that belongs to
//! someone signs what it adds with their name.
//!
//! Kept in `household.sqlite` in the storage root. Cleared items stay in
//! the database as history ("when did we last buy coffee?"). There is always at least one
//! list; a new household starts with "Shopping".
//!
//! HTTP (any token):
//! * `GET /api/lists`: every list with its items, and a version that
//!   moves on every change (`?after=version` waits up to 25 s for one).
//! * `POST /api/lists` `{name}`, `PUT /api/lists/{id}` `{name}`,
//!   `DELETE /api/lists/{id}` (not the last one).
//! * `POST /api/lists/{id}/items` `{text}`: "milk, eggs" adds two. Something
//!   already on the list isn't added twice; if it was ticked off, it comes
//!   back.
//! * `PUT /api/lists/{id}/items/{item}` `{text, done}`,
//!   `DELETE /api/lists/{id}/items/{item}`.
//! * `POST /api/lists/{id}/clear`: removes what's ticked off.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

/// At most this many lists, and items on one list.
const MAX_LISTS: usize = 20;
const MAX_ITEMS: usize = 300;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub done: bool,
    /// The person who added it, if their phone said who they are.
    #[serde(default)]
    pub by: Option<String>,
    pub added_ms: i64,
    #[serde(default)]
    pub done_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct List {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub items: Vec<Item>,
    pub created_ms: i64,
}

/// Changes to an item.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ItemEdit {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub done: Option<bool>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS lists (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    created_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS list_items (
    id TEXT PRIMARY KEY,
    list_id TEXT NOT NULL REFERENCES lists(id) ON DELETE CASCADE,
    text TEXT NOT NULL,
    done INTEGER NOT NULL DEFAULT 0,
    by_person TEXT,
    added_ms INTEGER NOT NULL,
    done_ms INTEGER,
    -- Cleared off the list (kept, so Argus can say when coffee was last
    -- bought).
    cleared_ms INTEGER
);
CREATE INDEX IF NOT EXISTS list_items_list ON list_items(list_id, cleared_ms);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
";

/// The lists, in `household.sqlite` in the storage root (shared with
/// [`crate::reminders`]).
pub struct Lists {
    db: Mutex<Connection>,
    changed: tokio::sync::watch::Sender<u64>,
}

fn random_id() -> Result<String> {
    let mut b = [0u8; 6];
    getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("random: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn clean(text: &str, what: &str, most: usize) -> Result<String> {
    let t = text.split_whitespace().collect::<Vec<_>>().join(" ");
    anyhow::ensure!(!t.is_empty(), "the {what} is empty");
    anyhow::ensure!(t.chars().count() <= most, "that {what} is too long");
    Ok(t)
}

/// "milk, eggs\nbread" → ["milk", "eggs", "bread"].
pub fn split_items(text: &str) -> Vec<String> {
    text.split([',', '\n', ';'])
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .collect()
}

/// Opens (or makes) the household database in `root`.
pub fn open_db(root: &Path) -> Result<Connection> {
    let path = root.join("household.sqlite");
    let db = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(db)
}

fn item_row(r: &rusqlite::Row) -> rusqlite::Result<Item> {
    Ok(Item {
        id: r.get(0)?,
        text: r.get(1)?,
        done: r.get(2)?,
        by: r.get(3)?,
        added_ms: r.get(4)?,
        done_ms: r.get(5)?,
    })
}

const ITEM_COLS: &str = "id, text, done, by_person, added_ms, done_ms";

fn version(tx: &Connection) -> Result<u64> {
    Ok(tx
        .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| {
            r.get::<_, i64>(0)
        })
        .optional()?
        .unwrap_or(0) as u64)
}

fn list_exists(tx: &Connection, id: &str) -> Result<bool> {
    Ok(tx
        .query_row("SELECT 1 FROM lists WHERE id = ?1", [id], |_| Ok(()))
        .optional()?
        .is_some())
}

impl Lists {
    pub fn open(root: &Path, now_ms: i64) -> Result<Self> {
        let db = open_db(root)?;
        db.execute_batch(SCHEMA)?;
        let n: i64 = db.query_row("SELECT COUNT(*) FROM lists", [], |r| r.get(0))?;
        if n == 0 {
            db.execute(
                "INSERT INTO lists (id, name, created_ms) VALUES (?1, 'Shopping', ?2)",
                params![random_id()?, now_ms],
            )?;
        }
        let v = version(&db)?;
        let (changed, _) = tokio::sync::watch::channel(v);
        Ok(Lists {
            db: Mutex::new(db),
            changed,
        })
    }

    /// Runs a change in one transaction and moves the version on.
    fn change<T>(&self, f: impl FnOnce(&rusqlite::Transaction) -> Result<T>) -> Result<T> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let out = f(&tx)?;
        let v = version(&tx)? + 1;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [v as i64],
        )?;
        tx.commit()?;
        drop(db);
        self.changed.send_replace(v);
        Ok(out)
    }

    pub fn all(&self) -> (Vec<List>, u64) {
        let db = self.db.lock().unwrap();
        let read = || -> Result<(Vec<List>, u64)> {
            let mut lists: Vec<List> = db
                .prepare("SELECT id, name, created_ms FROM lists ORDER BY created_ms, rowid")?
                .query_map([], |r| {
                    Ok(List {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        items: Vec::new(),
                        created_ms: r.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut q = db.prepare(&format!(
                "SELECT {ITEM_COLS} FROM list_items
                 WHERE list_id = ?1 AND cleared_ms IS NULL ORDER BY rowid"
            ))?;
            for l in &mut lists {
                l.items = q
                    .query_map([&l.id], item_row)?
                    .collect::<rusqlite::Result<_>>()?;
            }
            Ok((lists, version(&db)?))
        };
        read().unwrap_or_else(|e| {
            tracing::warn!("reading lists: {e:#}");
            (Vec::new(), 0)
        })
    }

    /// Waits until the version passes `after`, or `wait` passes.
    pub async fn wait(&self, after: u64, wait: std::time::Duration) {
        let mut rx = self.changed.subscribe();
        let _ = tokio::time::timeout(wait, rx.wait_for(|v| *v > after)).await;
    }

    fn name_taken(tx: &Connection, name: &str, except: &str) -> Result<bool> {
        Ok(tx
            .query_row(
                "SELECT 1 FROM lists WHERE name = ?1 COLLATE NOCASE AND id != ?2",
                params![name, except],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn add_list(&self, name: &str, now_ms: i64) -> Result<List> {
        let name = clean(name, "name", 40)?;
        self.change(|tx| {
            let n: i64 = tx.query_row("SELECT COUNT(*) FROM lists", [], |r| r.get(0))?;
            anyhow::ensure!(
                (n as usize) < MAX_LISTS,
                "that's as many lists as Argus keeps"
            );
            anyhow::ensure!(
                !Self::name_taken(tx, &name, "")?,
                "there's already a list called {name}"
            );
            let l = List {
                id: random_id()?,
                name,
                items: Vec::new(),
                created_ms: now_ms,
            };
            tx.execute(
                "INSERT INTO lists (id, name, created_ms) VALUES (?1, ?2, ?3)",
                params![l.id, l.name, l.created_ms],
            )?;
            Ok(l)
        })
    }

    pub fn rename_list(&self, id: &str, name: &str) -> Result<Option<List>> {
        let name = clean(name, "name", 40)?;
        self.change(|tx| {
            if !list_exists(tx, id)? {
                return Ok(None);
            }
            anyhow::ensure!(
                !Self::name_taken(tx, &name, id)?,
                "there's already a list called {name}"
            );
            tx.execute(
                "UPDATE lists SET name = ?1 WHERE id = ?2",
                params![name, id],
            )?;
            Ok(Some(()))
        })?;
        Ok(self.all().0.into_iter().find(|l| l.id == id))
    }

    pub fn remove_list(&self, id: &str) -> Result<bool> {
        self.change(|tx| {
            if !list_exists(tx, id)? {
                return Ok(false);
            }
            let n: i64 = tx.query_row("SELECT COUNT(*) FROM lists", [], |r| r.get(0))?;
            anyhow::ensure!(n > 1, "the last list can't be removed");
            tx.execute("DELETE FROM lists WHERE id = ?1", [id])?;
            Ok(true)
        })
    }

    /// Adds each thing in `text` (see [`split_items`]); returns the items
    /// as they now are on the list.
    pub fn add_items(
        &self,
        list: &str,
        text: &str,
        by: Option<String>,
        now_ms: i64,
    ) -> Result<Option<Vec<Item>>> {
        let names = split_items(text);
        anyhow::ensure!(!names.is_empty(), "what should go on the list?");
        for n in &names {
            clean(n, "item", 120)?;
        }
        self.change(|tx| {
            if !list_exists(tx, list)? {
                return Ok(None);
            }
            let mut out = Vec::new();
            for n in names {
                let found: Option<Item> = tx
                    .query_row(
                        &format!(
                            "SELECT {ITEM_COLS} FROM list_items WHERE list_id = ?1
                             AND cleared_ms IS NULL AND text = ?2 COLLATE NOCASE"
                        ),
                        params![list, n],
                        item_row,
                    )
                    .optional()?;
                if let Some(mut i) = found {
                    // Already there: bring it back if it was ticked off.
                    if i.done {
                        tx.execute(
                            "UPDATE list_items SET done = 0, done_ms = NULL, added_ms = ?1,
                             by_person = ?2 WHERE id = ?3",
                            params![now_ms, by, i.id],
                        )?;
                        i.done = false;
                        i.done_ms = None;
                        i.added_ms = now_ms;
                        i.by = by.clone();
                    }
                    out.push(i);
                    continue;
                }
                let count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM list_items WHERE list_id = ?1 AND cleared_ms IS NULL",
                    [list],
                    |r| r.get(0),
                )?;
                anyhow::ensure!((count as usize) < MAX_ITEMS, "that list is full");
                let i = Item {
                    id: random_id()?,
                    text: n,
                    done: false,
                    by: by.clone(),
                    added_ms: now_ms,
                    done_ms: None,
                };
                tx.execute(
                    "INSERT INTO list_items (id, list_id, text, by_person, added_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![i.id, list, i.text, i.by, i.added_ms],
                )?;
                out.push(i);
            }
            Ok(Some(out))
        })
    }

    fn item(tx: &Connection, list: &str, item: &str) -> Result<Option<Item>> {
        Ok(tx
            .query_row(
                &format!(
                    "SELECT {ITEM_COLS} FROM list_items
                     WHERE list_id = ?1 AND id = ?2 AND cleared_ms IS NULL"
                ),
                params![list, item],
                item_row,
            )
            .optional()?)
    }

    pub fn edit_item(
        &self,
        list: &str,
        item: &str,
        edit: &ItemEdit,
        now_ms: i64,
    ) -> Result<Option<Item>> {
        let text = edit
            .text
            .as_deref()
            .map(|t| clean(t, "item", 120))
            .transpose()?;
        self.change(|tx| {
            let Some(i) = Self::item(tx, list, item)? else {
                return Ok(None);
            };
            if let Some(t) = text {
                tx.execute(
                    "UPDATE list_items SET text = ?1 WHERE id = ?2",
                    params![t, i.id],
                )?;
            }
            if let Some(d) = edit.done
                && d != i.done
            {
                tx.execute(
                    "UPDATE list_items SET done = ?1, done_ms = ?2 WHERE id = ?3",
                    params![d, d.then_some(now_ms), i.id],
                )?;
            }
            Self::item(tx, list, item)
        })
    }

    pub fn remove_item(&self, list: &str, item: &str) -> Result<bool> {
        self.change(|tx| {
            Ok(tx.execute(
                "DELETE FROM list_items WHERE list_id = ?1 AND id = ?2",
                params![list, item],
            )? > 0)
        })
    }

    /// Takes what's ticked off off the list (kept as history); returns
    /// how many.
    pub fn clear_done(&self, list: &str, now_ms: i64) -> Result<Option<usize>> {
        self.change(|tx| {
            if !list_exists(tx, list)? {
                return Ok(None);
            }
            Ok(Some(tx.execute(
                "UPDATE list_items SET cleared_ms = ?1
                 WHERE list_id = ?2 AND done = 1 AND cleared_ms IS NULL",
                params![now_ms, list],
            )?))
        })
    }

    /// When `text` was last ticked off any list, if ever ("coffee").
    pub fn last_bought(&self, text: &str) -> Result<Option<i64>> {
        let db = self.db.lock().unwrap();
        Ok(db.query_row(
            "SELECT MAX(done_ms) FROM list_items WHERE done = 1 AND text = ?1 COLLATE NOCASE",
            [text.trim()],
            |r| r.get(0),
        )?)
    }
}

pub mod http {
    //! The list routes (see the module docs).

    use std::sync::Arc;
    use std::time::Duration;

    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Json, Response};
    use serde_json::json;

    use super::{ItemEdit, Lists};
    use crate::http::{AppState, DeviceId};

    fn lists(st: &AppState) -> Result<&Arc<Lists>, (StatusCode, &'static str)> {
        st.lists
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "lists are not enabled"))
    }

    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    /// The person whose phone this is, if it's a phone that says.
    pub fn asker(st: &AppState, device: Option<axum::Extension<DeviceId>>) -> Option<String> {
        let id = device?.0.0;
        st.devices.as_ref()?.get(&id)?.person
    }

    fn bad(e: anyhow::Error) -> Response {
        (StatusCode::BAD_REQUEST, e.to_string()).into_response()
    }

    #[derive(serde::Deserialize)]
    pub struct After {
        after: Option<u64>,
    }

    pub async fn get(State(st): State<AppState>, Query(q): Query<After>) -> Response {
        let l = match lists(&st) {
            Ok(l) => l,
            Err(r) => return r.into_response(),
        };
        if let Some(after) = q.after {
            l.wait(after, Duration::from_secs(25)).await;
        }
        let (all, version) = l.all();
        // Whose names to show next to what assistants added.
        let helpers = st.assistants.as_ref().map(|a| a.names());
        Json(json!({ "lists": all, "version": version, "assistants": helpers })).into_response()
    }

    #[derive(serde::Deserialize)]
    pub struct Name {
        name: String,
    }

    pub async fn add_list(State(st): State<AppState>, Json(n): Json<Name>) -> Response {
        let l = match lists(&st) {
            Ok(l) => l,
            Err(r) => return r.into_response(),
        };
        match l.add_list(&n.name, now_ms()) {
            Ok(list) => (StatusCode::CREATED, Json(json!({ "list": list }))).into_response(),
            Err(e) => bad(e),
        }
    }

    pub async fn rename_list(
        State(st): State<AppState>,
        Path(id): Path<String>,
        Json(n): Json<Name>,
    ) -> Response {
        let l = match lists(&st) {
            Ok(l) => l,
            Err(r) => return r.into_response(),
        };
        match l.rename_list(&id, &n.name) {
            Ok(Some(list)) => Json(json!({ "list": list })).into_response(),
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => bad(e),
        }
    }

    pub async fn remove_list(State(st): State<AppState>, Path(id): Path<String>) -> Response {
        let l = match lists(&st) {
            Ok(l) => l,
            Err(r) => return r.into_response(),
        };
        match l.remove_list(&id) {
            Ok(true) => StatusCode::NO_CONTENT.into_response(),
            Ok(false) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => bad(e),
        }
    }

    #[derive(serde::Deserialize)]
    pub struct Text {
        text: String,
    }

    pub async fn add_items(
        State(st): State<AppState>,
        device: Option<axum::Extension<DeviceId>>,
        Path(id): Path<String>,
        Json(t): Json<Text>,
    ) -> Response {
        let l = match lists(&st) {
            Ok(l) => l,
            Err(r) => return r.into_response(),
        };
        let by = asker(&st, device);
        match l.add_items(&id, &t.text, by, now_ms()) {
            Ok(Some(items)) => {
                (StatusCode::CREATED, Json(json!({ "items": items }))).into_response()
            }
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => bad(e),
        }
    }

    pub async fn edit_item(
        State(st): State<AppState>,
        Path((id, item)): Path<(String, String)>,
        Json(edit): Json<ItemEdit>,
    ) -> Response {
        let l = match lists(&st) {
            Ok(l) => l,
            Err(r) => return r.into_response(),
        };
        match l.edit_item(&id, &item, &edit, now_ms()) {
            Ok(Some(i)) => Json(json!({ "item": i })).into_response(),
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => bad(e),
        }
    }

    pub async fn remove_item(
        State(st): State<AppState>,
        Path((id, item)): Path<(String, String)>,
    ) -> Response {
        let l = match lists(&st) {
            Ok(l) => l,
            Err(r) => return r.into_response(),
        };
        match l.remove_item(&id, &item) {
            Ok(true) => StatusCode::NO_CONTENT.into_response(),
            Ok(false) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => bad(e),
        }
    }

    pub async fn clear(State(st): State<AppState>, Path(id): Path<String>) -> Response {
        let l = match lists(&st) {
            Ok(l) => l,
            Err(r) => return r.into_response(),
        };
        match l.clear_done(&id, now_ms()) {
            Ok(Some(n)) => Json(json!({ "removed": n })).into_response(),
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => bad(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_split_and_never_double_up() {
        assert_eq!(
            split_items(" milk,eggs \n\n bread ; "),
            ["milk", "eggs", "bread"]
        );
        let dir = tempfile::tempdir().unwrap();
        let l = Lists::open(dir.path(), 1).unwrap();
        let (all, v0) = l.all();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "Shopping");
        let id = all[0].id.clone();

        let added = l
            .add_items(&id, "Milk, eggs", Some("p1".into()), 2)
            .unwrap()
            .unwrap();
        assert_eq!(added.len(), 2);
        assert_eq!(added[0].by.as_deref(), Some("p1"));
        // Again: no second milk.
        l.add_items(&id, "milk", None, 3).unwrap();
        assert_eq!(l.all().0[0].items.len(), 2);

        let milk = added[0].id.clone();
        let done = ItemEdit {
            done: Some(true),
            ..ItemEdit::default()
        };
        let i = l.edit_item(&id, &milk, &done, 4).unwrap().unwrap();
        assert_eq!(i.done_ms, Some(4));
        // Wanted again: it comes back unticked.
        let back = l.add_items(&id, "MILK", None, 5).unwrap().unwrap();
        assert!(!back[0].done);
        assert_eq!(back[0].id, milk);

        l.edit_item(&id, &milk, &done, 6).unwrap();
        assert_eq!(l.clear_done(&id, 7).unwrap(), Some(1));
        assert_eq!(l.last_bought("milk").unwrap(), Some(6));
        assert_eq!(l.all().0[0].items.len(), 1);
        assert!(l.all().1 > v0);

        // It all survives a restart.
        let again = Lists::open(dir.path(), 7).unwrap();
        assert_eq!(again.all().0, l.all().0);
    }

    #[test]
    fn lists_have_unique_names_and_one_always_stays() {
        let dir = tempfile::tempdir().unwrap();
        let l = Lists::open(dir.path(), 1).unwrap();
        let first = l.all().0[0].id.clone();
        assert!(l.add_list("shopping", 2).is_err());
        let hw = l.add_list("Hardware", 2).unwrap();
        assert!(l.rename_list(&hw.id, "Shopping").is_err());
        assert_eq!(
            l.rename_list(&hw.id, "Bunnings").unwrap().unwrap().name,
            "Bunnings"
        );
        assert!(l.remove_list(&first).unwrap());
        assert!(l.remove_list(&hw.id).is_err());
        assert!(!l.remove_list("nope").unwrap());
    }
}
