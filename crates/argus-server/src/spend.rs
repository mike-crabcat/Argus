//! Model spend: what the agent's calls cost per local day, by feature and
//! camera (`GET /api/agent/spend`), and the notices about it: a push when
//! a day goes over `daily_budget_usd`, and when the month reaches
//! `cap_warning_percent` of the cap and the cap itself. Each is sent once
//! per day or month. Days and months are local, in the configured
//! timezone.
//!
//! With OpenRouter, Argus also asks it now and then what the key has
//! spent (`GET {base_url}/key`), as a cross-check on its own figures.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use argus_agent::runner::Agent;
use argus_agent::store::{Share, month_of};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use chrono::{Datelike, NaiveDate, TimeZone};
use serde::Serialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::agent::AgentHandle;
use crate::http::{AppState, Role};
use crate::push::{Notification, Notifier};

/// How often the notices are checked.
const CHECK_EVERY: Duration = Duration::from_secs(300);
/// How often OpenRouter is asked what the key spent.
const KEY_CHECK_EVERY_MS: i64 = 3_600_000;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// What OpenRouter says the API key has spent (its own UTC day and month).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct KeyUsage {
    pub usage_daily_usd: f64,
    pub usage_monthly_usd: f64,
    pub checked_ms: i64,
}

/// Days in the month holding local day `day` ("YYYY-MM-DD").
fn days_in_month(day: &str) -> Option<u32> {
    let d = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    let first = d.with_day(1)?;
    let next = if d.month() == 12 {
        NaiveDate::from_ymd_opt(d.year() + 1, 1, 1)?
    } else {
        NaiveDate::from_ymd_opt(d.year(), d.month() + 1, 1)?
    };
    Some((next - first).num_days() as u32)
}

fn day_of_month(day: &str) -> u32 {
    day.get(8..10).and_then(|d| d.parse().ok()).unwrap_or(1)
}

fn valid_day(day: &str) -> bool {
    NaiveDate::parse_from_str(day, "%Y-%m-%d").is_ok()
}

/// The last `n` local days up to `now_ms`, oldest first.
fn last_days(agent: &Agent, now_ms: i64, n: usize) -> Vec<String> {
    let mut days: Vec<String> = Vec::with_capacity(n);
    let mut t = now_ms;
    // Step back by a day (and a bit, for clock changes) until we have n.
    while days.len() < n {
        let d = agent.store.day_of(t);
        if days.last() != Some(&d) {
            days.push(d);
        }
        t -= 86_400_000;
    }
    days.reverse();
    days
}

fn shares_json(v: Vec<Share>) -> Value {
    v.into_iter()
        .map(|s| json!({"name": s.name, "cost_usd": s.cost_usd, "calls": s.calls}))
        .collect()
}

/// The spend summary the panel shows: `days` local days to today, and the
/// breakdown of `selected` (today if None).
pub fn summary(
    h: &AgentHandle,
    agent: &Agent,
    days: usize,
    selected: Option<&str>,
    now_ms: i64,
) -> anyhow::Result<Value> {
    let store = &agent.store;
    let today = store.day_of(now_ms);
    let month = month_of(&today);
    let list = last_days(agent, now_ms, days.clamp(1, 400));
    let first = list.first().cloned().unwrap_or_else(|| today.clone());
    let totals: HashMap<String, argus_agent::store::DayTotal> = store
        .daily(&first, &today)?
        .into_iter()
        .map(|d| (d.day.clone(), d))
        .collect();
    let day_rows: Vec<Value> = list
        .iter()
        .map(|d| {
            let t = totals.get(d).cloned().unwrap_or_default();
            json!({"day": d, "cost_usd": t.cost_usd, "calls": t.calls,
                   "input_tokens": t.input_tokens, "output_tokens": t.output_tokens})
        })
        .collect();
    let (spent, cap) = agent.spend();
    // Projection: the month so far plus the last 7 days' average for each
    // day left after today.
    let week = last_days(agent, now_ms, 8);
    let last7: f64 = store
        .daily(&week[0], &week[6])?
        .iter()
        .map(|d| d.cost_usd)
        .sum();
    let avg = last7 / 7.0;
    let left = days_in_month(&today).unwrap_or(30) - day_of_month(&today);
    let projected = spent + avg * f64::from(left);
    let sel = selected
        .filter(|d| valid_day(d))
        .unwrap_or(&today)
        .to_owned();
    let sel_total = store
        .daily(&sel, &sel)?
        .into_iter()
        .next()
        .unwrap_or_default();
    let time = |ms: i64| {
        h.tz.timestamp_millis_opt(ms)
            .single()
            .map(|t| t.format("%H:%M").to_string())
            .unwrap_or_default()
    };
    let top: Vec<Value> = store
        .top_calls(&sel, 8)?
        .into_iter()
        .map(|c| {
            json!({"run_id": c.run_id, "at_ms": c.at_ms, "time": time(c.at_ms),
                   "feature": c.feature, "camera": c.camera, "input_tokens": c.input_tokens,
                   "output_tokens": c.output_tokens, "cost_usd": c.cost_usd,
                   "cost_source": c.cost_source})
        })
        .collect();
    let today_total = totals.get(&today).cloned().unwrap_or_default();
    Ok(json!({
        "model": h.model,
        "timezone": h.tz.name(),
        "today": {"day": today, "cost_usd": today_total.cost_usd, "calls": today_total.calls,
                  "input_tokens": today_total.input_tokens, "output_tokens": today_total.output_tokens},
        "month": {"start_day": month, "spent_usd": spent, "cap_usd": cap,
                  "projected_usd": projected, "days_in_month": days_in_month(&today),
                  "warn_percent": agent.cfg.cap_warning_percent},
        "daily_budget_usd": agent.cfg.daily_budget_usd,
        "days": day_rows,
        "selected": {
            "day": sel, "cost_usd": sel_total.cost_usd, "calls": sel_total.calls,
            "input_tokens": sel_total.input_tokens, "output_tokens": sel_total.output_tokens,
            "by_feature": shares_json(store.shares("feature", &sel, &sel)?),
            "by_camera": shares_json(store.shares("camera", &sel, &sel)?),
            "top_calls": top,
        },
        "estimated_share": store.estimated_share(&month)?,
        "openrouter": h.openrouter.lock().unwrap().clone(),
    }))
}

/// `GET /api/agent/spend?days=30&day=YYYY-MM-DD` (main token only).
pub async fn get_spend(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if role != Role::Admin {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "only the main token can see spending"})),
        )
            .into_response();
    }
    let Some(h) = &st.agent else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": crate::agent::SET_UP})),
        )
            .into_response();
    };
    let Ok(agent) = &h.agent else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "the [agent] section has a problem; see /api/agent/status"})),
        )
            .into_response();
    };
    let days = q
        .get("days")
        .and_then(|d| d.parse().ok())
        .unwrap_or(30usize);
    match summary(h, agent, days, q.get("day").map(String::as_str), now_ms()) {
        Ok(v) => Json(v).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{e:#}")})),
        )
            .into_response(),
    }
}

fn feature_name(kind: &str) -> String {
    match kind {
        "event-summary" => "Event summaries".into(),
        "alert-check" => "Alert checks".into(),
        "alert-describe" => "Alert descriptions".into(),
        "alert-compile" => "Alert rules".into(),
        "daily-brief" => "Daily brief".into(),
        "event-search" => "Search".into(),
        "plan-import" => "Plan import".into(),
        "plan-ask" => "Plan questions".into(),
        other => other.into(),
    }
}

fn month_name(day: &str) -> String {
    NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .map(|d| d.format("%B").to_string())
        .unwrap_or_default()
}

/// The notices due now (each once per day or month), already marked sent.
pub fn due_notices(agent: &Agent, now_ms: i64) -> Vec<Notification> {
    let store = &agent.store;
    let cfg = &agent.cfg;
    let today = store.day_of(now_ms);
    let month = month_of(&today);
    let mut out = Vec::new();
    let today_spent = agent.spent_today();
    if cfg.daily_budget_usd > 0.0
        && today_spent > cfg.daily_budget_usd
        && store
            .note_once(&format!("budget:{today}"), now_ms)
            .unwrap_or(false)
    {
        let top = store
            .shares("feature", &today, &today)
            .ok()
            .and_then(|s| s.into_iter().next())
            .map(|s| {
                format!(
                    " {}: ${:.2}.",
                    feature_name(s.name.as_deref().unwrap_or("")),
                    s.cost_usd
                )
            })
            .unwrap_or_default();
        out.push(Notification {
            title: "Model spend over budget".into(),
            body: format!(
                "${today_spent:.2} today, over the ${:.2} daily budget.{top}",
                cfg.daily_budget_usd
            ),
            url: "/?spend=1".into(),
            tag: "spend".into(),
            ..Default::default()
        });
    }
    let (spent, cap) = agent.spend();
    if cap > 0.0 {
        let m = month_name(&today);
        if spent >= cap {
            if store
                .note_once(&format!("cap:{month}"), now_ms)
                .unwrap_or(false)
            {
                out.push(Notification {
                    title: "Model spending cap reached".into(),
                    body: format!(
                        "${spent:.2} of the ${cap:.2} cap for {m}. Event summaries and alert \
                         checks are paused until the 1st."
                    ),
                    url: "/?spend=1".into(),
                    tag: "spend".into(),
                    ..Default::default()
                });
            }
        } else if cfg.cap_warning_percent > 0.0
            && spent >= cap * cfg.cap_warning_percent / 100.0
            && store
                .note_once(&format!("warn:{month}"), now_ms)
                .unwrap_or(false)
        {
            out.push(Notification {
                title: "Model spend nearing the cap".into(),
                body: format!("${spent:.2} of the ${cap:.2} cap for {m}."),
                url: "/?spend=1".into(),
                tag: "spend".into(),
                ..Default::default()
            });
        }
    }
    out
}

/// One line for the daily brief: yesterday's spend.
pub fn yesterday_line(agent: &Agent, now_ms: i64) -> Option<String> {
    let today = agent.store.day_of(now_ms);
    // The local day before today (a day and a bit back, for clock changes).
    let mut t = now_ms - 86_400_000;
    let mut y = agent.store.day_of(t);
    while y == today {
        t -= 3_600_000;
        y = agent.store.day_of(t);
    }
    let d = agent.store.daily(&y, &y).ok()?.into_iter().next()?;
    Some(format!(
        "Model spend yesterday: ${:.2} ({} call{}).",
        d.cost_usd,
        d.calls,
        if d.calls == 1 { "" } else { "s" }
    ))
}

/// Asks OpenRouter what this key has spent. None for other providers.
pub async fn openrouter_key_usage(cfg: &argus_agent::config::AgentConfig) -> Option<KeyUsage> {
    let base = cfg.base_url.as_deref()?;
    if !base.contains("openrouter.ai") {
        return None;
    }
    let key = argus_agent::config::read_key(cfg.api_key_file.as_deref()?).ok()?;
    let resp = reqwest::Client::new()
        .get(format!("{}/key", base.trim_end_matches('/')))
        .bearer_auth(key)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| warn!("openrouter key check: {}", e.without_url()))
        .ok()?;
    if !resp.status().is_success() {
        warn!(
            status = resp.status().as_u16(),
            "openrouter key check refused"
        );
        return None;
    }
    let v: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
    let d = &v["data"];
    Some(KeyUsage {
        usage_daily_usd: d["usage_daily"].as_f64()?,
        usage_monthly_usd: d["usage_monthly"].as_f64()?,
        checked_ms: now_ms(),
    })
}

/// Checks the notices every few minutes, prunes old call rows daily and
/// asks OpenRouter what the key spent hourly.
pub async fn watch(h: Arc<AgentHandle>, notifier: Arc<Notifier>) {
    let Ok(agent) = &h.agent else {
        return;
    };
    let mut last_key_check = 0;
    let mut last_prune = 0;
    let mut tick = tokio::time::interval(CHECK_EVERY);
    loop {
        tick.tick().await;
        let now = now_ms();
        for n in due_notices(agent, now) {
            info!(title = %n.title, "spend notice");
            notifier.send(&n, None).await;
        }
        if now - last_prune > 86_400_000 {
            last_prune = now;
            match agent.store.prune_calls(now) {
                Ok(0) => {}
                Ok(n) => info!(rows = n, "pruned old model call rows"),
                Err(e) => warn!("pruning model call rows: {e:#}"),
            }
        }
        if now - last_key_check > KEY_CHECK_EVERY_MS {
            last_key_check = now;
            if let Some(u) = openrouter_key_usage(&agent.cfg).await {
                *h.openrouter.lock().unwrap() = Some(u);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_lengths() {
        assert_eq!(days_in_month("2026-12-13"), Some(31));
        assert_eq!(days_in_month("2028-02-03"), Some(29));
        assert_eq!(days_in_month("2026-11-30"), Some(30));
        assert_eq!(day_of_month("2026-12-13"), 13);
        assert!(!valid_day("2026-13-01") && valid_day("2026-12-01"));
    }
}
