use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::{sleep_until, Instant};
use crate::events::{self, Event};
use crate::conversation_utils::{self, DumpMsg};
use crate::tool_execution_handler::{ToolExecutionHandler, ToolCallContext, ToolResult};
use crate::model_client::{ModelCallError, ModelResponse, SharedModelClient, ModelConfig};
use crate::tools::ToolDefinition;


#[derive(Debug, Clone)]
pub enum RunOutcome {
    Completed,
    Failed(FailureReason),
}


pub struct RunResult {
    pub outcome: RunOutcome,
    pub(crate) conversation: Vec<Turn>,
}

#[derive(Debug, Clone)]
pub enum FailureReason {
    ModelError(String),
    IterationCapExceeded,
    EmptyTurn,
    NoToolCall,
    Crashed(String),
    QuotaExhausted(String),
    ProviderUnavailable(String),
}

impl std::fmt::Display for FailureReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FailureReason::ModelError(message) => write!(f, "model error: {message}"),
            FailureReason::IterationCapExceeded => write!(f, "used every available turn without finishing"),
            FailureReason::EmptyTurn => write!(f, "the model produced an empty response"),
            FailureReason::NoToolCall => write!(f, "the model replied with text instead of a tool call {MAX_TEXT_ONLY_TURNS} times in a row"),
            FailureReason::Crashed(message) => write!(f, "crashed: {message}"),
            FailureReason::QuotaExhausted(reset) => write!(f, "provider quota exhausted, resets in {reset}"),
            FailureReason::ProviderUnavailable(reason) => write!(f, "the provider stayed unavailable for {} minutes: {reason}", UNAVAILABLE_BUDGET.as_secs() / 60),
        }
    }
}

static COOLDOWN: LazyLock<Mutex<Instant>> = LazyLock::new(|| Mutex::new(Instant::now()));
const MAX_WAIT: Duration = Duration::from_secs(300);
const MAX_BACKOFF_EXPONENT: u32 = 5;
const UNAVAILABLE_BUDGET: Duration = Duration::from_secs(15 * 60);
const MAX_UNAVAILABLE_BACKOFF: Duration = Duration::from_secs(60);
const REASON_PREVIEW_CHARS: usize = 120;
const MAX_TEXT_ONLY_TURNS: u32 = 3;
const NUDGE: &str = "Your previous reply contained no tool call, so no action was taken. Continue the task by calling a tool. If the task is complete, call complete_task with your summary.";

async fn call_model(
    client: &SharedModelClient,
    system_prompt: &str,
    conversation: &[Turn],
    tools: &[ToolDefinition],
    config: &ModelConfig,
) -> Result<ModelResponse, ModelCallError> {
    let mut streak: u32 = 0;
    let mut unavailable_streak: u32 = 0;
    let mut unavailable_since: Option<Instant> = None;
    loop {
        let until = *COOLDOWN.lock().unwrap_or_else(PoisonError::into_inner);
        sleep_until(until).await;
        match client.call(system_prompt, conversation, tools, config).await {
            Err(ModelCallError::RateLimited { retry_after }) => {
                let wait = retry_after.unwrap_or_else(|| Duration::from_secs(1 << streak.min(MAX_BACKOFF_EXPONENT)));
                if wait > MAX_WAIT {
                    return Err(ModelCallError::QuotaExhausted { retry_after: Some(wait) });
                }
                streak += 1;
                let resume_at = Instant::now() + wait;
                let mut cooldown = COOLDOWN.lock().unwrap_or_else(PoisonError::into_inner);
                if resume_at > *cooldown {
                    *cooldown = resume_at;
                }
                events::emit(Event::RateLimited { wait_ms: wait.as_millis() as u64 });
            }
            Err(ModelCallError::Unavailable { reason, retry_after }) => {
                let since = *unavailable_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= UNAVAILABLE_BUDGET {
                    return Err(ModelCallError::Unavailable { reason, retry_after: None });
                }
                let wait = match retry_after {
                    Some(wait) => wait.min(MAX_WAIT),
                    None => jittered(Duration::from_secs(2u64 << unavailable_streak.min(MAX_BACKOFF_EXPONENT)).min(MAX_UNAVAILABLE_BACKOFF)),
                };
                unavailable_streak += 1;
                let resume_at = Instant::now() + wait;
                let mut cooldown = COOLDOWN.lock().unwrap_or_else(PoisonError::into_inner);
                if resume_at > *cooldown {
                    *cooldown = resume_at;
                }
                drop(cooldown);
                let preview: String = reason.chars().take(REASON_PREVIEW_CHARS).collect();
                eprintln!("WARN: provider unavailable ({preview}); waiting {}s before retrying", wait.as_secs_f64().round() as u64);
                events::emit(Event::ProviderUnavailable { reason: preview, wait_ms: wait.as_millis() as u64, elapsed_s: since.elapsed().as_secs() });
            }
            other => return other,
        }
    }
}

fn jittered(wait: Duration) -> Duration {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.subsec_nanos());
    wait.mul_f64(0.75 + f64::from(nanos % 500) / 1000.0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Turn{
    User { content: Arc<str>},
    Assistant { raw: Value, tool_results: Vec<ToolResult> },
}

pub struct AgentRuntime;

impl AgentRuntime {
    pub async fn run<'a>(
        system_prompt: &str,
        tool_schema: Vec<ToolDefinition>,
        task_prompt: Arc<str>,
        agent_name: String,
        model_config: ModelConfig,
        model_client: SharedModelClient,
        tool_handler: Arc<ToolExecutionHandler>,
        node_id: String,
        iteration_cap: u32,
        project_root: std::path::PathBuf,
        turn_tx: mpsc::Sender<DumpMsg>,
        initial_conversation: Option<Vec<Turn>>,
    ) -> RunResult {
        let mut conversation: Vec<Turn> = vec![Turn::User {
            content: task_prompt,
        }];

        match initial_conversation {
            Some(restored) => conversation = restored,
            None => conversation_utils::send_turn(&turn_tx, &agent_name, &node_id, &conversation[0], &[]).await,
        }

        let ctx = ToolCallContext {
            agent_role: agent_name.clone(),
            node_id: node_id.clone(),
            project_root: project_root
        };

        let mut iterations: u32 = 0;
        let mut text_only_turns: u32 = 0;

        loop {
            iterations += 1;
            if iterations > iteration_cap {
                return RunResult {
                    outcome: RunOutcome::Failed(FailureReason::IterationCapExceeded),
                    conversation,
                };
            }

            events::emit(Event::Thinking { node: node_id.clone(), agent: agent_name.clone() });
            let model_started = Instant::now();
            let response = match call_model(&model_client, system_prompt, &conversation, &tool_schema, &model_config).await {
                Ok(r) => r,
                Err(ModelCallError::QuotaExhausted { retry_after }) => {
                    let reset = retry_after.map_or(String::from("an unknown time"), |wait| format!("{} minutes", wait.as_secs() / 60));
                    return RunResult {
                        outcome: RunOutcome::Failed(FailureReason::QuotaExhausted(reset)),
                        conversation,
                    };
                }
                Err(ModelCallError::Unavailable { reason, .. }) => {
                    return RunResult {
                        outcome: RunOutcome::Failed(FailureReason::ProviderUnavailable(reason)),
                        conversation,
                    };
                }
                Err(e) => {
                    return RunResult {
                        outcome: RunOutcome::Failed(FailureReason::ModelError(e.to_string())),
                        conversation,
                    };
                }
            };

            events::emit(Event::ModelCalled { node: node_id.clone(), ms: model_started.elapsed().as_millis() as u64 });
            let has_text = response.text.as_ref().is_some_and(|t| !t.trim().is_empty());
            let no_calls = response.tool_calls.is_empty();
            if !has_text && response.tool_calls.is_empty() {
                // Not a valid stopping point — route to the existing
                // retry-with-reason path rather than looping on empty turns.
                return RunResult {
                    outcome: RunOutcome::Failed(FailureReason::EmptyTurn),
                    conversation,
                };
            }

            let mut tool_results = Vec::with_capacity(response.tool_calls.len());
            let mut saw_completion = false;

            for call in &response.tool_calls {
                let line = tool_handler.show(call);
                events::emit(Event::ToolStarted { node: node_id.clone(), agent: agent_name.clone(), line: line.clone() });
                let tool_started = Instant::now();
                let result = tool_handler.execute(call, &ctx, &tool_schema).await;
                events::emit(Event::ToolFinished {
                    node: node_id.clone(),
                    agent: agent_name.clone(),
                    line,
                    ok: !result.is_error,
                    ms: tool_started.elapsed().as_millis() as u64,
                });

                // create_exchange_node triggers complete_task internally per
                // its own tool semantics, so both end the loop. A failed call
                // does not: the model sees the error and retries.
                if !result.is_error && (call.name == "complete_task" || call.name == "create_exchange_node") {
                    saw_completion = true;
                }
                tool_results.push(result);
            }

            conversation.push(Turn::Assistant {
                raw: response.raw,
                tool_results,
            });
            if let Some(turn) = conversation.last() {
                conversation_utils::send_turn(&turn_tx, &agent_name, &node_id, turn, &response.tool_calls).await;
            }

            if saw_completion {
                return RunResult {
                    outcome: RunOutcome::Completed,
                    conversation,
                };
            }
            if no_calls {
                text_only_turns += 1;
                if text_only_turns >= MAX_TEXT_ONLY_TURNS {
                    return RunResult {
                        outcome: RunOutcome::Failed(FailureReason::NoToolCall),
                        conversation,
                    };
                }
                let nudge = Turn::User { content: Arc::from(NUDGE) };
                conversation_utils::send_turn(&turn_tx, &agent_name, &node_id, &nudge, &[]).await;
                conversation.push(nudge);
            } else {
                text_only_turns = 0;
            }
        }
    }
}