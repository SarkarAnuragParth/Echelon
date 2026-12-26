use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;

use crate::prompts::{agent_system_prompt, load_module, Module, Task};
use crate::tools::files::resolve_within;

pub const BOOTSTRAP_MODULE: &str = "bootstrap-module";
pub const INGESTION_MODULE: &str = "ingestion-module";
const TASKS_DIR: &str = ".echelon/tasks";
const INTERFACES_FILE: &str = ".echelon/interfaces.md";
const MIN_STORY_POINTS: u32 = 1;
const MAX_STORY_POINTS: u32 = 8;

struct Loaded {
    file: String,
    module: Module,
}

fn load_modules(project_root: &Path) -> Result<Vec<Loaded>, Vec<String>> {
    let entries = std::fs::read_dir(project_root.join(TASKS_DIR)).map_err(|e| vec![format!("could not read '{TASKS_DIR}': {e}")])?;
    let mut files: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "yaml"))
        .collect();
    files.sort();

    let (mut loaded, mut problems) = (Vec::new(), Vec::new());
    for path in files {
        let file = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        match load_module(path) {
            Ok(module) => loaded.push(Loaded { file, module }),
            Err(e) => problems.push(format!("'{file}' could not be loaded: {e}")),
        }
    }
    if problems.is_empty() {
        Ok(loaded)
    } else {
        Err(problems)
    }
}

fn order_of(modules: &[Loaded]) -> Result<Vec<String>, String> {
    let has = |id: &str| modules.iter().any(|loaded| loaded.module.id == id);
    let mut needs_of: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for loaded in modules {
        let module = &loaded.module;
        let mut needs: BTreeSet<&str> = module.depends_on_modules.iter().map(String::as_str).collect();
        if module.id != BOOTSTRAP_MODULE && has(BOOTSTRAP_MODULE) {
            needs.insert(BOOTSTRAP_MODULE);
        }
        if module.id != BOOTSTRAP_MODULE && module.id != INGESTION_MODULE && has(INGESTION_MODULE) {
            needs.insert(INGESTION_MODULE);
        }
        if needs_of.insert(module.id.as_str(), needs).is_some() {
            return Err(format!("module id '{}' is used by more than one module file", module.id));
        }
    }
    for (id, needs) in &needs_of {
        if let Some(unknown) = needs.iter().find(|need| !needs_of.contains_key(**need)) {
            return Err(format!("module '{id}' depends on '{unknown}', which is not a module"));
        }
    }

    let mut order: Vec<String> = Vec::with_capacity(needs_of.len());
    let mut placed: BTreeSet<&str> = BTreeSet::new();
    while placed.len() < needs_of.len() {
        let next = needs_of
            .iter()
            .find(|(id, needs)| !placed.contains(**id) && needs.iter().all(|need| placed.contains(need)))
            .map(|(id, _)| *id);
        let Some(id) = next else {
            let stuck: Vec<&str> = needs_of.keys().filter(|id| !placed.contains(**id)).copied().collect();
            return Err(format!("modules depend on each other in a cycle: {}", stuck.join(", ")));
        };
        placed.insert(id);
        order.push(id.to_string());
    }
    Ok(order)
}

pub fn modules_from(project_root: &Path, from: &str) -> Result<VecDeque<String>, String> {
    let modules = load_modules(project_root).map_err(|problems| format!("ERROR: {}", problems.join("; ")))?;
    let order = order_of(&modules).map_err(|e| format!("ERROR: {e}"))?;
    let Some(position) = order.iter().position(|id| id == from) else {
        return Err(format!("ERROR: module '{from}' was not found in '{TASKS_DIR}'"));
    };
    Ok(order.into_iter().skip(position).collect())
}

pub fn modules_after(project_root: &Path, after: &str) -> Result<VecDeque<String>, String> {
    let mut rest = modules_from(project_root, after)?;
    rest.pop_front();
    Ok(rest)
}

pub fn find_module(project_root: &Path, id: &str) -> Result<Module, String> {
    let modules = load_modules(project_root).map_err(|problems| format!("ERROR: {}", problems.join("; ")))?;
    modules
        .into_iter()
        .map(|loaded| loaded.module)
        .find(|module| module.id == id)
        .ok_or_else(|| format!("ERROR: module '{id}' was not found in '{TASKS_DIR}'"))
}

pub fn validate(project_root: &Path) -> Vec<String> {
    let modules = match load_modules(project_root) {
        Ok(modules) => modules,
        Err(problems) => return problems,
    };
    let mut problems = Vec::new();
    if let Err(e) = order_of(&modules) {
        problems.push(e);
    }

    let planned: Vec<&Loaded> = modules
        .iter()
        .filter(|loaded| loaded.module.id != BOOTSTRAP_MODULE && loaded.module.id != INGESTION_MODULE)
        .collect();
    if planned.is_empty() {
        problems.push(format!("the plan has no modules besides {BOOTSTRAP_MODULE} and {INGESTION_MODULE}"));
    }

    let mut owners: HashMap<&str, &str> = HashMap::new();
    for loaded in &modules {
        let mut ids: Vec<&String> = loaded.module.tasks.keys().collect();
        ids.sort();
        for id in ids {
            if let Some(first) = owners.insert(id.as_str(), loaded.module.id.as_str()) {
                problems.push(format!(
                    "task id '{id}' is used in module '{first}' and in module '{}'; task ids must be unique across all modules",
                    loaded.module.id
                ));
            }
        }
    }

    for loaded in planned {
        let module = &loaded.module;
        let at = format!("module '{}' ({})", module.id, loaded.file);
        if module.tasks.is_empty() {
            problems.push(format!("{at} has no tasks"));
        }
        if !module.lld.is_empty() && !is_non_empty_file(project_root, &module.lld) {
            problems.push(format!("{at}: the lld file '{}' does not exist or is empty", module.lld));
        }

        let mut tasks: Vec<(&String, &Task)> = module.tasks.iter().collect();
        tasks.sort_by_key(|(id, _)| *id);
        for (id, task) in tasks {
            if agent_system_prompt(&task.agent).is_none() {
                problems.push(format!("{at}: task '{id}' uses unknown agent '{}'", task.agent));
            }
            if !(MIN_STORY_POINTS..=MAX_STORY_POINTS).contains(&task.story_points) {
                problems.push(format!(
                    "{at}: task '{id}' has story_points {}, expected {MIN_STORY_POINTS} to {MAX_STORY_POINTS}",
                    task.story_points
                ));
            }
            for dependency in &task.depends_on {
                if !owners.contains_key(dependency.as_str()) {
                    problems.push(format!("{at}: task '{id}' depends on unknown task '{dependency}'"));
                }
            }
        }

        let stuck = cyclic_tasks(&module.tasks);
        if !stuck.is_empty() {
            problems.push(format!("{at}: these tasks form or wait on a dependency cycle: {}", stuck.join(", ")));
        }
    }

    if !is_non_empty_file(project_root, INTERFACES_FILE) {
        problems.push(format!("'{INTERFACES_FILE}' does not exist or is empty"));
    }
    problems
}

fn is_non_empty_file(project_root: &Path, path: &str) -> bool {
    resolve_within(project_root, path)
        .ok()
        .and_then(|full| std::fs::metadata(full).ok())
        .is_some_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

fn cyclic_tasks(tasks: &HashMap<String, Task>) -> Vec<String> {
    let mut waiting: HashMap<&str, usize> = tasks
        .iter()
        .map(|(id, task)| (id.as_str(), task.depends_on.iter().filter(|dependency| tasks.contains_key(*dependency)).count()))
        .collect();
    let mut ready: Vec<&str> = waiting.iter().filter(|(_, count)| **count == 0).map(|(id, _)| *id).collect();

    while let Some(done) = ready.pop() {
        waiting.remove(done);
        for (id, task) in tasks {
            let edges = task.depends_on.iter().filter(|dependency| dependency.as_str() == done).count();
            if edges == 0 {
                continue;
            }
            if let Some(count) = waiting.get_mut(id.as_str()) {
                *count = count.saturating_sub(edges);
                if *count == 0 {
                    ready.push(id.as_str());
                }
            }
        }
    }

    let mut stuck: Vec<String> = waiting.keys().map(|id| id.to_string()).collect();
    stuck.sort();
    stuck
}
