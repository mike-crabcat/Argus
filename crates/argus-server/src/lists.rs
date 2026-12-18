//! The family's lists: the shopping list first, and any others they make
//! (hardware, holiday packing). Anyone in the family can add to a list and
//! tick things off from the fridge or their phone; a phone that belongs to
//! someone signs what it adds with their name.
//!
//! Kept in `lists.json` in the storage root. There is always at least one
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

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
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

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    lists: Vec<List>,
    #[serde(default)]
    version: u64,
}

/// Changes to an item.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ItemEdit {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub done: Option<bool>,
}

pub struct Lists {
    path: PathBuf,
    file: Mutex<File>,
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

/// "milk, eggs\nbread" → ["milk", "eggs", "bread"]. A single item may keep
/// its commas if it's written in quotes, but nobody does that.
pub fn split_items(text: &str) -> Vec<String> {
    text.split([',', '\n', ';'])
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .collect()
}

fn same(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

impl Lists {
    pub fn open(root: &Path, now_ms: i64) -> Result<Self> {
        let path = root.join("lists.json");
        let mut file: File = match std::fs::read(&path) {
            Ok(b) => {
                serde_json::from_slice(&b).with_context(|| format!("reading {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => File::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        if file.lists.is_empty() {
            file.lists.push(List {
                id: random_id()?,
                name: "Shopping".into(),
                items: Vec::new(),
                created_ms: now_ms,
            });
        }
        let (changed, _) = tokio::sync::watch::channel(file.version);
        Ok(Lists {
            path,
            file: Mutex::new(file),
            changed,
        })
    }

    fn save(&self, file: &File) -> Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(file)?)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// Applies a change to a copy, saves it, then keeps it.
    fn change<T>(&self, f: impl FnOnce(&mut File) -> Result<T>) -> Result<T> {
        let mut cur = self.file.lock().unwrap();
        let mut next = cur.clone();
        let out = f(&mut next)?;
        next.version += 1;
        self.save(&next)?;
        let v = next.version;
        *cur = next;
        drop(cur);
        self.changed.send_replace(v);
        Ok(out)
    }

    pub fn all(&self) -> (Vec<List>, u64) {
        let f = self.file.lock().unwrap();
        (f.lists.clone(), f.version)
    }

    /// Waits until the version passes `after`, or `wait` passes.
    pub async fn wait(&self, after: u64, wait: std::time::Duration) {
        let mut rx = self.changed.subscribe();
        let _ = tokio::time::timeout(wait, rx.wait_for(|v| *v > after)).await;
    }

    pub fn add_list(&self, name: &str, now_ms: i64) -> Result<List> {
        let name = clean(name, "name", 40)?;
        self.change(|f| {
            anyhow::ensure!(
                f.lists.len() < MAX_LISTS,
                "that's as many lists as Argus keeps"
            );
            anyhow::ensure!(
                !f.lists.iter().any(|l| same(&l.name, &name)),
                "there's already a list called {name}"
            );
            let l = List {
                id: random_id()?,
                name,
                items: Vec::new(),
                created_ms: now_ms,
            };
            f.lists.push(l.clone());
            Ok(l)
        })
    }

    pub fn rename_list(&self, id: &str, name: &str) -> Result<Option<List>> {
        let name = clean(name, "name", 40)?;
        self.change(|f| {
            anyhow::ensure!(
                !f.lists.iter().any(|l| l.id != id && same(&l.name, &name)),
                "there's already a list called {name}"
            );
            Ok(f.lists.iter_mut().find(|l| l.id == id).map(|l| {
                l.name = name;
                l.clone()
            }))
        })
    }

    pub fn remove_list(&self, id: &str) -> Result<bool> {
        self.change(|f| {
            if !f.lists.iter().any(|l| l.id == id) {
                return Ok(false);
            }
            anyhow::ensure!(f.lists.len() > 1, "the last list can't be removed");
            f.lists.retain(|l| l.id != id);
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
        self.change(|f| {
            let Some(l) = f.lists.iter_mut().find(|l| l.id == list) else {
                return Ok(None);
            };
            let mut out = Vec::new();
            for n in names {
                if let Some(i) = l.items.iter_mut().find(|i| same(&i.text, &n)) {
                    // Already there: bring it back if it was ticked off.
                    if i.done {
                        i.done = false;
                        i.done_ms = None;
                        i.added_ms = now_ms;
                        i.by = by.clone();
                    }
                    out.push(i.clone());
                    continue;
                }
                anyhow::ensure!(l.items.len() < MAX_ITEMS, "that list is full");
                let i = Item {
                    id: random_id()?,
                    text: n,
                    done: false,
                    by: by.clone(),
                    added_ms: now_ms,
                    done_ms: None,
                };
                l.items.push(i.clone());
                out.push(i);
            }
            Ok(Some(out))
        })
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
        self.change(|f| {
            let Some(i) = f
                .lists
                .iter_mut()
                .find(|l| l.id == list)
                .and_then(|l| l.items.iter_mut().find(|i| i.id == item))
            else {
                return Ok(None);
            };
            if let Some(t) = text {
                i.text = t;
            }
            if let Some(d) = edit.done
                && d != i.done
            {
                i.done = d;
                i.done_ms = d.then_some(now_ms);
            }
            Ok(Some(i.clone()))
        })
    }

    pub fn remove_item(&self, list: &str, item: &str) -> Result<bool> {
        self.change(|f| {
            let Some(l) = f.lists.iter_mut().find(|l| l.id == list) else {
                return Ok(false);
            };
            let before = l.items.len();
            l.items.retain(|i| i.id != item);
            Ok(l.items.len() != before)
        })
    }

    /// Removes what's ticked off; returns how many.
    pub fn clear_done(&self, list: &str) -> Result<Option<usize>> {
        self.change(|f| {
            let Some(l) = f.lists.iter_mut().find(|l| l.id == list) else {
                return Ok(None);
            };
            let before = l.items.len();
            l.items.retain(|i| !i.done);
            Ok(Some(before - l.items.len()))
        })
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
        Json(json!({ "lists": all, "version": version })).into_response()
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
        match l.clear_done(&id) {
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
        assert_eq!(l.clear_done(&id).unwrap(), Some(1));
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
