//! What Argus told people: every notification sent is kept here in full,
//! so tapping one (or picking it in Activity > Alerts) shows all of it.
//! The phone's lock screen only fits a couple of lines.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

/// Notes kept; older ones are forgotten.
const KEEP: usize = 100;

/// Who a note was sent to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    Everyone,
    /// One phone, or (None) the main token's browsers.
    Only(Option<String>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub id: String,
    pub at_ms: i64,
    pub title: String,
    /// The whole text, which may be longer than the notification's.
    pub text: String,
    /// The viewer path for what it is about (a replay, the garage...).
    pub url: String,
    #[serde(default)]
    pub camera: Option<String>,
    /// The event it is about, for its picture and summary.
    #[serde(default)]
    pub event: Option<i64>,
    pub to: Audience,
}

impl Note {
    /// Whether the holder of `device`'s token (None: the main token) was
    /// sent it.
    pub fn is_for(&self, device: Option<&str>) -> bool {
        match &self.to {
            Audience::Everyone => true,
            Audience::Only(d) => d.as_deref() == device,
        }
    }
}

/// `notes.json` in the storage root, oldest first.
pub struct Notes {
    path: PathBuf,
    list: Mutex<Vec<Note>>,
}

impl Notes {
    pub fn open(root: &Path) -> Result<Self> {
        let path = root.join("notes.json");
        let list = match std::fs::read(&path) {
            Ok(b) => {
                serde_json::from_slice(&b).with_context(|| format!("reading {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Notes {
            path,
            list: Mutex::new(list),
        })
    }

    pub fn add(&self, n: Note) {
        let mut l = self.list.lock().unwrap();
        l.push(n);
        let excess = l.len().saturating_sub(KEEP);
        l.drain(..excess);
        if let Err(e) = self.save(&l) {
            // The notification still goes out, and opens until a restart.
            warn!("keeping a notification: {e:#}");
        }
    }

    fn save(&self, l: &[Note]) -> Result<()> {
        let tmp = self.path.with_extension("json.partial");
        std::fs::write(&tmp, serde_json::to_vec_pretty(l)?)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn get(&self, id: &str, device: Option<&str>) -> Option<Note> {
        let l = self.list.lock().unwrap();
        l.iter().find(|n| n.id == id && n.is_for(device)).cloned()
    }

    /// The newest first.
    pub fn recent(&self, device: Option<&str>, limit: usize) -> Vec<Note> {
        let l = self.list.lock().unwrap();
        l.iter()
            .rev()
            .filter(|n| n.is_for(device))
            .take(limit)
            .cloned()
            .collect()
    }
}

/// `text` on one line, cut at a word to at most `max` characters.
pub fn shorten(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let cut: String = line.chars().take(max.saturating_sub(1)).collect();
    let cut = match cut.rfind(' ') {
        // A word longer than half the text is cut as it falls.
        Some(i) if i > cut.len() / 2 => &cut[..i],
        _ => &cut,
    };
    format!("{}…", cut.trim_end_matches([' ', ',', '.', ';', ':']))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(id: &str, to: Audience) -> Note {
        Note {
            id: id.into(),
            at_ms: 1,
            title: "t".into(),
            text: "x".into(),
            url: "/".into(),
            camera: None,
            event: None,
            to,
        }
    }

    #[test]
    fn a_personal_note_is_only_for_its_phone() {
        let dir = tempfile::tempdir().unwrap();
        let n = Notes::open(dir.path()).unwrap();
        n.add(note("all", Audience::Everyone));
        n.add(note("mine", Audience::Only(Some("p1".into()))));
        n.add(note("main", Audience::Only(None)));
        let ids = |d: Option<&str>| -> Vec<String> {
            n.recent(d, 10).into_iter().map(|n| n.id).collect()
        };
        assert_eq!(ids(Some("p1")), ["mine", "all"]);
        assert_eq!(ids(Some("p2")), ["all"]);
        assert_eq!(ids(None), ["main", "all"]);
        assert!(n.get("mine", Some("p2")).is_none());
        // Kept over a restart.
        let again = Notes::open(dir.path()).unwrap();
        assert!(again.get("mine", Some("p1")).is_some());
    }

    #[test]
    fn old_notes_are_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let n = Notes::open(dir.path()).unwrap();
        for i in 0..KEEP + 5 {
            n.add(note(&i.to_string(), Audience::Everyone));
        }
        assert_eq!(n.recent(None, 1000).len(), KEEP);
        assert!(n.get("4", None).is_none() && n.get("5", None).is_some());
    }

    #[test]
    fn long_texts_are_cut_at_a_word() {
        assert_eq!(shorten("Quiet\n\nnight.", 40), "Quiet night.");
        assert_eq!(
            shorten("A courier leaves, a parcel", 19),
            "A courier leaves…"
        );
        assert_eq!(shorten("ééééééééé", 4), "ééé…");
    }
}
