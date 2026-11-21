use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::agent_runtime::{ToolCall, ToolResult, Turn};

// Bounded so a stalled disk slows the senders down instead of piling turns up in memory.
const CHANNEL_CAPACITY: usize = 16;
// Keeps the file path well under Windows' 260 character limit.
const MAX_STEM_LEN: usize = 100;
// Arguments longer than this are cut when tool calls are listed.
const MAX_ARGS_LEN: usize = 80;

pub enum DumpMsg {
    // A new attempt at a node: starts it with a header document.
    Attempt { agent: String, node_id: String, attempt: u32 },
    // One finished turn, already serialized, appended as its own document.
    Turn { agent: String, node_id: String, body: String },
}

#[derive(Serialize)]
struct Header<'a> {
    agent: &'a str,
    node: &'a str,
    attempt: u32,
    // Unix seconds.
    started: u64,
}

// An assistant turn as written to disk: the provider's raw response plus the parsed tool calls, so they
// can be listed without knowing the provider's format. Turn's reader ignores the extra key.
#[derive(Serialize)]
enum Dumped<'a> {
    Assistant { raw: &'a Value, tool_results: &'a [ToolResult], tool_calls: &'a [ToolCall] },
}

// Drop every sender and await the handle to be sure all queued turns are on disk.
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

// Serializes on the sender's side so the turn is never cloned: only its text sits in the queue.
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
            // The leading newline closes a document a kill left half-written.
            (agent, node_id, "\n---\n", body)
        }
        DumpMsg::Turn { agent, node_id, body } => (agent, node_id, "---\n", body),
    };

    let path = dir.join(file_name(&agent, &node_id));
    let write = async {
        let mut file = OpenOptions::new().create(true).append(true).open(&path).await?;
        file.write_all(prefix.as_bytes()).await?;
        file.write_all(body.as_bytes()).await?;
        // YAML's document end marker: a document without it was cut short by a kill.
        file.write_all(b"...\n").await?;
        file.flush().await
    };
    write.await.map_err(|e| format!("ERROR: could not write '{}': {e}", path.display()))
}

// The agent prefix and the .yaml suffix keep the name clear of Windows reserved names.
fn file_name(agent: &str, node_id: &str) -> String {
    let raw = format!("{agent}_{node_id}");
    let mut stem: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    // Replacing or cutting characters could make two ids collide, so the hash of the original tells them apart.
    if stem != raw || stem.len() > MAX_STEM_LEN {
        stem.truncate(MAX_STEM_LEN);
        stem = format!("{stem}-{:016x}", fnv1a(&raw));
    }
    format!("{stem}.yaml")
}

// FNV-1a: unlike std's hashers it never changes between Rust releases, so file names survive a rebuild.
fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

// The turns of a node's latest attempt, oldest first, ready to restore a conversation from. Any file that
// cannot give at least one complete turn is an error, never an empty conversation.
pub fn read_turns(path: &Path) -> Result<Vec<Turn>, String> {
    let turns = latest_attempt_docs(path)?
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

// One line per tool call of the latest attempt: name, shortened arguments, and whether it worked.
pub fn tool_call_list(path: &Path) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    for doc in latest_attempt_docs(path)? {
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

// The complete turn documents after the last header. Reads line by line so earlier attempts are
// never held in memory together.
fn latest_attempt_docs(path: &Path) -> Result<Vec<String>, String> {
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
        // A header starts a new attempt, even a torn one.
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