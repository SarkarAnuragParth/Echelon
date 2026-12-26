use serde::de::DeserializeOwned;
use serde_json::Value;
use serde::{Deserialize, Serialize};
use crate::tool_execution_handler::{Attachment, ToolCallContext};

pub mod external;
pub mod files;
pub mod git;
pub mod graph;
pub mod process;
pub mod skills;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

// A group of tools that act on the same thing and share one collaborator. A
// tool's definition lives beside its implementation so the two cannot drift.
#[async_trait::async_trait]
pub trait ToolGroup: Send + Sync {
    fn definitions(&self) -> Vec<ToolDefinition>;

    fn show(&self, name: &str, args: &Value) -> String {
        let detail = SHOW_KEYS.iter().find_map(|key| args.get(key).and_then(Value::as_str));
        match detail {
            Some(text) => format!("{name} {}", shorten(text.lines().next().unwrap_or(""))),
            None => name.to_string(),
        }
    }

    // Files the model should see alongside a successful call's text.
    fn attachments(&self, _name: &str, _args: &Value) -> Vec<Attachment> {
        Vec::new()
    }

    // Ok is a successful call, Err a failed one. Both are model-facing text.
    async fn call(&self, name: &str, args: &Value, ctx: &ToolCallContext) -> Result<String, String>;
}

const SHOW_KEYS: [&str; 9] = ["file_path", "command", "query", "target_agent", "need", "name", "term", "message", "question"];
const SHOW_MAX: usize = 80;

fn shorten(text: &str) -> String {
    let short: String = text.chars().take(SHOW_MAX).collect();
    if short.len() < text.len() {
        format!("{short}…")
    } else {
        short
    }
}

fn definition(name: &str, description: &str, input_schema: Value) -> ToolDefinition {
    ToolDefinition {
        name: name.to_string(),
        description: description.to_string(),
        input_schema,
    }
}

fn parse_args<T: DeserializeOwned>(tool: &str, args: &Value) -> Result<T, String> {
    T::deserialize(args).map_err(|e| format!("ERROR: malformed arguments for {tool}: {e}"))
}

fn require_non_empty(field: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("ERROR: {field} cannot be empty"));
    }
    Ok(())
}