use serde::Deserialize;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Timer slack for background processes (nanoseconds)
    pub bg_timerslack_ns: u64,
    /// Timer slack for foreground processes (nanoseconds)
    pub fg_timerslack_ns: u64,
    /// Background cgroup path (relative to /sys/fs/cgroup/)
    pub bg_cgroup: String,
    /// Foreground cgroup path (relative to /sys/fs/cgroup/)
    pub fg_cgroup: String,
    /// App IDs to never throttle (e.g. music players)
    pub bypass_app_ids: Vec<String>,
    /// Seconds an app must remain in the background before throttling begins
    pub grace_period_secs: u64,
    /// CPU quota for background cgroup in µs per 100ms period.
    /// None = unlimited (no cpu.max written). Example: 10000 = 10% of one core.
    pub bg_cpu_quota_us: Option<u64>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bg_timerslack_ns: 2_000_000_000, // 2 seconds
            fg_timerslack_ns: 50_000,        // 50µs — Linux default
            bg_cgroup: "background".into(),
            fg_cgroup: "".into(), // root cgroup
            bypass_app_ids: vec![],
            grace_period_secs: 5,
            bg_cpu_quota_us: None,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let cfg = if path.exists() {
            let content = std::fs::read_to_string(path)?;
            toml::from_str(&content)?
        } else {
            log::info!("Config not found at {}, using defaults", path.display());
            Self::default()
        };
        if cfg.bg_cpu_quota_us == Some(0) {
            anyhow::bail!("bg_cpu_quota_us must be > 0 (0 would starve all background processes)");
        }
        // The kernel stores timerslack in a u32 (max ~4.29s). Values above u32::MAX
        // would silently fail or be clamped when written to /proc/{tid}/timerslack_ns.
        const TIMERSLACK_MAX: u64 = u32::MAX as u64;
        if cfg.bg_timerslack_ns > TIMERSLACK_MAX {
            anyhow::bail!(
                "bg_timerslack_ns ({}) exceeds kernel maximum of {} ns (~4.29s)",
                cfg.bg_timerslack_ns,
                TIMERSLACK_MAX
            );
        }
        if cfg.fg_timerslack_ns > TIMERSLACK_MAX {
            anyhow::bail!(
                "fg_timerslack_ns ({}) exceeds kernel maximum of {} ns (~4.29s)",
                cfg.fg_timerslack_ns,
                TIMERSLACK_MAX
            );
        }
        Ok(cfg)
    }

    pub fn grace_period(&self) -> Duration {
        Duration::from_secs(self.grace_period_secs)
    }

    pub fn bg_cgroup_procs_path(&self) -> std::path::PathBuf {
        Path::new("/sys/fs/cgroup")
            .join(&self.bg_cgroup)
            .join("cgroup.procs")
    }

    pub fn fg_cgroup_procs_path(&self) -> std::path::PathBuf {
        if self.fg_cgroup.is_empty() {
            Path::new("/sys/fs/cgroup/cgroup.procs").to_path_buf()
        } else {
            Path::new("/sys/fs/cgroup")
                .join(&self.fg_cgroup)
                .join("cgroup.procs")
        }
    }
}
