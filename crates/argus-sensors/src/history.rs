//! Readings kept in SQLite: every device's latest reading (so the map
//! knows how old it is after a restart) and a history of each value.
//!
//! A value is written when it changes, and at most every
//! [`HEARTBEAT_MS`] while it doesn't, so a chatty device (link quality
//! changes on every message) doesn't fill the disk. Link quality isn't
//! kept at all.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{KINDS, Reading};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS reading (
    ieee   TEXT NOT NULL,
    kind   TEXT NOT NULL,
    t_ms   INTEGER NOT NULL,
    value  REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS reading_by_device ON reading (ieee, kind, t_ms);
CREATE INDEX IF NOT EXISTS reading_by_time ON reading (t_ms);
CREATE TABLE IF NOT EXISTS latest (
    ieee     TEXT PRIMARY KEY,
    t_ms     INTEGER NOT NULL,
    reading  TEXT NOT NULL
);
"#;

/// An unchanged value is written again after this long.
pub const HEARTBEAT_MS: i64 = 15 * 60 * 1000;

/// The most points [`History::series`] returns.
pub const MAX_POINTS: usize = 5000;

pub struct History {
    db: Connection,
    /// The last value written per (device, kind): when and what.
    last: HashMap<(String, &'static str), (i64, f64)>,
}

impl History {
    pub fn open(path: &Path) -> Result<History> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let db = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.execute_batch(SCHEMA)?;
        Ok(History {
            db,
            last: HashMap::new(),
        })
    }

    pub fn in_memory() -> Result<History> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(SCHEMA)?;
        Ok(History {
            db,
            last: HashMap::new(),
        })
    }

    fn last_written(&mut self, ieee: &str, kind: &'static str) -> Result<Option<(i64, f64)>> {
        let key = (ieee.to_owned(), kind);
        if let Some(v) = self.last.get(&key) {
            return Ok(Some(*v));
        }
        let row = self
            .db
            .query_row(
                "SELECT t_ms, value FROM reading WHERE ieee = ?1 AND kind = ?2
                 ORDER BY t_ms DESC LIMIT 1",
                params![ieee, kind],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
            )
            .optional()?;
        if let Some(v) = row {
            self.last.insert(key, v);
        }
        Ok(row)
    }

    /// Records what `ieee` reported at `t_ms`. Returns how many values
    /// went into the history.
    pub fn record(&mut self, ieee: &str, t_ms: i64, r: &Reading) -> Result<usize> {
        let json = serde_json::to_string(r)?;
        let mut wrote = Vec::new();
        for &kind in KINDS {
            if kind == "linkquality" {
                continue;
            }
            let Some(v) = r.get(kind) else { continue };
            let due = match self.last_written(ieee, kind)? {
                None => true,
                Some((t, old)) => t_ms > t && (old != v || t_ms - t >= HEARTBEAT_MS),
            };
            if due {
                wrote.push((kind, v));
            }
        }
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO latest (ieee, t_ms, reading) VALUES (?1, ?2, ?3)
             ON CONFLICT (ieee) DO UPDATE SET t_ms = excluded.t_ms, reading = excluded.reading
             WHERE excluded.t_ms >= latest.t_ms",
            params![ieee, t_ms, json],
        )?;
        for (kind, v) in &wrote {
            tx.execute(
                "INSERT INTO reading (ieee, kind, t_ms, value) VALUES (?1, ?2, ?3, ?4)",
                params![ieee, kind, t_ms, v],
            )?;
        }
        tx.commit()?;
        let written = wrote.len();
        for (kind, v) in wrote {
            self.last.insert((ieee.to_owned(), kind), (t_ms, v));
        }
        Ok(written)
    }

    /// Every device's latest reading: (IEEE address, Unix ms, reading).
    pub fn latest(&self) -> Result<Vec<(String, i64, Reading)>> {
        let mut st = self
            .db
            .prepare("SELECT ieee, t_ms, reading FROM latest ORDER BY ieee")?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (ieee, t, json) = row?;
            if let Ok(r) = serde_json::from_str(&json) {
                out.push((ieee, t, r));
            }
        }
        Ok(out)
    }

    /// `kind` from `ieee` between `from_ms` and `to_ms`, oldest first, with
    /// the value just before `from_ms` too (so a line starts at the left
    /// edge). At most [`MAX_POINTS`].
    pub fn series(
        &self,
        ieee: &str,
        kind: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<(i64, f64)>> {
        let before = self
            .db
            .query_row(
                "SELECT t_ms, value FROM reading WHERE ieee = ?1 AND kind = ?2 AND t_ms < ?3
                 ORDER BY t_ms DESC LIMIT 1",
                params![ieee, kind, from_ms],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
            )
            .optional()?;
        let mut st = self.db.prepare(
            "SELECT t_ms, value FROM reading WHERE ieee = ?1 AND kind = ?2
             AND t_ms >= ?3 AND t_ms <= ?4 ORDER BY t_ms LIMIT ?5",
        )?;
        let mut out: Vec<(i64, f64)> = before.into_iter().collect();
        let rows = st.query_map(
            params![ieee, kind, from_ms, to_ms, MAX_POINTS as i64],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
        )?;
        for row in rows {
            out.push(row?);
        }
        out.truncate(MAX_POINTS);
        Ok(out)
    }

    /// Forgets history from before `before_ms`. Returns how many values
    /// went.
    pub fn prune(&mut self, before_ms: i64) -> Result<usize> {
        let n = self
            .db
            .execute("DELETE FROM reading WHERE t_ms < ?1", params![before_ms])?;
        Ok(n)
    }

    /// Forgets a device entirely (it left the network).
    pub fn forget(&mut self, ieee: &str) -> Result<()> {
        self.db
            .execute("DELETE FROM reading WHERE ieee = ?1", params![ieee])?;
        self.db
            .execute("DELETE FROM latest WHERE ieee = ?1", params![ieee])?;
        self.last.retain(|k, _| k.0 != ieee);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60 * 1000;

    fn temp(t: f64) -> Reading {
        Reading {
            temperature: Some(t),
            humidity: Some(50.0),
            linkquality: Some(100.0),
            ..Default::default()
        }
    }

    #[test]
    fn writes_changes_and_heartbeats_only() {
        let mut h = History::in_memory().unwrap();
        let d = "0x00158d0001";
        // First report: temperature and humidity (not link quality).
        assert_eq!(h.record(d, 0, &temp(23.0)).unwrap(), 2);
        // Same values a minute later: nothing.
        assert_eq!(h.record(d, MIN, &temp(23.0)).unwrap(), 0);
        // Temperature moves: only it.
        assert_eq!(h.record(d, 2 * MIN, &temp(23.5)).unwrap(), 1);
        // Unchanged for the heartbeat: both again.
        assert_eq!(h.record(d, 2 * MIN + HEARTBEAT_MS, &temp(23.5)).unwrap(), 2);
        // An older message (replayed) writes nothing.
        assert_eq!(h.record(d, MIN, &temp(30.0)).unwrap(), 0);
        let s = h.series(d, "temperature", 0, i64::MAX).unwrap();
        assert_eq!(
            s,
            vec![(0, 23.0), (2 * MIN, 23.5), (2 * MIN + HEARTBEAT_MS, 23.5)]
        );
        // The latest reading is the newest, not the replayed one.
        let l = h.latest().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].1, 2 * MIN + HEARTBEAT_MS);
        assert_eq!(l[0].2.temperature, Some(23.5));
    }

    #[test]
    fn series_starts_with_the_value_before() {
        let mut h = History::in_memory().unwrap();
        let d = "a";
        h.record(d, 0, &temp(20.0)).unwrap();
        h.record(d, 10 * MIN, &temp(21.0)).unwrap();
        h.record(d, 20 * MIN, &temp(22.0)).unwrap();
        let s = h.series(d, "temperature", 15 * MIN, 30 * MIN).unwrap();
        assert_eq!(s, vec![(10 * MIN, 21.0), (20 * MIN, 22.0)]);
        assert!(h.series(d, "pressure", 0, i64::MAX).unwrap().is_empty());
    }

    #[test]
    fn survives_reopening_and_prunes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sensors.db");
        {
            let mut h = History::open(&path).unwrap();
            h.record("a", 0, &temp(20.0)).unwrap();
            h.record("a", 10 * MIN, &temp(21.0)).unwrap();
        }
        let mut h = History::open(&path).unwrap();
        // Remembers what it last wrote, so an unchanged value isn't
        // written again.
        assert_eq!(h.record("a", 11 * MIN, &temp(21.0)).unwrap(), 0);
        assert_eq!(h.latest().unwrap()[0].1, 11 * MIN);
        assert_eq!(h.prune(5 * MIN).unwrap(), 2);
        assert_eq!(h.series("a", "temperature", 0, i64::MAX).unwrap().len(), 1);
        h.forget("a").unwrap();
        assert!(h.latest().unwrap().is_empty());
    }
}
