//! The app's memory limit, how much memory things use, and the times the app
//! stopped by itself.
//!
//! box-app.service caps the app at `DEFAULT_MB` (MemoryMax=): above that the
//! kernel kills it and systemd restarts it, instead of the whole box freezing.
//! The owner can pick another limit on the status page. It's kept in
//! `app-memory-limit` in the agent's data folder and applied with `systemctl
//! set-property --runtime` (the unit file is on the read-only root) when the
//! agent starts and when the owner saves it.
//!
//! Whenever the app stops without being asked to, the unit's ExecStopPost
//! (`/usr/libexec/box/app-stopped`) adds a line to `app-events` there:
//! `<unix time> <systemd's $SERVICE_RESULT> <$EXIT_CODE> <$EXIT_STATUS>`,
//! e.g. `1765230000 oom-kill killed KILL`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

pub const DEFAULT_MB: u32 = 256;
/// What the owner can choose from. The rest of the box holds ~80 MB and needs
/// room for its programs' code on top (QEMU test, "memory use"); 384 MB of
/// ~450 would leave too little and bring back the thrashing.
pub const CHOICES_MB: [u32; 4] = [128, 192, 256, 320];
const UNIT: &str = "box-app.service";
/// Problems older than this aren't shown
pub const RECENT_SECONDS: u64 = 7 * 86400;

#[derive(Clone)]
pub struct AppMemory {
    limit_file: PathBuf,
    events_file: PathBuf,
    /// The cgroup v2 folder of system services
    services: PathBuf,
    meminfo: PathBuf,
    systemctl: String,
}

#[derive(Serialize, Debug, PartialEq, Clone)]
#[serde(rename_all = "kebab-case")]
pub enum Problem {
    /// Went over its memory limit and was killed
    OutOfMemory,
    /// Exited with an error, crashed, or anything else systemd reports
    Stopped,
}

#[derive(Serialize, Debug, PartialEq, Clone)]
pub struct Event {
    /// Unix time
    pub at: u64,
    pub problem: Problem,
    /// e.g. "exit-code 1", "signal SEGV"
    pub detail: String,
}

/// What the status page shows; byte counts are None where unknown
#[derive(Serialize, Debug, Default, PartialEq)]
pub struct View {
    pub limit_mb: u32,
    pub app_bytes: Option<u64>,
    pub tailscale_bytes: Option<u64>,
    pub agent_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    /// The last week's, oldest first
    pub events: Vec<Event>,
    /// Unix time the view was made
    pub now: u64,
}

impl AppMemory {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            limit_file: data_dir.join("app-memory-limit"),
            events_file: data_dir.join("app-events"),
            services: "/sys/fs/cgroup/system.slice".into(),
            meminfo: "/proc/meminfo".into(),
            systemctl: "systemctl".into(),
        }
    }

    /// For tests: nothing of this machine's is read or changed
    #[cfg(test)]
    pub fn inert(data_dir: &Path) -> Self {
        Self {
            services: data_dir.join("cgroups"),
            meminfo: data_dir.join("meminfo"),
            systemctl: "true".into(),
            ..Self::new(data_dir)
        }
    }

    pub fn limit_mb(&self) -> u32 {
        std::fs::read_to_string(&self.limit_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .filter(|mb| CHOICES_MB.contains(mb))
            .unwrap_or(DEFAULT_MB)
    }

    /// Saves the owner's choice and applies it to the app at once
    pub async fn set_limit(&self, mb: u32) -> Result<(), String> {
        if !CHOICES_MB.contains(&mb) {
            return Err(format!("{mb} MB isn't one of the choices."));
        }
        let tmp = self.limit_file.with_extension("new");
        std::fs::write(&tmp, format!("{mb}\n"))
            .and_then(|_| std::fs::rename(&tmp, &self.limit_file))
            .map_err(|e| format!("Couldn't save the limit: {e}"))?;
        self.apply().await
    }

    /// Applies the saved limit (the unit's own MemoryMax= is the default)
    pub async fn apply(&self) -> Result<(), String> {
        let max = format!("MemoryMax={}M", self.limit_mb());
        let run = tokio::process::Command::new(&self.systemctl)
            .args(["set-property", "--runtime", UNIT, &max])
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(Duration::from_secs(30), run).await {
            Ok(Ok(out)) if out.status.success() => Ok(()),
            Ok(Ok(out)) => Err(format!(
                "Couldn't apply the memory limit: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
            Ok(Err(e)) => Err(format!("Couldn't apply the memory limit: {e}")),
            Err(_) => Err("Couldn't apply the memory limit: systemctl didn't answer".into()),
        }
    }

    pub fn view(&self, now: u64) -> View {
        let current = |service: &str| read_number(&self.services.join(service).join("memory.current"));
        let meminfo = std::fs::read_to_string(&self.meminfo).unwrap_or_default();
        View {
            limit_mb: self.limit_mb(),
            app_bytes: current(UNIT),
            tailscale_bytes: current("tailscaled.service"),
            agent_bytes: current("box-agent.service"),
            available_bytes: meminfo_kb(&meminfo, "MemAvailable").map(|kb| kb * 1024),
            total_bytes: meminfo_kb(&meminfo, "MemTotal").map(|kb| kb * 1024),
            events: parse_events(&std::fs::read_to_string(&self.events_file).unwrap_or_default())
                .into_iter()
                .filter(|e| e.at + RECENT_SECONDS > now)
                .collect(),
            now,
        }
    }
}

fn read_number(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// A field of /proc/meminfo, in kB ("MemAvailable:  181234 kB")
fn meminfo_kb(meminfo: &str, field: &str) -> Option<u64> {
    meminfo.lines().find_map(|line| {
        let (name, rest) = line.split_once(':')?;
        (name == field).then(|| rest.split_whitespace().next()?.parse().ok())?
    })
}

fn parse_events(text: &str) -> Vec<Event> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let at = parts.next()?.parse().ok()?;
            let result = parts.next()?;
            let (problem, detail) = match result {
                "oom-kill" => (Problem::OutOfMemory, String::new()),
                _ => {
                    // $EXIT_CODE is exited/killed/dumped; $EXIT_STATUS a number or signal name
                    let detail = match (parts.next(), parts.next()) {
                        (Some("exited"), Some(status)) => format!("exit status {status}"),
                        (Some("killed" | "dumped"), Some(signal)) => format!("signal {signal}"),
                        _ => result.to_owned(),
                    };
                    (Problem::Stopped, detail)
                }
            };
            Some(Event { at, problem, detail })
        })
        .collect()
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_stop_log() {
        let events = parse_events(
            "1000 oom-kill killed KILL\n1100 exit-code exited 1\n1200 signal killed SEGV\n\
             1300 watchdog - -\nnonsense\n",
        );
        assert_eq!(
            events,
            vec![
                Event { at: 1000, problem: Problem::OutOfMemory, detail: "".into() },
                Event { at: 1100, problem: Problem::Stopped, detail: "exit status 1".into() },
                Event { at: 1200, problem: Problem::Stopped, detail: "signal SEGV".into() },
                Event { at: 1300, problem: Problem::Stopped, detail: "watchdog".into() },
            ]
        );
    }

    #[test]
    fn reads_meminfo() {
        let m = "MemTotal:         443868 kB\nMemFree:  1 kB\nMemAvailable:     301234 kB\n";
        assert_eq!(meminfo_kb(m, "MemTotal"), Some(443868));
        assert_eq!(meminfo_kb(m, "MemAvailable"), Some(301234));
        assert_eq!(meminfo_kb(m, "Mem"), None);
    }

    #[tokio::test]
    async fn limit_is_one_of_the_choices() {
        let dir = tempfile::tempdir().unwrap();
        let m = AppMemory::inert(dir.path());
        assert_eq!(m.limit_mb(), DEFAULT_MB);
        m.set_limit(192).await.unwrap();
        assert_eq!(m.limit_mb(), 192);
        assert!(m.set_limit(4096).await.is_err());
        assert_eq!(m.limit_mb(), 192);
        // A hand-edited file with something odd falls back to the default
        std::fs::write(dir.path().join("app-memory-limit"), "9999\n").unwrap();
        assert_eq!(m.limit_mb(), DEFAULT_MB);
    }

    #[test]
    fn view_reads_usage_and_recent_events() {
        let dir = tempfile::tempdir().unwrap();
        let m = AppMemory::inert(dir.path());
        let app = dir.path().join("cgroups/box-app.service");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("memory.current"), "35651584\n").unwrap();
        std::fs::write(dir.path().join("meminfo"), "MemTotal: 400 kB\nMemAvailable: 100 kB\n").unwrap();
        let now = 1_000_000;
        let old = now - RECENT_SECONDS - 1;
        std::fs::write(
            dir.path().join("app-events"),
            format!("{old} oom-kill killed KILL\n{now} oom-kill killed KILL\n"),
        )
        .unwrap();
        let v = m.view(now);
        assert_eq!(v.app_bytes, Some(35651584));
        assert_eq!(v.tailscale_bytes, None);
        assert_eq!((v.available_bytes, v.total_bytes), (Some(102400), Some(409600)));
        assert_eq!(v.events.len(), 1);
    }
}
