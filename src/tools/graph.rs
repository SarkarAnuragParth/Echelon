use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use serde_json::{json, Value};

use super::{definition, parse_args, require_non_empty, ToolGroup};
use crate::tools::ToolDefinition;
use crate::tool_execution_handler::ToolCallContext;
use crate::context::validate_skills;
use crate::plan;
use crate::events::{self, Event};
use crate::prompts::{agent_system_prompt, agent_tools};
use crate::prompts::Task;

const EXCHANGE_NODE_TEMPLATE: &str = include_str!("../../prompts/prompt_templates/exchange_node.md");

const EXCHANGE_PREFIX: &str = "exchange-";
const SKILL_CREATOR_NODE: &str = "skill_creator";
const PLAN_NODE: &str = "architect_implementation_plan";
const REQUEST_SKILL_TOOL: &str = "request_skill";
const CONVERSATIONS_DIR: &str = ".echelon/conversations";
const SKILL_CREATOR_HEADER: &str = "These agents reviewed the implementation plan and requested skills. Merge requests that overlap, then create one skill per distinct need. List every requesting agent in the agents field of the skill.\n\n";

#[derive(PartialEq, Clone, Serialize, Deserialize)]
pub enum State {
    Waiting,
    Executing,
    Interrupted,
    Failed(String),
    Completed(String),
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Graph {
    pub nodes: HashMap<String, Task>,
    #[serde(skip)]
    pub ord_nodes: Vec<String>,
    pub node_state: HashMap<String, State>,
    #[serde(skip)]
    pub changed: Arc<Notify>,
    #[serde(default)]
    pub lld: String,
}

#[derive(Deserialize)]
struct CompleteTaskArgs {
    summary: String,
}

#[derive(Deserialize)]
struct ExchangeArgs {
    target_agent: String,
    message: String,
    context: String,
}

#[derive(Deserialize)]
struct RequestSkillArgs {
    need: String,
}

// Every tool that changes the orchestrator's graph state.
pub struct GraphTools {
    graph: Arc<std::sync::Mutex<Graph>>,
}


impl Graph{

    pub fn topological_sort(&mut self) {
        let mut dependents: HashMap<&String, usize> = self.nodes.keys().map(|k| (k, 0)).collect();

        for (id, task) in &self.nodes {
            for parent in &task.depends_on {
                match dependents.get_mut(parent) {
                    Some(count) => *count += 1,
                    None => eprintln!("WARN: '{id}' depends on '{parent}', which is not in this module; ignoring it"),
                }
            }
        }


        let total_nodes = dependents.len();
        let mut result: Vec<String> = Vec::with_capacity(total_nodes);


        for (&node, &count) in &dependents {
            if count == 0 {
                result.push(node.clone());
            }
        }


        let mut cursor = 0;
        while cursor < result.len() {
            
            let Some(task) = self.nodes.get(&result[cursor]) else {
                cursor += 1;
                continue;
            };
            let parents = &task.depends_on;
            cursor += 1;

            if parents.len() > 0 {
                for parent in parents {
                    if let Some(count) = dependents.get_mut(parent) {
                        *count -= 1;
                        if *count == 0 {
                            result.push(parent.clone());
                        }
                    }
                }
            }
        }

        if result.len() != total_nodes {
            eprintln!("Cycle detected in self.nodes");
        }

        //result.reverse();
        
        self.ord_nodes = result;
    }


    pub fn check_dependencies_state(&self, node: &String) -> State{
        let Some(task) = self.nodes.get(node) else { return State::Failed(format!("unknown task {node}")) };
        let (mut waiting, mut has_executing) = (false, false);

        for parent in &task.depends_on {
            match self.node_state.get(parent) {
                None => {}
                Some(State::Failed(_)) => return State::Failed(parent.clone()),
                Some(State::Waiting | State::Interrupted) => waiting = true,
                Some(State::Executing) => has_executing = true,
                Some(State::Completed(_)) => {}
            }
        }

        if waiting {
            State::Waiting
        } else if has_executing {
            State::Executing
        } else {
            State::Completed(String::from(""))
        }
    }

    pub fn parent_summaries(&self, node: &String) -> String {
        let Some(task) = self.nodes.get(node) else { return String::new() };
        let mut text = String::new();
        for parent in &task.depends_on {
            match self.node_state.get(parent) {
                Some(State::Completed(summary)) if !summary.is_empty() => text.push_str(&format!("### {parent}\n{summary}\n\n")),
                Some(_) => {}
                None => eprintln!("WARN: '{node}' depends on '{parent}', which is not in this module; no summary attached"),
            }
        }
        if text.is_empty() {
            text
        } else {
            format!("## Completed tasks you depend on\n\n{text}")
        }
    }

    pub fn set_state(&mut self, node: &String, state: State) {
        if let Some(slot) = self.node_state.get_mut(node) {
            *slot = state;
            self.changed.notify_one();
        }
    }

    fn complete_task(&mut self, node: &String, summary: String, project_root: &Path) {
        if let Some((filename, round)) = exchange_parts(node) {
            let block = format!("## Round {round}: summary of the reply\n\n{summary}\n\n");
            if let Err(e) = append_to_conversation(project_root, &filename, &block) {
                eprintln!("ERROR: could not append to '{filename}': {e}");
            }
        }
        self.set_state(node, State::Completed(summary));
    }

    fn create_exchange_node(&mut self, ctx: &ToolCallContext, target_agent: String, message: String, context:String) -> Result<(), String> {
        let caller_agent = ctx.agent_role.clone();
        let caller_id = ctx.node_id.clone();
        if caller_id.starts_with(EXCHANGE_PREFIX) {
            return Err(String::from("ERROR: a reply to an exchange cannot open another exchange; answer with what you know"));
        }
        if !self.nodes.contains_key(&caller_id) {
            return Err(format!("ERROR: task {caller_id} is not in the graph"));
        }

        let stem = conversation_stem(&caller_id, &caller_agent, &target_agent);
        let mut round = 1;
        while self.nodes.contains_key(&exchange_id(&stem, round)) {
            round += 1;
        }
        let node_id = exchange_id(&stem, round);
        let filename = format!("{stem}.md");
        let block = format!("## Round {round}: {caller_agent} ({caller_id}) to {target_agent}\n\n{message}\n\nContext:\n\n{context}\n\n");
        let err_str: String = match append_to_conversation(&ctx.project_root, &filename, &block) {
            Ok(_) => String::from("The file has already been created and holds the caller's message, no need to create it yourself"),
            Err(_) => format!("The file {filename} was not created, please create it yourself")
        };

        if let Some(caller) = self.nodes.get_mut(&caller_id) {
            caller.task_prompt = Arc::from(format!("{}\n\nYou have already attempted this task. You found a discrepancy while attempting it. You communicated this discrepancy to the {target_agent} with the message - {message}. The agent reviewed your concern and replied to you in the file .echelon/conversations/{filename}. Attempt reading the file before starting the task.", caller.task_prompt));
            caller.depends_on.push(node_id.clone());
        }
        self.set_state(&caller_id, State::Waiting);
        self.ord_nodes.push(caller_id.clone());

        self.node_state.insert(node_id.clone(), State::Waiting);
        let task_prompt: Arc<str> = EXCHANGE_NODE_TEMPLATE
                                                .replace("{{caller_agent}}", &caller_agent)
                                                .replace("{{message}}", &message)
                                                .replace("{{context}}", &context)
                                                .replace("{{filename}}", &filename)
                                                .replace("{{creation_status}}", &err_str).into();

        let task: Task = Task{agent:target_agent.clone(), story_points: 1, depends_on: vec!(), task_prompt: task_prompt, temperature:0.05, literal: true, extra_tools: vec!()};
        self.nodes.insert(node_id.clone(), task);
        self.ord_nodes.push(node_id);
        events::emit(Event::ExchangeOpened { from: caller_id, to: target_agent });
        self.changed.notify_one();
        Ok(())
    }

    fn request_skill(&mut self, agent: String, caller_id: String, need:String) -> Result<(), String> {
        let entry = format!("## Request from the {agent} agent (task {caller_id})\n\n{need}\n\n");
        if let Some(creator) = self.nodes.get_mut(SKILL_CREATOR_NODE) {
            if !creator.depends_on.contains(&caller_id) {
                return Err(String::from("ERROR: skill requests are closed, only the ingestion tasks the skill creator waits for can make them"));
            }
            creator.task_prompt = Arc::from(format!("{}{entry}", creator.task_prompt));
        } else {
            let mut ingestion: Vec<String> = self.nodes.iter()
                .filter(|(_, task)| task.extra_tools.iter().any(|tool| tool == REQUEST_SKILL_TOOL))
                .map(|(id, _)| id.clone())
                .collect();
            ingestion.sort();
            let task_prompt: Arc<str> = format!("{SKILL_CREATOR_HEADER}{entry}").into();
            let task: Task = Task {agent:String::from("skill_creator"), story_points: 1, depends_on: ingestion,
            task_prompt: task_prompt, temperature: 0.1, literal: true, extra_tools: vec!()};
            self.node_state.insert(SKILL_CREATOR_NODE.to_string(), State::Waiting);
            self.nodes.insert(SKILL_CREATOR_NODE.to_string(), task);
            self.ord_nodes.push(SKILL_CREATOR_NODE.to_string());
        }
        events::emit(Event::SkillRequested { agent, node: caller_id });
        self.changed.notify_one();
        Ok(())
    }

}

fn conversation_stem(caller_id: &str, caller_agent: &str, target_agent: &str) -> String {
    format!("{caller_id}_{caller_agent}_{target_agent}")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect()
}

fn exchange_id(stem: &str, round: usize) -> String {
    format!("{EXCHANGE_PREFIX}{stem}-{round}")
}

fn exchange_parts(node_id: &str) -> Option<(String, &str)> {
    let (stem, round) = node_id.strip_prefix(EXCHANGE_PREFIX)?.rsplit_once('-')?;
    Some((format!("{stem}.md"), round))
}

fn append_to_conversation(project_root: &Path, filename: &str, block: &str) -> std::io::Result<()> {
    let dir = project_root.join(CONVERSATIONS_DIR);
    std::fs::create_dir_all(&dir)?;
    let mut file = OpenOptions::new().create(true).append(true).open(dir.join(filename))?;
    file.write_all(block.as_bytes())
}

fn check_completion(ctx: &ToolCallContext) -> Result<(), String> {
    match ctx.node_id.as_str() {
        SKILL_CREATOR_NODE => {
            let problems = validate_skills(&ctx.project_root);
            if problems.is_empty() {
                Ok(())
            } else {
                Err(format!("ERROR: the skills are not valid yet. Fix these, then call complete_task again:\n- {}", problems.join("\n- ")))
            }
        }
        PLAN_NODE => {
            let problems = plan::validate(&ctx.project_root);
            if problems.is_empty() {
                Ok(())
            } else {
                Err(format!("ERROR: the implementation plan is not valid yet. Fix these, then call complete_task again:\n- {}", problems.join("\n- ")))
            }
        }
        _ => Ok(()),
    }
}

impl GraphTools {
    pub fn new(graph: Arc<std::sync::Mutex<Graph>>) -> Self {
        Self { graph }
    }

    fn graph(&self) -> MutexGuard<'_, Graph> {
        self.graph.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn complete_task(&self, args: &Value, ctx: &ToolCallContext) -> Result<String, String> {
        let args: CompleteTaskArgs = parse_args("complete_task", args)?;
        require_non_empty("summary", &args.summary)?;
        check_completion(ctx)?;

        self.graph().complete_task(&ctx.node_id, args.summary, &ctx.project_root);
        Ok("TASK COMPLETE".to_string())
    }

    async fn create_exchange_node(&self, args: &Value, ctx: &ToolCallContext) -> Result<String, String> {
        let args: ExchangeArgs = parse_args("create_exchange_node", args)?;
        require_non_empty("target_agent", &args.target_agent)?;
        require_non_empty("message", &args.message)?;
        require_non_empty("context", &args.context)?;
        if agent_system_prompt(&args.target_agent).is_none() {
            let mut roles: Vec<&str> = agent_tools().map(|(role, _)| role).collect();
            roles.sort();
            return Err(format!("ERROR: '{}' is not an agent you can open an exchange with. Valid values: {}", args.target_agent, roles.join(", ")));
        }

        // Opening an exchange also completes the current task. --> Cancelling this because calling complete_task overwrites state -> Wcich should be Waiting.
    //   /  let summary = format!("Opened an exchange with {}: {}", args.target_agent, args.message);
        self.graph().create_exchange_node(ctx, args.target_agent, args.message, args.context)?;
        //self.graph.lock().unwrap().complete_task(&ctx.node_id, summary);

        Ok("EXCHANGE OPENED".to_string())
    }

    async fn request_skill(&self, args: &Value, ctx: &ToolCallContext) -> Result<String, String> {
        let args: RequestSkillArgs = parse_args("request_skill", args)?;
        require_non_empty("need", &args.need)?;

        self.graph().request_skill(ctx.agent_role.clone(), ctx.node_id.clone(), args.need)?;
        Ok("SKILL REQUESTED".to_string())
    }
}

#[async_trait::async_trait]
impl ToolGroup for GraphTools {
    fn definitions(&self) -> Vec<ToolDefinition> {
        vec![
            definition(
                "complete_task",
                concat!(
                    "Signal to the orchestrator that your current task is fully complete. ",
                    "Call this as the final action of every task — after all writes are done and committed. ",
                    "Do not make further changes to project files after calling complete_task(). ",
                    "The summary is injected as carryover context for downstream agents — write it as if briefing the next agent on what you did, what decisions you made, and anything they should know before starting their work.",
                    "The reader sees only this summary, never your conversation, so it must stand on its own: name the files you created or changed, give each decision with its reason, and never refer to earlier messages. If your task is a reply to another agent, the summary is your answer to them."
                ),
                json!({
                    "type": "object",
                    "properties": {
                        "summary": {
                            "type": "string",
                            "description": "A self-contained briefing, 2-3 sentences describing: what was produced, any significant decisions made and why, and anything the next agent should be aware of. Example: 'Created functional-requirements.md covering 12 feature areas and 4 explicit exclusions. Assumed multi-tenancy is in scope based on enterprise client mention — flagged in assumptions section for user review. Terminology.md seeded with 8 domain terms.'"
                        }
                    },
                    "required": ["summary"]
                }),
            ),
            definition(
                "create_exchange_node",
                concat!(
                    "Open a bounded request/response exchange with another agent. ",
                    "Use this when your task depends on information or a decision that belongs to another agent, when you detect a collision with another agent's work, or when you need a review or clarification. ",
                    "The orchestrator will trigger the target agent with your message on its next cycle. ",
                    "Your current task ends when the exchange is opened. ",
                    "Always include the specific context (document excerpt, code section, prior decision) that the target agent needs — they have no other way to know what you are referring to.",
                ),
                json!({
                    "type": "object",
                    "properties": {
                        "target_agent": {
                            "type": "string",
                            "description": "The agent to open an exchange with. Valid values: pm, ux_designer, ui_designer, interaction_designer, architect, mid_level_engineer, security_expert, backend_engineer, frontend_engineer, qa_engineer, automation_engineer, deployment_engineer."
                        },
                        "message": {
                            "type": "string",
                            "description": "Your question, request, or finding — specific and actionable. Do not ask vague questions."
                        },
                        "context": {
                            "type": "string",
                            "description": "The specific artifact section, code block, or prior decision this exchange is about. Example: paste the relevant lines from the architecture doc, the function in question, or the requirement that is unclear. Never leave this empty."
                        }
                    },
                    "required": ["target_agent", "message", "context"]
                }),
            ),
            definition(
                "request_skill",
                concat!(
                    "Request a skill to be created and made available for your tasks. ",
                    "Call this during your ingestion task when you identify a knowledge gap — a specific technique, pattern, or library your tasks require that your system prompt and LLD do not fully cover. ",
                    "The skill creator agent produces the skill and it is injected into all your subsequent tasks for this project. ",
                    "Multiple tasks can benefit from the same skill — request it once. ",
                    "Do not request skills for anything your system prompt, LLD, or general professional knowledge already covers.",
                ),
                json!({
                    "type": "object",
                    "properties": {
                        "need": {
                            "type": "string",
                            "description": "A precise description of what you need to know and why. Include: the specific technique or pattern required, which of your tasks need it, and what exactly is missing from your current context. Be specific — vague needs produce vague skills. Example: 'I need to verify Stripe webhook signatures in tasks payment_webhook_handler and payment_refund_webhook. I know to call stripe.webhooks.constructEvent() but need the correct header extraction, error handling pattern, and how to structure this in an Express middleware.'"
                        }
                    },
                    "required": ["need"]
                }),
            ),
        ]
    }

    async fn call(&self, name: &str, args: &Value, ctx: &ToolCallContext) -> Result<String, String> {
        match name {
            "complete_task" => self.complete_task(args, ctx).await,
            "create_exchange_node" => self.create_exchange_node(args, ctx).await,
            "request_skill" => self.request_skill(args, ctx).await,
            other => Err(format!("ERROR: unknown tool '{other}'")),
        }
    }
}