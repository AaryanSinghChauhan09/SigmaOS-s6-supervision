//! s6-supervision — s6/s6-rc service-directory model plus backend
//! dispatch (s6-svscan, s6-svstat, s6-rc, s6-svc).
//!
//! Faithful to s6 supervision conventions:
//! - service dir = a directory containing an executable `run` script
//!   (longrun) or `run` + `finish` (supervised oneshot)
//! - s6-rc metadata: `type` file (`longrun`|`oneshot`|`bundle`),
//!   `dependencies.d/<name>` entries, optional `notification-fd`,
//!   `timeout-kill`, `timeout-finish`, `data/` dir
//! - `s6-svstat <dir>` state: `up`, `down`, or `finish` variants
//!
//! The library models the on-disk contract; execution stays with the
//! real s6 binaries via `run_backend`.
#![forbid(unsafe_code)]
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// Locate a backend binary on PATH or in sbin dirs.
pub fn find_backend(name: &str) -> Option<String> {
    let mut cands = vec![name.to_string()];
    for d in [
        "/usr/sbin",
        "/sbin",
        "/usr/bin",
        "/usr/local/sbin",
        "/usr/local/bin",
    ] {
        cands.push(format!("{d}/{name}"));
    }
    cands.into_iter().find(|c| PathBuf::from(c).exists())
}

/// Run backend with args.
pub fn run_backend(name: &str, args: &[OsString]) -> std::io::Result<Option<ExitStatus>> {
    match find_backend(name) {
        Some(b) => Ok(Some(Command::new(b).args(args).status()?)),
        None => Ok(None),
    }
}

// ---------- service model ----------

/// s6-rc service type (`type` file contents).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceType {
    /// Long-running service supervised until it exits.
    Longrun,
    /// Runs to completion; finish script may follow.
    Oneshot,
    /// Meta-service grouping dependencies only (no run script).
    Bundle,
    /// Not declared — inferred.
    Unknown,
}

impl ServiceType {
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "longrun" => Self::Longrun,
            "oneshot" => Self::Oneshot,
            "bundle" => Self::Bundle,
            _ => Self::Unknown,
        }
    }
}

/// s6-svstat-style runtime state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    /// Currently running (pid alive).
    Up,
    /// Not running, ready to start.
    Down,
    /// Finished successfully (oneshot done).
    FinishOk,
    /// Finished with failure.
    FinishFail,
    /// Paused.
    Pause,
    /// Unknown/cannot determine.
    Unknown,
}

/// A discovered s6 service directory.
#[derive(Debug, Clone)]
pub struct Service {
    /// Directory name (service name).
    pub name: String,
    pub dir: PathBuf,
    /// Service type from `type` file (or inferred).
    pub service_type: ServiceType,
    /// Executable `run` script present.
    pub has_run: bool,
    /// `finish` script present.
    pub has_finish: bool,
    /// `dependencies.d/` entries (service names it requires).
    pub dependencies: Vec<String>,
    /// `data/` directory present.
    pub has_data: bool,
    /// `notification-fd` file present.
    pub has_notification_fd: bool,
    /// `timeout-kill` value if present.
    pub timeout_kill: Option<String>,
    /// `timeout-finish` value if present.
    pub timeout_finish: Option<String>,
}

impl Service {
    /// Whether this service can be started directly (has run script
    /// or is a bundle whose deps provide behavior).
    pub fn is_startable(&self) -> bool {
        self.has_run || self.service_type == ServiceType::Bundle
    }
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// Scan a service directory (`/run/service`, `/var/service`, …).
pub fn scan_service_dir(root: &Path) -> Vec<Service> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        let has_run = is_executable(&p.join("run"));
        let has_finish = p.join("finish").exists();
        // s6-rc type file
        let service_type = std::fs::read_to_string(p.join("type"))
            .map(|s| ServiceType::parse(&s))
            .unwrap_or_else(|_| {
                if has_run {
                    ServiceType::Longrun
                } else {
                    ServiceType::Unknown
                }
            });
        // dependencies.d/<name> entries — dirs or symlinks
        let mut deps = Vec::new();
        let depdir = p.join("dependencies.d");
        if let Ok(dents) = std::fs::read_dir(&depdir) {
            for d in dents.flatten() {
                deps.push(d.file_name().to_string_lossy().to_string());
            }
        }
        deps.sort();
        let has_data = p.join("data").is_dir();
        let has_notification_fd = p.join("notification-fd").exists();
        let timeout_kill = std::fs::read_to_string(p.join("timeout-kill"))
            .ok()
            .map(|s| s.trim().to_string());
        let timeout_finish = std::fs::read_to_string(p.join("timeout-finish"))
            .ok()
            .map(|s| s.trim().to_string());
        out.push(Service {
            name,
            dir: p,
            service_type,
            has_run,
            has_finish,
            dependencies: deps,
            has_data,
            has_notification_fd,
            timeout_kill,
            timeout_finish,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Merge multiple scan roots (e.g. /etc/s6-overlay/s6-rc.d + /run/service).
pub fn merge_scans(roots: &[&Path]) -> Vec<Service> {
    let mut map: BTreeMap<String, Service> = BTreeMap::new();
    for r in roots {
        for s in scan_service_dir(r) {
            // later roots override earlier (run > etc convention)
            map.insert(s.name.clone(), s);
        }
    }
    map.into_values().collect()
}

// ---------- dependency graph ----------

/// Build dependency graph: service → its required services.
/// Missing deps are reported but don't break ordering.
pub fn dependency_graph(services: &[Service]) -> BTreeMap<String, Vec<String>> {
    services
        .iter()
        .map(|s| (s.name.clone(), s.dependencies.clone()))
        .collect()
}

/// Topological start order — dependencies before dependents.
/// Services with unmet/missing deps still appear (sorted last among
/// ready set) so callers can report them.
pub fn start_order(services: &[Service]) -> Vec<String> {
    let names: BTreeSet<String> = services.iter().map(|s| s.name.clone()).collect();
    let graph = dependency_graph(services);
    // Kahn's: indegree = number of deps that exist in the set
    let mut indeg: BTreeMap<String, usize> = BTreeMap::new();
    let mut rdeps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for n in &names {
        indeg.insert(n.clone(), 0);
    }
    for (svc, deps) in &graph {
        for d in deps {
            if names.contains(d) {
                *indeg.get_mut(svc).unwrap() += 1;
                rdeps.entry(d.clone()).or_default().push(svc.clone());
            }
        }
    }
    let mut ready: Vec<String> = indeg
        .iter()
        .filter(|(_, &n)| n == 0)
        .map(|(m, _)| m.clone())
        .collect();
    ready.sort();
    let mut out = Vec::new();
    let mut emitted: BTreeSet<String> = BTreeSet::new();
    while !ready.is_empty() {
        let m = ready.remove(0);
        if !emitted.insert(m.clone()) {
            continue;
        }
        out.push(m.clone());
        if let Some(users) = rdeps.get(&m) {
            for u in users {
                if let Some(n) = indeg.get_mut(u) {
                    *n = n.saturating_sub(1);
                    if *n == 0 && !emitted.contains(u) && !ready.contains(u) {
                        ready.push(u.clone());
                    }
                }
            }
        }
        ready.sort();
    }
    // leftovers: cycles or missing-dep-blocked — append sorted
    let mut rest: Vec<String> = names
        .iter()
        .filter(|n| !emitted.contains(*n))
        .cloned()
        .collect();
    rest.sort();
    out.extend(rest);
    out
}

/// Services that (transitively) depend on `name` — safe-to-stop check.
pub fn dependents_of(services: &[Service], name: &str) -> Vec<String> {
    let graph = dependency_graph(services);
    let mut out = BTreeSet::new();
    let mut stack = vec![name.to_string()];
    while let Some(cur) = stack.pop() {
        for (svc, deps) in &graph {
            if deps.contains(&cur) && out.insert(svc.clone()) {
                stack.push(svc.clone());
            }
        }
    }
    out.into_iter().collect()
}

/// Missing dependencies across all services.
pub fn missing_deps(services: &[Service]) -> Vec<(String, String)> {
    let names: BTreeSet<String> = services.iter().map(|s| s.name.clone()).collect();
    let mut out = Vec::new();
    for s in services {
        for d in &s.dependencies {
            if !names.contains(d) {
                out.push((s.name.clone(), d.clone()));
            }
        }
    }
    out
}

/// Parse `s6-svstat <dir>` output.
/// Real format: `up (pid 1234) 12 seconds`, `down 3 seconds`,
/// `finish: 0s (pid 1234) 5 seconds` variants.
#[derive(Debug, Clone, PartialEq)]
pub struct Svstat {
    pub state: ServiceState,
    pub pid: Option<u32>,
    pub seconds: Option<u64>,
}

pub fn parse_svstat(output: &str) -> Svstat {
    let t = output.trim();
    let pid = extract_pid(t);
    let secs = extract_seconds(t);
    let state = if t.starts_with("up") {
        ServiceState::Up
    } else if t.starts_with("finish") {
        if t.contains("exit 0") || t.contains(": 0") {
            ServiceState::FinishOk
        } else {
            ServiceState::FinishFail
        }
    } else if t.starts_with("pause") {
        ServiceState::Pause
    } else if t.starts_with("down") {
        ServiceState::Down
    } else {
        ServiceState::Unknown
    };
    Svstat {
        state,
        pid,
        seconds: secs,
    }
}

fn extract_pid(s: &str) -> Option<u32> {
    let i = s.find("pid ")?;
    s[i + 4..]
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|n| n.parse().ok())
}

fn extract_seconds(s: &str) -> Option<u64> {
    // "N seconds" or "N second"
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i].is_ascii_digit() {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if s[j..].starts_with(" second") {
                return s[i..j].parse().ok();
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn mk(root: &Path, name: &str, files: &[(&str, &str)]) {
        let d = root.join(name);
        fs::create_dir_all(&d).unwrap();
        for (f, content) in files {
            let p = d.join(f);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(p, content).unwrap();
        }
        // chmod +x run scripts
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let run = d.join("run");
            if run.exists() {
                let mut perm = fs::metadata(&run).unwrap().permissions();
                perm.set_mode(0o755);
                fs::set_permissions(&run, perm).unwrap();
            }
        }
    }

    #[test]
    fn scans_service_dirs() {
        let dir = std::env::temp_dir().join(format!("s6-{}", std::process::id()));
        mk(
            &dir,
            "nginx",
            &[("run", "#!/bin/sh\nexec nginx\n"), ("type", "longrun")],
        );
        mk(
            &dir,
            "db-init",
            &[
                ("run", "#!/bin/sh\ninitdb\n"),
                ("type", "oneshot"),
                ("finish", "#!/bin/sh\n"),
            ],
        );
        fs::create_dir_all(dir.join("web/dependencies.d")).unwrap();
        fs::write(dir.join("web/run"), "#!/bin/sh\nx\n").unwrap();
        fs::write(dir.join("web/type"), "longrun").unwrap();
        fs::create_dir_all(dir.join("web/dependencies.d/nginx")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [dir.join("web/run"), dir.join("db-init/finish")] {
                if p.exists() {
                    let mut perm = fs::metadata(&p).unwrap().permissions();
                    perm.set_mode(0o755);
                    fs::set_permissions(&p, perm).unwrap();
                }
            }
        }
        let svcs = scan_service_dir(&dir);
        assert_eq!(svcs.len(), 3);
        let web = svcs.iter().find(|s| s.name == "web").unwrap();
        assert_eq!(web.dependencies, vec!["nginx".to_string()]);
        let db = svcs.iter().find(|s| s.name == "db-init").unwrap();
        assert_eq!(db.service_type, ServiceType::Oneshot);
        assert!(db.has_finish);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_order_respects_deps() {
        let dir = std::env::temp_dir().join(format!("s6o-{}", std::process::id()));
        mk(&dir, "a", &[("run", "x"), ("type", "longrun")]);
        mk(&dir, "b", &[("run", "x"), ("type", "longrun")]);
        mk(&dir, "c", &[("run", "x"), ("type", "longrun")]);
        fs::create_dir_all(dir.join("c/dependencies.d/a")).unwrap();
        fs::create_dir_all(dir.join("c/dependencies.d/b")).unwrap();
        fs::create_dir_all(dir.join("a/dependencies.d/b")).unwrap();
        let svcs = scan_service_dir(&dir);
        let order = start_order(&svcs);
        let pos = |n: &str| order.iter().position(|x| x == n).unwrap();
        assert!(pos("b") < pos("a"));
        assert!(pos("a") < pos("c"));
        assert!(pos("b") < pos("c"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dependents_and_missing() {
        let dir = std::env::temp_dir().join(format!("s6d-{}", std::process::id()));
        mk(&dir, "base", &[("run", "x")]);
        mk(&dir, "top", &[("run", "x")]);
        fs::create_dir_all(dir.join("top/dependencies.d/base")).unwrap();
        fs::create_dir_all(dir.join("top/dependencies.d/ghost")).unwrap();
        let svcs = scan_service_dir(&dir);
        assert_eq!(dependents_of(&svcs, "base"), vec!["top".to_string()]);
        let missing = missing_deps(&svcs);
        assert_eq!(missing, vec![("top".to_string(), "ghost".to_string())]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_svstat() {
        let s = parse_svstat("up (pid 1234) 12 seconds");
        assert_eq!(s.state, ServiceState::Up);
        assert_eq!(s.pid, Some(1234));
        assert_eq!(s.seconds, Some(12));
        let d = parse_svstat("down 3 seconds, normally up, ready");
        assert_eq!(d.state, ServiceState::Down);
        let f = parse_svstat("finish: 0s (pid 55) 2 seconds");
        assert_eq!(f.state, ServiceState::FinishOk);
    }
}
