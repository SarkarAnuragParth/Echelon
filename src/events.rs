use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::task::JoinHandle;

const CAPACITY: usize = 64;

#[derive(Clone, Serialize)]
#[serde(tag = "event")]
pub enum Event {
    ModuleStarted { module: String },
    NodeStarted { node: String, agent: String },
    NodeCompleted { node: String },
    NodeFailed { node: String, reason: String },
    NodeInterrupted { node: String, reason: String },
    Thinking { node: String, agent: String },
    ModelCalled { node: String, ms: u64 },
    ToolStarted { node: String, agent: String, line: String },
    ToolFinished { node: String, agent: String, line: String, ok: bool, ms: u64 },
    RateLimited { wait_ms: u64 },
    ProviderUnavailable { reason: String, wait_ms: u64, elapsed_s: u64 },
    ExchangeOpened { from: String, to: String },
    SkillRequested { agent: String, node: String },
    RunPaused { reason: String },
    ModuleFinished { module: String, ending: String, completed: usize, failed: usize, unfinished: usize },
    RunFinished,
}

#[derive(Clone, Serialize)]
struct Stamped {
    ts: u64,
    #[serde(flatten)]
    event: Event,
}

static EVENTS: LazyLock<broadcast::Sender<Stamped>> = LazyLock::new(|| broadcast::channel(CAPACITY).0);

pub fn emit(event: Event) {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let _ = EVENTS.send(Stamped { ts, event });
}

pub fn spawn_log(path: PathBuf) -> JoinHandle<()> {
    let mut rx = EVENTS.subscribe();
    tokio::spawn(async move {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir).await;
        }
        let mut file = match OpenOptions::new().create(true).append(true).open(&path).await {
            Ok(file) => file,
            Err(e) => {
                eprintln!("ERROR: could not open '{}': {e}", path.display());
                return;
            }
        };
        loop {
            match rx.recv().await {
                Ok(stamped) => {
                    if let Ok(mut line) = serde_json::to_string(&stamped) {
                        line.push('\n');
                        if let Err(e) = file.write_all(line.as_bytes()).await {
                            eprintln!("ERROR: could not write '{}': {e}", path.display());
                        }
                        let _ = file.flush().await;
                    }
                    if matches!(stamped.event, Event::RunFinished) {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    })
}