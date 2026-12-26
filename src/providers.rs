use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};

use serde_json::{json, Map, Value};

use crate::tools::ToolDefinition;
use crate::tool_execution_handler::{Attachment, ToolCall, ToolResult};
use crate::agent_runtime::Turn;
use crate::tools::files::resolve_within;

use crate::model_client::{ModelClient, ModelConfig, ModelResponse, ModelCallError, SharedModelClient};

const GOOGLE_ENDPOINT: &str = "https://generativelanguage.googleapis.com/v1beta/models";
const GOOGLE_DEFAULT_MODEL: &str = "gemini-4-hydrogen";
const GOOGLE_CONCURRENCY: usize = 3;
const MOCK_CONCURRENCY: usize = 5;
const GOOGLE_MAX_OUTPUT_TOKENS: u32 = 32_768;
const ATTACHMENT_BUDGET_BYTES: u64 = 10 * 1024 * 1024;
const GOOGLE_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const GOOGLE_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
const MALFORMED_ATTEMPTS: u32 = 3;
const RATE_LIMIT_STREAK_LIMIT: u32 = 10;
const THINKING_ON: &str = "high";
const THINKING_OFF: &str = "low";
const NVIDIA_ENDPOINT: &str = "https://integrate.api.nvidia.com/v1/chat/completions";
const NVIDIA_DEFAULT_MODEL: &str = "moonshotai/kimi-k3.1-pro";
const NVIDIA_CONCURRENCY: usize = 3;
const CHAT_DEFAULT_MAX_TOKENS: u32 = 16_384;
const CHAT_READ_TIMEOUT: Duration = Duration::from_secs(360);
const CHAT_MAX_IMAGES: usize = 8;
const NVIDIA_EFFORT_ON: &str = "high";
const NVIDIA_EFFORT_OFF: &str = "low";
const GROQ_ENDPOINT: &str = "https://api.groq.com/openai/v1/chat/completions";
const GROQ_DEFAULT_MODEL: &str = "openai/gpt-oss-120b";
const GROQ_CONCURRENCY: usize = 3;
const GROQ_GPT_OSS_ON: &str = "high";
const GROQ_GPT_OSS_OFF: &str = "low";
const GROQ_QWEN_MARKER: &str = "qwen3";
const GROQ_QWEN_ON: &str = "default";
const GROQ_QWEN_OFF: &str = "none";
const GROQ_GPT_OSS_PREFIX: &str = "openai/gpt-oss";
// come from the module you pasted.

pub enum MockStep {
    /// Plain text, no tool calls.
    Text(String),
    /// One or more tool calls in a single model turn: (tool name, arguments).
    ToolCalls(Vec<(String, Value)>),
    /// Simulate a provider failure.
    Error(ModelCallError),
}

pub struct MockModelClient {
    script: Mutex<VecDeque<MockStep>>,
    next_id: AtomicU64,
    /// Returned once the script runs out.
    fallback_text: String,
}

impl MockModelClient {
    pub fn new(steps: Vec<MockStep>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(steps.into()),
            next_id: AtomicU64::new(0),
            fallback_text: "mock: script exhausted".to_string(),
        })
    }

    pub fn all_tools_script() -> Arc<Self> {
        Self::new(vec![
            Self::tool("web_search", json!({ "query": "rust async trait objects", "topic": "general"})),
            Self::tool(
                "create_file",
                json!({
                    "file_path": "mock/notes.md",
                    "file_purpose": "Scratch file created by the mock model to exercise file tools",
                    "initial_content": "# Notes\n"
                }),
            ),
            Self::tool(
                "complete_task",
                json!({ "summary": "Mock run exercised 1 tool." }),
            ),
            Self::tool(
                "read",
                json!({ "file_path": "mock/notes.md", "include_git_info": false }),
            ),
            Self::tool(
                "complete_task",
                json!({ "summary": "Mock run exercised 1 tool." }),
            ),
            Self::tool("view_project_structure", json!({})),
            // create_file returns version 1, so this write is valid without a fresh read.
            Self::tool(
                "write",
                json!({
                    "file_path": "mock/notes.md",
                    "content": "# Notes\n\nUpdated by the mock model.\n",
                    "version": 1
                }),
            ),
            Self::tool(
                "update_terminology",
                json!({
                    "term": "Mock Run",
                    "definition": "A test execution where a scripted client replaces the real model."
                }),
            ),
            Self::tool("bash", json!({ "command": "python3 -m venv .venv" })),
            Self::tool("commit", json!({ "message": "test(mock): add notes.md via mock run" })),
            Self::tool("load_skill", json!({ "name": "logging" })),
            Self::tool(
                "request_skill",
                json!({ "need": "Mock request: need a skill covering X for tasks A and B." }),
            ),
            Self::tool(
                "ask_user",
                json!({
                    "question": "Should the mock run continue?",
                    "recommendation": "Yes, continue; this is a test."
                }),
            ),
            Self::tool(
                "complete_task",
                json!({ "summary": "Mock run exercised every tool and completed." }),
            ),
        ])
    }

    /// Convenience: single tool call step.
    pub fn tool(name: &str, args: Value) -> MockStep {
        MockStep::ToolCalls(vec![(name.to_string(), args)])
    }
}

#[async_trait::async_trait]
impl ModelClient for MockModelClient {
    async fn call(
        &self,
        _system_prompt: &str,
        _conversation: &[Turn],
        _tools: &[ToolDefinition],
        _config: &ModelConfig,
    ) -> Result<ModelResponse, ModelCallError> {
        // Guard is dropped at the end of this statement, before any await.
        let step = self.script.lock().unwrap().pop_front();

        match step {
            Some(MockStep::Text(t)) => Ok(ModelResponse {
                raw: json!({ "mock": true, "text": t }),
                text: Some(t),
                tool_calls: vec![],
            }),
            Some(MockStep::ToolCalls(calls)) => {
                let tool_calls: Vec<ToolCall> = calls
                    .into_iter()
                    .map(|(name, arguments)| ToolCall {
                        id: format!("mock_call_{}", self.next_id.fetch_add(1, Ordering::Relaxed)),
                        name,
                        arguments,
                    })
                    .collect();
                Ok(ModelResponse {
                    raw: json!({ "mock": true, "tool_calls": tool_calls.len() }),
                    text: None,
                    tool_calls,
                })
            }
            Some(MockStep::Error(e)) => Err(e),
            None => Ok(ModelResponse {
                raw: json!({ "mock": true, "exhausted": true }),
                text: Some(self.fallback_text.clone()),
                tool_calls: vec![],
            }),
        }
    }
}

pub struct ModelSetup {
    pub client: SharedModelClient,
    pub config: ModelConfig,
    pub concurrency: usize,
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn max_tokens_from_env() -> Result<Option<u32>, String> {
    match env_value("ECHELON_MAX_TOKENS") {
        Some(value) => value
            .parse::<u32>()
            .ok()
            .filter(|tokens| *tokens > 0)
            .map(Some)
            .ok_or_else(|| format!("ERROR: ECHELON_MAX_TOKENS '{value}' is not a positive number")),
        None => Ok(None),
    }
}

pub fn get_model_setup(provider: Option<&str>, project_root: &Path) -> Result<ModelSetup, String> {
    let provider = provider.map(str::to_string).or_else(|| env_value("ECHELON_PROVIDER")).unwrap_or_else(|| String::from("local"));
    let override_limit = env_value("ECHELON_CONCURRENCY").and_then(|value| value.parse::<usize>().ok()).filter(|limit| *limit > 0);
    match provider.as_str() {
        "google" => {
            let key = env_value("GEMINI_API_KEY")
                .or_else(|| env_value("GOOGLE_API_KEY"))
                .ok_or_else(|| String::from("ERROR: set GEMINI_API_KEY (or GOOGLE_API_KEY) to use the google provider"))?;
            let model = env_value("ECHELON_MODEL").unwrap_or_else(|| String::from(GOOGLE_DEFAULT_MODEL));
            let client = GoogleClient::new(key, project_root.to_path_buf())?;
            Ok(ModelSetup {
                client: Arc::new(client),
                config: ModelConfig { provider, model, temperature: None, enable_thinking: Some(true) },
                concurrency: override_limit.unwrap_or(GOOGLE_CONCURRENCY),
            })
        }
        "local" | "mock" => Ok(ModelSetup {
            client: MockModelClient::all_tools_script(),
            config: ModelConfig { provider, model: String::from("mock"), temperature: None, enable_thinking: Some(true) },
            concurrency: override_limit.unwrap_or(MOCK_CONCURRENCY),
        }),
        "nvidia" => {
            let key = env_value("NVIDIA_API_KEY").ok_or_else(|| String::from("ERROR: set NVIDIA_API_KEY to use the nvidia provider"))?;
            let model = env_value("ECHELON_MODEL").unwrap_or_else(|| String::from(NVIDIA_DEFAULT_MODEL));
            let client = ChatClient::nvidia(key, max_tokens_from_env()?, project_root.to_path_buf())?;
            Ok(ModelSetup {
                client: Arc::new(client),
                config: ModelConfig { provider, model, temperature: None, enable_thinking: Some(true) },
                concurrency: override_limit.unwrap_or(NVIDIA_CONCURRENCY),
            })
        }
        "groq" => {
            let key = env_value("GROQ_API_KEY").ok_or_else(|| String::from("ERROR: set GROQ_API_KEY to use the groq provider"))?;
            let model = env_value("ECHELON_MODEL").unwrap_or_else(|| String::from(GROQ_DEFAULT_MODEL));
            let client = ChatClient::groq(key, max_tokens_from_env()?, project_root.to_path_buf())?;
            Ok(ModelSetup {
                client: Arc::new(client),
                config: ModelConfig { provider, model, temperature: None, enable_thinking: Some(true) },
                concurrency: override_limit.unwrap_or(GROQ_CONCURRENCY),
            })
        }
        other => Err(format!("ERROR: unknown provider '{other}'; supported providers are google, nvidia, groq and local")),
    }
}

pub struct GoogleClient {
    http: reqwest::Client,
    api_key: String,
    project_root: PathBuf,
    rate_limit_streak: AtomicU32,
}

enum SendError {
    Transient { reason: String, retry_after: Option<Duration> },
    Malformed(String),
    Final(ModelCallError),
}

enum Rejected {
    Retry(String),
    Fail(String),
}

struct RateLimitDetails {
    retry_delay: Option<Duration>,
    daily: bool,
}

impl GoogleClient {
    pub fn new(api_key: String, project_root: PathBuf) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(GOOGLE_CONNECT_TIMEOUT)
            .timeout(GOOGLE_REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("ERROR: could not build the HTTP client: {e}"))?;
        Ok(Self { http, api_key, project_root, rate_limit_streak: AtomicU32::new(0) })
    }

    async fn send(&self, url: &str, body: &Value) -> Result<Value, SendError> {
        let response = self.http.post(url).header("x-goog-api-key", &self.api_key).json(body).send().await.map_err(request_error)?;
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let text = response.text().await.map_err(request_error)?;

        if status.is_success() {
            self.rate_limit_streak.store(0, Ordering::Relaxed);
            return serde_json::from_str(&text).map_err(|e| SendError::Final(ModelCallError::MalformedResponse(e.to_string())));
        }
        let message = api_message(&text);
        match status.as_u16() {
            429 => Err(SendError::Final(self.rate_limited(&text, retry_after))),
            500 | 502 | 503 | 504 => Err(SendError::Transient { reason: format!("{status}: {message}"), retry_after }),
            _ => Err(SendError::Final(ModelCallError::Request(format!("{status}: {message}")))),
        }
    }

    fn rate_limited(&self, body: &str, header_delay: Option<Duration>) -> ModelCallError {
        if self.rate_limit_streak.fetch_add(1, Ordering::Relaxed) + 1 >= RATE_LIMIT_STREAK_LIMIT {
            self.rate_limit_streak.store(0, Ordering::Relaxed);
            return ModelCallError::QuotaExhausted { retry_after: None };
        }
        let details = rate_limit_details(body);
        let delay = details.retry_delay.or(header_delay);
        if delay.is_none() && details.daily {
            return ModelCallError::QuotaExhausted { retry_after: None };
        }
        ModelCallError::RateLimited { retry_after: delay }
    }
}

#[async_trait::async_trait]
impl ModelClient for GoogleClient {
    async fn call(
        &self,
        system_prompt: &str,
        conversation: &[Turn],
        tools: &[ToolDefinition],
        config: &ModelConfig,
    ) -> Result<ModelResponse, ModelCallError> {
        let body = build_request(system_prompt, conversation, tools, config, &self.project_root);
        let url = format!("{GOOGLE_ENDPOINT}/{}:generateContent", config.model);
        let mut rejected = 0u32;
        loop {
            match self.send(&url, &body).await {
                Ok(value) => match parse_response(&value) {
                    Ok(response) => return Ok(response),
                    Err(Rejected::Retry(reason)) => {
                        rejected += 1;
                        if rejected >= MALFORMED_ATTEMPTS {
                            return Err(ModelCallError::MalformedResponse(reason));
                        }
                        eprintln!("WARN: {reason}; retrying ({rejected}/{})", MALFORMED_ATTEMPTS - 1);
                    }
                    Err(Rejected::Fail(reason)) => return Err(ModelCallError::MalformedResponse(reason)),
                },
                Err(SendError::Transient { reason, retry_after }) => return Err(ModelCallError::Unavailable { reason, retry_after }),
                Err(SendError::Malformed(reason)) => return Err(ModelCallError::MalformedResponse(reason)),
                Err(SendError::Final(e)) => return Err(e),
            }
        }
    }
}

fn request_error(e: reqwest::Error) -> SendError {
    if e.is_timeout() || e.is_connect() || e.is_body() || e.is_decode() {
        SendError::Transient { reason: e.to_string(), retry_after: None }
    } else {
        SendError::Final(ModelCallError::Request(e.to_string()))
    }
}

fn api_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value.pointer("/error/message").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| body.chars().take(300).collect())
}

fn parse_delay(text: &str) -> Option<Duration> {
    let seconds = text.trim().strip_suffix('s')?.parse::<f64>().ok()?;
    (seconds.is_finite() && (0.0..1.0e7).contains(&seconds)).then(|| Duration::from_secs_f64(seconds))
}

fn rate_limit_details(body: &str) -> RateLimitDetails {
    let value = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
    let mut details = RateLimitDetails { retry_delay: None, daily: false };
    for detail in value.pointer("/error/details").and_then(Value::as_array).into_iter().flatten() {
        if let Some(delay) = detail.get("retryDelay").and_then(Value::as_str).and_then(parse_delay) {
            details.retry_delay = Some(delay);
        }
        for violation in detail.get("violations").and_then(Value::as_array).into_iter().flatten() {
            if violation.get("quotaId").and_then(Value::as_str).is_some_and(|id| id.contains("PerDay")) {
                details.daily = true;
            }
        }
    }
    details
}

fn call_parts(content: &Value) -> impl Iterator<Item = &Value> {
    content.get("parts").and_then(Value::as_array).into_iter().flatten().filter_map(|part| part.get("functionCall"))
}

fn attachment_part(project_root: &Path, attachment: &Attachment) -> Option<Value> {
    let bytes = std::fs::read(resolve_within(project_root, &attachment.path).ok()?).ok()?;
    Some(json!({ "inlineData": { "mimeType": attachment.mime, "data": STANDARD.encode(bytes) } }))
}

fn included_attachments(project_root: &Path, conversation: &[Turn], accepts: impl Fn(&str) -> bool, max_files: usize) -> HashSet<(usize, usize, usize)> {
    let mut included = HashSet::new();
    let mut used: u64 = 0;
    for (turn_index, turn) in conversation.iter().enumerate().rev() {
        let Turn::Assistant { tool_results, .. } = turn else { continue };
        for (result_index, result) in tool_results.iter().enumerate().rev() {
            for (attachment_index, attachment) in result.attachments.iter().enumerate().rev() {
                if !accepts(&attachment.mime) || included.len() >= max_files {
                    continue;
                }
                let size = resolve_within(project_root, &attachment.path)
                    .ok()
                    .and_then(|path| std::fs::metadata(path).ok())
                    .map(|metadata| metadata.len());
                if let Some(size) = size {
                    if used + size <= ATTACHMENT_BUDGET_BYTES {
                        used += size;
                        included.insert((turn_index, result_index, attachment_index));
                    }
                }
            }
        }
    }
    included
}

fn function_response(call: &Value, result: &ToolResult, project_root: &Path, included: &HashSet<(usize, usize, usize)>, at: (usize, usize)) -> Value {
    let mut output = result.output.clone();
    let mut media = Vec::new();
    for (attachment_index, attachment) in result.attachments.iter().enumerate() {
        let part = if included.contains(&(at.0, at.1, attachment_index)) { attachment_part(project_root, attachment) } else { None };
        match part {
            Some(part) => media.push(part),
            None => output.push_str(&format!(
                "\n\n[{} is no longer attached because of the request size limit or because it cannot be read; call read() on it again if you need it.]",
                attachment.path
            )),
        }
    }

    let key = if result.is_error { "error" } else { "output" };
    let mut response = Map::new();
    response.insert(key.to_string(), Value::String(output));
    let mut part = Map::new();
    part.insert(String::from("name"), call.get("name").cloned().unwrap_or(Value::Null));
    part.insert(String::from("response"), Value::Object(response));
    if let Some(id) = call.get("id") {
        part.insert(String::from("id"), id.clone());
    }
    if !media.is_empty() {
        part.insert(String::from("parts"), Value::Array(media));
    }
    json!({ "functionResponse": Value::Object(part) })
}

fn push_user_text(contents: &mut Vec<Value>, text: &str) {
    if let Some(last) = contents.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some("user") {
            if let Some(parts) = last.get_mut("parts").and_then(Value::as_array_mut) {
                if let Some(response) = parts.last_mut().and_then(|part| part.pointer_mut("/functionResponse/response")) {
                    let key = if response.get("error").is_some() { "error" } else { "output" };
                    if let Some(existing) = response.get(key).and_then(Value::as_str) {
                        let combined = format!("{existing}\n\n{text}");
                        response[key] = Value::String(combined);
                        return;
                    }
                }
                parts.push(json!({ "text": text }));
                return;
            }
        }
    }
    contents.push(json!({ "role": "user", "parts": [{ "text": text }] }));
}

fn gemini_schema(schema: &Value) -> Value {
    let Value::Object(map) = schema else { return schema.clone() };
    let mut out = Map::new();
    for key in ["type", "description", "required", "enum"] {
        if let Some(value) = map.get(key) {
            out.insert(key.to_string(), value.clone());
        }
    }
    if let Some(Value::Object(properties)) = map.get("properties") {
        let properties: Map<String, Value> = properties.iter().map(|(name, property)| (name.clone(), gemini_schema(property))).collect();
        out.insert(String::from("properties"), Value::Object(properties));
    }
    if let Some(items) = map.get("items") {
        out.insert(String::from("items"), gemini_schema(items));
    }
    Value::Object(out)
}

fn declaration(tool: &ToolDefinition) -> Value {
    let mut declaration = json!({ "name": tool.name, "description": tool.description });
    let parameters = gemini_schema(&tool.input_schema);
    let has_properties = parameters.get("properties").and_then(Value::as_object).is_some_and(|properties| !properties.is_empty());
    if has_properties {
        declaration["parameters"] = parameters;
    }
    declaration
}

fn build_request(system_prompt: &str, conversation: &[Turn], tools: &[ToolDefinition], config: &ModelConfig, project_root: &Path) -> Value {
    let included = included_attachments(project_root, conversation, |_| true, usize::MAX);
    let mut contents: Vec<Value> = Vec::with_capacity(conversation.len() * 2);
    for (turn_index, turn) in conversation.iter().enumerate() {
        match turn {
            Turn::User { content } => push_user_text(&mut contents, content),
            Turn::Assistant { raw, tool_results } => {
                let mut model_content = raw.clone();
                if let Value::Object(map) = &mut model_content {
                    map.entry("role").or_insert_with(|| json!("model"));
                }
                let responses: Vec<Value> = call_parts(raw)
                    .zip(tool_results)
                    .enumerate()
                    .map(|(result_index, (call, result))| function_response(call, result, project_root, &included, (turn_index, result_index)))
                    .collect();
                contents.push(model_content);
                if !responses.is_empty() {
                    contents.push(json!({ "role": "user", "parts": responses }));
                }
            }
        }
    }

    let level = if config.enable_thinking == Some(false) { THINKING_OFF } else { THINKING_ON };
    let mut generation = json!({ "maxOutputTokens": GOOGLE_MAX_OUTPUT_TOKENS, "thinkingConfig": { "thinkingLevel": level } });
    if let Some(temperature) = config.temperature {
        generation["temperature"] = json!(temperature);
    }

    let mut request = json!({
        "systemInstruction": { "parts": [{ "text": system_prompt }] },
        "contents": contents,
        "generationConfig": generation,
    });
    if !tools.is_empty() {
        let declarations: Vec<Value> = tools.iter().map(declaration).collect();
        request["tools"] = json!([{ "functionDeclarations": declarations }]);
        request["toolConfig"] = json!({ "functionCallingConfig": { "mode": "VALIDATED" } });
    }
    request
}

fn parse_response(value: &Value) -> Result<ModelResponse, Rejected> {
    if let Some(reason) = value.pointer("/promptFeedback/blockReason").and_then(Value::as_str) {
        return Err(Rejected::Fail(format!("the prompt was blocked: {reason}")));
    }
    let Some(candidate) = value.pointer("/candidates/0") else {
        return Err(Rejected::Retry(String::from("the response had no candidates")));
    };
    let finish = candidate.get("finishReason").and_then(Value::as_str).unwrap_or("");
    match finish {
        "MAX_TOKENS" => {
            return Err(Rejected::Fail(format!(
                "the response was cut off at {GOOGLE_MAX_OUTPUT_TOKENS} tokens, and thinking counts toward that; split the task"
            )))
        }
        "CONTINUATION" => return Err(Rejected::Fail(String::from("the model asked to continue past the per-request output limit, which is not supported"))),
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY" => {
            return Err(Rejected::Fail(format!("the response was blocked: {finish}")))
        }
        "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" | "TOO_MANY_TOOL_CALLS" => {
            return Err(Rejected::Retry(format!("the model produced an invalid tool call ({finish})")))
        }
        _ => {}
    }

    let content = candidate.get("content");
    let parts = content.and_then(|content| content.get("parts")).and_then(Value::as_array);
    let mut text = String::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    for part in parts.into_iter().flatten() {
        if let Some(call) = part.get("functionCall") {
            let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
            if name.is_empty() {
                return Err(Rejected::Retry(String::from("the model produced a tool call without a name")));
            }
            let index = tool_calls.len();
            tool_calls.push(ToolCall {
                id: call.get("id").and_then(Value::as_str).map_or_else(|| format!("call_{index}"), str::to_string),
                name: name.to_string(),
                arguments: call.get("args").cloned().unwrap_or_else(|| json!({})),
            });
        } else if part.get("thought").and_then(Value::as_bool) != Some(true) {
            if let Some(chunk) = part.get("text").and_then(Value::as_str) {
                text.push_str(chunk);
            }
        }
    }
    if text.trim().is_empty() && tool_calls.is_empty() {
        let reason = if finish.is_empty() { "none" } else { finish };
        return Err(Rejected::Retry(format!("the response was empty (finishReason {reason})")));
    }

    let mut raw = content.cloned().unwrap_or_else(|| json!({ "parts": [] }));
    if let Value::Object(map) = &mut raw {
        map.entry("role").or_insert_with(|| json!("model"));
    }
    Ok(ModelResponse { text: if text.is_empty() { None } else { Some(text) }, tool_calls, raw })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavor {
    Nvidia,
    Groq,
}

pub struct ChatClient {
    flavor: Flavor,
    http: reqwest::Client,
    endpoint: String,
    api_key: String,
    max_tokens: u32,
    project_root: PathBuf,
    rate_limit_streak: AtomicU32,
}

#[derive(Default)]
struct StreamedCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct Streamed {
    content: String,
    reasoning: String,
    calls: BTreeMap<usize, StreamedCall>,
    finish: Option<String>,
    done: bool,
}

impl ChatClient {
    pub fn nvidia(api_key: String, max_tokens: Option<u32>, project_root: PathBuf) -> Result<Self, String> {
        Self::build(Flavor::Nvidia, NVIDIA_ENDPOINT, api_key, max_tokens, project_root)
    }

    pub fn groq(api_key: String, max_tokens: Option<u32>, project_root: PathBuf) -> Result<Self, String> {
        Self::build(Flavor::Groq, GROQ_ENDPOINT, api_key, max_tokens, project_root)
    }

    fn build(flavor: Flavor, endpoint: &str, api_key: String, max_tokens: Option<u32>, project_root: PathBuf) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(GOOGLE_CONNECT_TIMEOUT)
            .read_timeout(CHAT_READ_TIMEOUT)
            .build()
            .map_err(|e| format!("ERROR: could not build the HTTP client: {e}"))?;
        Ok(Self {
            flavor,
            http,
            endpoint: String::from(endpoint),
            api_key,
            max_tokens: max_tokens.unwrap_or(CHAT_DEFAULT_MAX_TOKENS),
            project_root,
            rate_limit_streak: AtomicU32::new(0),
        })
    }

    fn accepts_images(&self) -> bool {
        self.flavor == Flavor::Nvidia
    }

    fn keeps_reasoning(&self) -> bool {
        self.flavor == Flavor::Nvidia
    }

    fn key_name(&self) -> &'static str {
        match self.flavor {
            Flavor::Nvidia => "NVIDIA_API_KEY",
            Flavor::Groq => "GROQ_API_KEY",
        }
    }

    fn extra_params(&self, model: &str, thinking: bool) -> Map<String, Value> {
        let mut extra = Map::new();
        match self.flavor {
            Flavor::Nvidia => {
                extra.insert(String::from("max_tokens"), json!(self.max_tokens));
                extra.insert(String::from("reasoning_effort"), json!(if thinking { NVIDIA_EFFORT_ON } else { NVIDIA_EFFORT_OFF }));
            }
            Flavor::Groq => {
                extra.insert(String::from("max_completion_tokens"), json!(self.max_tokens));
                if model.starts_with(GROQ_GPT_OSS_PREFIX) {
                    extra.insert(String::from("reasoning_effort"), json!(if thinking { GROQ_GPT_OSS_ON } else { GROQ_GPT_OSS_OFF }));
                    extra.insert(String::from("include_reasoning"), json!(false));
                } else if model.contains(GROQ_QWEN_MARKER) {
                    extra.insert(String::from("reasoning_effort"), json!(if thinking { GROQ_QWEN_ON } else { GROQ_QWEN_OFF }));
                    extra.insert(String::from("reasoning_format"), json!("hidden"));
                }
            }
        }
        extra
    }

    async fn send(&self, body: &Value) -> Result<Streamed, SendError> {
        let mut response = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .header("Accept", "text/event-stream")
            .json(body)
            .send()
            .await
            .map_err(request_error)?;
        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            let text = response.text().await.unwrap_or_default();
            let message = api_message(&text);
            let code = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|value| value.pointer("/error/code").and_then(Value::as_str).map(str::to_string));
            return Err(match status.as_u16() {
                429 => SendError::Final(self.rate_limited(retry_after)),
                402 if self.flavor == Flavor::Nvidia => SendError::Final(ModelCallError::QuotaExhausted { retry_after: None }),
                413 => SendError::Final(ModelCallError::Request(format!(
                    "{status}: {message} (this request is larger than your plan allows per minute for this model; use a model or plan with a higher tokens-per-minute limit)"
                ))),
                400 if code.as_deref() == Some("tool_use_failed") => SendError::Malformed(String::from("the model produced an invalid tool call (tool_use_failed)")),
                401 | 403 => SendError::Final(ModelCallError::Request(format!(
                    "{status}: {message} (check {} and that the account is allowed to use this model)",
                    self.key_name()
                ))),
                408 | 498 | 500 | 502 | 503 | 504 => SendError::Transient { reason: format!("{status}: {message}"), retry_after },
                _ => SendError::Final(ModelCallError::Request(format!("{status}: {message}"))),
            });
        }
        self.rate_limit_streak.store(0, Ordering::Relaxed);

        let mut streamed = Streamed::default();
        let mut buffer: Vec<u8> = Vec::new();
        while !streamed.done {
            match response.chunk().await.map_err(request_error)? {
                Some(bytes) => feed(&mut streamed, &mut buffer, &bytes)?,
                None => break,
            }
        }
        if !buffer.is_empty() {
            apply_line(&mut streamed, &buffer)?;
        }
        Ok(streamed)
    }

    fn rate_limited(&self, header_delay: Option<Duration>) -> ModelCallError {
        if self.rate_limit_streak.fetch_add(1, Ordering::Relaxed) + 1 >= RATE_LIMIT_STREAK_LIMIT {
            self.rate_limit_streak.store(0, Ordering::Relaxed);
            return ModelCallError::QuotaExhausted { retry_after: None };
        }
        ModelCallError::RateLimited { retry_after: header_delay }
    }
}

#[async_trait::async_trait]
impl ModelClient for ChatClient {
    async fn call(
        &self,
        system_prompt: &str,
        conversation: &[Turn],
        tools: &[ToolDefinition],
        config: &ModelConfig,
    ) -> Result<ModelResponse, ModelCallError> {
        let extra = self.extra_params(&config.model, config.enable_thinking != Some(false));
        let body = build_chat_request(system_prompt, conversation, tools, &config.model, &extra, self.accepts_images(), &self.project_root);
        let mut rejected = 0u32;
        loop {
            let outcome = match self.send(&body).await {
                Ok(streamed) => finish_stream(streamed, self.keeps_reasoning()),
                Err(SendError::Malformed(reason)) => Err(Rejected::Retry(reason)),
                Err(SendError::Transient { reason, retry_after }) => return Err(ModelCallError::Unavailable { reason, retry_after }),
                Err(SendError::Final(e)) => return Err(e),
            };
            match outcome {
                Ok(response) => return Ok(response),
                Err(Rejected::Retry(reason)) => {
                    rejected += 1;
                    if rejected >= MALFORMED_ATTEMPTS {
                        return Err(ModelCallError::MalformedResponse(reason));
                    }
                    eprintln!("WARN: {reason}; retrying ({rejected}/{})", MALFORMED_ATTEMPTS - 1);
                }
                Err(Rejected::Fail(reason)) => return Err(ModelCallError::MalformedResponse(reason)),
            }
        }
    }
}

fn feed(streamed: &mut Streamed, buffer: &mut Vec<u8>, bytes: &[u8]) -> Result<(), SendError> {
    buffer.extend_from_slice(bytes);
    while let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
        let line: Vec<u8> = buffer.drain(..=newline).collect();
        apply_line(streamed, &line)?;
    }
    Ok(())
}

fn apply_line(streamed: &mut Streamed, line: &[u8]) -> Result<(), SendError> {
    let text = String::from_utf8_lossy(line);
    let Some(data) = text.trim().strip_prefix("data:") else { return Ok(()) };
    let data = data.trim();
    if data == "[DONE]" {
        streamed.done = true;
        return Ok(());
    }
    let chunk: Value = serde_json::from_str(data)
        .map_err(|e| SendError::Final(ModelCallError::MalformedResponse(format!("invalid stream event: {e}"))))?;
    if let Some(error) = chunk.get("error") {
        let message = error.get("message").and_then(Value::as_str).map_or_else(|| error.to_string(), str::to_string);
        return Err(SendError::Transient { reason: format!("the provider reported an error mid-stream: {message}"), retry_after: None });
    }
    apply_chunk(streamed, &chunk);
    Ok(())
}

fn apply_chunk(streamed: &mut Streamed, chunk: &Value) {
    let Some(choice) = chunk.pointer("/choices/0") else { return };
    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
        streamed.finish = Some(reason.to_string());
    }
    let Some(delta) = choice.get("delta") else { return };
    if let Some(text) = delta.get("content").and_then(Value::as_str) {
        streamed.content.push_str(text);
    }
    if let Some(text) = delta.get("reasoning_content").or_else(|| delta.get("reasoning")).and_then(Value::as_str) {
        streamed.reasoning.push_str(text);
    }
    for call in delta.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
        let index = match call.get("index").and_then(Value::as_u64) {
            Some(index) => index as usize,
            None if call.get("id").is_some() => streamed.calls.len(),
            None => streamed.calls.len().saturating_sub(1),
        };
        let entry = streamed.calls.entry(index).or_default();
        if let Some(id) = call.get("id").and_then(Value::as_str) {
            if !id.is_empty() {
                entry.id = id.to_string();
            }
        }
        if let Some(function) = call.get("function") {
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                if entry.name.is_empty() {
                    entry.name = name.to_string();
                }
            }
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                entry.arguments.push_str(arguments);
            }
        }
    }
}

fn finish_stream(streamed: Streamed, keep_reasoning: bool) -> Result<ModelResponse, Rejected> {
    match streamed.finish.as_deref() {
        Some("length") => {
            return Err(Rejected::Fail(String::from(
                "the response was cut off at the max token limit, and reasoning counts toward it; raise ECHELON_MAX_TOKENS or split the task",
            )))
        }
        Some("content_filter") => return Err(Rejected::Fail(String::from("the response was blocked by a content filter"))),
        None if !streamed.done => {
            return Err(Rejected::Retry(String::from("the stream ended before the model finished (the gateway may have timed out)")))
        }
        _ => {}
    }

    let mut tool_calls: Vec<ToolCall> = Vec::new();
    let mut raw_calls: Vec<Value> = Vec::new();
    for (position, call) in streamed.calls.values().enumerate() {
        if call.name.is_empty() {
            return Err(Rejected::Retry(String::from("the model produced a tool call without a name")));
        }
        let arguments_text = if call.arguments.trim().is_empty() { String::from("{}") } else { call.arguments.clone() };
        let arguments: Value = serde_json::from_str(&arguments_text)
            .map_err(|_| Rejected::Retry(format!("the model produced invalid JSON arguments for {}", call.name)))?;
        let id = if call.id.is_empty() { format!("call_{position}") } else { call.id.clone() };
        raw_calls.push(json!({ "id": id, "type": "function", "function": { "name": call.name, "arguments": arguments_text } }));
        tool_calls.push(ToolCall { id, name: call.name.clone(), arguments });
    }
    if streamed.content.trim().is_empty() && tool_calls.is_empty() {
        return Err(Rejected::Retry(String::from("the response was empty")));
    }

    let mut raw = json!({ "role": "assistant", "content": if streamed.content.is_empty() { Value::Null } else { Value::String(streamed.content.clone()) } });
    if keep_reasoning && !streamed.reasoning.is_empty() {
        raw["reasoning_content"] = Value::String(streamed.reasoning);
    }
    if !raw_calls.is_empty() {
        raw["tool_calls"] = Value::Array(raw_calls);
    }
    Ok(ModelResponse { text: if streamed.content.is_empty() { None } else { Some(streamed.content) }, tool_calls, raw })
}

fn build_chat_request(
    system_prompt: &str,
    conversation: &[Turn],
    tools: &[ToolDefinition],
    model: &str,
    extra: &Map<String, Value>,
    accepts_images: bool,
    project_root: &Path,
) -> Value {
    let included = included_attachments(project_root, conversation, |mime| accepts_images && mime.starts_with("image/"), CHAT_MAX_IMAGES);
    let mut messages: Vec<Value> = vec![json!({ "role": "system", "content": system_prompt })];
    for (turn_index, turn) in conversation.iter().enumerate() {
        match turn {
            Turn::User { content } => messages.push(json!({ "role": "user", "content": &**content })),
            Turn::Assistant { raw, tool_results } => {
                messages.push(raw.clone());
                let mut media: Vec<Value> = Vec::new();
                for (result_index, result) in tool_results.iter().enumerate() {
                    let mut output = result.output.clone();
                    for (attachment_index, attachment) in result.attachments.iter().enumerate() {
                        if !accepts_images || !attachment.mime.starts_with("image/") {
                            output.push_str(&format!(
                                "\n\n[{} cannot be attached through this provider; ask the user for its text or for screenshots of the pages.]",
                                attachment.path
                            ));
                            continue;
                        }
                        let bytes = included
                            .contains(&(turn_index, result_index, attachment_index))
                            .then(|| resolve_within(project_root, &attachment.path).ok())
                            .flatten()
                            .and_then(|path| std::fs::read(path).ok());
                        match bytes {
                            Some(bytes) => {
                                media.push(json!({ "type": "text", "text": format!("Attached by read(): {}", attachment.path) }));
                                media.push(json!({ "type": "image_url", "image_url": { "url": format!("data:{};base64,{}", attachment.mime, STANDARD.encode(bytes)) } }));
                            }
                            None => output.push_str(&format!(
                                "\n\n[{} is no longer attached because of the request size or image limit or because it cannot be read; call read() on it again if you need it.]",
                                attachment.path
                            )),
                        }
                    }
                    messages.push(json!({ "role": "tool", "tool_call_id": result.tool_call_id, "content": output }));
                }
                if !media.is_empty() {
                    messages.push(json!({ "role": "user", "content": media }));
                }
            }
        }
    }

    let mut request = json!({
        "model": model,
        "messages": messages,
        "stream": true,
    });
    for (key, value) in extra {
        request[key] = value.clone();
    }
    if !tools.is_empty() {
        let declarations: Vec<Value> = tools
            .iter()
            .map(|tool| json!({ "type": "function", "function": { "name": tool.name, "description": tool.description, "parameters": tool.input_schema } }))
            .collect();
        request["tools"] = Value::Array(declarations);
        request["tool_choice"] = json!("auto");
    }
    request
}