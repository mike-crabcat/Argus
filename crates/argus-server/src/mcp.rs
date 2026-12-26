//! `POST /api/mcp`: Argus as an MCP server, so another agent can use the
//! house much as a person would with the app: read and change the calendar,
//! lists and reminders, look back over the activity, and look at a camera.
//!
//! The transport is MCP's Streamable HTTP without sessions: every request
//! is one JSON-RPC message, answered in the same response with plain JSON.
//! Nothing is kept between requests, so a client may connect afresh for
//! each call. There is no stream to `GET` (405). It speaks the
//! `initialize` generation of the protocol ([`VERSIONS`]); clients of the
//! 2026-07-28 revision fall back to that.
//!
//! Every request needs an assistant's key as `Authorization: Bearer`
//! (see [`crate::assistants`]). Neither the main token nor a phone's works
//! here. An assistant is only shown the tools it may use, and what it may
//! do is checked again on every call. What it changes, and the pictures it
//! looks at, go in its log in Settings.
//!
//! There are deliberately no tools for the garage door, settings, faces or
//! what visitors said at the door.

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, TimeZone};
use chrono_tz::Tz;
use serde_json::{Value, json};

use crate::assistants::{Assistant, Can};
use crate::http::AppState;
use crate::voice::tool::{person_id, person_name, pick_calendar, when_words};
use crate::voice::{Speaker, best_match, local_ms};

pub const PATH: &str = "/api/mcp";
/// Protocol versions spoken, newest first.
pub const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

/// Pictures are shrunk to fit this many pixels on their longer edge:
/// enough to read a number plate up close, small enough for a model.
const EDGE: u32 = 1280;
const QUALITY: u8 = 80;
const DAY_MS: i64 = 86_400_000;
/// Events of one camera this close together are one visit, as in Activity.
const VISIT_GAP_MS: i64 = 60_000;

/// A tool: what it needs, and how it's described to the model.
struct Tool {
    name: &'static str,
    about: &'static str,
    /// Its arguments' JSON Schema properties, and the ones it must have.
    props: Value,
    required: &'static [&'static str],
    allowed: fn(&Can) -> bool,
    /// Does it change anything, and does it take something away?
    changes: bool,
    removes: bool,
}

fn tools() -> Vec<Tool> {
    let t = |name, about, props, required, allowed| Tool {
        name,
        about,
        props,
        required,
        allowed,
        changes: false,
        removes: false,
    };
    let changing = |t: Tool| Tool { changes: true, ..t };
    let removing = |t: Tool| Tool {
        changes: true,
        removes: true,
        ..t
    };
    let text = |d: &str| json!({"type": "string", "description": d});
    let list = text("Which list; leave out for the first (usually Shopping)");
    let items = json!({"type": "array", "items": {"type": "string"}});
    let person = text("A family member's name; leave out for the whole family");
    let start = text("Local time, YYYY-MM-DDTHH:MM; or YYYY-MM-DD for all day");
    let minutes = json!({"type": "integer", "minimum": 5, "maximum": 44640});
    let event = text("The event's id, from get_agenda");
    let reminder = text("The reminder's id, from get_reminders");
    let repeat =
        json!({"type": "string", "enum": ["never", "daily", "weekdays", "weekly", "monthly"]});
    vec![
        t(
            "about_home",
            "Start here: the local time, the family, and the names of the calendars, lists and cameras (with what each camera sees). All times in these tools are the house's local time.",
            json!({}),
            &[],
            |_| true,
        ),
        t(
            "get_agenda",
            "The family calendar, from a week ago to 60 days ahead. Gives the ids that change_event and remove_event need.",
            json!({
                "date": text("First day, YYYY-MM-DD; leave out for today"),
                "days": {"type": "integer", "minimum": 1, "maximum": 60, "description": "How many days (1 if left out)"},
                "person": person,
            }),
            &[],
            |c| c.calendar,
        ),
        changing(t(
            "add_event",
            "Put something on the family's Google Calendar. It goes on that person's calendar, or the family's.",
            json!({
                "title": {"type": "string"},
                "start": start,
                "duration_minutes": minutes,
                "last_day": text("For an all-day event over several days: its last day, YYYY-MM-DD"),
                "person": person,
                "location": {"type": "string"},
                "notes": {"type": "string"},
            }),
            &["title", "start"],
            |c| c.calendar_change,
        )),
        changing(t(
            "change_event",
            "Change a calendar event; leave out what stays the same. A new start keeps the length. For a repeating event this changes only that one time.",
            json!({
                "event": event,
                "title": {"type": "string"},
                "start": start,
                "duration_minutes": minutes,
                "last_day": text("For an all-day event: its last day, YYYY-MM-DD"),
                "location": {"type": "string"},
            }),
            &["event"],
            |c| c.calendar_change,
        )),
        removing(t(
            "remove_event",
            "Delete a calendar event for everyone. For a repeating event this deletes only that one time.",
            json!({"event": event}),
            &["event"],
            |c| c.calendar_change,
        )),
        t(
            "get_lists",
            "The family's lists, with what's still to get or do.",
            json!({"list": text("Only this list; leave out for all")}),
            &[],
            |c| c.lists,
        ),
        changing(t(
            "add_to_list",
            "Add things to a list.",
            json!({"items": items, "list": list}),
            &["items"],
            |c| c.lists_change,
        )),
        changing(t(
            "tick_off",
            "Tick things off a list (bought or done).",
            json!({"items": items, "list": list}),
            &["items"],
            |c| c.lists_change,
        )),
        removing(t(
            "remove_from_list",
            "Take things off a list that were added by mistake.",
            json!({"items": items, "list": list}),
            &["items"],
            |c| c.lists_change,
        )),
        t(
            "get_reminders",
            "The reminders still to do, with their ids.",
            json!({}),
            &[],
            |c| c.lists,
        ),
        changing(t(
            "add_reminder",
            "Set a reminder. When due it pings that person's phone (everyone's if for the family) and shows on the fridge.",
            json!({
                "text": {"type": "string"},
                "when": text("Local time, YYYY-MM-DDTHH:MM"),
                "person": person,
                "repeat": repeat,
            }),
            &["text", "when"],
            |c| c.lists_change,
        )),
        changing(t(
            "change_reminder",
            "Change a reminder, or tick it off with done. Leave out what stays the same.",
            json!({
                "reminder": reminder,
                "text": {"type": "string"},
                "when": text("Local time, YYYY-MM-DDTHH:MM"),
                "person": text("A family member's name, or \"family\" for everyone"),
                "repeat": repeat,
                "done": {"type": "boolean", "description": "true ticks it off; a repeating one moves to its next time"},
            }),
            &["reminder"],
            |c| c.lists_change,
        )),
        removing(t(
            "remove_reminder",
            "Delete a reminder, with all its repeats.",
            json!({"reminder": reminder}),
            &["reminder"],
            |c| c.lists_change,
        )),
        t(
            "get_activity",
            "What the cameras noticed, newest first: when, where, a written summary, and who it was if Argus knew the face. The last 24 hours unless told otherwise.",
            json!({
                "from": text("Local time, YYYY-MM-DDTHH:MM, or a day, YYYY-MM-DD"),
                "to": text("The same; a day means to the end of it"),
                "cameras": {"type": "array", "items": {"type": "string"}, "description": "Only these cameras"},
                "words": text("Only events that mention any of these words, e.g. \"parcel van\""),
                "person": text("Only when this family member or known visitor was seen"),
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "40 if left out"},
            }),
            &[],
            |c| c.activity,
        ),
        t(
            "get_activity_picture",
            "The picture kept from one event in get_activity.",
            json!({"event": {"type": "integer", "description": "The event's id, from get_activity"}}),
            &["event"],
            |c| c.activity,
        ),
        t(
            "get_brief",
            "Argus's daily written report of what happened around the house, newest first.",
            json!({"days": {"type": "integer", "minimum": 1, "maximum": 14, "description": "How many reports (1 if left out)"}}),
            &[],
            |c| c.activity,
        ),
        t(
            "look_at_camera",
            "A picture from a camera right now.",
            json!({"camera": {"type": "string"}}),
            &["camera"],
            |c| c.cameras,
        ),
        t(
            "get_house",
            "The weather and forecast, room temperatures and other sensors, and whether the garage door is open (it can't be moved from here).",
            json!({}),
            &[],
            |c| c.house,
        ),
    ]
}

fn list_tools(can: &Can) -> Value {
    let all: Vec<Value> = tools()
        .into_iter()
        .filter(|t| (t.allowed)(can))
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.about,
                "inputSchema": {
                    "type": "object",
                    "properties": t.props,
                    "required": t.required,
                },
                "annotations": {
                    "readOnlyHint": !t.changes,
                    "destructiveHint": t.removes,
                },
            })
        })
        .collect();
    json!({ "tools": all })
}

/// What a tool answers: JSON for the model, perhaps with a picture.
struct Answer {
    value: Value,
    jpeg: Option<Vec<u8>>,
    /// For the assistant's log.
    note: Option<String>,
}

impl Answer {
    fn read(value: Value) -> Self {
        Answer {
            value,
            jpeg: None,
            note: None,
        }
    }

    fn did(value: Value, note: String) -> Self {
        Answer {
            value,
            jpeg: None,
            note: Some(note),
        }
    }

    fn picture(value: Value, jpeg: Vec<u8>, note: String) -> Self {
        Answer {
            value,
            jpeg: Some(jpeg),
            note: Some(note),
        }
    }
}

/// The house's time zone.
fn tz(st: &AppState) -> Tz {
    match (&st.alerts, &st.reminders) {
        (Some(a), _) => a.tz,
        (None, Some(r)) => r.tz(),
        (None, None) => chrono_tz::UTC,
    }
}

/// "2026-12-26T19:05", local.
fn iso(ms: i64, tz: Tz) -> String {
    tz.timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%Y-%m-%dT%H:%M").to_string())
        .unwrap_or_default()
}

fn day(s: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
        .with_context(|| format!("{s:?} should be a day like 2026-12-21"))
}

/// The start of a local day (or its first moment, if clocks skip midnight).
fn midnight(d: NaiveDate, tz: Tz) -> Result<i64> {
    (0..3)
        .find_map(|h| local_ms(&format!("{d}T{h:02}:00"), tz))
        .context("that day")
}

fn next_day(d: NaiveDate) -> Result<NaiveDate> {
    d.succ_opt().context("that day is too far off")
}

/// A local time, or a day (its start, or its end for `end`).
fn moment(s: &str, tz: Tz, end: bool) -> Result<i64> {
    if s.trim().len() == 10 {
        let d = day(s)?;
        return midnight(if end { next_day(d)? } else { d }, tz);
    }
    local_ms(s, tz).with_context(|| format!("{s:?} should be a local time like 2026-12-21T19:00"))
}

fn text<'a>(args: &'a Value, k: &str) -> Option<&'a str> {
    args.get(k)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn need<'a>(args: &'a Value, k: &str) -> Result<&'a str> {
    text(args, k).with_context(|| format!("{k} is missing"))
}

/// A whole number; some models send them as text or 3.0.
fn number(args: &Value, k: &str) -> Option<i64> {
    let v = args.get(k)?;
    v.as_i64()
        .or_else(|| v.as_f64().map(|f| f as i64))
        .or_else(|| v.as_str()?.trim().parse().ok())
}

fn cameras(st: &AppState) -> Vec<String> {
    let mut v: Vec<String> = st.live.all().map(|s| s.camera.clone()).collect();
    v.sort();
    v.dedup();
    v
}

fn pick_camera(all: &[String], want: &str) -> Result<String> {
    // Cameras are named front_door; people and models say "front door".
    let plain = |s: &str| s.replace(['_', '-'], " ");
    let named: Vec<(&str, String)> = all.iter().map(|c| (c.as_str(), plain(c))).collect();
    best_match(&plain(want), named.iter().map(|(c, n)| (*c, n.as_str())))
        .map(str::to_owned)
        .with_context(|| {
            format!(
                "there's no camera called {want}; there are: {}",
                all.join(", ")
            )
        })
}

/// What the floor plan says a camera looks at.
fn camera_place(st: &AppState, camera: &str) -> Option<String> {
    let plan = st.plan.as_ref()?.get().plan;
    Some(argus_plan::context::camera_context(&plan, camera)?.describe(camera))
}

fn calendars(st: &AppState) -> Result<&crate::calendar::Calendars> {
    let c = st.calendar.as_ref().context("the calendar isn't on")?;
    anyhow::ensure!(
        c.status().connected,
        "Google Calendar isn't connected to Argus yet (Settings > Calendar)"
    );
    Ok(c)
}

/// An event's id for assistants. The same meeting has the same Google id on
/// every invited calendar, so the calendar is part of it, shortened: its
/// own id is somebody's email address.
fn event_ref(e: &crate::calendar::Event) -> String {
    format!("{}:{}", &crate::devices::hash(&e.calendar)[..6], e.id)
}

fn find_event(c: &crate::calendar::Calendars, id: &str) -> Result<crate::calendar::Event> {
    c.events(i64::MIN / 2, i64::MAX / 2)
        .into_iter()
        .find(|e| event_ref(e) == id)
        .context("there's no event with that id; get_agenda gives the ids")
}

fn event_when(e: &crate::calendar::Event, tz: Tz) -> String {
    match (&e.start_day, e.all_day) {
        (Some(d), true) => day(d)
            .map(|d| d.format("%a %-d %b, all day").to_string())
            .unwrap_or_default(),
        _ => when_words(e.start_ms, tz),
    }
}

fn event_json(st: &AppState, e: &crate::calendar::Event, tz: Tz) -> Value {
    // Google's end day is the day after the last.
    let last_day = e
        .end_day
        .as_deref()
        .and_then(|d| day(d).ok()?.pred_opt())
        .map(|d| d.to_string());
    json!({
        "id": event_ref(e),
        "title": e.title,
        "when": event_when(e, tz),
        "start": e.start_day.clone().unwrap_or_else(|| iso(e.start_ms, tz)),
        "end": last_day.unwrap_or_else(|| iso(e.end_ms, tz)),
        "location": e.location,
        "whose": person_name(st, e.person.as_deref()).unwrap_or("family".into()),
    })
}

/// Fills in when an event is, from `start`, `duration_minutes` and
/// `last_day`. `old`: the event being changed, for what isn't given.
fn set_times(
    edit: &mut crate::calendar::EventEdit,
    args: &Value,
    old: Option<&crate::calendar::Event>,
    tz: Tz,
) -> Result<()> {
    let start = text(args, "start");
    let minutes = number(args, "duration_minutes");
    let last = text(args, "last_day").map(day).transpose()?;
    if start.is_none() && minutes.is_none() && last.is_none() {
        anyhow::ensure!(old.is_some(), "when does it start?");
        return Ok(());
    }
    let all_day = match (start, old) {
        (Some(s), _) => s.len() == 10,
        (None, Some(o)) => o.all_day,
        (None, None) => bail!("when does it start?"),
    };
    if let Some(o) = old {
        anyhow::ensure!(
            o.all_day == all_day,
            "an event can't be switched between all-day and timed; remove it and add it again"
        );
    }
    if all_day {
        anyhow::ensure!(
            minutes.is_none(),
            "an all-day event has a last_day, not duration_minutes"
        );
        let old_days = old.and_then(|o| {
            Some((
                day(o.start_day.as_deref()?).ok()?,
                day(o.end_day.as_deref()?).ok()?,
            ))
        });
        let first = match (start, old_days) {
            (Some(s), _) => day(s)?,
            (None, Some((a, _))) => a,
            (None, None) => bail!("when does it start?"),
        };
        let end = match (last, old_days) {
            (Some(l), _) => {
                anyhow::ensure!(l >= first, "the event ends before it starts");
                next_day(l)?
            }
            (None, Some((a, b))) => first
                .checked_add_signed(b - a)
                .context("that day is too far off")?,
            (None, None) => next_day(first)?,
        };
        edit.all_day = Some(true);
        edit.start_day = Some(first.to_string());
        edit.end_day = Some(end.to_string());
    } else {
        anyhow::ensure!(
            last.is_none(),
            "last_day is for all-day events; use duration_minutes"
        );
        let a = match (start, old) {
            (Some(s), _) => moment(s, tz, false)?,
            (None, Some(o)) => o.start_ms,
            (None, None) => bail!("when does it start?"),
        };
        let length = match (minutes, old) {
            (Some(m), _) => {
                anyhow::ensure!((1..=44_640).contains(&m), "that's too long or too short");
                m * 60_000
            }
            (None, Some(o)) => (o.end_ms - o.start_ms).max(60_000),
            (None, None) => 3_600_000,
        };
        edit.start_ms = Some(a);
        edit.end_ms = Some(a + length);
    }
    Ok(())
}

fn reminders(st: &AppState) -> Result<&crate::reminders::Reminders> {
    Ok(st.reminders.as_ref().context("reminders aren't on")?)
}

fn reminder_json(st: &AppState, r: &crate::reminders::Reminder, tz: Tz, now: i64) -> Value {
    json!({
        "id": r.id,
        "text": r.text,
        "when": when_words(r.due_ms, tz),
        "time": iso(r.due_ms, tz),
        "for": person_name(st, r.person.as_deref()).unwrap_or("everyone".into()),
        "repeat": r.repeat,
        "due_now": r.due_ms <= now && r.done_ms.is_none(),
    })
}

fn repeat(args: &Value) -> Result<Option<crate::reminders::Repeat>> {
    text(args, "repeat")
        .map(|x| serde_json::from_value(json!(x)))
        .transpose()
        .context("repeat is never, daily, weekdays, weekly or monthly")
}

fn due(args: &Value, tz: Tz, now: i64) -> Result<Option<i64>> {
    let Some(w) = text(args, "when") else {
        return Ok(None);
    };
    let t = local_ms(w, tz).context("when should be a local time like 2026-12-21T19:00")?;
    anyhow::ensure!(t > now - 60_000, "that time has already passed");
    Ok(Some(t))
}

/// The words of a JSON list of strings, joined.
fn joined(v: &Value) -> String {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// Runs a tool that voice has too, signed by the assistant.
async fn shared(st: &AppState, who: &Speaker, name: &str, args: &Value, now: i64) -> Result<Value> {
    crate::voice::tool::run(st, who, name, args, now).await
}

async fn run(st: &AppState, a: &Assistant, name: &str, args: &Value, now: i64) -> Result<Answer> {
    let tz = tz(st);
    let who = Speaker {
        assistant: Some(a.id.clone()),
        ..Default::default()
    };
    let person = |k: &str| person_id(st, &who, text(args, k));
    match name {
        "about_home" => Ok(Answer::read(about_home(st, a, tz, now))),
        "get_agenda" => {
            let c = calendars(st)?;
            let first = match text(args, "date") {
                Some(d) => day(d)?,
                None => day(&iso(now, tz)[..10])?,
            };
            let days = number(args, "days").unwrap_or(1).clamp(1, 60);
            let last = first
                .checked_add_signed(chrono::Duration::days(days))
                .context("that day is too far off")?;
            let (from, to) = (midnight(first, tz)?, midnight(last, tz)?);
            let whose = person("person")?;
            let (first, last) = (first.to_string(), last.to_string());
            let events: Vec<Value> = c
                .events(from, to)
                .iter()
                // All-day events go by day, whatever the zone.
                .filter(|e| match (&e.start_day, &e.end_day) {
                    (Some(s), Some(end)) => *s < last && *end > first,
                    _ => true,
                })
                .filter(|e| whose.is_none() || e.person == whose)
                .map(|e| event_json(st, e, tz))
                .collect();
            let mut v = json!({ "from": first, "days": days, "events": events });
            let status = c.status();
            if from < now - crate::calendar::BEHIND_MS - DAY_MS
                || to > now + crate::calendar::AHEAD_MS
            {
                v["note"] =
                    json!("Argus only keeps the calendar from a week ago to 60 days ahead.");
            }
            if let Some(e) = status.error {
                v["problem"] = json!(format!("The calendar may be out of date: {e}"));
            }
            Ok(Answer::read(v))
        }
        "add_event" => {
            let c = calendars(st)?;
            let title = need(args, "title")?;
            let cal = pick_calendar(c, person("person")?.as_deref())?;
            let signed = format!("Added by {} through Argus.", a.name);
            let mut edit = crate::calendar::EventEdit {
                calendar: Some(cal.id.clone()),
                title: Some(title.to_owned()),
                location: text(args, "location").map(str::to_owned),
                description: Some(match text(args, "notes") {
                    Some(n) => format!("{n}\n\n{signed}"),
                    None => signed,
                }),
                ..Default::default()
            };
            set_times(&mut edit, args, None, tz)?;
            let e = c.create(&edit).await?;
            let note = format!(
                "Added \"{}\" to {}, {}",
                e.title,
                cal.name,
                event_when(&e, tz)
            );
            Ok(Answer::did(
                json!({ "added": event_json(st, &e, tz), "calendar": cal.name }),
                note,
            ))
        }
        "change_event" => {
            let c = calendars(st)?;
            let old = find_event(c, need(args, "event")?)?;
            let mut edit = crate::calendar::EventEdit {
                title: text(args, "title").map(str::to_owned),
                // An empty place takes it off.
                location: args
                    .get("location")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                ..Default::default()
            };
            set_times(&mut edit, args, Some(&old), tz)?;
            anyhow::ensure!(
                edit.title.is_some()
                    || edit.location.is_some()
                    || edit.start_ms.is_some()
                    || edit.start_day.is_some(),
                "change what?"
            );
            let e = c.update(&old.calendar, &old.id, &edit).await?;
            let note = if e.title == old.title {
                format!("Changed \"{}\", {}", e.title, event_when(&e, tz))
            } else {
                format!(
                    "Changed \"{}\" to \"{}\", {}",
                    old.title,
                    e.title,
                    event_when(&e, tz)
                )
            };
            Ok(Answer::did(
                json!({ "was": event_json(st, &old, tz), "now": event_json(st, &e, tz) }),
                note,
            ))
        }
        "remove_event" => {
            let c = calendars(st)?;
            let old = find_event(c, need(args, "event")?)?;
            c.delete(&old.calendar, &old.id).await?;
            let note = format!("Removed \"{}\", {}", old.title, event_when(&old, tz));
            Ok(Answer::did(
                json!({ "removed": event_json(st, &old, tz) }),
                note,
            ))
        }
        "get_lists" => {
            if text(args, "list").is_some() {
                let v = shared(st, &who, "read_list", args, now).await?;
                return Ok(Answer::read(json!({ "lists": [v] })));
            }
            let all: Vec<Value> = st
                .lists
                .as_ref()
                .context("lists aren't on")?
                .all()
                .0
                .iter()
                .map(|l| {
                    let open: Vec<&str> = l
                        .items
                        .iter()
                        .filter(|i| !i.done)
                        .map(|i| i.text.as_str())
                        .collect();
                    json!({ "list": l.name, "items": open })
                })
                .collect();
            Ok(Answer::read(json!({ "lists": all })))
        }
        "add_to_list" | "tick_off" | "remove_from_list" => {
            let v = shared(st, &who, name, args, now).await?;
            let list = v["list"].as_str().unwrap_or_default();
            let (what, note) = match name {
                "add_to_list" => {
                    let w = joined(&v["added"]);
                    let n = format!("Added {w} to {list}");
                    (w, n)
                }
                "tick_off" => {
                    let w = joined(&v["done"]);
                    let n = format!("Ticked {w} off {list}");
                    (w, n)
                }
                _ => {
                    let w = joined(&v["done"]);
                    let n = format!("Took {w} off {list}");
                    (w, n)
                }
            };
            Ok(Answer {
                value: v,
                jpeg: None,
                note: (!what.is_empty()).then_some(note),
            })
        }
        "get_reminders" => {
            let open: Vec<Value> = reminders(st)?
                .list(now)
                .0
                .iter()
                .map(|r| reminder_json(st, r, tz, now))
                .collect();
            Ok(Answer::read(json!({ "reminders": open })))
        }
        "add_reminder" => {
            let edit = crate::reminders::ReminderEdit {
                text: Some(need(args, "text")?.to_owned()),
                due_ms: Some(due(args, tz, now)?.context("when should it be?")?),
                person: Some(person("person")?),
                repeat: repeat(args)?,
                done: None,
            };
            let r = reminders(st)?.add(&edit, Some(a.id.clone()), now)?;
            let v = reminder_json(st, &r, tz, now);
            let note = format!(
                "Set a reminder: \"{}\", {}, for {}",
                r.text,
                when_words(r.due_ms, tz),
                v["for"].as_str().unwrap_or("everyone")
            );
            Ok(Answer::did(json!({ "set": v }), note))
        }
        "change_reminder" => {
            let edit = crate::reminders::ReminderEdit {
                text: text(args, "text").map(str::to_owned),
                due_ms: due(args, tz, now)?,
                person: text(args, "person").map(|_| person("person")).transpose()?,
                repeat: repeat(args)?,
                done: args.get("done").and_then(Value::as_bool),
            };
            let r = reminders(st)?
                .edit(need(args, "reminder")?, &edit, now)?
                .context("there's no reminder with that id; get_reminders gives the ids")?;
            let did = if edit.done == Some(true) {
                "Ticked off"
            } else {
                "Changed"
            };
            let mut v = reminder_json(st, &r, tz, now);
            v["done"] = json!(r.done_ms.is_some());
            Ok(Answer::did(
                json!({ "reminder": v }),
                format!("{did} the reminder \"{}\"", r.text),
            ))
        }
        "remove_reminder" => {
            let all = reminders(st)?;
            let id = need(args, "reminder")?;
            let r = all
                .list(now)
                .0
                .into_iter()
                .find(|r| r.id == id)
                .context("there's no reminder with that id; get_reminders gives the ids")?;
            all.remove(id)?;
            Ok(Answer::did(
                json!({ "removed": r.text }),
                format!("Removed the reminder \"{}\"", r.text),
            ))
        }
        "get_activity" => {
            let (st, args) = (st.clone(), args.clone());
            let v = tokio::task::spawn_blocking(move || activity(&st, &args, tz, now)).await??;
            Ok(Answer::read(v))
        }
        "get_activity_picture" => {
            let id = number(args, "event").context("event is missing")?;
            let (st, name) = (st.clone(), "Looked at a picture from");
            tokio::task::spawn_blocking(move || {
                let rec = st.recordings.as_ref().context("nothing is recorded")?;
                let row = rec
                    .index
                    .lock()
                    .unwrap()
                    .event(id)?
                    .context("there's no event with that id; get_activity gives the ids")?;
                let stills = crate::stills::StillStore::new(&rec.root);
                let n = *stills
                    .list(id)
                    .first()
                    .context("no picture was kept from that event")?;
                let full = stills.read(id, n).context("that picture has gone")?;
                let jpeg = crate::stills::shrink(&full, EDGE)?.unwrap_or(full);
                let when = when_words(row.start_ms, tz);
                Ok(Answer::picture(
                    json!({
                        "camera": row.camera,
                        "when": when,
                        "seen": row.label,
                        "summary": row.summary.map(|s| s.summary),
                    }),
                    jpeg,
                    format!("{name} {}, {when}", row.camera),
                ))
            })
            .await?
        }
        "get_brief" => {
            let briefs = &st
                .alerts
                .as_ref()
                .context("the daily brief isn't on")?
                .briefs;
            let n = number(args, "days").unwrap_or(1).clamp(1, 14) as usize;
            let all: Vec<Value> = briefs
                .recent()
                .iter()
                .take(n)
                .map(|b| {
                    json!({
                        "written": when_words(b.at_ms, tz),
                        "text": b.text,
                        "events": b.events,
                        "notable": b.notable,
                    })
                })
                .collect();
            Ok(Answer::read(json!({ "briefs": all })))
        }
        "look_at_camera" => look(st, a, need(args, "camera")?, tz, now).await,
        "get_house" => {
            // Weather can fail on its own; the rest still stands.
            let weather = match shared(st, &who, "get_weather", &json!({}), now).await {
                Ok(w) => w,
                Err(e) => json!({ "problem": format!("{e:#}") }),
            };
            Ok(Answer::read(json!({
                "weather": weather,
                "garage": garage(st, tz),
                "sensors": sensors(st, tz, now),
            })))
        }
        other => bail!("Argus has no tool called {other}"),
    }
}

fn about_home(st: &AppState, a: &Assistant, tz: Tz, now: i64) -> Value {
    let people: Vec<Value> = st
        .home
        .as_ref()
        .map(|h| h.people())
        .unwrap_or_default()
        .iter()
        .map(|p| json!({ "name": p.name, "role": p.role }))
        .collect();
    let mut v = json!({
        "you_are": a.name,
        "now": when_words(now, tz),
        "today": iso(now, tz)[..10],
        "time_zone": tz.name(),
        "family": people,
    });
    if a.can.calendar
        && let Some(c) = &st.calendar
    {
        v["calendars"] = c
            .calendars()
            .iter()
            .map(|c| {
                json!({
                    "name": c.name,
                    "whose": person_name(st, c.person.as_deref()).unwrap_or("family".into()),
                    "can_change": c.can_write && a.can.calendar_change,
                })
            })
            .collect();
    }
    if a.can.lists
        && let Some(l) = &st.lists
    {
        v["lists"] = l.all().0.iter().map(|l| json!(l.name)).collect();
    }
    if a.can.cameras || a.can.activity {
        v["cameras"] = cameras(st)
            .iter()
            .map(|c| json!({ "name": c, "about": camera_place(st, c) }))
            .collect();
    }
    v
}

/// Who a visit's events show, once each: "Sam", "probably Mia".
fn seen(events: &std::path::Path, ids: impl Iterator<Item = i64>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in ids.filter_map(|id| crate::faces::read_who(events, id)) {
        let Some(name) = w.name else { continue };
        let name = match w.level {
            _ if w.confirmed => name,
            crate::faces::Level::Sure => name,
            crate::faces::Level::Probably => format!("probably {name}"),
            crate::faces::Level::Unknown => continue,
        };
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// `get_activity`: the visits, as Activity shows them. Reads files: call
/// it off the async threads.
fn activity(st: &AppState, args: &Value, tz: Tz, now: i64) -> Result<Value> {
    let rec = st.recordings.as_ref().context("nothing is recorded")?;
    let to = text(args, "to").map(|t| moment(t, tz, true)).transpose()?;
    let from = match text(args, "from") {
        Some(f) => moment(f, tz, false)?,
        None => to.unwrap_or(now) - DAY_MS,
    };
    anyhow::ensure!(to.is_none_or(|t| t > from), "to is before from");
    let all = cameras(st);
    let only: Vec<String> = args
        .get("cameras")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|c| pick_camera(&all, c))
        .collect::<Result<_>>()?;
    let limit = number(args, "limit").unwrap_or(40).clamp(1, 100) as usize;
    let query = argus_store::summaries::SearchQuery {
        text: text(args, "words").unwrap_or_default().to_owned(),
        from_ms: Some(from),
        to_ms: to,
        cameras: only,
        limit: crate::search::GROUP_SCAN,
    };
    let rows = {
        let index = rec.index.lock().unwrap();
        index.index_new_events()?;
        index.search_events(&query)?
    };
    let scanned = rows.len();
    let stills = crate::stills::StillStore::new(&rec.root);
    let person = text(args, "person").map(str::to_lowercase);
    let mut visits = crate::search::visits(rows, VISIT_GAP_MS);
    visits.sort_by_key(|v| std::cmp::Reverse(v[0].start_ms));
    let mut found = visits.iter().filter_map(|v| {
        let who = seen(stills.root(), v.iter().map(|e| e.id));
        let wanted = person
            .as_ref()
            .is_none_or(|p| who.iter().any(|w| w.to_lowercase().contains(p)));
        wanted.then_some((v, who))
    });
    let events: Vec<Value> = found
        .by_ref()
        .take(limit)
        .map(|(v, who)| {
            let j = crate::search::visit_json(v, &stills);
            // The event whose picture to ask for: the one that tells it
            // best, if it has one.
            let pictured = std::iter::once(j["id"].as_i64().unwrap_or_default())
                .chain(v.iter().map(|e| e.id))
                .find(|id| !stills.list(*id).is_empty());
            json!({
                "event": pictured.map_or(j["id"].clone(), |id| json!(id)),
                "camera": j["camera"],
                "when": when_words(v[0].start_ms, tz),
                "seconds": (j["end_ms"].as_i64().unwrap_or(0) - v[0].start_ms) / 1000,
                "seen": j["labels"],
                "summary": j["summary"],
                "who": who,
                "notable": j["notable"] == true,
                "has_picture": pictured.is_some(),
            })
        })
        .collect();
    let mut out = json!({
        "from": iso(from, tz),
        "to": iso(to.unwrap_or(now), tz),
        "events": events,
    });
    if found.next().is_some() || scanned >= crate::search::GROUP_SCAN {
        out["more"] = json!("There was more: ask for a shorter time, or a higher limit.");
    }
    Ok(out)
}

/// `look_at_camera`: the newest picture the camera has sent, the sharpest
/// stream first.
async fn look(st: &AppState, a: &Assistant, want: &str, tz: Tz, now: i64) -> Result<Answer> {
    let camera = pick_camera(&cameras(st), want)?;
    let frames: Vec<_> = ["main", "sub"]
        .iter()
        .filter_map(|s| st.live.get(&camera, s))
        .chain(st.live.all().filter(|s| s.camera == camera).cloned())
        .filter_map(|s| s.last_keyframe())
        .collect();
    let newest = frames
        .iter()
        .map(|(_, f)| f.wall_us)
        .max()
        .with_context(|| format!("{camera} hasn't sent a picture yet; it may be offline"))?;
    let (jpeg, wall_us) = tokio::task::spawn_blocking(move || {
        let mut problem = None;
        for (cfg, f) in &frames {
            // A stream that has stalled isn't "now".
            if newest - f.wall_us > 15_000_000 {
                continue;
            }
            // Not every main stream can be decoded here (H.265).
            match crate::camstill::jpeg(cfg, f, Some(EDGE), QUALITY) {
                Ok(j) => return Ok((j, f.wall_us)),
                Err(e) => problem = Some(e),
            }
        }
        Err(problem.unwrap_or_else(|| anyhow::anyhow!("no picture")))
    })
    .await?
    .with_context(|| format!("{camera}'s picture can't be read"))?;
    let at = wall_us / 1000;
    let age_s = ((now - at) / 1000).max(0);
    let mut v = json!({
        "camera": camera,
        "taken": when_words(at, tz),
        "seconds_ago": age_s,
        "about": camera_place(st, &camera),
    });
    if age_s > 60 {
        v["warning"] = json!("The camera seems to be offline: this is the last picture it sent.");
    }
    // What was last noticed there, for a client that can't take pictures.
    if a.can.activity {
        let (st2, args) = (st.clone(), json!({ "cameras": [&camera], "limit": 1 }));
        let last = tokio::task::spawn_blocking(move || activity(&st2, &args, tz, now)).await?;
        if let Ok(l) = last {
            v["last_noticed"] = l["events"].get(0).cloned().unwrap_or(Value::Null);
        }
    }
    Ok(Answer::picture(v, jpeg, format!("Looked at {camera}")))
}

fn garage(st: &AppState, tz: Tz) -> Value {
    let Some(v) = st.garage.as_ref().map(|g| g.status()) else {
        return Value::Null;
    };
    if v["configured"] != true {
        return Value::Null;
    }
    json!({
        "door": v["phase"],
        "since": v["since_ms"].as_i64().map(|t| when_words(t, tz)),
        "problem": v["fault"]["message"],
    })
}

fn sensors(st: &AppState, tz: Tz, now: i64) -> Vec<Value> {
    let Some(s) = &st.sensors else {
        return Vec::new();
    };
    s.list(now)
        .into_iter()
        .filter_map(|v| {
            let mut r = json!(v.reading.as_ref()?);
            let o = r.as_object_mut()?;
            o.remove("linkquality");
            o.insert("name".into(), json!(v.name));
            o.insert(
                "heard".into(),
                json!(v.updated_ms.map(|t| when_words(t, tz))),
            );
            o.insert("status".into(), json!(v.status));
            Some(r)
        })
        .collect()
}

pub mod http {
    //! The MCP transport (see the module docs).

    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::{IntoResponse, Json, Response};
    use base64::Engine;
    use serde_json::{Value, json};

    use super::VERSIONS;
    use crate::assistants::Assistant;
    use crate::http::AppState;

    fn failed(status: StatusCode, id: Value, code: i64, message: &str) -> Response {
        (
            status,
            Json(json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": code, "message": message },
            })),
        )
            .into_response()
    }

    /// Whether a browser page elsewhere sent this (DNS rebinding).
    fn foreign(headers: &HeaderMap) -> bool {
        let get = |h| headers.get(h).map(|v| v.to_str().unwrap_or("?"));
        match get(header::ORIGIN) {
            None => false,
            Some(o) => o.split_once("://").map(|(_, h)| h) != get(header::HOST),
        }
    }

    pub async fn post(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
        let Some(store) = &st.assistants else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if foreign(&headers) {
            return (StatusCode::FORBIDDEN, "not from there").into_response();
        }
        let now = crate::now_ms();
        let who = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .and_then(|k| store.verify(k.trim(), now));
        let Some(who) = who else {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "missing or wrong assistant key",
            )
                .into_response();
        };
        let bad = StatusCode::BAD_REQUEST;
        let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
            return failed(bad, Value::Null, -32700, "that isn't JSON");
        };
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let version = headers
            .get("mcp-protocol-version")
            .and_then(|v| v.to_str().ok());
        if let Some(v) = version
            && !VERSIONS.contains(&v)
        {
            let m = format!(
                "unsupported protocol version; Argus speaks {}",
                VERSIONS.join(", ")
            );
            return failed(bad, id, -32600, &m);
        }
        if msg["jsonrpc"] != "2.0" || !msg.is_object() {
            return failed(bad, id, -32600, "that isn't a JSON-RPC 2.0 message");
        }
        let Some(method) = msg["method"].as_str() else {
            // A response: Argus never asks clients anything.
            return StatusCode::ACCEPTED.into_response();
        };
        if msg.get("id").is_none() {
            return StatusCode::ACCEPTED.into_response();
        }
        let params = &msg["params"];
        let result = match method {
            "initialize" => {
                let asked = params["protocolVersion"].as_str().unwrap_or_default();
                let v = VERSIONS
                    .iter()
                    .find(|v| **v == asked)
                    .unwrap_or(&VERSIONS[0]);
                json!({
                    "protocolVersion": v,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "argus",
                        "title": "Argus",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": "Argus runs this family's home: cameras, calendar, lists, \
                        reminders and sensors. Call about_home first for the local time and the \
                        names of people, lists and cameras. All times are the house's local time.",
                })
            }
            "ping" => json!({}),
            "tools/list" => super::list_tools(&who.can),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                let Some(tool) = super::tools().into_iter().find(|t| t.name == name) else {
                    let m = format!("Argus has no tool called {name}");
                    return failed(StatusCode::OK, id, -32602, &m);
                };
                let args = match &params["arguments"] {
                    Value::Null => json!({}),
                    v => v.clone(),
                };
                call(&st, &who, &tool, &args, now).await
            }
            _ => return failed(StatusCode::OK, id, -32601, "Argus doesn't do that"),
        };
        Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
    }

    /// Runs a tool; what goes wrong is told to the model, as MCP asks.
    async fn call(
        st: &AppState,
        who: &Assistant,
        tool: &super::Tool,
        args: &Value,
        now: i64,
    ) -> Value {
        let answer = if (tool.allowed)(&who.can) {
            super::run(st, who, tool.name, args, now).await
        } else {
            Err(anyhow::anyhow!(
                "{} isn't allowed to do that (Settings > Assistants in Argus)",
                who.name
            ))
        };
        tracing::info!(assistant = %who.name, tool = tool.name, ok = answer.is_ok(), "mcp tool");
        match answer {
            Ok(a) => {
                if let (Some(n), Some(s)) = (&a.note, &st.assistants) {
                    s.note(&who.id, n, now);
                }
                let mut content = vec![json!({ "type": "text", "text": a.value.to_string() })];
                if let Some(j) = a.jpeg {
                    content.push(json!({
                        "type": "image",
                        "mimeType": "image/jpeg",
                        "data": base64::engine::general_purpose::STANDARD.encode(j),
                    }));
                }
                json!({ "content": content, "isError": false })
            }
            Err(e) => json!({
                "content": [{ "type": "text", "text": format!("{e:#}") }],
                "isError": true,
            }),
        }
    }
}
