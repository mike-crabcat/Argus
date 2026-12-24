//! The tool loop: send the conversation, run the tools the model asks for,
//! send back their results, until the model answers without tools, a tool
//! finishes the run, or the step limit is hit. Spending is checked against
//! the monthly cap before every model call and logged after it.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::config::{AgentConfig, cost};
use crate::store::{CallRow, RunStore, month_of};
use crate::{AgentError, ChatRequest, Message, ModelProvider, Part, Role, ToolSpec, Usage};

/// What a tool hands back.
pub enum ToolOutcome {
    /// Text for the model (results, or what to fix); the loop goes on.
    Reply(String),
    /// Text and pictures for the model to look at; the loop goes on.
    Show(String, Vec<Part>),
    /// The run's result; the loop ends.
    Finish(Value),
}

pub struct Tool<'a> {
    pub spec: ToolSpec,
    pub run: Box<dyn FnMut(&Value) -> ToolOutcome + Send + 'a>,
}

pub struct RunSpec<'a> {
    /// What the run is for ("plan-import", "plan-ask"...), for the log
    /// and the spend breakdown.
    pub kind: String,
    /// The camera the run is about, if one, for the spend breakdown.
    pub camera: Option<String>,
    pub system: String,
    pub user: Vec<Part>,
    pub tools: Vec<Tool<'a>>,
    pub limits: Limits,
}

/// What a hard job needs instead of the configured settings.
#[derive(Clone, Debug, Default)]
pub struct Limits {
    /// Another model of the same provider, if not the configured one.
    pub model: Option<String>,
    /// The most one answer may be, thinking included. OpenRouter holds
    /// credit for the longest possible answer before each call, which with a
    /// dear model and no limit comes to dollars, and refuses the call when
    /// there isn't that much left.
    pub max_tokens: Option<u32>,
    /// Model calls allowed, if not the configured `max_steps`.
    pub max_steps: Option<usize>,
    /// How long to wait for one answer, if not the configured
    /// `timeout_seconds`.
    pub timeout: Option<std::time::Duration>,
    /// Have the model think longer before each answer, where the service
    /// lets us ask.
    pub think_hard: bool,
}

#[derive(Debug)]
pub struct RunOutcome {
    pub run_id: i64,
    /// What a tool finished with, if one did.
    pub result: Option<Value>,
    /// The model's last text.
    pub text: String,
    pub usage: Usage,
    pub cost_usd: f64,
    /// Model calls made.
    pub steps: usize,
}

/// A configured model with its run log.
pub struct Agent {
    pub provider: Arc<dyn ModelProvider>,
    pub store: Arc<RunStore>,
    pub cfg: AgentConfig,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn clip(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_owned()
    } else {
        let mut end = n;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}… ({} bytes)", &s[..end], s.len())
    }
}

impl Agent {
    /// (spent, cap) this local month.
    pub fn spend(&self) -> (f64, f64) {
        let month = month_of(&self.store.day_of(now_ms()));
        let spent = self.store.spent_from_day(&month).unwrap_or(0.0);
        (spent, self.cfg.monthly_cap_usd)
    }

    /// Spent today (local day).
    pub fn spent_today(&self) -> f64 {
        let today = self.store.day_of(now_ms());
        self.store.spent_from_day(&today).unwrap_or(0.0)
    }

    pub async fn run(&self, mut spec: RunSpec<'_>) -> Result<RunOutcome, AgentError> {
        let prompt = format!(
            "{}\n---\n{}",
            spec.system,
            spec.user
                .iter()
                .map(|p| match p {
                    Part::Text { text } => text.clone(),
                    Part::Image { media_type, data } =>
                        format!("[{media_type} image, {} bytes]", data.len()),
                })
                .collect::<Vec<_>>()
                .join("\n")
        );
        let model = spec.limits.model.clone();
        let model_name = model
            .clone()
            .unwrap_or_else(|| self.provider.model().to_owned());
        let store_err = |e: anyhow::Error| AgentError::Other(format!("agent log: {e}"));
        let id = self
            .store
            .start_for(
                &spec.kind,
                spec.camera.as_deref(),
                &model_name,
                &clip(&prompt, 20_000),
                now_ms(),
            )
            .map_err(store_err)?;
        let mut messages = vec![
            Message::text(Role::System, spec.system.clone()),
            Message {
                role: Role::User,
                parts: std::mem::take(&mut spec.user),
                tool_calls: Vec::new(),
                tool_call_id: None,
            },
        ];
        let max_steps = spec.limits.max_steps.unwrap_or(self.cfg.max_steps).max(1);
        let tool_specs: Vec<ToolSpec> = spec.tools.iter().map(|t| t.spec.clone()).collect();
        let mut usage = Usage::default();
        let mut run_cost = 0.0_f64;
        let mut log: Vec<Value> = Vec::new();
        let mut text = String::new();
        let result = 'run: {
            for step in 0..max_steps {
                let (spent, cap) = self.spend();
                if spent >= cap {
                    break 'run Err(AgentError::CapReached { spent, cap });
                }
                let req = ChatRequest {
                    messages: messages.clone(),
                    tools: tool_specs.clone(),
                    json_schema: None,
                    max_tokens: spec.limits.max_tokens,
                    temperature: Some(0.2),
                    timeout: spec.limits.timeout,
                    model: model.clone(),
                    think_hard: spec.limits.think_hard,
                };
                let resp = match self.provider.chat(&req).await {
                    Ok(r) => r,
                    Err(e) => break 'run Err(e),
                };
                usage.add(&resp.usage);
                let (call_cost, source) = match resp.usage.cost_usd {
                    Some(c) => (c, "reported"),
                    None => (
                        cost(&self.cfg, resp.usage.input_tokens, resp.usage.output_tokens),
                        "estimated",
                    ),
                };
                run_cost += call_cost;
                let _ = self.store.record_call(&CallRow {
                    run_id: id,
                    at_ms: now_ms(),
                    day: String::new(),
                    feature: spec.kind.clone(),
                    camera: spec.camera.clone(),
                    model: model_name.clone(),
                    input_tokens: resp.usage.input_tokens as i64,
                    cached_tokens: resp.usage.cached_tokens as i64,
                    output_tokens: resp.usage.output_tokens as i64,
                    cost_usd: call_cost,
                    cost_source: source.to_owned(),
                    generation_id: resp.generation_id.clone(),
                });
                text = resp.message.joined_text();
                let mut entry = json!({
                    "step": step + 1,
                    "text": clip(&text, 4000),
                    "usage": resp.usage,
                    "calls": [],
                });
                let calls = resp.message.tool_calls.clone();
                messages.push(resp.message);
                let mut finished = None;
                let mut shown: Vec<Part> = Vec::new();
                for call in &calls {
                    let outcome = match spec.tools.iter_mut().find(|t| t.spec.name == call.name) {
                        Some(t) => (t.run)(&call.arguments),
                        None => {
                            ToolOutcome::Reply(format!("There is no tool called {:?}.", call.name))
                        }
                    };
                    let (reply, done) = match outcome {
                        ToolOutcome::Reply(r) => (r, None),
                        ToolOutcome::Show(r, parts) => {
                            shown.extend(parts);
                            (r, None)
                        }
                        ToolOutcome::Finish(v) => ("Done.".to_string(), Some(v)),
                    };
                    entry["calls"].as_array_mut().unwrap().push(json!({
                        "name": call.name,
                        "arguments": clip(&call.arguments.to_string(), 20_000),
                        "result": clip(&reply, 4000),
                    }));
                    messages.push(Message::tool_result(&call.id, reply));
                    if done.is_some() {
                        finished = done;
                    }
                }
                // Not every provider takes pictures in a tool's answer, so
                // they follow in a message of their own.
                if !shown.is_empty() {
                    messages.push(Message {
                        role: Role::User,
                        parts: shown,
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                    });
                }
                log.push(entry);
                let _ = self.store.update(
                    id,
                    &Value::Array(log.clone()),
                    usage.input_tokens,
                    usage.output_tokens,
                    run_cost,
                );
                if finished.is_some() || calls.is_empty() {
                    break 'run Ok((finished, step + 1));
                }
            }
            Err(AgentError::TooManySteps(max_steps))
        };
        let c = run_cost;
        match result {
            Ok((value, steps)) => {
                let _ = self.store.finish(id, "ok", None, now_ms());
                tracing::info!(run = id, steps, cost_usd = c, "agent run finished");
                Ok(RunOutcome {
                    run_id: id,
                    result: value,
                    text,
                    usage,
                    cost_usd: c,
                    steps,
                })
            }
            Err(e) => {
                let outcome = match e {
                    AgentError::CapReached { .. } => "cap",
                    AgentError::TooManySteps(_) => "steps",
                    _ => "error",
                };
                let _ = self
                    .store
                    .finish(id, outcome, Some(&e.to_string()), now_ms());
                tracing::warn!(run = id, "agent run failed: {e}");
                Err(e)
            }
        }
    }
}
