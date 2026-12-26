//! `GET /api/events/search?q=...&from=MS&to=MS&cameras=a,b&limit=N&smart=1`:
//! full-text search over event summaries, labels and camera names. With
//! `smart=1` and a model configured, the model first turns a question
//! ("anyone at the back gate last night?") into search words, a time
//! window and cameras; without a model (or if that fails) the words are
//! searched as typed.
//!
//! With `group=SECONDS`, events of one camera with at most that long
//! between them come back as one result, a visit (see [`visits`]): the
//! event that tells it best, `start_ms`/`end_ms` of the whole visit, its
//! `labels`, and every event of it, oldest first, in `events`. `limit`
//! then counts visits.

use std::collections::HashMap;

use argus_agent::runner::{RunSpec, Tool, ToolOutcome};
use argus_agent::{Part, ToolSpec};
use argus_store::summaries::{EventRow, SearchQuery};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde_json::{Value, json};

use crate::http::AppState;
use crate::stills::StillStore;

fn parse_time(v: &Value) -> Option<i64> {
    let s = v.as_str()?;
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.timestamp_millis())
}

/// Asks the model to turn `question` into a search. None if it can't.
async fn rewrite(
    st: &AppState,
    question: &str,
    cameras: &[String],
    now_ms: i64,
) -> Option<SearchQuery> {
    let agent = st.agent.as_ref()?.agent.as_ref().ok()?;
    let tz = st.alerts.as_ref().map_or(chrono_tz::UTC, |a| a.tz);
    let plan = st.plan.as_ref().map(|p| p.get().plan);
    let places: Vec<String> = cameras
        .iter()
        .map(|c| {
            plan.as_ref()
                .and_then(|p| argus_plan::context::camera_context(p, c))
                .map(|x| x.describe(c))
                .unwrap_or_else(|| format!("Camera \"{c}\"."))
        })
        .collect();
    let tool = Tool {
        spec: ToolSpec {
            name: "search_events".into(),
            description: "Search the event log.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "A few plain words likely to appear in event summaries (person, van, parcel, dog, gate...). Empty to list everything in the window."},
                    "from": {"type": "string", "description": "Window start, RFC 3339 with offset, or omit."},
                    "to": {"type": "string", "description": "Window end, RFC 3339 with offset, or omit."},
                    "cameras": {"type": "array", "items": {"type": "string"}, "description": "Only these cameras (names from the list), or omit for all."}
                },
                "required": ["text"]
            }),
        },
        run: Box::new(|args: &Value| ToolOutcome::Finish(args.clone())),
    };
    let out = agent
        .run(RunSpec {
            kind: "event-search".into(),
            camera: None,
            system: "You turn questions about a home's security camera events into a search. \
                     Call search_events once."
                .into(),
            user: vec![Part::Text {
                text: format!(
                    "Now: {} ({}).\nCameras:\n{}\n\nQuestion: {question}",
                    crate::summaries::local_time(now_ms, tz),
                    chrono::DateTime::from_timestamp_millis(now_ms)
                        .map(|t| t.with_timezone(&tz).to_rfc3339())
                        .unwrap_or_default(),
                    places.join("\n")
                ),
            }],
            tools: vec![tool],
            limits: Default::default(),
        })
        .await
        .ok()?;
    let v = out.result?;
    Some(SearchQuery {
        text: v["text"].as_str().unwrap_or("").to_owned(),
        from_ms: parse_time(&v["from"]),
        to_ms: parse_time(&v["to"]),
        cameras: v["cameras"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|c| c.as_str())
                    .filter(|c| cameras.iter().any(|k| k == c))
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default(),
        limit: 0,
    })
}

/// An event for the API: its summary and the media keys of its stills.
pub fn event_json(e: &EventRow, stills: &StillStore) -> Value {
    json!({
        "id": e.id,
        "camera": e.camera,
        "start_ms": e.start_ms,
        "end_ms": e.end_ms,
        "source": e.source,
        "label": e.label,
        "summary": e.summary.as_ref().map(|s| s.summary.clone()),
        "objects": e.summary.as_ref().map(|s| s.objects.clone()),
        "notable": e.summary.as_ref().map(|s| s.notable),
        "confidence": e.summary.as_ref().map(|s| s.confidence),
        "stills": stills.list(e.id).into_iter().map(|n| StillStore::key(e.id, n)).collect::<Vec<_>>(),
        "who": crate::faces::who_json(stills.root(), e.id),
        "greeter": crate::greeter::saved_call(stills.root(), e.id),
    })
}

/// Events read to make visits from: days of a busy camera.
pub(crate) const GROUP_SCAN: usize = 2000;
/// The longest gap that can join events, seconds.
const MAX_GAP_S: i64 = 3600;

/// Joins each camera's events with at most `gap_ms` between one's end and
/// the next's start. Each visit's events are oldest first; visits keep the
/// order in which `rows` first mentions them.
pub fn visits(rows: Vec<EventRow>, gap_ms: i64) -> Vec<Vec<EventRow>> {
    let mut ranked: Vec<(usize, EventRow)> = rows.into_iter().enumerate().collect();
    ranked.sort_by(|(_, a), (_, b)| {
        (&a.camera, a.start_ms, a.id).cmp(&(&b.camera, b.start_ms, b.id))
    });
    // (best rank, latest end, events)
    let mut out: Vec<(usize, i64, Vec<EventRow>)> = Vec::new();
    for (rank, e) in ranked {
        match out.last_mut() {
            Some((best, end, v)) if v[0].camera == e.camera && e.start_ms - *end <= gap_ms => {
                *best = rank.min(*best);
                *end = e.end_ms.max(*end);
                v.push(e);
            }
            _ => out.push((rank, e.end_ms, vec![e])),
        }
    }
    out.sort_by_key(|(rank, ..)| *rank);
    out.into_iter().map(|(.., v)| v).collect()
}

/// A visit for the API: its most telling event (a notable one, else the
/// newest with a summary, else the first with a still), with the visit's
/// times, labels and events.
pub(crate) fn visit_json(visit: &[EventRow], stills: &StillStore) -> Value {
    let events: Vec<Value> = visit.iter().map(|e| event_json(e, stills)).collect();
    let has_still = |v: &Value| v["stills"].as_array().is_some_and(|s| !s.is_empty());
    let best = events
        .iter()
        .find(|v| v["notable"] == true)
        .or_else(|| events.iter().rev().find(|v| v["summary"].is_string()))
        .or_else(|| events.iter().find(|v| has_still(v)))
        .unwrap_or(&events[0]);
    let mut out = best.clone();
    if !has_still(best)
        && let Some(v) = events.iter().find(|v| has_still(v))
    {
        out["stills"] = v["stills"].clone();
    }
    if out["who"].is_null()
        && let Some(v) = events.iter().find(|v| !v["who"].is_null())
    {
        out["who"] = v["who"].clone();
    }
    // The door answered: show what was said, whichever event it was on.
    if out["greeter"].is_null()
        && let Some(v) = events.iter().find(|v| !v["greeter"].is_null())
    {
        out["greeter"] = v["greeter"].clone();
    }
    let mut labels: Vec<&str> = Vec::new();
    for e in visit {
        if !labels.contains(&e.label.as_str()) {
            labels.push(&e.label);
        }
    }
    // Someone at the door comes first, whatever else was seen.
    labels.sort_by_key(|l| *l != "ring");
    out["labels"] = json!(labels);
    out["start_ms"] = json!(visit[0].start_ms);
    out["end_ms"] = json!(visit.iter().map(|e| e.end_ms).max());
    out["events"] = json!(events);
    out
}

pub async fn search(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(rec) = st.recordings.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let int = |k: &str| q.get(k).and_then(|v| v.parse::<i64>().ok());
    let all_cameras: Vec<String> = {
        let mut v: Vec<String> = st.live.all().map(|s| s.camera.clone()).collect();
        v.dedup();
        v
    };
    let text = q.get("q").cloned().unwrap_or_default();
    let limit = int("limit").unwrap_or(50).clamp(1, 200) as usize;
    let gap_ms = int("group")
        .filter(|s| *s > 0)
        .map(|s| s.min(MAX_GAP_S) * 1000);
    let scan = if gap_ms.is_some() { GROUP_SCAN } else { limit };
    let mut query = SearchQuery {
        text: text.clone(),
        from_ms: int("from"),
        to_ms: int("to"),
        cameras: q
            .get("cameras")
            .map(|c| {
                c.split(',')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default(),
        limit: scan,
    };
    let mut rewritten = false;
    if q.get("smart").is_some_and(|v| v == "1") && !text.trim().is_empty() {
        let now = crate::recorder::now_us() / 1000;
        if let Some(mut r) = rewrite(&st, &text, &all_cameras, now).await {
            r.limit = scan;
            // The user's own filters win.
            r.from_ms = query.from_ms.or(r.from_ms);
            r.to_ms = query.to_ms.or(r.to_ms);
            if !query.cameras.is_empty() {
                r.cameras = query.cameras.clone();
            }
            query = r;
            rewritten = true;
        }
    }
    let stills = StillStore::new(&rec.root);
    let rows = {
        let index = rec.index.lock().unwrap();
        let _ = index.index_new_events();
        index.search_events(&query)
    };
    match rows {
        Ok(rows) => Json(json!({
            "query": {
                "text": query.text, "from_ms": query.from_ms, "to_ms": query.to_ms,
                "cameras": query.cameras, "rewritten": rewritten,
            },
            "results": match gap_ms {
                Some(g) => visits(rows, g)
                    .iter()
                    .take(limit)
                    .map(|v| visit_json(v, &stills))
                    .collect::<Vec<_>>(),
                None => rows.iter().map(|e| event_json(e, &stills)).collect(),
            },
        }))
        .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(id: i64, camera: &str, start_s: i64, end_s: i64) -> EventRow {
        EventRow {
            id,
            camera: camera.into(),
            start_ms: start_s * 1000,
            end_ms: end_s * 1000,
            source: "reolink".into(),
            label: "person".into(),
            summary: None,
        }
    }

    fn ids(rows: Vec<EventRow>, gap_s: i64) -> Vec<Vec<i64>> {
        visits(rows, gap_s * 1000)
            .iter()
            .map(|v| v.iter().map(|e| e.id).collect())
            .collect()
    }

    #[test]
    fn visits_join_one_cameras_close_events() {
        // Newest first, as the index lists them. 3 comes 60 s after 1 ends;
        // 5 comes 61 s after 3; the driveway's 4 is in between.
        let rows = || {
            vec![
                ev(5, "back", 141, 150),
                ev(4, "driveway", 75, 76),
                ev(3, "back", 70, 80),
                ev(1, "back", 0, 10),
            ]
        };
        assert_eq!(ids(rows(), 60), [vec![5], vec![4], vec![1, 3]]);
        assert_eq!(ids(rows(), 61), [vec![1, 3, 5], vec![4]]);
        assert_eq!(ids(rows(), 10), [vec![5], vec![4], vec![3], vec![1]]);
        assert!(ids(vec![], 60).is_empty());
    }

    #[test]
    fn a_long_event_holds_its_visit_open() {
        // A short event inside a long one doesn't end the visit early.
        let rows = vec![
            ev(3, "back", 130, 140),
            ev(2, "back", 10, 12),
            ev(1, "back", 0, 100),
        ];
        assert_eq!(ids(rows, 60), [vec![1, 2, 3]]);
    }
}
