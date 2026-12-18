//! Reminders: "bins out at 7 pm on Mondays", "Olivia's library books
//! tomorrow". Each is for one person or the whole family. When one comes
//! due, Argus sends a notification to that person's phones (everyone's,
//! for the family) and the fridge shows it until someone ticks it off.
//!
//! A repeating reminder moves to its next time when it's ticked off; if
//! nobody ticks it, it still moves on when that next time comes, and rings
//! again. Times repeat in the house's time zone, so "7 pm every Monday"
//! stays 7 pm.
//!
//! Kept in `reminders.json` in the storage root.
//!
//! HTTP (any token):
//! * `GET /api/reminders`: the ones still to do, soonest first, and those
//!   ticked off in the last day.
//! * `POST /api/reminders` `{text, due_ms, person, repeat}`.
//! * `PUT /api/reminders/{id}` `{text, due_ms, person, repeat, done}`.
//! * `DELETE /api/reminders/{id}`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{Datelike, LocalResult, Months, NaiveDateTime, TimeZone, Weekday};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use crate::push::{Notification, Notifier};

/// How often the clock is checked.
const TICK: Duration = Duration::from_secs(15);
/// Ticked-off reminders are kept this long (for the fridge's "done").
const KEEP_DONE_MS: i64 = 24 * 3_600_000;
const MAX_REMINDERS: usize = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    #[default]
    Never,
    Daily,
    Weekdays,
    Weekly,
    Monthly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reminder {
    pub id: String,
    pub text: String,
    /// When it's next due.
    pub due_ms: i64,
    /// Whose it is; none is the family's.
    #[serde(default)]
    pub person: Option<String>,
    #[serde(default)]
    pub repeat: Repeat,
    /// The due time it last rang for.
    #[serde(default)]
    pub rang_ms: Option<i64>,
    /// Ticked off (one-off reminders only).
    #[serde(default)]
    pub done_ms: Option<i64>,
    /// Who made it, if their phone said.
    #[serde(default)]
    pub by: Option<String>,
    pub created_ms: i64,
}

/// A new reminder, or changes to one.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ReminderEdit {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub due_ms: Option<i64>,
    /// `null` makes it the family's.
    #[serde(default, deserialize_with = "present")]
    pub person: Option<Option<String>>,
    #[serde(default)]
    pub repeat: Option<Repeat>,
    #[serde(default)]
    pub done: Option<bool>,
}

fn present<'de, D, T>(d: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// A reminder that just came due: who to tell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rung {
    pub id: String,
    pub text: String,
    pub person: Option<String>,
}

fn local(tz: Tz, naive: NaiveDateTime) -> Option<i64> {
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(t) => Some(t.timestamp_millis()),
        // A clock change: the earlier of the two, or an hour on.
        LocalResult::Ambiguous(a, _) => Some(a.timestamp_millis()),
        LocalResult::None => tz
            .from_local_datetime(&(naive + chrono::Duration::hours(1)))
            .earliest()
            .map(|t| t.timestamp_millis()),
    }
}

/// The time after `due_ms` that `repeat` comes round again, at the same
/// local time of day.
pub fn next_time(due_ms: i64, repeat: Repeat, tz: Tz) -> Option<i64> {
    let at = tz.timestamp_millis_opt(due_ms).single()?.naive_local();
    let next = match repeat {
        Repeat::Never => return None,
        Repeat::Daily => at + chrono::Days::new(1),
        Repeat::Weekly => at + chrono::Days::new(7),
        Repeat::Weekdays => {
            let mut n = at + chrono::Days::new(1);
            while matches!(n.weekday(), Weekday::Sat | Weekday::Sun) {
                n = n + chrono::Days::new(1);
            }
            n
        }
        // The 31st becomes the last day of a shorter month.
        Repeat::Monthly => at.checked_add_months(Months::new(1))?,
    };
    local(tz, next)
}

/// The latest time `repeat` came round at or before `now` (or `due_ms`
/// itself if it's still ahead).
pub fn catch_up(due_ms: i64, repeat: Repeat, tz: Tz, now: i64) -> i64 {
    let mut due = due_ms;
    for _ in 0..4000 {
        match next_time(due, repeat, tz) {
            Some(n) if n <= now => due = n,
            _ => break,
        }
    }
    due
}

fn random_id() -> Result<String> {
    let mut b = [0u8; 6];
    getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn clean(text: &str) -> Result<String> {
    let t = text.split_whitespace().collect::<Vec<_>>().join(" ");
    anyhow::ensure!(!t.is_empty(), "what's the reminder?");
    anyhow::ensure!(t.chars().count() <= 200, "that reminder is too long");
    Ok(t)
}

pub struct Reminders {
    path: PathBuf,
    list: Mutex<Vec<Reminder>>,
    tz: Tz,
}

impl Reminders {
    pub fn open(root: &Path, tz: Tz) -> Result<Self> {
        let path = root.join("reminders.json");
        let list = match std::fs::read(&path) {
            Ok(b) => {
                serde_json::from_slice(&b).with_context(|| format!("reading {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Reminders {
            path,
            list: Mutex::new(list),
            tz,
        })
    }

    fn change<T>(&self, f: impl FnOnce(&mut Vec<Reminder>) -> Result<T>) -> Result<T> {
        let mut cur = self.list.lock().unwrap();
        let mut next = cur.clone();
        let out = f(&mut next)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&next)?)?;
        std::fs::rename(&tmp, &self.path)?;
        *cur = next;
        Ok(out)
    }

    /// (still to do, soonest first; ticked off in the last day).
    pub fn list(&self, now: i64) -> (Vec<Reminder>, Vec<Reminder>) {
        let all = self.list.lock().unwrap().clone();
        let (mut done, mut open): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|r| r.done_ms.is_some());
        open.sort_by_key(|r| r.due_ms);
        done.retain(|r| r.done_ms.is_some_and(|d| d > now - KEEP_DONE_MS));
        done.sort_by_key(|r| std::cmp::Reverse(r.done_ms));
        (open, done)
    }

    pub fn add(&self, e: &ReminderEdit, by: Option<String>, now: i64) -> Result<Reminder> {
        let text = clean(e.text.as_deref().unwrap_or(""))?;
        let due_ms = e.due_ms.context("when is it due?")?;
        let r = Reminder {
            id: random_id()?,
            text,
            due_ms,
            person: e.person.clone().flatten(),
            repeat: e.repeat.unwrap_or_default(),
            // One made for a time already past doesn't ring.
            rang_ms: (due_ms <= now).then_some(due_ms),
            done_ms: None,
            by,
            created_ms: now,
        };
        self.change(|l| {
            anyhow::ensure!(
                l.len() < MAX_REMINDERS,
                "that's as many reminders as Argus keeps"
            );
            l.push(r.clone());
            Ok(())
        })?;
        Ok(r)
    }

    pub fn edit(&self, id: &str, e: &ReminderEdit, now: i64) -> Result<Option<Reminder>> {
        let text = e.text.as_deref().map(clean).transpose()?;
        let tz = self.tz;
        self.change(|l| {
            let Some(r) = l.iter_mut().find(|r| r.id == id) else {
                return Ok(None);
            };
            if let Some(t) = text {
                r.text = t;
            }
            if let Some(p) = &e.person {
                r.person = p.clone();
            }
            if let Some(rep) = e.repeat {
                r.repeat = rep;
            }
            if let Some(d) = e.due_ms {
                r.due_ms = d;
                r.rang_ms = (d <= now).then_some(d);
                r.done_ms = None;
            }
            match e.done {
                Some(true) => match r.repeat {
                    Repeat::Never => r.done_ms = Some(now),
                    // Done for this time (even if early): on to the next.
                    rep => {
                        let n = catch_up(r.due_ms, rep, tz, now);
                        r.due_ms = next_time(n, rep, tz).unwrap_or(n);
                        r.rang_ms = None;
                    }
                },
                Some(false) => r.done_ms = None,
                None => {}
            }
            Ok(Some(r.clone()))
        })
    }

    pub fn remove(&self, id: &str) -> Result<bool> {
        self.change(|l| {
            let before = l.len();
            l.retain(|r| r.id != id);
            Ok(l.len() != before)
        })
    }

    /// Someone left the household: their reminders become the family's.
    pub fn forget_person(&self, person: &str) -> Result<()> {
        if !self
            .list
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.person.as_deref() == Some(person))
        {
            return Ok(());
        }
        self.change(|l| {
            for r in l.iter_mut() {
                if r.person.as_deref() == Some(person) {
                    r.person = None;
                }
            }
            Ok(())
        })
    }

    /// The reminders that have come due since they last rang. A repeating
    /// one nobody ticked off moves on to its latest time first. Old
    /// ticked-off ones are dropped.
    pub fn tick(&self, now: i64) -> Result<Vec<Rung>> {
        let tz = self.tz;
        let needs = {
            let l = self.list.lock().unwrap();
            l.iter().any(|r| {
                (r.done_ms.is_none() && r.due_ms <= now && r.rang_ms != Some(r.due_ms))
                    || (r.done_ms.is_none()
                        && r.repeat != Repeat::Never
                        && next_time(r.due_ms, r.repeat, tz).is_some_and(|n| n <= now))
                    || r.done_ms.is_some_and(|d| d <= now - KEEP_DONE_MS)
            })
        };
        if !needs {
            return Ok(Vec::new());
        }
        self.change(|l| {
            l.retain(|r| !r.done_ms.is_some_and(|d| d <= now - KEEP_DONE_MS));
            let mut rung = Vec::new();
            for r in l.iter_mut().filter(|r| r.done_ms.is_none()) {
                if r.repeat != Repeat::Never {
                    r.due_ms = catch_up(r.due_ms, r.repeat, tz, now);
                }
                if r.due_ms <= now && r.rang_ms != Some(r.due_ms) {
                    r.rang_ms = Some(r.due_ms);
                    rung.push(Rung {
                        id: r.id.clone(),
                        text: r.text.clone(),
                        person: r.person.clone(),
                    });
                }
            }
            Ok(rung)
        })
    }

    /// Checks the clock every few seconds and rings what's due: the
    /// person's phones, or everyone's for the family.
    pub fn spawn(
        self: Arc<Self>,
        notifier: Option<Arc<Notifier>>,
        devices: Option<Arc<crate::devices::Devices>>,
        home: Option<Arc<crate::home::Home>>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(TICK);
            loop {
                tick.tick().await;
                let now = chrono::Utc::now().timestamp_millis();
                let rung = match self.tick(now) {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!("reminders: {e:#}");
                        continue;
                    }
                };
                let Some(n) = &notifier else { continue };
                for r in rung {
                    let who = r
                        .person
                        .as_deref()
                        .and_then(|p| home.as_ref().and_then(|h| h.person(p)));
                    let note = Notification {
                        title: match &who {
                            Some(p) => format!("Reminder for {}", p.name),
                            None => "Reminder".into(),
                        },
                        body: r.text.clone(),
                        url: "/?today".into(),
                        tag: format!("reminder-{}", r.id),
                    };
                    match (&r.person, &devices) {
                        (Some(p), Some(d)) => {
                            let phones: Vec<String> = d
                                .list()
                                .into_iter()
                                .filter(|x| x.person.as_deref() == Some(p))
                                .map(|x| x.id)
                                .collect();
                            if phones.is_empty() {
                                // No phone of theirs: everyone hears it.
                                n.send(&note, None).await;
                            }
                            for id in phones {
                                n.send(&note, Some(Some(&id))).await;
                            }
                        }
                        _ => {
                            n.send(&note, None).await;
                        }
                    }
                }
            }
        })
    }
}

pub mod http {
    //! The reminder routes (see the module docs).

    use std::sync::Arc;

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Json, Response};
    use serde_json::json;

    use super::{ReminderEdit, Reminders};
    use crate::http::{AppState, DeviceId};

    fn reminders(st: &AppState) -> Result<&Arc<Reminders>, (StatusCode, &'static str)> {
        st.reminders
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "reminders are not enabled"))
    }

    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn check_person(st: &AppState, e: &ReminderEdit) -> Result<(), (StatusCode, &'static str)> {
        if let Some(Some(p)) = &e.person
            && !st.home.as_ref().is_some_and(|h| h.person(p).is_some())
        {
            return Err((StatusCode::BAD_REQUEST, "no such person"));
        }
        Ok(())
    }

    pub async fn get(State(st): State<AppState>) -> Response {
        let r = match reminders(&st) {
            Ok(r) => r,
            Err(e) => return e.into_response(),
        };
        let now = now_ms();
        let (open, done) = r.list(now);
        Json(json!({ "reminders": open, "done": done, "now_ms": now })).into_response()
    }

    pub async fn add(
        State(st): State<AppState>,
        device: Option<axum::Extension<DeviceId>>,
        Json(e): Json<ReminderEdit>,
    ) -> Response {
        let r = match reminders(&st) {
            Ok(r) => r,
            Err(e) => return e.into_response(),
        };
        if let Err(resp) = check_person(&st, &e) {
            return resp.into_response();
        }
        let by = crate::lists::http::asker(&st, device);
        match r.add(&e, by, now_ms()) {
            Ok(x) => (StatusCode::CREATED, Json(json!({ "reminder": x }))).into_response(),
            Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        }
    }

    pub async fn edit(
        State(st): State<AppState>,
        Path(id): Path<String>,
        Json(e): Json<ReminderEdit>,
    ) -> Response {
        let r = match reminders(&st) {
            Ok(r) => r,
            Err(e) => return e.into_response(),
        };
        if let Err(resp) = check_person(&st, &e) {
            return resp.into_response();
        }
        match r.edit(&id, &e, now_ms()) {
            Ok(Some(x)) => Json(json!({ "reminder": x })).into_response(),
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        }
    }

    pub async fn remove(State(st): State<AppState>, Path(id): Path<String>) -> Response {
        let r = match reminders(&st) {
            Ok(r) => r,
            Err(e) => return e.into_response(),
        };
        match r.remove(&id) {
            Ok(true) => StatusCode::NO_CONTENT.into_response(),
            Ok(false) => StatusCode::NOT_FOUND.into_response(),
            Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERTH: Tz = chrono_tz::Australia::Perth;
    const SYDNEY: Tz = chrono_tz::Australia::Sydney;

    fn at(tz: Tz, s: &str) -> i64 {
        let n = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap();
        tz.from_local_datetime(&n).unwrap().timestamp_millis()
    }

    #[test]
    fn repeats_keep_the_local_time() {
        let mon = at(PERTH, "2026-12-21 19:00");
        assert_eq!(
            next_time(mon, Repeat::Weekly, PERTH),
            Some(at(PERTH, "2026-12-28 19:00"))
        );
        assert_eq!(next_time(mon, Repeat::Never, PERTH), None);
        let fri = at(PERTH, "2026-12-25 07:30");
        assert_eq!(
            next_time(fri, Repeat::Weekdays, PERTH),
            Some(at(PERTH, "2026-12-28 07:30"))
        );
        let jan31 = at(PERTH, "2027-01-31 09:00");
        assert_eq!(
            next_time(jan31, Repeat::Monthly, PERTH),
            Some(at(PERTH, "2027-02-28 09:00"))
        );
        // Across daylight saving in Sydney, still 8 am.
        let before = at(SYDNEY, "2027-04-03 08:00");
        assert_eq!(
            next_time(before, Repeat::Daily, SYDNEY),
            Some(at(SYDNEY, "2027-04-04 08:00"))
        );
    }

    #[test]
    fn reminders_ring_once_and_move_on() {
        let dir = tempfile::tempdir().unwrap();
        let r = Reminders::open(dir.path(), PERTH).unwrap();
        let t0 = at(PERTH, "2026-12-19 08:00");
        let bins = r
            .add(
                &ReminderEdit {
                    text: Some(" Bins  out ".into()),
                    due_ms: Some(at(PERTH, "2026-12-21 19:00")),
                    repeat: Some(Repeat::Weekly),
                    ..ReminderEdit::default()
                },
                None,
                t0,
            )
            .unwrap();
        assert_eq!(bins.text, "Bins out");
        let books = r
            .add(
                &ReminderEdit {
                    text: Some("Library books".into()),
                    due_ms: Some(at(PERTH, "2026-12-20 08:00")),
                    person: Some(Some("p3".into())),
                    ..ReminderEdit::default()
                },
                None,
                t0,
            )
            .unwrap();
        assert!(r.tick(t0).unwrap().is_empty());

        // Sunday 8 am: the books ring, once.
        let sun = at(PERTH, "2026-12-20 08:00");
        let rung = r.tick(sun).unwrap();
        assert_eq!(rung.len(), 1);
        assert_eq!(rung[0].person.as_deref(), Some("p3"));
        assert!(r.tick(sun + 60_000).unwrap().is_empty());
        // Ticked off: done, and gone a day later.
        r.edit(
            &books.id,
            &ReminderEdit {
                done: Some(true),
                ..ReminderEdit::default()
            },
            sun + 120_000,
        )
        .unwrap();
        let (open, done) = r.list(sun + 180_000);
        assert_eq!((open.len(), done.len()), (1, 1));
        r.tick(sun + KEEP_DONE_MS + 200_000).unwrap();
        assert_eq!(r.list(sun + KEEP_DONE_MS + 200_000).1.len(), 0);

        // Bins ring Monday; nobody ticks them; next Monday they ring again.
        assert_eq!(r.tick(at(PERTH, "2026-12-21 19:00")).unwrap().len(), 1);
        assert!(r.tick(at(PERTH, "2026-12-25 12:00")).unwrap().is_empty());
        assert_eq!(r.tick(at(PERTH, "2026-12-28 19:01")).unwrap().len(), 1);
        // Ticked off now: next is 4 January.
        let x = r
            .edit(
                &bins.id,
                &ReminderEdit {
                    done: Some(true),
                    ..ReminderEdit::default()
                },
                at(PERTH, "2026-12-28 19:30"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(x.due_ms, at(PERTH, "2027-01-04 19:00"));
        assert!(x.done_ms.is_none());

        // Survives a restart; a person leaving makes theirs the family's.
        let again = Reminders::open(dir.path(), PERTH).unwrap();
        assert_eq!(again.list(0).0, r.list(0).0);
        r.forget_person("p3").unwrap();
    }
}
