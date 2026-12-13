//! The agent, if `[agent]` is configured: the model, its run log
//! (`agent.sqlite` in the storage root) and `/api/agent/status`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::TimeZone;

use argus_agent::config::AgentConfig;
use argus_agent::runner::Agent;
use argus_agent::store::RunStore;
use axum::extract::State;
use axum::response::{IntoResponse, Json, Response};
use serde_json::json;

use crate::http::{AppState, Role};

/// The configured agent, or why it isn't usable.
pub struct AgentHandle {
    pub agent: Result<Agent, String>,
    pub provider: String,
    pub model: String,
    /// The configured timezone: spend days and months are local.
    pub tz: chrono_tz::Tz,
    /// What OpenRouter last said this key spent, if checked.
    pub openrouter: Mutex<Option<crate::spend::KeyUsage>>,
}

/// A local-day function for the run log, in `tz`.
pub fn local_day(tz: chrono_tz::Tz) -> argus_agent::store::LocalDay {
    Box::new(move |ms| {
        tz.timestamp_millis_opt(ms)
            .single()
            .map(|t| t.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| argus_agent::store::utc_day(ms))
    })
}

/// Shown wherever agent features are offered but no model is set up.
pub const SET_UP: &str =
    "Set up a model in argus.toml: add an [agent] section (see argus.example.toml).";

impl AgentHandle {
    /// Builds the agent from config. A bad setup (missing key file...)
    /// doesn't stop Argus; it is reported by the status endpoint.
    pub fn new(cfg: &AgentConfig, root: &Path, tz: chrono_tz::Tz) -> Self {
        let agent = (|| {
            let provider = cfg.provider().map_err(|e| e.to_string())?;
            let store = RunStore::open_in(&root.join("agent.sqlite"), local_day(tz))
                .map_err(|e| format!("agent log: {e}"))?;
            Ok(Agent {
                provider,
                store: Arc::new(store),
                cfg: cfg.clone(),
            })
        })();
        if let Err(e) = &agent {
            tracing::warn!("agent not available: {e}");
        }
        AgentHandle {
            agent,
            provider: cfg.provider.clone(),
            model: cfg.model.clone(),
            tz,
            openrouter: Mutex::new(None),
        }
    }
}

/// `GET /api/agent/status`: whether a model is set up and, for the main
/// token, this month's spending.
pub async fn status(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
) -> Response {
    let Some(h) = &st.agent else {
        return Json(json!({ "configured": false, "message": SET_UP })).into_response();
    };
    let mut v = json!({
        "configured": h.agent.is_ok(),
        "provider": h.provider,
        "model": h.model,
    });
    match &h.agent {
        Err(e) => v["message"] = format!("The [agent] section has a problem: {e}").into(),
        Ok(a) if role == Role::Admin => {
            let (spent, cap) = a.spend();
            let month = argus_agent::store::month_of(&a.store.day_of(crate::spend::now_ms()));
            v["month_spend_usd"] = spent.into();
            v["monthly_cap_usd"] = cap.into();
            v["runs_this_month"] = a.store.runs_from_day(&month).unwrap_or(0).into();
            v["today_spend_usd"] = a.spent_today().into();
            v["daily_budget_usd"] = a.cfg.daily_budget_usd.into();
        }
        Ok(_) => {}
    }
    Json(v).into_response()
}
