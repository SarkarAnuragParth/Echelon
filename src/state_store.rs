use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::tools::graph::Graph;

const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Serialize, Deserialize)]
pub enum Status {
    Running,
    Paused,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Harness {
    pub phase: u8,
    pub status: Status,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Modules {
    pub order: Vec<String>,
    pub completed: Vec<String>,
    pub current: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct StateFile {
    pub schema_version: u32,
    pub harness: Harness,
    pub modules: Modules,
    pub graph: Graph,
}

pub struct SnapshotWriter {
    handle: JoinHandle<()>,
    changed: Arc<Notify>,
    finished: Arc<AtomicBool>,
}

pub fn spawn(path: PathBuf, graph: Arc<Mutex<Graph>>, phase: u8, module: String) -> SnapshotWriter {
    let changed = Arc::clone(&graph.lock().unwrap().changed);
    let finished = Arc::new(AtomicBool::new(false));
    let (changed_task, finished_task) = (Arc::clone(&changed), Arc::clone(&finished));

    let handle = tokio::spawn(async move {
        let harness = Harness { phase, status: Status::Running };
        let mut modules = Modules { order: vec![module.clone()], completed: vec![], current: Some(module) };
        save(&path, &graph, &harness, &modules).await;
        loop {
            changed_task.notified().await;
            let last = finished_task.load(Ordering::SeqCst);
            if last {
                modules.completed.extend(modules.current.take());
            }
            save(&path, &graph, &harness, &modules).await;
            if last {
                break;
            }
        }
    });
    SnapshotWriter { handle, changed, finished }
}

impl SnapshotWriter {
    pub async fn finish(self) {
        self.finished.store(true, Ordering::SeqCst);
        self.changed.notify_one();
        let _ = self.handle.await;
    }
}

async fn save(path: &Path, graph: &Mutex<Graph>, harness: &Harness, modules: &Modules) {
    let state = StateFile {
        schema_version: SCHEMA_VERSION,
        harness: harness.clone(),
        modules: modules.clone(),
        graph: graph.lock().unwrap().clone(),
    };
    let path = path.to_path_buf();
    let save = move || {
        let _ = std::fs::copy(&path, path.with_extension("json.prev"));
        write_atomic(&path, &state)
    };
    match tokio::task::spawn_blocking(save).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("ERROR: could not save state: {e}"),
        Err(e) => eprintln!("ERROR: state saving panicked: {e}"),
    }
}

pub fn write_atomic<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut out = BufWriter::new(File::create(&tmp)?);
    serde_json::to_writer_pretty(&mut out, value)?;
    out.flush()?;
    out.get_ref().sync_all()?;
    std::fs::rename(&tmp, path)
}

pub fn load(path: &Path) -> Result<Option<StateFile>, String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("ERROR: could not open '{}': {e}", path.display())),
    };
    let state: StateFile = serde_json::from_reader(BufReader::new(file)).map_err(|e| {
        format!("ERROR: '{}' is unreadable ({e}); the save before it is '{}'", path.display(), path.with_extension("json.prev").display())
    })?;
    if state.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "ERROR: '{}' has schema {} but this build reads schema {SCHEMA_VERSION}",
            path.display(),
            state.schema_version
        ));
    }
    Ok(Some(state))
}