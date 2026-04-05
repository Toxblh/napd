mod audio;
mod config;
mod process;
mod throttle;
mod wayland;

use std::collections::{HashMap, HashSet};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use config::Config;
use throttle::ThreadState;
use wayland::WaylandState;

// ── Signal handling ───────────────────────────────────────────────────────────

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_: libc::c_int) {
    // Only atomic store — async-signal-safe.
    SHUTDOWN.store(true, Ordering::Relaxed);
}

// ── Per-app throttle state ────────────────────────────────────────────────────

struct ThrottledApp {
    /// Process IDs (TGIDs) that were moved to the bg cgroup.
    tgids: HashSet<u32>,
    /// Thread IDs → saved state (timerslack, ioprio, nice) before throttling.
    thread_states: HashMap<u32, ThreadState>,
}

// ── Central throttle map ──────────────────────────────────────────────────────

struct AppThrottleMap {
    /// Apps currently throttled.
    throttled: HashMap<String, ThrottledApp>,
    /// Apps waiting for the grace period to expire (app_id → time it went background).
    pending: HashMap<String, Instant>,
}

impl AppThrottleMap {
    fn new() -> Self {
        Self {
            throttled: HashMap::new(),
            pending: HashMap::new(),
        }
    }

    /// Start the grace-period countdown for a background app.
    /// No-op if the app is already throttled or already pending.
    fn mark_pending(&mut self, app_id: &str) {
        if !self.throttled.contains_key(app_id) && !self.pending.contains_key(app_id) {
            self.pending.insert(app_id.to_string(), Instant::now());
        }
    }

    /// Throttle any pending apps whose grace period has expired AND are not playing audio.
    /// Apps still playing audio remain in pending and are re-checked each tick.
    fn flush_pending(&mut self, grace: Duration, config: &Config, audio_apps: &HashSet<String>) {
        let ready: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, t)| t.elapsed() >= grace)
            .filter(|(app_id, _)| !audio::is_playing_audio(app_id, audio_apps))
            .map(|(k, _)| k.clone())
            .collect();
        for app_id in ready {
            self.pending.remove(&app_id);
            self.do_throttle(&app_id, config);
        }
    }

    fn do_throttle(&mut self, app_id: &str, config: &Config) {
        if self.throttled.contains_key(app_id) {
            return;
        }

        let ps = process::resolve_with_children(app_id);
        if ps.is_empty() {
            log::debug!("No PIDs found for app_id '{}', skipping throttle", app_id);
            return;
        }

        log::info!(
            "Throttling '{}' ({} processes, {} threads)",
            app_id,
            ps.tgids.len(),
            ps.all_tids.len()
        );

        for &tgid in &ps.tgids {
            if let Err(e) = throttle::throttle_process(tgid, config) {
                log::warn!("Failed to throttle process {} ({}): {}", tgid, app_id, e);
            }
        }

        let mut thread_states = HashMap::new();
        for &tid in &ps.all_tids {
            match throttle::throttle_thread(tid, config) {
                Ok(state) => {
                    thread_states.insert(tid, state);
                }
                Err(e) => log::warn!("Failed to throttle thread {} ({}): {}", tid, app_id, e),
            }
        }

        self.throttled.insert(
            app_id.to_string(),
            ThrottledApp {
                tgids: ps.tgids,
                thread_states,
            },
        );
    }

    fn unthrottle_app(&mut self, app_id: &str, config: &Config) {
        // Cancel grace period if the app hasn't been throttled yet.
        self.pending.remove(app_id);

        let Some(app) = self.throttled.remove(app_id) else {
            return;
        };

        // Re-resolve to catch processes spawned while throttled.
        let current = process::resolve_with_children(app_id);

        let all_tgids: HashSet<u32> = app.tgids.union(&current.tgids).copied().collect();
        log::info!("Unthrottling '{}' ({} processes)", app_id, all_tgids.len());

        for &tgid in &all_tgids {
            if let Err(e) = throttle::unthrottle_process(tgid, config) {
                log::warn!("Failed to unthrottle process {} ({}): {}", tgid, app_id, e);
            }
        }

        // Restore exact saved state where available;
        // use fg defaults for threads spawned during the throttle window.
        let all_tids: HashSet<u32> = app
            .thread_states
            .keys()
            .copied()
            .chain(current.all_tids.iter().copied())
            .collect();

        let default_state = ThreadState::default_fg(config);
        for &tid in &all_tids {
            let state = app.thread_states.get(&tid).unwrap_or(&default_state);
            if let Err(e) = throttle::unthrottle_thread(tid, state) {
                log::warn!("Failed to unthrottle thread {} ({}): {}", tid, app_id, e);
            }
        }
    }

    /// Iterator over app_ids currently in the throttled state.
    fn throttled_app_ids(&self) -> impl Iterator<Item = &str> {
        self.throttled.keys().map(|s| s.as_str())
    }

    /// Iterator over all app_ids currently pending or throttled.
    fn all_tracked(&self) -> impl Iterator<Item = &str> {
        self.throttled
            .keys()
            .map(|s| s.as_str())
            .chain(self.pending.keys().map(|s| s.as_str()))
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    log::info!("napd starting");

    // Register signal handlers via sigaction (with SA_RESTART) so SIGTERM/SIGINT
    // trigger a clean shutdown that restores all throttled processes before exit.
    // SA_RESTART causes slow syscalls (e.g. poll) to be restarted automatically
    // after signal delivery, making EINTR handling in the poll loop a safety net.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_signal as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT,  &sa, std::ptr::null_mut());
    }

    let config_path = std::env::var("NAP_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/etc/napd/config.toml"));
    let config = Config::load(&config_path)?;
    log::info!("Config: {:?}", config);

    let cgroup_ok = ensure_cgroup(&config)?;
    if !cgroup_ok {
        log::error!(
            "Background cgroup '{}' is not available. CPU cgroup throttling will be disabled. \
             Run as root or pre-create /sys/fs/cgroup/{} to enable it.",
            config.bg_cgroup, config.bg_cgroup
        );
    }

    let wl_state = Arc::new(Mutex::new(WaylandState::default()));
    let mut wl_ctx = wayland::connect(Arc::clone(&wl_state))?;
    log::info!("Connected to Wayland compositor");

    {
        let state = wl_state.lock().unwrap();
        for (id, info) in &state.toplevels {
            log::info!(
                "  Toplevel {}: app_id='{}' title='{}' active={}",
                id,
                info.app_id,
                info.title,
                info.is_activated
            );
        }
    }

    let mut throttle_map = AppThrottleMap::new();
    let (audio_apps_shared, audio_monitor) = audio::spawn_audio_monitor();

    log::info!(
        "Entering main loop (grace period: {}s)",
        config.grace_period_secs
    );

    let mut run_err: Option<anyhow::Error> = None;

    'main: loop {
        // Poll the Wayland fd with a 1s timeout so we can service the grace-period
        // timer and check for shutdown even when the compositor is idle.
        let n = {
            let fd = wl_ctx.as_fd();
            let mut poll_fds = [nix::poll::PollFd::new(fd, nix::poll::PollFlags::POLLIN)];
            match nix::poll::poll(&mut poll_fds, nix::poll::PollTimeout::from(1000u16)) {
                Ok(n) => n,
                Err(nix::errno::Errno::EINTR) => 0, // signal interrupted — fall through to SHUTDOWN check
                Err(e) => {
                    run_err = Some(e.into());
                    break 'main;
                }
            }
        };

        // Check shutdown flag — set by SIGTERM/SIGINT handler.
        if SHUTDOWN.load(Ordering::Relaxed) {
            log::info!("Received shutdown signal");
            break 'main;
        }

        if n > 0 {
            if let Err(e) = wl_ctx.dispatch() {
                run_err = Some(e);
                break 'main;
            }
        }

        // Fetch audio state once per tick — reused by both flush_pending and focus handling.
        let audio_apps = audio_apps_shared.lock().unwrap().clone();

        // Grace-period flush runs every tick, independent of focus events.
        throttle_map.flush_pending(config.grace_period(), &config, &audio_apps);

        // Unthrottle any already-throttled app that started playing audio.
        // Runs every tick so we don't need a focus change to catch this.
        let audio_throttled: Vec<String> = throttle_map
            .throttled_app_ids()
            .filter(|app_id| audio::is_playing_audio(app_id, &audio_apps))
            .map(String::from)
            .collect();
        for app_id in audio_throttled {
            log::info!("Unthrottling '{}' (started playing audio while throttled)", app_id);
            throttle_map.unthrottle_app(&app_id, &config);
        }

        let mut state = wl_state.lock().unwrap();

        // If the compositor shut down the toplevel manager, clean up and exit.
        // systemd will restart the daemon once the compositor is back.
        if state.manager_finished {
            log::warn!("Wayland toplevel manager finished, initiating shutdown");
            break 'main;
        }

        if !state.focus_changed {
            continue 'main;
        }
        state.focus_changed = false;

        let active_app = state.active_app_id().map(String::from);
        let background_apps = state.background_app_ids();
        drop(state);

        if let Some(ref active) = active_app {
            log::info!("Active app: '{}'", active);
        }
        if !background_apps.is_empty() {
            log::debug!("Background apps: {:?}", background_apps);
        }

        // Unthrottle the newly focused app (also cancels its pending timer).
        if let Some(ref active) = active_app {
            throttle_map.unthrottle_app(active, &config);
        }

        for app_id in &background_apps {
            if config.bypass_app_ids.contains(app_id) {
                log::debug!("Bypassing throttle for '{}' (in bypass list)", app_id);
                continue;
            }
            if audio::is_playing_audio(app_id, &audio_apps) {
                log::info!("Bypassing throttle for '{}' (playing audio)", app_id);
                throttle_map.unthrottle_app(app_id, &config);
                continue;
            }
            throttle_map.mark_pending(app_id);
        }

        // Unthrottle / cancel apps no longer in the toplevel list (closed windows).
        let known: HashSet<&str> = background_apps
            .iter()
            .map(|s| s.as_str())
            .chain(active_app.as_deref())
            .collect();
        let stale: Vec<String> = throttle_map
            .all_tracked()
            .filter(|k| !known.contains(*k))
            .map(String::from)
            .collect();
        for app_id in stale {
            log::info!("App '{}' no longer tracked, unthrottling", app_id);
            throttle_map.unthrottle_app(&app_id, &config);
        }
    }

    // ── Shutdown: restore all throttled/pending applications ─────────────────
    let all_apps: Vec<String> = throttle_map.all_tracked().map(String::from).collect();
    if !all_apps.is_empty() {
        log::info!(
            "Shutdown: restoring {} tracked application(s)",
            all_apps.len()
        );
        for app_id in &all_apps {
            throttle_map.unthrottle_app(app_id, &config);
        }
    }
    audio_monitor.shutdown();
    log::info!("napd stopped");

    match run_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Ensure the background cgroup directory exists.
/// Returns `Ok(true)` if the cgroup is available, `Ok(false)` if it could not be created.
fn ensure_cgroup(config: &Config) -> anyhow::Result<bool> {
    let cgroup_dir = std::path::Path::new("/sys/fs/cgroup").join(&config.bg_cgroup);
    if !cgroup_dir.exists() {
        log::info!("Creating cgroup directory: {}", cgroup_dir.display());
        match std::fs::create_dir_all(&cgroup_dir) {
            Ok(()) => log::info!("Created cgroup: {}", cgroup_dir.display()),
            Err(e) => {
                log::warn!(
                    "Cannot create cgroup {} (run as root or pre-create it): {}",
                    cgroup_dir.display(),
                    e
                );
                return Ok(false);
            }
        }
    }
    if let Some(quota) = config.bg_cpu_quota_us {
        let cpu_max_path = cgroup_dir.join("cpu.max");
        let value = format!("{} 100000", quota);
        match std::fs::write(&cpu_max_path, &value) {
            Ok(()) => log::info!("Set cpu.max={} for cgroup {}", value, cgroup_dir.display()),
            Err(e) => log::warn!("Failed to set cpu.max for cgroup {}: {}", cgroup_dir.display(), e),
        }
    }
    Ok(true)
}
