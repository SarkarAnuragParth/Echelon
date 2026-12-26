use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::tool_execution_handler::{ToolCall, ToolResult};
use crate::agent_runtime::Turn;

const CHANNEL_CAPACITY: usize = 16;
const MAX_STEM_LEN: usize = 100;
const MAX_ARGS_LEN: usize = 80;
const INTERRUPTED: &str = "Work on this task was started but interrupted.";

pub enum DumpMsg {
    Attempt { agent: String, node_id: String, attempt: u32 },
    Turn { agent: String, node_id: String, body: String },
}

#[derive(Serialize)]
struct Header<'a> {
    agent: &'a str,
    node: &'a str,
    attempt: u32,
    started: u64,
}

#[derive(Serialize)]
enum Dumped<'a> {
    Assistant { raw: &'a Value, tool_results: &'a [ToolResult], tool_calls: &'a [ToolCall] },
}

pub fn spawn(project_root: PathBuf) -> (mpsc::Sender<DumpMsg>, JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<DumpMsg>(CHANNEL_CAPACITY);
    let dir = project_root.join(".echelon/dumps");
    let handle = tokio::spawn(async move {
        if let Err(e) = fs::create_dir_all(&dir).await {
            eprintln!("ERROR: could not create '{}': {e}", dir.display());
        }
        while let Some(msg) = rx.recv().await {
            if let Err(e) = write_msg(&dir, msg).await {
                eprintln!("{e}");
            }
        }
    });
    (tx, handle)
}

pub async fn send_turn(tx: &mpsc::Sender<DumpMsg>, agent: &str, node_id: &str, turn: &Turn, calls: &[ToolCall]) {
    let body = match turn {
        Turn::Assistant { raw, tool_results } if !calls.is_empty() => {
            serde_yaml::to_string(&Dumped::Assistant { raw, tool_results, tool_calls: calls })
        }
        _ => serde_yaml::to_string(turn),
    };
    match body {
        Ok(body) => {
            let _ = tx.send(DumpMsg::Turn { agent: agent.to_string(), node_id: node_id.to_string(), body }).await;
        }
        Err(e) => eprintln!("ERROR: could not serialize turn: {e}"),
    }
}

async fn write_msg(dir: &Path, msg: DumpMsg) -> Result<(), String> {
    let (agent, node_id, prefix, body) = match msg {
        DumpMsg::Attempt { agent, node_id, attempt } => {
            let started = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let header = Header { agent: &agent, node: &node_id, attempt, started };
            let body = serde_yaml::to_string(&header).map_err(|e| format!("ERROR: could not serialize header: {e}"))?;
            (agent, node_id, "\n---\n", body)
        }
        DumpMsg::Turn { agent, node_id, body } => (agent, node_id, "---\n", body),
    };

    let path = dir.join(file_name(&agent, &node_id));
    let write = async {
        let mut file = OpenOptions::new().create(true).append(true).open(&path).await?;
        file.write_all(prefix.as_bytes()).await?;
        file.write_all(body.as_bytes()).await?;
        file.write_all(b"...\n").await?;
        file.flush().await
    };
    write.await.map_err(|e| format!("ERROR: could not write '{}': {e}", path.display()))
}

fn file_name(agent: &str, node_id: &str) -> String {
    let raw = format!("{agent}_{node_id}");
    let mut stem: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    if stem != raw || stem.len() > MAX_STEM_LEN {
        stem.truncate(MAX_STEM_LEN);
        stem = format!("{stem}-{:016x}", fnv1a(&raw));
    }
    format!("{stem}.yaml")
}

fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

pub fn read_turns(path: &Path) -> Result<Vec<Turn>, String> {
    parse_turns(path, latest_attempt(path)?)
}

fn parse_turns(path: &Path, docs: Vec<String>) -> Result<Vec<Turn>, String> {
    let turns = docs
        .into_iter()
        .map(|doc| serde_yaml::from_str::<Turn>(&doc).map_err(|e| format!("ERROR: unreadable turn in '{}': {e}", path.display())))
        .collect::<Result<Vec<Turn>, String>>()?;
    if turns.is_empty() {
        return Err(format!("ERROR: no complete turns in '{}'", path.display()));
    }
    Ok(turns)
}

#[derive(Deserialize)]
struct CallsView {
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
    #[serde(default)]
    tool_results: Vec<ToolResult>,
}

pub fn tool_call_list(path: &Path) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    for doc in latest_attempt(path)? {
        let Some(body) = doc.strip_prefix("!Assistant\n") else { continue };
        let view: CallsView = serde_yaml::from_str(body)
            .map_err(|e| format!("ERROR: unreadable turn in '{}': {e}", path.display()))?;
        for (i, call) in view.tool_calls.iter().enumerate() {
            let outcome = match view.tool_results.get(i) {
                Some(result) if result.is_error => "error",
                Some(_) => "ok",
                None => "no result",
            };
            let args = call.arguments.to_string();
            let short: String = args.chars().take(MAX_ARGS_LEN).collect();
            let ellipsis = if short.len() < args.len() { "…" } else { "" };
            lines.push(format!("{}({short}{ellipsis}) -> {outcome}", call.name));
        }
    }
    Ok(lines)
}

fn latest_attempt(path: &Path) -> Result<Vec<String>, String> {
    let file = File::open(path).map_err(|e| format!("ERROR: could not open '{}': {e}", path.display()))?;
    let (mut docs, mut doc) = (Vec::new(), String::new());
    let (mut complete, mut seen) = (false, false);

    for line in BufReader::new(file).split(b'\n') {
        let line = line.map_err(|e| format!("ERROR: could not read '{}': {e}", path.display()))?;
        match String::from_utf8_lossy(&line).as_ref() {
            "..." => complete = true,
            "---" => end_doc(&mut doc, &mut complete, &mut seen, &mut docs),
            text => {
                doc.push_str(text);
                doc.push('\n');
            }
        }
    }
    end_doc(&mut doc, &mut complete, &mut seen, &mut docs);

    if !seen {
        return Err(format!("ERROR: '{}' holds no readable documents", path.display()));
    }
    Ok(docs)
}

fn end_doc(doc: &mut String, complete: &mut bool, seen: &mut bool, docs: &mut Vec<String>) {
    if doc.starts_with("agent:") {
        docs.clear();
        *seen = true;
    } else if doc.starts_with('!') {
        *seen = true;
        if *complete {
            docs.push(std::mem::take(doc));
        }
    }
    doc.clear();
    *complete = false;
}

pub fn dump_path(project_root: &Path, agent: &str, node_id: &str) -> PathBuf {
    project_root.join(".echelon/dumps").join(file_name(agent, node_id))
}

pub fn resume(path: &Path, prompt: Arc<str>) -> (Arc<str>, Option<Vec<Turn>>) {
    if !path.exists() {
        return (prompt, None);
    }
    let read = read_turns(path);
    if let Ok(mut turns) = read {
        if turns.len() > 1 {
            let note = format!("{INTERRUPTED} Its last tool call may or may not have completed, so check the files on disk before repeating anything.");
            turns.push(Turn::User { content: Arc::from(note) });
            return (prompt, Some(turns));
        }
    } else if let Err(e) = read {
        eprintln!("{e}");
    }
    let mut text = format!("{prompt}\n\n{INTERRUPTED}");
    if let Ok(calls) = tool_call_list(path) {
        if !calls.is_empty() {
            text.push_str(" These are the tool calls it made, in order:\n");
            text.push_str(&calls.join("\n"));
        }
    }
    text.push_str("\nCheck the files on disk before redoing anything.");
    (Arc::from(text), None)
}