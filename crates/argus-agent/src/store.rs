//! The log of agent runs (`agent.sqlite` in the storage root): what was
//! asked, which tools were called, tokens and cost. API keys are never
//! written here; images are logged by size only.
//!
//! Every model call also gets a row in `agent_calls`: its local day,
//! feature (the run's kind), camera, tokens and cost. Daily spend, the
//! monthly cap and the Spend panel all read from there. Days are local
//! dates ("2026-12-13") in the configured timezone, fixed when the row is
//! written.

use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS agent_runs (
    id            INTEGER PRIMARY KEY,
    kind          TEXT NOT NULL,
    model         TEXT NOT NULL,
    started_ms    INTEGER NOT NULL,
    finished_ms   INTEGER,
    prompt        TEXT NOT NULL,
    steps         TEXT NOT NULL DEFAULT '[]',
    input_tokens  INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cost_usd      REAL NOT NULL DEFAULT 0,
    outcome       TEXT NOT NULL DEFAULT 'running',
    error         TEXT
);
CREATE INDEX IF NOT EXISTS agent_runs_by_time ON agent_runs (started_ms);
CREATE TABLE IF NOT EXISTS agent_calls (
    id            INTEGER PRIMARY KEY,
    run_id        INTEGER NOT NULL,
    at_ms         INTEGER NOT NULL,
    day           TEXT NOT NULL,
    feature       TEXT NOT NULL,
    camera        TEXT,
    model         TEXT NOT NULL,
    input_tokens  INTEGER NOT NULL DEFAULT 0,
    cached_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cost_usd      REAL NOT NULL DEFAULT 0,
    cost_source   TEXT NOT NULL,
    generation_id TEXT
);
CREATE INDEX IF NOT EXISTS agent_calls_by_day ON agent_calls (day);
CREATE TABLE IF NOT EXISTS agent_notices (
    key   TEXT PRIMARY KEY,
    at_ms INTEGER NOT NULL
);
"#;

/// Per-call rows are kept this long.
pub const KEEP_CALL_DAYS: i64 = 400;

/// Turns a time (ms since 1970) into its local date, "YYYY-MM-DD".
pub type LocalDay = Box<dyn Fn(i64) -> String + Send + Sync>;

/// The UTC date of `ms`, "YYYY-MM-DD" (the default without a timezone).
pub fn utc_day(ms: i64) -> String {
    let (y, m, d) = civil_from_days(ms.div_euclid(86_400_000));
    format!("{y:04}-{m:02}-{d:02}")
}

/// The first day of `day`'s month: "2026-12-13" -> "2026-12-01".
pub fn month_of(day: &str) -> String {
    format!("{}-01", day.get(..7).unwrap_or(day))
}

/// One model call, as logged.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CallRow {
    pub run_id: i64,
    pub at_ms: i64,
    pub day: String,
    pub feature: String,
    pub camera: Option<String>,
    pub model: String,
    pub input_tokens: i64,
    pub cached_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
    /// "reported" (by the provider) or "estimated" (from config prices).
    pub cost_source: String,
    pub generation_id: Option<String>,
}

/// Spend on one day.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DayTotal {
    pub day: String,
    pub cost_usd: f64,
    pub calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

/// Spend for one feature or camera over some days.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Share {
    /// The feature (run kind) or camera; None for calls with no camera.
    pub name: Option<String>,
    pub cost_usd: f64,
    pub calls: i64,
}

pub struct RunStore {
    db: Mutex<Connection>,
    local_day: LocalDay,
}

/// One logged run, for listing.
#[derive(Clone, Debug, Serialize)]
pub struct RunRow {
    pub id: i64,
    pub kind: String,
    pub model: String,
    pub started_ms: i64,
    pub finished_ms: Option<i64>,
    pub prompt: String,
    pub steps: serde_json::Value,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
    pub outcome: String,
    pub error: Option<String>,
}

/// Midnight UTC at the start of the month holding `now_ms`.
pub fn month_start_ms(now_ms: i64) -> i64 {
    // Days since 1970-01-01 to the first of this month (proleptic
    // Gregorian), without a date library.
    let days = now_ms.div_euclid(86_400_000);
    let (y, m, _) = civil_from_days(days);
    days_from_civil(y, m, 1) * 86_400_000
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The camera named on a summary prompt's "Camera: ..." line.
fn camera_in_prompt(prompt: &str) -> Option<String> {
    prompt
        .lines()
        .find_map(|l| l.strip_prefix("Camera: "))
        .map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty())
}

/// A run logged before per-call rows: id, kind, model, started, prompt,
/// input and output tokens, cost.
type OldRun = (i64, String, String, i64, String, i64, i64, f64);

/// Sets up the tables and brings an older log up to date: a `camera`
/// column on runs, and one estimated call row for each run logged before
/// calls were.
fn migrate(db: &Connection, local_day: &LocalDay) -> Result<()> {
    db.execute_batch(SCHEMA)?;
    let has_camera = db
        .prepare("SELECT 1 FROM pragma_table_info('agent_runs') WHERE name = 'camera'")?
        .exists([])?;
    if !has_camera {
        db.execute_batch("ALTER TABLE agent_runs ADD COLUMN camera TEXT")?;
    }
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        let old: Vec<OldRun> = db
            .prepare(
                "SELECT id, kind, model, started_ms, prompt, input_tokens, output_tokens, cost_usd
                   FROM agent_runs r
                  WHERE (input_tokens > 0 OR cost_usd > 0)
                    AND NOT EXISTS (SELECT 1 FROM agent_calls c WHERE c.run_id = r.id)",
            )?
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })?
            .collect::<Result<_, _>>()?;
        for (id, kind, model, at, prompt, input, output, cost) in old {
            let camera = (kind == "event-summary")
                .then(|| camera_in_prompt(&prompt))
                .flatten();
            db.execute(
                "INSERT INTO agent_calls (run_id, at_ms, day, feature, camera, model,
                        input_tokens, output_tokens, cost_usd, cost_source)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'estimated')",
                params![
                    id,
                    at,
                    local_day(at),
                    kind,
                    camera,
                    model,
                    input,
                    output,
                    cost
                ],
            )?;
            db.execute(
                "UPDATE agent_runs SET camera = ?2 WHERE id = ?1",
                params![id, camera],
            )?;
        }
        db.execute_batch("PRAGMA user_version = 1")?;
    }
    Ok(())
}

impl RunStore {
    /// Opens the log; days are UTC dates.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_in(path, Box::new(utc_day))
    }

    /// Opens the log; days are local dates as `local_day` gives them.
    pub fn open_in(path: &Path, local_day: LocalDay) -> Result<Self> {
        let db = Connection::open(path)?;
        migrate(&db, &local_day)?;
        Ok(RunStore {
            db: Mutex::new(db),
            local_day,
        })
    }

    pub fn in_memory() -> Result<Self> {
        Self::in_memory_in(Box::new(utc_day))
    }

    pub fn in_memory_in(local_day: LocalDay) -> Result<Self> {
        let db = Connection::open_in_memory()?;
        migrate(&db, &local_day)?;
        Ok(RunStore {
            db: Mutex::new(db),
            local_day,
        })
    }

    /// The local date of `ms`.
    pub fn day_of(&self, ms: i64) -> String {
        (self.local_day)(ms)
    }

    pub fn start(&self, kind: &str, model: &str, prompt: &str, now_ms: i64) -> Result<i64> {
        self.start_for(kind, None, model, prompt, now_ms)
    }

    /// Starts a run about one camera (or none).
    pub fn start_for(
        &self,
        kind: &str,
        camera: Option<&str>,
        model: &str,
        prompt: &str,
        now_ms: i64,
    ) -> Result<i64> {
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO agent_runs (kind, model, started_ms, prompt, camera)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![kind, model, now_ms, prompt, camera],
        )?;
        Ok(db.last_insert_rowid())
    }

    /// Logs one model call. `call.day` is filled from `at_ms` if empty.
    pub fn record_call(&self, call: &CallRow) -> Result<()> {
        let day = if call.day.is_empty() {
            self.day_of(call.at_ms)
        } else {
            call.day.clone()
        };
        self.db.lock().unwrap().execute(
            "INSERT INTO agent_calls (run_id, at_ms, day, feature, camera, model, input_tokens,
                    cached_tokens, output_tokens, cost_usd, cost_source, generation_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                call.run_id,
                call.at_ms,
                day,
                call.feature,
                call.camera,
                call.model,
                call.input_tokens,
                call.cached_tokens,
                call.output_tokens,
                call.cost_usd,
                call.cost_source,
                call.generation_id
            ],
        )?;
        Ok(())
    }

    /// Dollars spent on calls on or after local day `from_day`.
    pub fn spent_from_day(&self, from_day: &str) -> Result<f64> {
        Ok(self.db.lock().unwrap().query_row(
            "SELECT COALESCE(SUM(cost_usd), 0) FROM agent_calls WHERE day >= ?1",
            params![from_day],
            |r| r.get(0),
        )?)
    }

    /// Totals per local day from `from_day` to `to_day` (inclusive); days
    /// without calls are left out.
    pub fn daily(&self, from_day: &str, to_day: &str) -> Result<Vec<DayTotal>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT day, SUM(cost_usd), COUNT(*), SUM(input_tokens), SUM(output_tokens)
               FROM agent_calls WHERE day >= ?1 AND day <= ?2 GROUP BY day ORDER BY day",
        )?;
        let rows = st
            .query_map(params![from_day, to_day], |r| {
                Ok(DayTotal {
                    day: r.get(0)?,
                    cost_usd: r.get(1)?,
                    calls: r.get(2)?,
                    input_tokens: r.get(3)?,
                    output_tokens: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Spend per feature (`by = "feature"`) or camera (`by = "camera"`)
    /// over the days given, most expensive first.
    pub fn shares(&self, by: &str, from_day: &str, to_day: &str) -> Result<Vec<Share>> {
        let col = match by {
            "camera" => "camera",
            _ => "feature",
        };
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(&format!(
            "SELECT {col}, SUM(cost_usd), COUNT(*) FROM agent_calls
              WHERE day >= ?1 AND day <= ?2 GROUP BY {col} ORDER BY SUM(cost_usd) DESC, {col}"
        ))?;
        let rows = st
            .query_map(params![from_day, to_day], |r| {
                Ok(Share {
                    name: r.get(0)?,
                    cost_usd: r.get(1)?,
                    calls: r.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Runs with calls on or after local day `from_day`.
    pub fn runs_from_day(&self, from_day: &str) -> Result<i64> {
        Ok(self.db.lock().unwrap().query_row(
            "SELECT COUNT(DISTINCT run_id) FROM agent_calls WHERE day >= ?1",
            params![from_day],
            |r| r.get(0),
        )?)
    }

    /// The most expensive calls on one day.
    pub fn top_calls(&self, day: &str, limit: usize) -> Result<Vec<CallRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT run_id, at_ms, day, feature, camera, model, input_tokens, cached_tokens,
                    output_tokens, cost_usd, cost_source, generation_id
               FROM agent_calls WHERE day = ?1 ORDER BY cost_usd DESC, at_ms DESC LIMIT ?2",
        )?;
        let rows = st
            .query_map(params![day, limit as i64], |r| {
                Ok(CallRow {
                    run_id: r.get(0)?,
                    at_ms: r.get(1)?,
                    day: r.get(2)?,
                    feature: r.get(3)?,
                    camera: r.get(4)?,
                    model: r.get(5)?,
                    input_tokens: r.get(6)?,
                    cached_tokens: r.get(7)?,
                    output_tokens: r.get(8)?,
                    cost_usd: r.get(9)?,
                    cost_source: r.get(10)?,
                    generation_id: r.get(11)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The share of spend since `from_day` priced from config rather than
    /// reported by the provider (0 to 1).
    pub fn estimated_share(&self, from_day: &str) -> Result<f64> {
        let (est, all): (f64, f64) = self.db.lock().unwrap().query_row(
            "SELECT COALESCE(SUM(CASE WHEN cost_source = 'estimated' THEN cost_usd END), 0),
                    COALESCE(SUM(cost_usd), 0)
               FROM agent_calls WHERE day >= ?1",
            params![from_day],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(if all > 0.0 { est / all } else { 0.0 })
    }

    /// Records `key` (e.g. "budget:2026-12-13") and says whether it is
    /// new, so each notice is sent once.
    pub fn note_once(&self, key: &str, now_ms: i64) -> Result<bool> {
        let n = self.db.lock().unwrap().execute(
            "INSERT OR IGNORE INTO agent_notices (key, at_ms) VALUES (?1, ?2)",
            params![key, now_ms],
        )?;
        Ok(n == 1)
    }

    /// Drops call rows older than `KEEP_CALL_DAYS` before `now_ms`.
    pub fn prune_calls(&self, now_ms: i64) -> Result<usize> {
        let before = self.day_of(now_ms - KEEP_CALL_DAYS * 86_400_000);
        Ok(self
            .db
            .lock()
            .unwrap()
            .execute("DELETE FROM agent_calls WHERE day < ?1", params![before])?)
    }

    /// Updates a run's steps and totals so far.
    pub fn update(
        &self,
        id: i64,
        steps: &serde_json::Value,
        input_tokens: u64,
        output_tokens: u64,
        cost_usd: f64,
    ) -> Result<()> {
        self.db.lock().unwrap().execute(
            "UPDATE agent_runs SET steps = ?2, input_tokens = ?3, output_tokens = ?4, cost_usd = ?5 WHERE id = ?1",
            params![id, steps.to_string(), input_tokens as i64, output_tokens as i64, cost_usd],
        )?;
        Ok(())
    }

    pub fn finish(&self, id: i64, outcome: &str, error: Option<&str>, now_ms: i64) -> Result<()> {
        self.db.lock().unwrap().execute(
            "UPDATE agent_runs SET outcome = ?2, error = ?3, finished_ms = ?4 WHERE id = ?1",
            params![id, outcome, error, now_ms],
        )?;
        Ok(())
    }

    /// Dollars spent since `from_ms` (the month's start).
    pub fn spent_since(&self, from_ms: i64) -> Result<f64> {
        Ok(self.db.lock().unwrap().query_row(
            "SELECT COALESCE(SUM(cost_usd), 0) FROM agent_runs WHERE started_ms >= ?1",
            params![from_ms],
            |r| r.get(0),
        )?)
    }

    pub fn runs_since(&self, from_ms: i64) -> Result<i64> {
        Ok(self.db.lock().unwrap().query_row(
            "SELECT COUNT(*) FROM agent_runs WHERE started_ms >= ?1",
            params![from_ms],
            |r| r.get(0),
        )?)
    }

    /// The most recent runs, newest first.
    pub fn recent(&self, limit: usize) -> Result<Vec<RunRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT id, kind, model, started_ms, finished_ms, prompt, steps, input_tokens,
                    output_tokens, cost_usd, outcome, error
               FROM agent_runs ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = st
            .query_map(params![limit as i64], |r| {
                let steps: String = r.get(6)?;
                Ok(RunRow {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    model: r.get(2)?,
                    started_ms: r.get(3)?,
                    finished_ms: r.get(4)?,
                    prompt: r.get(5)?,
                    steps: serde_json::from_str(&steps).unwrap_or_default(),
                    input_tokens: r.get(7)?,
                    output_tokens: r.get(8)?,
                    cost_usd: r.get(9)?,
                    outcome: r.get(10)?,
                    error: r.get(11)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_start() {
        // 2026-11-18T04:56:46Z -> 2026-11-01T00:00:00Z.
        assert_eq!(month_start_ms(1_794_891_406_000), 1_793_491_200_000);
        // 2024-02-29 -> 2024-02-01; 1970-01-01 -> 0.
        assert_eq!(month_start_ms(1_709_164_800_000), 1_706_745_600_000);
        assert_eq!(month_start_ms(0), 0);
    }

    #[test]
    fn spend_is_summed_per_month() {
        let s = RunStore::in_memory().unwrap();
        let a = s.start("import", "m", "draw", 1_000).unwrap();
        s.update(a, &serde_json::json!([]), 10, 5, 0.25).unwrap();
        s.finish(a, "ok", None, 2_000).unwrap();
        let b = s.start("ask", "m", "x", 5_000).unwrap();
        s.update(b, &serde_json::json!([]), 1, 1, 0.5).unwrap();
        assert_eq!(s.spent_since(0).unwrap(), 0.75);
        assert_eq!(s.spent_since(3_000).unwrap(), 0.5);
        assert_eq!(s.runs_since(0).unwrap(), 2);
        let r = s.recent(10).unwrap();
        assert_eq!(r[0].kind, "ask");
        assert_eq!(r[1].outcome, "ok");
    }

    #[test]
    fn days_months_and_old_runs_are_backfilled() {
        assert_eq!(utc_day(1_794_891_406_000), "2026-11-17");
        // 23:30 UTC is the next morning in Perth.
        assert_eq!(utc_day(1_794_958_200_000 + 8 * 3_600_000), "2026-11-18");
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(month_of("2026-12-13"), "2026-12-01");
        // A log from before per-call rows: one run, priced, about a camera.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sqlite");
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE agent_runs (id INTEGER PRIMARY KEY, kind TEXT NOT NULL,
                  model TEXT NOT NULL, started_ms INTEGER NOT NULL, finished_ms INTEGER,
                  prompt TEXT NOT NULL, steps TEXT NOT NULL DEFAULT '[]',
                  input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
                  cost_usd REAL NOT NULL DEFAULT 0, outcome TEXT NOT NULL DEFAULT 'running', error TEXT);
                 INSERT INTO agent_runs (kind, model, started_ms, prompt, input_tokens, output_tokens, cost_usd, outcome)
                 VALUES ('event-summary', 'm', 1794891406000, 'sys\n---\nCamera: back_yard\nTime: x', 5600, 140, 0.001, 'ok'),
                        ('daily-brief', 'm', 1794891406000, 'brief', 0, 0, 0, 'error');",
            )
            .unwrap();
        }
        // 04:56 UTC on the 17th is 12:56 the same day in Perth.
        let s = RunStore::open_in(&path, Box::new(|ms| utc_day(ms + 8 * 3_600_000))).unwrap();
        let days = s.daily("2026-11-01", "2026-11-30").unwrap();
        assert_eq!(days.len(), 1);
        assert_eq!((days[0].day.as_str(), days[0].calls), ("2026-11-17", 1));
        let cams = s.shares("camera", "2026-11-17", "2026-11-17").unwrap();
        assert_eq!(cams[0].name.as_deref(), Some("back_yard"));
        assert_eq!(s.estimated_share("2026-11-01").unwrap(), 1.0);
        drop(s);
        // Opening again doesn't add the rows twice.
        let s = RunStore::open(&path).unwrap();
        assert_eq!(s.daily("2026-11-01", "2026-11-30").unwrap()[0].calls, 1);
        assert!(s.note_once("budget:2026-11-18", 1).unwrap());
        assert!(!s.note_once("budget:2026-11-18", 2).unwrap());
    }
}
