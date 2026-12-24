//! The agent, if `[agent]` is configured: the model, its run log
//! (`agent.sqlite` in the storage root), `/api/agent/status` and
//! `/api/agent/plan-model`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::TimeZone;

use argus_agent::config::AgentConfig;
use argus_agent::runner::Agent;
use argus_agent::store::RunStore;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
    pub plan_model: PlanModel,
}

/// The model for floor plan work, if the user picked another than the
/// configured one: drawing a plan is rare and hard, so it can be worth a
/// dearer model. Set in the app and kept in `plan-model.json` in the storage
/// root.
#[derive(Default)]
pub struct PlanModel {
    path: Option<PathBuf>,
    id: Mutex<Option<String>>,
}

#[derive(Serialize, Deserialize)]
pub struct PlanModelBody {
    /// None or empty: the configured model.
    model: Option<String>,
}

impl PlanModel {
    pub fn open(path: PathBuf) -> Self {
        let id = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<PlanModelBody>(&b).ok())
            .and_then(|b| b.model);
        PlanModel {
            path: Some(path),
            id: Mutex::new(id),
        }
    }

    pub fn get(&self) -> Option<String> {
        self.id.lock().unwrap().clone()
    }

    pub fn set(&self, model: Option<String>) -> anyhow::Result<()> {
        let mut id = self.id.lock().unwrap();
        if let Some(path) = &self.path {
            let tmp = path.with_extension("json.tmp");
            let body = PlanModelBody {
                model: model.clone(),
            };
            std::fs::write(&tmp, serde_json::to_vec_pretty(&body)?)?;
            std::fs::rename(&tmp, path)?;
        }
        *id = model;
        Ok(())
    }
}

/// Why OpenRouter's list of models rules `model` out for floor plans.
fn unfit(list: &Value, model: &str) -> Option<String> {
    let m = list["data"].as_array()?.iter().find(|m| m["id"] == model);
    let Some(m) = m else {
        return Some(format!("OpenRouter has no model called {model:?}."));
    };
    let has = |v: &Value, what: &str| v.as_array().is_none_or(|a| a.iter().any(|x| x == what));
    if !has(&m["architecture"]["input_modalities"], "image") {
        return Some(format!("{model} can't look at pictures."));
    }
    if !has(&m["supported_parameters"], "tools") {
        return Some(format!("{model} can't use tools, which drawing needs."));
    }
    None
}

/// `PUT /api/agent/plan-model` (`{"model": "vendor/name"}`, or null for the
/// configured one): the model for floor plan work. Main token only.
pub async fn put_plan_model(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
    Json(body): Json<PlanModelBody>,
) -> Response {
    if let Err(r) = crate::plan_agent::admin(role) {
        return *r;
    }
    let refuse = |code: StatusCode, e: String| (code, Json(json!({ "error": e }))).into_response();
    let Some(h) = &st.agent else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, SET_UP.into());
    };
    let model = body.model.map(|m| m.trim().to_owned());
    let model = model.filter(|m| !m.is_empty() && *m != h.model);
    if let Some(m) = &model {
        let fine = |c: char| c.is_ascii_alphanumeric() || "/-._:~".contains(c);
        if m.len() > 100 || !m.chars().all(fine) {
            return refuse(
                StatusCode::BAD_REQUEST,
                "That isn't a model name, such as vendor/model-name.".into(),
            );
        }
        // A typo is better found now than when drawing. If the list can't
        // be had, the name is taken as it is.
        let base = h.agent.as_ref().ok().and_then(|a| a.cfg.base_url.clone());
        if let Some(base) = base.filter(|b| b.contains("openrouter.ai")) {
            let list = reqwest::Client::new()
                .get(format!("{}/models", base.trim_end_matches('/')))
                .timeout(std::time::Duration::from_secs(20))
                .send()
                .await;
            if let Ok(r) = list
                && let Ok(text) = r.text().await
                && let Ok(list) = serde_json::from_str::<Value>(&text)
                && let Some(e) = unfit(&list, m)
            {
                return refuse(StatusCode::BAD_REQUEST, e);
            }
        }
    }
    if let Err(e) = h.plan_model.set(model.clone()) {
        return refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Couldn't save it: {e}"),
        );
    }
    Json(json!({ "plan_model": model })).into_response()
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
            plan_model: PlanModel::open(root.join("plan-model.json")),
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
        "plan_model": h.plan_model.get(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_model_must_exist_see_and_use_tools() {
        let list = json!({"data": [
            {"id": "a/sees", "architecture": {"input_modalities": ["text", "image"]},
             "supported_parameters": ["tools"]},
            {"id": "a/blind", "architecture": {"input_modalities": ["text"]},
             "supported_parameters": ["tools"]},
            {"id": "a/toolless", "architecture": {"input_modalities": ["image"]},
             "supported_parameters": []},
        ]});
        assert_eq!(unfit(&list, "a/sees"), None);
        assert!(unfit(&list, "a/blind").unwrap().contains("pictures"));
        assert!(unfit(&list, "a/toolless").unwrap().contains("tools"));
        assert!(unfit(&list, "a/typo").unwrap().contains("no model"));
        // An odd answer rules nothing out.
        assert_eq!(unfit(&json!({}), "a/typo"), None);
    }
}
