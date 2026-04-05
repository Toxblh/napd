use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;

/// Two disjoint views of an application's process tree.
pub struct ProcessSet {
    /// Thread Group IDs (main process PIDs) — use for cgroup.procs.
    pub tgids: HashSet<u32>,
    /// All thread IDs (TGIDs + per-process TIDs) — use for timerslack, ioprio, nice.
    pub all_tids: HashSet<u32>,
}

impl ProcessSet {
    pub fn is_empty(&self) -> bool {
        self.tgids.is_empty()
    }
}

impl Default for ProcessSet {
    fn default() -> Self {
        Self {
            tgids: HashSet::new(),
            all_tids: HashSet::new(),
        }
    }
}

/// Per-process metadata captured in a single /proc scan pass.
struct ProcEntry {
    ppid: Option<u32>,
    /// /proc/pid/comm — truncated to 15 chars by kernel, lowercased.
    comm: String,
    /// argv[0] basename from /proc/pid/cmdline — not truncated, lowercased.
    exe_basename: Option<String>,
}

/// Single-pass scan of /proc capturing ppid + names simultaneously.
/// Avoids the TOCTOU race of two separate directory traversals.
fn scan_proc() -> HashMap<u32, ProcEntry> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return map;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        let proc_path = entry.path();
        let comm = fs::read_to_string(proc_path.join("comm"))
            .map(|s| s.trim().to_lowercase())
            .unwrap_or_default();
        let exe_basename = read_exe_basename(&proc_path);
        let ppid = read_ppid(pid);
        map.insert(pid, ProcEntry { ppid, comm, exe_basename });
    }
    map
}

fn read_exe_basename(proc_path: &Path) -> Option<String> {
    let data = fs::read(proc_path.join("cmdline")).ok()?;
    let exe = data.split(|&b| b == 0).next()?;
    let exe_str = String::from_utf8_lossy(exe);
    let basename = exe_str.rsplit('/').next()?.to_string();
    if basename.is_empty() { None } else { Some(basename.to_lowercase()) }
}

/// Resolve a Wayland `app_id` to its process tree in a single /proc pass.
pub fn resolve_with_children(app_id: &str) -> ProcessSet {
    let candidates = app_id_to_candidates(app_id);
    log::debug!("Resolving app_id '{}' → candidates: {:?}", app_id, candidates);

    // Single scan: avoids TOCTOU between name lookup and ppid lookup.
    let proc_map = scan_proc();

    let root_pids: HashSet<u32> = proc_map
        .iter()
        .filter(|(_, entry)| matches_candidates(entry, &candidates))
        .map(|(&pid, _)| pid)
        .collect();

    if root_pids.is_empty() {
        log::debug!("No PIDs found for app_id '{}'", app_id);
        return ProcessSet::default();
    }

    // Build children map from the same snapshot — no second /proc scan.
    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, entry) in &proc_map {
        if let Some(ppid) = entry.ppid {
            children_map.entry(ppid).or_default().push(pid);
        }
    }

    let mut tgids = root_pids.clone();
    let mut all_tids = root_pids.clone();

    for &root in &root_pids {
        collect_threads(root, &mut all_tids);
        collect_descendants(root, &children_map, &mut tgids, &mut all_tids);
    }

    ProcessSet { tgids, all_tids }
}

/// Iteratively collect all descendants of `root` via BFS.
/// Avoids stack overflow on deep process trees (containers, Flatpak, etc.).
fn collect_descendants(
    root: u32,
    children_map: &HashMap<u32, Vec<u32>>,
    tgids: &mut HashSet<u32>,
    all_tids: &mut HashSet<u32>,
) {
    let mut queue = VecDeque::new();
    queue.push_back(root);
    while let Some(pid) = queue.pop_front() {
        let Some(children) = children_map.get(&pid) else {
            continue;
        };
        for &child in children {
            if tgids.insert(child) {
                all_tids.insert(child);
                collect_threads(child, all_tids);
                queue.push_back(child);
            }
        }
    }
}

/// Add all thread TIDs for a process from /proc/{pid}/task/.
fn collect_threads(pid: u32, out: &mut HashSet<u32>) {
    let tasks_dir = format!("/proc/{}/task", pid);
    if let Ok(entries) = fs::read_dir(&tasks_dir) {
        for entry in entries.flatten() {
            if let Ok(tid) = entry.file_name().to_string_lossy().parse::<u32>() {
                out.insert(tid);
            }
        }
    }
}

/// Read the parent PID (ppid) from /proc/{pid}/stat.
fn read_ppid(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    // Format: "pid (comm) state ppid ..."
    // Use rfind(')') to handle comms that contain spaces or parentheses.
    let after_comm = stat.get(stat.rfind(')')? + 2..)?;
    let mut fields = after_comm.split_whitespace();
    fields.next(); // state
    fields.next()?.parse().ok()
}

/// Build lowercase candidate binary names from an app_id.
fn app_id_to_candidates(app_id: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    let lower = app_id.to_lowercase();
    candidates.push(lower.clone());

    if app_id.contains('.') {
        // Last component only: "dev.zed.Zed" → "zed", "org.mozilla.firefox" → "firefox".
        // The second-to-last component ("kde", "mozilla", "gnome") is intentionally excluded
        // because it is too broad and would match unrelated system processes (kded5, etc.).
        if let Some(last) = app_id.split('.').last() {
            let s = last.to_lowercase();
            if !candidates.contains(&s) {
                candidates.push(s);
            }
        }
    }

    candidates
}

/// Check if a /proc entry matches any of the candidate names.
fn matches_candidates(entry: &ProcEntry, candidates: &[String]) -> bool {
    for candidate in candidates {
        // Exact match on comm.
        if entry.comm == *candidate {
            return true;
        }
        // comm is truncated by the kernel to 15 chars. If it is exactly 15 chars,
        // it may be a prefix of the real name — allow prefix matching only in that case.
        if entry.comm.len() == 15 && candidate.starts_with(entry.comm.as_str()) {
            return true;
        }
        // exe basename from cmdline is not truncated.
        if let Some(ref exe) = entry.exe_basename {
            // Exact match, or exe equals candidate + a known binary wrapper suffix.
            // Using starts_with would cause false positives (e.g. candidate "pro" matching "proton").
            const KNOWN_SUFFIXES: &[&str] = &["-bin", "-wrapped", "-stable", "-beta", "-nightly"];
            if exe == candidate
                || KNOWN_SUFFIXES
                    .iter()
                    .any(|suffix| *exe == format!("{candidate}{suffix}"))
            {
                return true;
            }
        }
    }
    false
}
