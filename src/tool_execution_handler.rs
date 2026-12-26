use std::collections::HashMap;
use std::path::{Path};
use std::sync::Arc;
use std::sync::Mutex;
use serde::{Serialize, Deserialize};
use serde_json::Value;
use crate::prompts::agent_tools;
use crate::tools::external::{ExternalTools};
use crate::tools::files::FileTools;
use crate::tools::graph::{Graph, GraphTools};
use crate::tools::process::{ProcessTools};
use crate::tools::skills::SkillTools;
use crate::tools::{ToolGroup,ToolDefinition};


#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub path: String,
    pub mime: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub output: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone)]
 pub struct ToolCallContext {
    pub agent_role: String,
    pub node_id: String,
    pub project_root: std::path::PathBuf
}


pub struct ToolExecutionHandler {
    groups: Vec<Box<dyn ToolGroup>>,
    // Tool name to the index of the group that owns it.
    routes: HashMap<String, usize>,
}

impl ToolExecutionHandler {
    pub fn new(
        project_root: &Path,
        graph: Arc<Mutex<Graph>>
    ) -> Self {
        let groups: Vec<Box<dyn ToolGroup>> = vec![
            Box::new(FileTools::load(project_root.to_path_buf())),
            Box::new(SkillTools::new(project_root.join(".echelon/skills"))),
            Box::new(GraphTools::new(graph)),
            Box::new(ProcessTools::new(project_root.to_path_buf())),
            Box::new(ExternalTools::new()),
        ];

        let mut routes = HashMap::new();
        for (index, group) in groups.iter().enumerate() {
            for definition in group.definitions() {
                let name = definition.name;
                assert!(routes.insert(name.clone(), index).is_none(), "duplicate tool name: {name}");
            }
        }

        for (role, tools) in agent_tools() {
            assert!(!tools.is_empty(), "agent {role} lists no tools");
            for tool in tools {
                assert!(routes.contains_key(tool), "agent {role} lists unknown tool: {tool}");
            }
        }

        Self { groups, routes }
    }

    // Every tool this handler can run. The orchestrator picks each role's
    // subset from this by name.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.groups.iter().flat_map(|group| group.definitions()).collect()
    }

    pub fn show(&self, call: &ToolCall) -> String {
        match self.routes.get(&call.name) {
            Some(&index) => self.groups[index].show(&call.name, &call.arguments),
            None => call.name.clone(),
        }
    }

    pub fn definitions_for(&self, names: &[String]) -> Vec<ToolDefinition> {
        self.definitions().into_iter().filter(|definition| names.contains(&definition.name)).collect()
    }

    pub async fn execute(&self, call: &ToolCall, ctx: &ToolCallContext, allowed: &[ToolDefinition]) -> ToolResult {
        let result = match self.routes.get(&call.name) {
            Some(&index) if allowed.iter().any(|tool| tool.name == call.name) => {
                self.groups[index].call(&call.name, &call.arguments, ctx).await
            }
            _ => Err(format!("ERROR: unknown tool '{}'", call.name)),
        };

        let attachments = match (&result, self.routes.get(&call.name)) {
            (Ok(_), Some(&index)) => self.groups[index].attachments(&call.name, &call.arguments),
            _ => Vec::new(),
        };
        let (output, is_error) = match result {
            Ok(output) => (output, false),
            Err(output) => (output, true),
        };

        ToolResult {
            tool_call_id: call.id.clone(),
            output,
            is_error,
            attachments,
        }
    }
}