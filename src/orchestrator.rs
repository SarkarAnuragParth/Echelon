use std::collections::VecDeque;
use std::path::{Path,PathBuf};
use std::sync::LazyLock;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::task::{JoinHandle, JoinSet};
use tokio::sync::{mpsc, Semaphore};
use regex::Regex;

use crate::agent_runtime::{AgentRuntime, FailureReason, RunOutcome};
use crate::context;
use crate::tools::files::resolve_within;
use crate::events::{self, Event};
use crate::conversation_utils::{self, DumpMsg};
use crate::model_client::{ModelConfig, SharedModelClient};
use crate::providers::{get_model_setup, ModelSetup};
use crate::plan;
use crate::state_store;
use crate::tools::graph::{Graph, State};
use crate::prompts::{Module, AgentPrompt, agent_system_prompt};
use crate::tool_execution_handler::{ToolExecutionHandler};


static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{\{(.*?)\}\}").unwrap()
});

const PARENT_POLL: Duration = Duration::from_millis(500);

const STATE_FILE: &str = ".echelon/state/state.json";
const HIGH_REASONING_STORY_POINTS: u32 = 5;
const EVENTS_FILE: &str = ".echelon/state/events.log";

static PAUSED: AtomicBool = AtomicBool::new(false);


struct Run {
    state_path: PathBuf,
    queue: VecDeque<String>,
    resumed: Option<Graph>,
    dump_tx: mpsc::Sender<DumpMsg>,
    dump_handle: JoinHandle<()>,
    log: JoinHandle<()>,
}

struct ModuleRun {
    id: String,
    graph: Arc<Mutex<Graph>>,
    handler: Arc<ToolExecutionHandler>,
    snapshots: state_store::SnapshotWriter,
}

pub async fn start(provider: Option<&str>, project_path: PathBuf) {
    let setup = match get_model_setup(provider, &project_path) {
        Ok(setup) => setup,
        Err(e) => {
            eprintln!("{e}");
            return;
        }
    };
    let concurrency = Arc::new(Semaphore::new(setup.concurrency));
    let run = match prepare_run(&project_path) {
        Ok(run) => run,
        Err(e) => {
            eprintln!("{e}");
            return;
        }
    };
    let Run { state_path, mut queue, mut resumed, dump_tx, dump_handle, log } = run;

    let mut finished = false;
    while let Some(module_id) = queue.pop_front() {
        let graph = match resumed.take() {
            Some(graph) => graph,
            None => match plan::find_module(&project_path, &module_id) {
                Ok(module) => create_graph_from_module(module),
                Err(e) => {
                    eprintln!("{e}");
                    break;
                }
            },
        };
        let module = prepare_module(&project_path, &state_path, module_id.clone(), graph);
        if !run_module(module, &project_path, &setup, &concurrency, &dump_tx).await {
            break;
        }
        if module_id == plan::BOOTSTRAP_MODULE {
            queue = match plan::modules_after(&project_path, &module_id) {
                Ok(queue) => queue,
                Err(e) => {
                    eprintln!("{e}");
                    break;
                }
            };
        }
        finished = queue.is_empty();
    }
    if finished {
        println!("All modules completed.");
    }
    drop(dump_tx);
    let _ = dump_handle.await;
    events::emit(Event::RunFinished);
    let _ = log.await;
}

fn prepare_run(project_path: &Path) -> Result<Run, String> {
    let state_path = project_path.join(STATE_FILE);
    let (queue, resumed) = match state_store::load(&state_path)? {
        Some(state) => {
            println!("Resuming {} from the saved state.", state.module);
            (plan::modules_from(project_path, &state.module)?, Some(graph_from_state(state.graph)))
        }
        None => (plan::modules_from(project_path, plan::BOOTSTRAP_MODULE)?, None),
    };
    let (dump_tx, dump_handle) = conversation_utils::spawn(project_path.to_path_buf());
    let log = events::spawn_log(project_path.join(EVENTS_FILE));
    Ok(Run { state_path, queue, resumed, dump_tx, dump_handle, log })
}

fn prepare_module(project_path: &Path, state_path: &Path, id: String, graph: Graph) -> ModuleRun {
    let phase = if id == plan::BOOTSTRAP_MODULE { 1 } else { 2 };
    let graph = Arc::new(Mutex::new(graph));
    let handler = Arc::new(ToolExecutionHandler::new(project_path, Arc::clone(&graph)));
    let snapshots = state_store::spawn(state_path.to_path_buf(), Arc::clone(&graph), phase, id.clone());
    ModuleRun { id, graph, handler, snapshots }
}

async fn run_module(module: ModuleRun, project_path: &Path, setup: &ModelSetup, concurrency: &Arc<Semaphore>, dump_tx: &mpsc::Sender<DumpMsg>) -> bool {
    let ModuleRun { id, graph, handler: tool_execution_handler, snapshots } = module;
    let mut set = JoinSet::new();
    events::emit(Event::ModuleStarted { module: id.clone() });
    loop {
        while !PAUSED.load(Ordering::SeqCst) {
            let curr_node = locked(&graph).ord_nodes.pop();
            let Some(node) = curr_node else { break };
            if matches!(locked(&graph).node_state.get(&node), Some(State::Completed(_))) {
                continue
            }

            let parents = locked(&graph).check_dependencies_state(&node);
            match parents {
                State::Completed(_) | State::Executing => {}
                State::Failed(blocker) => {
                    fail(&graph, &node, format!("blocked by {blocker}"));
                    continue
                }
                _ => {
                    eprintln!("ERROR: {node} was reached before the tasks it depends on were started");
                    continue
                }
            }

            let interrupted = {
                let mut lock = locked(&graph);
                let interrupted = matches!(lock.node_state.get(&node), Some(State::Interrupted));
                lock.set_state(&node, State::Executing);
                interrupted
            };
            let graph_clone = Arc::clone(&graph);
            let handler = Arc::clone(&tool_execution_handler);
            let model_client_clone = Arc::clone(&setup.client);
            let model_config_clone = setup.config.clone();
            let concurrency_clone = Arc::clone(concurrency);
            let dump_tx_clone = dump_tx.clone();
            set.spawn(execute_node_or_wait(node, handler, graph_clone, model_client_clone, model_config_clone, concurrency_clone, project_path.to_path_buf(), dump_tx_clone, interrupted));
        }
        match set.join_next().await {
            Some(Ok(())) => continue,
            Some(Err(e)) => eprintln!("Task failed: {e}"),
            None => break,
        }
    }
    let (completed, failed, unfinished) = tally(&locked(&graph));
    let ending = if PAUSED.load(Ordering::SeqCst) {
        state_store::Ending::Paused
    } else if failed == 0 && unfinished == 0 {
        state_store::Ending::Completed
    } else {
        state_store::Ending::Stopped
    };
    let label = match &ending {
        state_store::Ending::Paused => "paused",
        state_store::Ending::Completed => "completed",
        state_store::Ending::Stopped => "stopped",
    };
    events::emit(Event::ModuleFinished { module: id, ending: label.to_string(), completed, failed, unfinished });
    let passed = matches!(ending, state_store::Ending::Completed);
    snapshots.finish(ending).await;
    passed
}

async fn execute_node_or_wait(node: String, handler: Arc<ToolExecutionHandler>, graph: Arc<Mutex<Graph>>, model_client: SharedModelClient, base_config: ModelConfig, concurrency: Arc<Semaphore>, project_path: PathBuf, dump_tx: mpsc::Sender<DumpMsg>, interrupted: bool){

    loop {
        if PAUSED.load(Ordering::SeqCst) {
            return;
        }
        let parents = locked(&graph).check_dependencies_state(&node);
        match parents {
            State::Completed(_) => break,
            State::Failed(blocker) => {
                fail(&graph, &node, format!("blocked by {blocker}"));
                return;
            }
            _ => tokio::time::sleep(PARENT_POLL).await,
        }
    }

    let Ok(_permit) = concurrency.acquire().await else { return };
    if PAUSED.load(Ordering::SeqCst) {
        return;
    }

    let task = locked(&graph).nodes.get(&node).map(|task| (task.agent.clone(), Arc::clone(&task.task_prompt), task.temperature, task.literal, task.extra_tools.clone(), task.story_points));
    let Some((agent_name, task_prompt, temperature, literal, extra_tools, story_points)) = task else {
        fail(&graph, &node, String::from("the task is missing from the graph"));
        return;
    };
    let Some(agent): Option<&AgentPrompt> = agent_system_prompt(&agent_name) else {
        fail(&graph, &node, format!("unknown agent {agent_name}"));
        return;
    };
    events::emit(Event::NodeStarted { node: node.clone(), agent: agent_name.clone() });
    let content = resolve_task_prompt(task_prompt, literal, &project_path);
    let (summaries, lld) = {
        let lock = locked(&graph);
        (lock.parent_summaries(&node), lock.lld.clone())
    };
    let content = context::task_prompt(content, &summaries, &agent.frontmatter.context, &lld, &project_path);
    let tools: Vec<String> = agent.frontmatter.tools.iter().chain(&extra_tools).cloned().collect();
    let schema = handler.definitions_for(&tools);
    let system_prompt = context::system_prompt(agent, &agent_name, &project_path);
    let model_config = ModelConfig { temperature: Some(temperature), enable_thinking: Some(story_points >= HIGH_REASONING_STORY_POINTS), ..base_config };

    let (content, restored) = if interrupted {
        let path = conversation_utils::dump_path(&project_path, &agent_name, &node);
        conversation_utils::resume(&path, content)
    } else {
        (content, None)
    };
    match &restored {
        Some(turns) => {
            if let Some(turn) = turns.last() {
                conversation_utils::send_turn(&dump_tx, &agent_name, &node, turn, &[]).await;
            }
        }
        None => {
            let _ = dump_tx.send(DumpMsg::Attempt { agent: agent_name.clone(), node_id: node.clone(), attempt: 1 }).await;
        }
    }

    let result = AgentRuntime::run(&system_prompt, schema, content, agent_name, model_config, model_client, handler, node.clone(), 20, project_path, dump_tx, restored).await;
    match result.outcome {
        RunOutcome::Completed => {
            if matches!(locked(&graph).node_state.get(&node), Some(State::Completed(_))) {
                events::emit(Event::NodeCompleted { node });
            }
        }
        RunOutcome::Failed(reason @ (FailureReason::QuotaExhausted(_) | FailureReason::ProviderUnavailable(_))) => {
            let reason = reason.to_string();
            locked(&graph).set_state(&node, State::Interrupted);
            PAUSED.store(true, Ordering::SeqCst);
            events::emit(Event::NodeInterrupted { node, reason: reason.clone() });
            events::emit(Event::RunPaused { reason });
        }
        RunOutcome::Failed(reason) => fail(&graph, &node, reason.to_string()),
    }
}

fn locked(graph: &Mutex<Graph>) -> MutexGuard<'_, Graph> {
    graph.lock().unwrap_or_else(PoisonError::into_inner)
}

fn fail(graph: &Mutex<Graph>, node: &String, reason: String) {
    locked(graph).set_state(node, State::Failed(reason.clone()));
    events::emit(Event::NodeFailed { node: node.clone(), reason });
}

fn tally(graph: &Graph) -> (usize, usize, usize) {
    let completed = graph.node_state.values().filter(|state| matches!(state, State::Completed(_))).count();
    let failed = graph.node_state.values().filter(|state| matches!(state, State::Failed(_))).count();
    (completed, failed, graph.node_state.len() - completed - failed)
}

fn resolve_task_prompt(task_prompt:Arc<str>, literal: bool, project_path: &PathBuf) -> Arc<str>{
    if literal {
        return task_prompt;
    }
    let resolved: Cow<str> = PATTERN.replace_all(&task_prompt, |cap: &regex::Captures| {
        let target = cap[1].trim();
        fetch_placeholder(project_path, target).unwrap_or_else(|_| format!("Unable to fetch {target}"))
    });
    match resolved {
    Cow::Borrowed(_) => task_prompt,      // reuse the Arc, zero copy
    Cow::Owned(s) => Arc::from(s),   // one copy, only when placeholders matched
    }
}

fn fetch_placeholder(project_path: &Path, target: &str) -> Result<String, String> {
    let path = resolve_within(project_path, target)?;
    if !target.ends_with('/') {
        return std::fs::read_to_string(path).map_err(|e| e.to_string());
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(&path)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|file| file.is_file())
        .collect();
    files.sort();
    let directory = target.trim_end_matches('/');
    let sections: Vec<String> = files
        .iter()
        .filter_map(|file| {
            let name = file.file_name()?.to_string_lossy().into_owned();
            let content = std::fs::read_to_string(file).ok()?;
            Some(format!("### {directory}/{name}\n\n{}", content.trim_end()))
        })
        .collect();
    if sections.is_empty() {
        return Err(format!("no files in {target}"));
    }
    Ok(sections.join("\n\n"))
}

fn graph_from_state(mut g: Graph) -> Graph {
    for state in g.node_state.values_mut() {
        if *state == State::Executing {
            *state = State::Interrupted;
        } else if matches!(state, State::Failed(_)) {
            *state = State::Waiting;
        }
    }
    g.topological_sort();
    g
}

fn create_graph_from_module(module: Module) -> Graph{
    // ord_nodes = topologically_sort_nodes(&module.tasks);
    let states = module.tasks.keys().map(|k| (k.clone(), State::Waiting)).collect();
    let mut g = Graph{
        nodes: module.tasks,
        ord_nodes: vec!(),
        node_state: states,
        changed: Default::default(),
        lld: module.lld,
    };
    g.topological_sort();
    g
}