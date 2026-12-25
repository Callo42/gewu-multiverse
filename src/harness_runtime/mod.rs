//! Per-role resident harness server/RPC pool (`HarnessRuntime`).
//!
//! Each active native role owns at most ONE dedicated, Landlock-confined resident
//! harness process (`dsh --profile sdk`, `pi --mode rpc`, `codex app-server`, or
//! `opencode serve`). Runtimes are NEVER shared across roles, keys, workspaces, or
//! permission tiers.
//!
//! Every wakeup opens a strictly **fresh ephemeral session** (`sessionId = run_id`,
//! `new_session`, `thread/start { ephemeral: true }`, or `--archived` run + delete)
//! and discards it at round completion so zero cross-round chat history leaks.
//! Idle runtimes self-park after `runtime_idle_secs` (default 300s) to reclaim RAM,
//! and any transport failure, timeout, or mid-turn abort immediately recycles the
//! underlying harness process.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::credentials::{self, Secret};
use crate::engine::settings::RolePermissions;
use crate::harness::{Program, Protocol};
use crate::mcp_forgejo::ActiveRunPointer;
use crate::role_mcp::{self, ExternalMcpServer};
use crate::run::RunForgejo;

/// File name of the role runtime socket inside `<state-root>/<agent>/runtime/`.
pub const RUNTIME_SOCKET_FILE: &str = "runtime.sock";
/// File name of the role runtime pid marker inside `<state-root>/<agent>/runtime/`.
pub const RUNTIME_PID_FILE: &str = "runtime.pid";
/// File name of the boot-id + start-time metadata alongside `runtime.pid`.
pub const RUNTIME_META_FILE: &str = "runtime.meta";
/// File name of the non-secret runtime launch spec.
pub const RUNTIME_SPEC_FILE: &str = "runtime-spec.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RuntimeMeta {
    pid: u32,
    boot_id: String,
    start_time: u64,
}

/// Specification written by the engine (mode 0600 under state_root, inaccessible
/// to Landlock-confined agents) before spawning `--role-runtime`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleRuntimeSpec {
    pub agent: String,
    pub fingerprint: String,
    /// Per-boot 256-bit random capability required on every `runtime.sock` request.
    pub auth_cookie: String,
    /// Authoritative `<state-root>/<agent>` directory under which `run_dir` must live.
    pub runs_root: PathBuf,
    pub workspace: PathBuf,
    pub skills_dir: PathBuf,
    pub credentials: PathBuf,
    pub socket: PathBuf,
    pub pid_file: PathBuf,
    pub harness: String,
    pub version: String,
    pub program: PathBuf,
    pub install_root: PathBuf,
    pub protocol: String,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub vision: bool,
    #[serde(default)]
    pub codex_sandbox: String,
    #[serde(default)]
    pub workspace_read_only: bool,
    #[serde(default)]
    pub tool_profile: String,
    pub timeout_secs: u64,
    pub idle_secs: u64,
    #[serde(default)]
    pub permissions: RolePermissions,
    #[serde(default)]
    pub role_env: BTreeMap<String, String>,
    #[serde(default)]
    pub role_mcp_config: Option<PathBuf>,
    #[serde(default)]
    pub forgejo: Option<RunForgejo>,
}

/// Request sent from `--run-agent` to its role's `RoleRuntimeHost` over `runtime.sock`.
///
/// Every variant carries the per-boot 256-bit `cookie`. Permissions are NEVER
/// accepted from clients — the host enforces its immutable `RoleRuntimeSpec.permissions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuntimeRequest {
    Ping {
        cookie: String,
    },
    Shutdown {
        cookie: String,
    },
    Execute {
        cookie: String,
        run_id: String,
        run_dir: PathBuf,
        prompt: String,
        timeout_secs: u64,
        ledger: PathBuf,
        counter: PathBuf,
    },
    Steer {
        cookie: String,
        run_id: String,
        steer_id: String,
        mode: String,
        source: String,
        text: String,
    },
    Interrupt {
        cookie: String,
        run_id: String,
    },
}

impl RuntimeRequest {
    fn cookie(&self) -> &str {
        match self {
            Self::Ping { cookie }
            | Self::Shutdown { cookie }
            | Self::Execute { cookie, .. }
            | Self::Steer { cookie, .. }
            | Self::Interrupt { cookie, .. } => cookie,
        }
    }
}

/// Streamed response frame sent from `RoleRuntimeHost` back to `--run-agent` or control callers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuntimeFrame {
    Pong,
    Event {
        line: String,
    },
    Stderr {
        line: String,
    },
    SteerApplied {
        steer_id: String,
        mode: String,
        source: String,
        text: String,
    },
    Steered {
        delivery: crate::steer::SteerDelivery,
    },
    Interrupted,
    Done {
        exit_code: i32,
        #[serde(default)]
        interrupted: bool,
    },
    Error {
        message: String,
    },
}

/// Outcome of one ephemeral turn on a resident role runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeTurnOutcome {
    pub exit_code: i32,
    pub interrupted: bool,
}

/// Compute a stable configuration fingerprint for one role's resident runtime.
///
/// Any change in harness version/binary, model/provider, permissions, skills,
/// `mcp.json`, Forgejo repos, or role env/secrets yields a new fingerprint so
/// `HarnessPool` transparently recycles the host.
#[allow(clippy::too_many_arguments)]
pub fn compute_fingerprint(
    agent: &str,
    program: Program,
    version: &str,
    executable: &Path,
    protocol: Protocol,
    base_url: &str,
    model: &str,
    vision: bool,
    codex_sandbox: &str,
    workspace_read_only: bool,
    tool_profile: &str,
    permissions: &RolePermissions,
    role_env: &BTreeMap<String, String>,
    role_secrets: &BTreeMap<String, Secret>,
    skills_dir: &Path,
    mcp_config: Option<&Path>,
    forgejo: Option<&RunForgejo>,
) -> String {
    let mut hasher = Sha256::new();
    let feed = |h: &mut Sha256, label: &str, value: &str| {
        h.update(label.as_bytes());
        h.update(b":");
        h.update(value.as_bytes());
        h.update(b"\n");
    };
    feed(&mut hasher, "agent", agent);
    feed(&mut hasher, "program", program.id());
    feed(&mut hasher, "version", version);
    feed(&mut hasher, "exe", &executable.display().to_string());
    feed(&mut hasher, "protocol", protocol.id());
    feed(&mut hasher, "base_url", base_url);
    feed(&mut hasher, "model", model);
    feed(&mut hasher, "vision", if vision { "1" } else { "0" });
    feed(&mut hasher, "codex_sandbox", codex_sandbox);
    feed(
        &mut hasher,
        "workspace_read_only",
        if workspace_read_only { "1" } else { "0" },
    );
    feed(&mut hasher, "tool_profile", tool_profile);
    if let Ok(p) = serde_json::to_string(permissions) {
        feed(&mut hasher, "permissions", &p);
    }
    for (k, v) in role_env {
        feed(&mut hasher, "env_k", k);
        feed(&mut hasher, "env_v", v);
    }
    for (k, secret) in role_secrets {
        feed(&mut hasher, "sec_k", k);
        let digest = Sha256::digest(secret.expose().as_bytes());
        hasher.update(digest);
    }
    if let Some(fj) = forgejo
        && let Ok(j) = serde_json::to_string(fj)
    {
        feed(&mut hasher, "forgejo", &j);
    }
    if let Some(mcp_path) = mcp_config
        && let Ok(bytes) = fs::read(mcp_path)
    {
        hasher.update(b"mcp:");
        hasher.update(bytes);
    }
    hash_dir_tree(&mut hasher, skills_dir);
    let out = hasher.finalize();
    let mut hex = String::with_capacity(out.len() * 2);
    for b in out {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn hash_dir_tree(hasher: &mut Sha256, dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            hasher.update(name.as_bytes());
            hasher.update(b"/");
        }
        if path.is_dir() {
            hash_dir_tree(hasher, &path);
        } else if let Ok(bytes) = fs::read(&path) {
            hasher.update(&bytes);
        }
    }
}

/// Engine-owned pool of per-role resident harness hosts.
pub struct HarnessPool {
    entries: HashMap<String, PoolEntry>,
}

struct PoolEntry {
    fingerprint: String,
    auth_cookie: String,
    socket: PathBuf,
    pid_file: PathBuf,
    /// Held open for the lifetime of the pool entry; EOF on `--role-runtime`'s stdin
    /// signals cleanly if the Engine process exits (even on SIGKILL) without the
    /// thread-bound pitfalls of Linux `PR_SET_PDEATHSIG`.
    _keepalive: Option<ChildStdin>,
    child: Child,
}

impl Default for HarnessPool {
    fn default() -> Self {
        Self::new()
    }
}

impl HarnessPool {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// Runtime directory for one role under `<state-root>/<agent>/runtime/`.
    pub fn role_runtime_dir(state_root: &Path, agent: &str) -> PathBuf {
        state_root.join(agent).join("runtime")
    }

    /// Return `(socket_path, auth_cookie)` for a live resident role runtime, if running.
    pub fn role_socket(&mut self, agent: &str) -> Option<(PathBuf, String)> {
        let entry = self.entries.get_mut(agent)?;
        if matches!(entry.child.try_wait(), Ok(None)) && entry.socket.exists() {
            Some((entry.socket.clone(), entry.auth_cookie.clone()))
        } else {
            None
        }
    }

    /// Ensure a live per-role resident runtime matching `spec.fingerprint` is ready,
    /// returning `(socket_path, auth_cookie)`. Spawns a fresh host in its own
    /// process group if absent, exited, or mismatched fingerprint.
    pub fn ensure_ready(
        &mut self,
        product_binary: &Path,
        spec: &RoleRuntimeSpec,
    ) -> Result<(PathBuf, String), String> {
        if let Some(entry) = self.entries.get_mut(&spec.agent) {
            let alive = entry.child.try_wait().ok().flatten().is_none();
            if alive
                && entry.fingerprint == spec.fingerprint
                && ping_socket(&entry.socket, &entry.auth_cookie)
            {
                return Ok((entry.socket.clone(), entry.auth_cookie.clone()));
            }
            self.stop_role(&spec.agent);
        }

        if let Some(parent) = spec.socket.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("role runtime directory cannot be created: {e}"))?;
            let _ = crate::mode::set_mode(parent, crate::mode::PRIVATE_DIR_MODE);
        }
        let auth_cookie = crate::mode::random_hex_256()
            .map_err(|e| format!("role runtime auth cookie cannot be generated: {e}"))?;
        let mut owned_spec = spec.clone();
        owned_spec.auth_cookie = auth_cookie.clone();
        let spec_path = spec
            .socket
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(RUNTIME_SPEC_FILE);
        let spec_json = serde_json::to_vec_pretty(&owned_spec)
            .map_err(|e| format!("role runtime spec cannot be encoded: {e}"))?;
        crate::mode::write_private_nofollow(&spec_path, &spec_json)
            .map_err(|e| format!("role runtime spec cannot be written: {e}"))?;
        let _ = fs::remove_file(&spec.socket);

        let mut cmd = Command::new(product_binary);
        cmd.arg("--role-runtime")
            .arg(&spec_path)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("role runtime host cannot start: {e}"))?;
        let keepalive = child.stdin.take();

        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if spec.socket.exists() && ping_socket(&spec.socket, &auth_cookie) {
                self.entries.insert(
                    spec.agent.clone(),
                    PoolEntry {
                        fingerprint: spec.fingerprint.clone(),
                        auth_cookie: auth_cookie.clone(),
                        socket: spec.socket.clone(),
                        pid_file: spec.pid_file.clone(),
                        _keepalive: keepalive,
                        child,
                    },
                );
                return Ok((spec.socket.clone(), auth_cookie));
            }
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }

        crate::run::adapter_signal_run_group(child.id(), true);
        let _ = child.kill();
        let _ = child.wait();
        let mut err_text = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut err_text);
        }
        let _ = fs::remove_file(&spec.socket);
        Err(format!(
            "role runtime for `{}` did not become ready: {}",
            spec.agent,
            err_text.lines().next().unwrap_or("startup timeout")
        ))
    }

    /// Reap any host that has self-parked (idle timeout) or exited, sweeping its
    /// entire process group so an OOM/SIGKILLed host never leaves orphaned MCP or
    /// harness children behind.
    pub fn reap_exited(&mut self) {
        let mut dead = Vec::new();
        for (agent, entry) in &mut self.entries {
            if matches!(entry.child.try_wait(), Ok(Some(_))) {
                dead.push(agent.clone());
            }
        }
        for agent in dead {
            if let Some(entry) = self.entries.remove(&agent) {
                crate::run::adapter_signal_run_group(entry.child.id(), true);
                let _ = fs::remove_file(&entry.socket);
                let _ = fs::remove_file(&entry.pid_file);
            }
        }
    }

    /// Stop one role's resident runtime cleanly, killing its entire process group
    /// (`killpg`) on timeout so zero driver/MCP/OpenCode descendants survive.
    pub fn stop_role(&mut self, agent: &str) {
        let Some(mut entry) = self.entries.remove(agent) else {
            return;
        };
        send_shutdown_socket(&entry.socket, &entry.auth_cookie);
        drop(entry._keepalive.take());
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if matches!(entry.child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let pgid = entry.child.id();
        if matches!(entry.child.try_wait(), Ok(None)) {
            crate::run::adapter_signal_run_group(pgid, false);
            std::thread::sleep(Duration::from_millis(150));
            crate::run::adapter_signal_run_group(pgid, true);
            let _ = entry.child.kill();
            let _ = entry.child.wait();
        } else {
            // Also sweep any lingering descendants that stayed in the process group.
            crate::run::adapter_signal_run_group(pgid, true);
        }
        let _ = fs::remove_file(&entry.socket);
        let _ = fs::remove_file(&entry.pid_file);
    }

    /// Register a synthetic resident runtime entry in tests (real child + Unix socket)
    /// to verify Engine redirect fallback recycles the resident runtime cleanly.
    #[cfg(test)]
    pub(crate) fn insert_test_entry(
        &mut self,
        agent: &str,
        socket: PathBuf,
        pid_file: PathBuf,
        auth_cookie: String,
        child: Child,
    ) {
        self.entries.insert(
            agent.to_owned(),
            PoolEntry {
                fingerprint: "test-fp".to_owned(),
                socket,
                pid_file,
                auth_cookie,
                child,
                _keepalive: None,
            },
        );
    }

    /// Stop all resident role runtimes on engine shutdown.
    pub fn stop_all(&mut self) {
        let agents: Vec<String> = self.entries.keys().cloned().collect();
        for agent in agents {
            self.stop_role(&agent);
        }
    }

    /// Clean up stale runtime sockets/pid files, kill orphaned role-runtime process
    /// groups left by a crashed earlier engine, and remove dead `/tmp/gewu-rt-*` trees.
    pub fn recover_stale_runtimes(state_root: &Path) {
        if let Ok(entries) = fs::read_dir(state_root) {
            for entry in entries.flatten() {
                let rt_dir = entry.path().join("runtime");
                if !rt_dir.is_dir() {
                    continue;
                }
                let pid_file = rt_dir.join(RUNTIME_PID_FILE);
                let meta_file = rt_dir.join(RUNTIME_META_FILE);
                let sock = rt_dir.join(RUNTIME_SOCKET_FILE);
                let spec_file = rt_dir.join(RUNTIME_SPEC_FILE);
                let cookie = crate::mode::read_private_regular(&spec_file)
                    .ok()
                    .and_then(|t| serde_json::from_str::<RoleRuntimeSpec>(&t).ok())
                    .map(|s| s.auth_cookie)
                    .unwrap_or_default();
                let meta = crate::mode::read_private_regular(&meta_file)
                    .ok()
                    .and_then(|t| serde_json::from_str::<RuntimeMeta>(&t).ok());
                let boot_now = current_boot_id();
                let my_pid = std::process::id();
                let my_pgrp = process_group_of(my_pid);
                // Fall back to `RuntimeMeta.pid` when `runtime.pid` was already removed
                // (e.g. clean self-exit on engine EOF) so orphaned confined descendants
                // are still swept before deleting the tombstone.
                let recorded_pid = fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|t| t.trim().parse::<u32>().ok())
                    .or_else(|| meta.as_ref().map(|m| m.pid));
                if let Some(pid) = recorded_pid
                    && pid > 1
                    && pid != my_pid
                    && Some(pid) != my_pgrp
                {
                    let same_boot = meta
                        .as_ref()
                        .zip(boot_now.as_deref())
                        .is_none_or(|(m, now)| m.boot_id == now);
                    if same_boot {
                        if process_is_role_runtime(pid) {
                            if !cookie.is_empty() {
                                send_shutdown_socket(&sock, &cookie);
                            }
                            let deadline = Instant::now() + Duration::from_secs(2);
                            while Instant::now() < deadline && process_is_role_runtime(pid) {
                                std::thread::sleep(Duration::from_millis(50));
                            }
                            if process_is_role_runtime(pid) {
                                crate::run::adapter_kill_orphan_runtime(pid);
                            } else {
                                crate::run::adapter_signal_run_group(pid, true);
                            }
                        } else if process_is_dead_or_zombie(pid)
                            && process_group_has_orphaned_members(
                                pid,
                                meta.as_ref().map(|m| m.start_time),
                            )
                        {
                            // Leader died (reaped or unreaped zombie) leaving live orphaned
                            // descendants in its process group (which Linux cannot reuse
                            // while any member survives): sweep the verified process group
                            // regardless of descendant argv.
                            crate::run::adapter_signal_run_group(pid, true);
                        }
                    }
                }
                let _ = fs::remove_file(&sock);
                let _ = fs::remove_file(&pid_file);
                let _ = fs::remove_file(&meta_file);
            }
        }
        // Clean up orphaned `/tmp/gewu-rt-<pid>-*` directories whose host PID is gone.
        if let Some(temp_root) = crate::confinement::resolved_temp()
            && let Ok(entries) = fs::read_dir(temp_root)
        {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let Some(rest) = name.strip_prefix("gewu-rt-") else {
                    continue;
                };
                let Some((pid_str, _)) = rest.split_once('-') else {
                    continue;
                };
                let Ok(pid) = pid_str.parse::<u32>() else {
                    continue;
                };
                if !process_is_role_runtime(pid) {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
    }
}

impl Drop for HarnessPool {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn process_is_role_runtime(pid: u32) -> bool {
    let path = format!("/proc/{pid}/cmdline");
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    text.contains("--role-runtime")
}

fn current_boot_id() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn parse_proc_stat(pid: u32) -> Option<(char, u32, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    // Fields after ')': 0=state, 1=ppid, 2=pgrp, ..., 19=starttime.
    let state = fields.next()?.chars().next()?;
    let pgrp = fields.nth(1)?.parse::<u32>().ok()?;
    let start_time = fields.nth(16)?.parse::<u64>().ok()?;
    Some((state, pgrp, start_time))
}

fn process_is_dead_or_zombie(pid: u32) -> bool {
    match parse_proc_stat(pid) {
        None => true,
        Some((state, _, _)) => matches!(state, 'Z' | 'X' | 'x'),
    }
}

fn process_group_of(pid: u32) -> Option<u32> {
    parse_proc_stat(pid).map(|(_, pgrp, _)| pgrp)
}

/// Check whether an orphaned process group `pgid` (whose leader PID is dead or a
/// zombie, preventing Linux from reusing `pgid` while any member survives) still has
/// any live same-UID member process (verified against `min_start_time` when available).
fn process_group_has_orphaned_members(pgid: u32, min_start_time: Option<u64>) -> bool {
    use std::os::unix::fs::MetadataExt;
    if pgid <= 1 {
        return false;
    }
    let my_uid = rustix::process::geteuid().as_raw();
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let proc_dir = entry.path();
        let Ok(meta) = fs::metadata(&proc_dir) else {
            continue;
        };
        if meta.uid() != my_uid {
            continue;
        }
        let Some((state, pgrp, start_time)) = parse_proc_stat(pid) else {
            continue;
        };
        if matches!(state, 'Z' | 'X' | 'x') {
            continue;
        }
        if pgrp != pgid {
            continue;
        }
        if min_start_time.is_some_and(|min_t| start_time < min_t) {
            continue;
        }
        return true;
    }
    false
}

fn connect_unix_safe(socket: &Path) -> std::io::Result<UnixStream> {
    if socket.as_os_str().len() <= 100 {
        return UnixStream::connect(socket);
    }
    if let (Some(parent), Some(name)) = (socket.parent(), socket.file_name())
        && Path::new("/proc/self/fd").is_dir()
    {
        use std::os::fd::AsRawFd;
        let dir_file = fs::File::open(parent)?;
        let proc_sock = PathBuf::from(format!("/proc/self/fd/{}", dir_file.as_raw_fd())).join(name);
        return UnixStream::connect(&proc_sock);
    }
    UnixStream::connect(socket)
}

fn bind_unix_safe(socket: &Path) -> std::io::Result<UnixListener> {
    if socket.as_os_str().len() <= 100 {
        return UnixListener::bind(socket);
    }
    if let (Some(parent), Some(name)) = (socket.parent(), socket.file_name())
        && Path::new("/proc/self/fd").is_dir()
    {
        use std::os::fd::AsRawFd;
        let dir_file = fs::File::open(parent)?;
        let proc_sock = PathBuf::from(format!("/proc/self/fd/{}", dir_file.as_raw_fd())).join(name);
        return UnixListener::bind(&proc_sock);
    }
    UnixListener::bind(socket)
}

/// Client helper: check if a runtime socket responds to an authenticated `Ping`.
pub fn ping_socket(socket: &Path, cookie: &str) -> bool {
    if cookie.is_empty() {
        return false;
    }
    let Ok(mut stream) = connect_unix_safe(socket) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let Ok(req) = serde_json::to_string(&RuntimeRequest::Ping {
        cookie: cookie.to_owned(),
    }) else {
        return false;
    };
    if writeln!(stream, "{req}").is_err() || stream.flush().is_err() {
        return false;
    }
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line).ok().unwrap_or(0) > 0
        && matches!(serde_json::from_str::<RuntimeFrame>(&line), Ok(RuntimeFrame::Pong))
}

fn send_shutdown_socket(socket: &Path, cookie: &str) {
    if cookie.is_empty() {
        return;
    }
    let Ok(mut stream) = connect_unix_safe(socket) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    if let Ok(req) = serde_json::to_string(&RuntimeRequest::Shutdown {
        cookie: cookie.to_owned(),
    }) {
        let _ = writeln!(stream, "{req}");
        let _ = stream.flush();
    }
}

/// One incoming item delivered by `execute_on_runtime`.
pub enum RuntimeOutput<'a> {
    Event(&'a str),
    Stderr(&'a str),
    SteerApplied {
        steer_id: &'a str,
        mode: &'a str,
        source: &'a str,
        text: &'a str,
    },
}

/// Client helper called by Engine to inject a mid-turn steer into an active turn.
#[allow(clippy::too_many_arguments)]
pub fn steer_on_runtime(
    socket: &Path,
    cookie: &str,
    run_id: &str,
    steer_id: &str,
    mode: crate::steer::SteerMode,
    source: crate::steer::SteerSource,
    text: &str,
) -> Result<crate::steer::SteerDelivery, String> {
    if cookie.is_empty() {
        return Err("role runtime cookie is missing".to_owned());
    }
    let mut stream = connect_unix_safe(socket)
        .map_err(|e| format!("cannot connect to role runtime {}: {e}", socket.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let req = RuntimeRequest::Steer {
        cookie: cookie.to_owned(),
        run_id: run_id.to_owned(),
        steer_id: steer_id.to_owned(),
        mode: mode.as_str().to_owned(),
        source: source.as_str().to_owned(),
        text: text.to_owned(),
    };
    let line = serde_json::to_string(&req)
        .map_err(|e| format!("cannot serialize steer request: {e}"))?;
    writeln!(stream, "{line}")
        .and_then(|()| stream.flush())
        .map_err(|e| format!("cannot send steer request: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut buf = String::new();
    let n = reader
        .read_line(&mut buf)
        .map_err(|e| format!("role runtime steer response failed: {e}"))?;
    if n == 0 {
        return Err("role runtime closed steer connection without response".to_owned());
    }
    let frame: RuntimeFrame = serde_json::from_str(buf.trim())
        .map_err(|e| format!("role runtime returned malformed steer response: {e}"))?;
    match frame {
        RuntimeFrame::Steered { delivery } => Ok(delivery),
        RuntimeFrame::Error { message } => Err(message),
        other => Err(format!("unexpected steer response frame: {other:?}")),
    }
}

/// Client helper called by Engine to cleanly interrupt an active turn (`redirect`)
/// without tearing down the warm resident harness process.
pub fn interrupt_on_runtime(socket: &Path, cookie: &str, run_id: &str) -> Result<(), String> {
    if cookie.is_empty() {
        return Err("role runtime cookie is missing".to_owned());
    }
    let mut stream = connect_unix_safe(socket)
        .map_err(|e| format!("cannot connect to role runtime {}: {e}", socket.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let req = RuntimeRequest::Interrupt {
        cookie: cookie.to_owned(),
        run_id: run_id.to_owned(),
    };
    let line = serde_json::to_string(&req)
        .map_err(|e| format!("cannot serialize interrupt request: {e}"))?;
    writeln!(stream, "{line}")
        .and_then(|()| stream.flush())
        .map_err(|e| format!("cannot send interrupt request: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut buf = String::new();
    let n = reader
        .read_line(&mut buf)
        .map_err(|e| format!("role runtime interrupt response failed: {e}"))?;
    if n == 0 {
        return Err("role runtime closed interrupt connection without response".to_owned());
    }
    let frame: RuntimeFrame = serde_json::from_str(buf.trim())
        .map_err(|e| format!("role runtime returned malformed interrupt response: {e}"))?;
    match frame {
        RuntimeFrame::Interrupted => Ok(()),
        RuntimeFrame::Error { message } => Err(message),
        other => Err(format!("unexpected interrupt response frame: {other:?}")),
    }
}

/// Client helper called by `--run-agent` (`agent_run/native.rs`) to execute one
/// stateless wakeup on its role's resident `RoleRuntimeHost`.
#[allow(clippy::too_many_arguments)]
pub fn execute_on_runtime(
    socket: &Path,
    cookie: &str,
    run_id: &str,
    run_dir: &Path,
    prompt: &str,
    timeout_secs: u64,
    ledger: &Path,
    counter: &Path,
    mut on_output: impl FnMut(RuntimeOutput<'_>),
) -> Result<RuntimeTurnOutcome, String> {
    if cookie.is_empty() {
        return Err("role runtime cookie is missing".to_owned());
    }
    let mut stream = connect_unix_safe(socket)
        .map_err(|e| format!("cannot connect to role runtime {}: {e}", socket.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(timeout_secs.saturating_add(30))));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let req = RuntimeRequest::Execute {
        cookie: cookie.to_owned(),
        run_id: run_id.to_owned(),
        run_dir: run_dir.to_path_buf(),
        prompt: prompt.to_owned(),
        timeout_secs,
        ledger: ledger.to_path_buf(),
        counter: counter.to_path_buf(),
    };
    let line = serde_json::to_string(&req)
        .map_err(|e| format!("cannot serialize runtime request: {e}"))?;
    writeln!(stream, "{line}")
        .and_then(|()| stream.flush())
        .map_err(|e| format!("cannot send runtime request: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut buf = String::new();
    loop {
        buf.clear();
        let n = reader
            .read_line(&mut buf)
            .map_err(|e| format!("role runtime stream closed unexpectedly: {e}"))?;
        if n == 0 {
            return Err("role runtime closed the connection before completing the turn".to_owned());
        }
        let frame: RuntimeFrame = serde_json::from_str(buf.trim())
            .map_err(|e| format!("role runtime returned malformed frame: {e}"))?;
        match frame {
            RuntimeFrame::Event { line } => on_output(RuntimeOutput::Event(&line)),
            RuntimeFrame::Stderr { line } => on_output(RuntimeOutput::Stderr(&line)),
            RuntimeFrame::SteerApplied {
                steer_id,
                mode,
                source,
                text,
            } => on_output(RuntimeOutput::SteerApplied {
                steer_id: &steer_id,
                mode: &mode,
                source: &source,
                text: &text,
            }),
            RuntimeFrame::Done {
                exit_code,
                interrupted,
            } => {
                return Ok(RuntimeTurnOutcome {
                    exit_code,
                    interrupted,
                });
            }
            RuntimeFrame::Error { message } => return Err(message),
            RuntimeFrame::Pong | RuntimeFrame::Steered { .. } | RuntimeFrame::Interrupted => {}
        }
    }
}

/// Entrypoint for `gewu-multiverse --role-runtime <spec-file>`.
pub fn serve_role_runtime(spec_path: &Path) -> i32 {
    let text = match fs::read_to_string(spec_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("gewu-multiverse: role runtime spec cannot be read: {e}");
            return 1;
        }
    };
    let spec: RoleRuntimeSpec = match serde_json::from_str(&text) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("gewu-multiverse: role runtime spec is invalid: {e}");
            return 1;
        }
    };
    match run_role_runtime_host(&spec) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("gewu-multiverse: role runtime failed: {e}");
            1
        }
    }
}

fn run_role_runtime_host(spec: &RoleRuntimeSpec) -> Result<(), String> {
    let program = Program::parse(&spec.harness)
        .ok_or_else(|| format!("unknown native harness `{}`", spec.harness))?;
    let protocol = Protocol::parse(&spec.protocol)
        .ok_or_else(|| format!("unknown protocol `{}`", spec.protocol))?;
    if !crate::confinement::landlock_enforced() {
        return Err("role runtime requires enforced kernel Landlock".to_owned());
    }
    let engine_temp = crate::confinement::resolved_temp()
        .ok_or_else(|| "engine temporary root cannot be resolved".to_owned())?;
    let rt_root = engine_temp.join(format!("gewu-rt-{}-{}", std::process::id(), spec.agent));
    let _cleanup = TempDirGuard(rt_root.clone());

    let mut host = RoleRuntimeHost::boot(spec, program, protocol, &rt_root)?;

    if spec.auth_cookie.trim().is_empty() {
        return Err("role runtime spec is missing auth_cookie".to_owned());
    }
    let _ = fs::remove_file(&spec.socket);
    let listener = bind_unix_safe(&spec.socket)
        .map_err(|e| format!("cannot bind role runtime socket: {e}"))?;
    let _ = crate::mode::set_mode(&spec.socket, 0o600);
    let _ = listener.set_nonblocking(true);
    let _ = crate::mode::write_private_nofollow(
        &spec.pid_file,
        std::process::id().to_string().as_bytes(),
    );
    if let (Some(boot_id), Some((_, _, start_time))) = (
        current_boot_id(),
        parse_proc_stat(std::process::id()),
    ) && let Some(parent) = spec.pid_file.parent()
    {
        let meta = RuntimeMeta {
            pid: std::process::id(),
            boot_id,
            start_time,
        };
        if let Ok(bytes) = serde_json::to_vec(&meta) {
            let _ = crate::mode::write_private_nofollow(parent.join(RUNTIME_META_FILE), &bytes);
        }
    }

    let my_uid = rustix::process::geteuid();
    let idle_limit = Duration::from_secs(spec.idle_secs.clamp(30, 3600));
    let shutdown_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let active_run = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let last_activity = std::sync::Arc::new(std::sync::Mutex::new(Instant::now()));

    // Watch our inherited stdin keepalive pipe: EOF means the Engine process exited
    // (even via SIGKILL) or explicitly dropped this role's PoolEntry.
    {
        let flag = std::sync::Arc::clone(&shutdown_flag);
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 16];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });
    }

    run_runtime_socket_loop(
        listener,
        &spec.socket,
        &spec.pid_file,
        spec.auth_cookie.clone(),
        my_uid,
        idle_limit,
        active_run,
        last_activity,
        shutdown_flag,
        &mut host,
    );
    Ok(())
}

/// Verify same-UID peer credentials and constant-time per-boot 256-bit cookie
/// before acting on any role runtime request (`Ping`, `Execute`, `Steer`,
/// `Interrupt`, or `Shutdown`).
pub fn authorize_runtime_request(
    peer_uid: u32,
    expected_uid: u32,
    supplied_cookie: &str,
    expected_cookie: &str,
) -> Result<(), &'static str> {
    if peer_uid != expected_uid {
        return Err("peer uid mismatch");
    }
    if expected_cookie.is_empty()
        || !crate::mode::constant_time_eq(supplied_cookie.as_bytes(), expected_cookie.as_bytes())
    {
        return Err("unauthorized role runtime request");
    }
    Ok(())
}

trait RuntimeExecutor {
    #[allow(clippy::too_many_arguments)]
    fn handle_execute(
        &mut self,
        stream: &mut UnixStream,
        run_id: &str,
        run_dir: &Path,
        prompt: &str,
        timeout: Duration,
        ledger: &Path,
        counter: &Path,
        ctrl_rx: &mpsc::Receiver<ControlTask>,
    );
    fn shutdown(&mut self);
    fn exit_requested(&self) -> bool {
        false
    }
}

impl RuntimeExecutor for RoleRuntimeHost {
    fn handle_execute(
        &mut self,
        stream: &mut UnixStream,
        run_id: &str,
        run_dir: &Path,
        prompt: &str,
        timeout: Duration,
        ledger: &Path,
        counter: &Path,
        ctrl_rx: &mpsc::Receiver<ControlTask>,
    ) {
        RoleRuntimeHost::handle_execute(
            self, stream, run_id, run_dir, prompt, timeout, ledger, counter, ctrl_rx,
        );
    }

    fn shutdown(&mut self) {
        RoleRuntimeHost::shutdown(self);
    }

    fn exit_requested(&self) -> bool {
        self.exit_after_turn
    }
}

#[allow(clippy::too_many_arguments)]
fn run_runtime_socket_loop(
    listener: UnixListener,
    socket_path: &Path,
    pid_file: &Path,
    auth_cookie: String,
    my_uid: rustix::process::Uid,
    idle_limit: Duration,
    active_run: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    last_activity: std::sync::Arc<std::sync::Mutex<Instant>>,
    shutdown_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    executor: &mut dyn RuntimeExecutor,
) {
    let (exec_tx, exec_rx) = mpsc::channel::<ExecTask>();
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ControlTask>();
    let expected_uid = my_uid.as_raw();
    let listener_handle = {
        let flag = std::sync::Arc::clone(&shutdown_flag);
        let active = std::sync::Arc::clone(&active_run);
        let activity = std::sync::Arc::clone(&last_activity);
        let in_flight_ctrl = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::thread::spawn(move || {
            loop {
                if flag.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
                        let peer_uid = match rustix::net::sockopt::get_socket_peercred(&stream) {
                            Ok(cred) => cred.uid.as_raw(),
                            Err(_) => continue,
                        };
                        if peer_uid != expected_uid {
                            continue;
                        }
                        let Ok(cloned) = stream.try_clone() else {
                            continue;
                        };
                        let mut reader = BufReader::new(cloned);
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            continue;
                        }
                        let Ok(req) = serde_json::from_str::<RuntimeRequest>(line.trim()) else {
                            let _ = send_frame(
                                &mut stream,
                                &RuntimeFrame::Error {
                                    message: "invalid role runtime request".to_owned(),
                                },
                            );
                            continue;
                        };
                        if let Err(msg) = authorize_runtime_request(
                            peer_uid,
                            expected_uid,
                            req.cookie(),
                            &auth_cookie,
                        ) {
                            let _ = send_frame(
                                &mut stream,
                                &RuntimeFrame::Error {
                                    message: msg.to_owned(),
                                },
                            );
                            continue;
                        }
                        match req {
                            RuntimeRequest::Ping { .. } => {
                                let _ = send_frame(&mut stream, &RuntimeFrame::Pong);
                            }
                            RuntimeRequest::Shutdown { .. } => {
                                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                                let _ = ctrl_tx.send(ControlTask::Shutdown);
                                break;
                            }
                            RuntimeRequest::Execute {
                                run_id,
                                run_dir,
                                prompt,
                                timeout_secs,
                                ledger,
                                counter,
                                ..
                            } => {
                                let mut guard = active.lock().unwrap_or_else(|e| e.into_inner());
                                if guard.is_some() {
                                    let _ = send_frame(
                                        &mut stream,
                                        &RuntimeFrame::Error {
                                            message: "role runtime is already executing a turn"
                                                .to_owned(),
                                        },
                                    );
                                    continue;
                                }
                                *guard = Some(run_id.clone());
                                drop(guard);
                                let task = ExecTask {
                                    stream,
                                    run_id,
                                    run_dir,
                                    prompt,
                                    timeout: Duration::from_secs(timeout_secs.max(5)),
                                    ledger,
                                    counter,
                                };
                                if exec_tx.send(task).is_err() {
                                    let mut guard =
                                        active.lock().unwrap_or_else(|e| e.into_inner());
                                    *guard = None;
                                    break;
                                }
                            }
                            RuntimeRequest::Steer {
                                run_id,
                                steer_id,
                                mode,
                                source,
                                text,
                                ..
                            } => {
                                if in_flight_ctrl.load(std::sync::atomic::Ordering::Relaxed) >= 16 {
                                    let _ = send_frame(
                                        &mut stream,
                                        &RuntimeFrame::Error {
                                            message: "too many concurrent steer requests".to_owned(),
                                        },
                                    );
                                    continue;
                                }
                                let (reply_tx, reply_rx) = mpsc::channel();
                                if ctrl_tx
                                    .send(ControlTask::Steer {
                                        run_id,
                                        steer_id,
                                        mode,
                                        source,
                                        text,
                                        reply: reply_tx,
                                    })
                                    .is_err()
                                {
                                    let _ = send_frame(
                                        &mut stream,
                                        &RuntimeFrame::Error {
                                            message: "role runtime is shutting down".to_owned(),
                                        },
                                    );
                                    continue;
                                }
                                let counter = std::sync::Arc::clone(&in_flight_ctrl);
                                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                std::thread::spawn(move || {
                                    let frame = match reply_rx.recv_timeout(Duration::from_secs(4)) {
                                        Ok(Ok(delivery)) => RuntimeFrame::Steered { delivery },
                                        Ok(Err(message)) => RuntimeFrame::Error { message },
                                        Err(_) => RuntimeFrame::Error {
                                            message: "timed out waiting for mid-turn steer"
                                                .to_owned(),
                                        },
                                    };
                                    let _ = send_frame(&mut stream, &frame);
                                    counter.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                                });
                            }
                            RuntimeRequest::Interrupt { run_id, .. } => {
                                if in_flight_ctrl.load(std::sync::atomic::Ordering::Relaxed) >= 16 {
                                    let _ = send_frame(
                                        &mut stream,
                                        &RuntimeFrame::Error {
                                            message: "too many concurrent control requests"
                                                .to_owned(),
                                        },
                                    );
                                    continue;
                                }
                                let (reply_tx, reply_rx) = mpsc::channel();
                                if ctrl_tx
                                    .send(ControlTask::Interrupt {
                                        run_id,
                                        reply: reply_tx,
                                    })
                                    .is_err()
                                {
                                    let _ = send_frame(
                                        &mut stream,
                                        &RuntimeFrame::Error {
                                            message: "role runtime is shutting down".to_owned(),
                                        },
                                    );
                                    continue;
                                }
                                let counter = std::sync::Arc::clone(&in_flight_ctrl);
                                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                std::thread::spawn(move || {
                                    let frame = match reply_rx.recv_timeout(Duration::from_secs(4)) {
                                        Ok(Ok(())) => RuntimeFrame::Interrupted,
                                        Ok(Err(message)) => RuntimeFrame::Error { message },
                                        Err(_) => RuntimeFrame::Error {
                                            message: "timed out waiting for turn interrupt"
                                                .to_owned(),
                                        },
                                    };
                                    let _ = send_frame(&mut stream, &frame);
                                    counter.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                                });
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        let idle_now = active.lock().unwrap_or_else(|e| e.into_inner()).is_none()
                            && activity
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .elapsed()
                                >= idle_limit;
                        if idle_now {
                            flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(30));
                    }
                    Err(_) => {
                        flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        break;
                    }
                }
            }
        })
    };

    loop {
        while let Ok(ctrl) = ctrl_rx.try_recv() {
            match ctrl {
                ControlTask::Steer { reply, .. } => {
                    let _ = reply.send(Err("no active turn on role runtime".to_owned()));
                }
                ControlTask::Interrupt { reply, .. } => {
                    let _ = reply.send(Err("no active turn on role runtime".to_owned()));
                }
                ControlTask::Shutdown => {
                    shutdown_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        if shutdown_flag.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        match exec_rx.recv_timeout(Duration::from_millis(40)) {
            Ok(mut task) => {
                executor.handle_execute(
                    &mut task.stream,
                    &task.run_id,
                    &task.run_dir,
                    &task.prompt,
                    task.timeout,
                    &task.ledger,
                    &task.counter,
                    &ctrl_rx,
                );
                if executor.exit_requested() {
                    shutdown_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                while let Ok(ctrl) = ctrl_rx.try_recv() {
                    match ctrl {
                        ControlTask::Steer { reply, .. } => {
                            let _ = reply.send(Err("turn already finished".to_owned()));
                        }
                        ControlTask::Interrupt { reply, .. } => {
                            let _ = reply.send(Err("turn already finished".to_owned()));
                        }
                        ControlTask::Shutdown => {
                            shutdown_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                }
                *last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
                *active_run.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    shutdown_flag.store(true, std::sync::atomic::Ordering::SeqCst);
    executor.shutdown();
    let _ = listener_handle.join();
    let _ = fs::remove_file(socket_path);
    let _ = fs::remove_file(pid_file);
}

struct ExecTask {
    stream: UnixStream,
    run_id: String,
    run_dir: PathBuf,
    prompt: String,
    timeout: Duration,
    ledger: PathBuf,
    counter: PathBuf,
}

enum ControlTask {
    Steer {
        run_id: String,
        steer_id: String,
        mode: String,
        source: String,
        text: String,
        reply: mpsc::Sender<Result<crate::steer::SteerDelivery, String>>,
    },
    Interrupt {
        run_id: String,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Shutdown,
}

struct PendingSteerAck {
    steer_id: String,
    mode: String,
    source: String,
    redacted_text: String,
    reply: mpsc::Sender<Result<crate::steer::SteerDelivery, String>>,
}

fn send_frame(stream: &mut UnixStream, frame: &RuntimeFrame) -> bool {
    let Ok(line) = serde_json::to_string(frame) else {
        return false;
    };
    writeln!(stream, "{line}").is_ok() && stream.flush().is_ok()
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Per-role resident host holding supervisor helpers + one confined harness driver.
struct RoleRuntimeHost {
    spec: RoleRuntimeSpec,
    program: Program,
    protocol: Protocol,
    exe: PathBuf,
    /// Canonicalized non-writable runtime root (`/tmp/gewu-rt-<pid>-<agent>`).
    /// NEVER granted writable in Landlock so a confined harness can never `rmdir`,
    /// `rename`, or replace its leaf children (`home`, `tmp`, `xdg`, `<program>`)
    /// with symlinks.
    rt_root: PathBuf,
    /// Supervisor-owned directory granted ONLY read-only in Landlock for THIS role
    /// (`model.key`, `mcp.cookie`, `.gitconfig`, `--confined-program` specs, overlays).
    /// Neither this role nor any sibling role can modify or symlink files here.
    ro_dir: PathBuf,
    /// Leaf writable directories directly under non-writable `rt_root`.
    home: PathBuf,
    tmp: PathBuf,
    config: PathBuf,
    /// Canonicalized role workspace and harness install root.
    workspace: PathBuf,
    install_root: PathBuf,
    /// Per-boot proxy token held for DSH respawns; never the upstream key.
    proxy_secret: Secret,
    key_file: PathBuf,
    git_config: PathBuf,
    skills: Vec<PathBuf>,
    external_env: BTreeMap<String, String>,
    external_secrets: BTreeMap<String, Secret>,
    role_mcp_servers: Vec<ExternalMcpServer>,
    redactor: Secret,
    mcp_state: Option<PathBuf>,
    mcp_socket: Option<PathBuf>,
    mcp_cookie: Option<PathBuf>,
    _mcp_child: Option<ChildGuard>,
    _git_proxy: Option<crate::git_proxy::GitProxy>,
    _model_proxy: Option<crate::model_proxy::ModelProxy>,
    model_url: Option<String>,
    model_catalog: Option<PathBuf>,
    driver: Option<Box<dyn ResidentDriver>>,
    exit_after_turn: bool,
}

trait ResidentDriver {
    fn is_alive(&mut self) -> bool;
    fn run_ephemeral_turn(
        &mut self,
        run_id: &str,
        prompt: &str,
        timeout: Duration,
        redactor: &Secret,
        stream: &mut UnixStream,
        ctrl_rx: &mpsc::Receiver<ControlTask>,
    ) -> Result<RuntimeTurnOutcome, String>;
    fn shutdown(&mut self);
}

fn scrub_io(error: nix::errno::Errno) -> std::io::Error {
    std::io::Error::from_raw_os_error(error as i32)
}

fn normalize_scrub_dir(fd: &std::os::fd::OwnedFd) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(
        format!("/proc/self/fd/{}", fd.as_raw_fd()),
        fs::Permissions::from_mode(0o700),
    )
}

fn open_scrub_child(
    parent: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> std::io::Result<Option<std::os::fd::OwnedFd>> {
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;
    match openat(
        parent,
        name,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(probe) => {
            normalize_scrub_dir(&probe)?;
            match openat(
                parent,
                name,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => Ok(Some(fd)),
                Err(Errno::ENOENT) => Ok(None),
                Err(error) => Err(scrub_io(error)),
            }
        }
        Err(Errno::ENOENT) => Ok(None),
        Err(error) => Err(scrub_io(error)),
    }
}

fn remove_scrub_entry(parent: &std::os::fd::OwnedFd, name: &std::ffi::OsStr, dir: bool) -> std::io::Result<()> {
    use nix::errno::Errno;
    use nix::unistd::{UnlinkatFlags, unlinkat};
    let flags = if dir {
        UnlinkatFlags::RemoveDir
    } else {
        UnlinkatFlags::NoRemoveDir
    };
    match unlinkat(parent, name, flags) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(error) => Err(scrub_io(error)),
    }
}

fn clear_open_scrub_dir(dir: &std::os::fd::OwnedFd) -> std::io::Result<()> {
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;
    use std::os::fd::AsRawFd;
    normalize_scrub_dir(dir)?;
    let entries: Vec<std::ffi::OsString> = fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()?;
    for name in entries {
        match openat(
            dir,
            name.as_os_str(),
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(probe) => {
                normalize_scrub_dir(&probe)?;
                match openat(
                    dir,
                    name.as_os_str(),
                    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(child) => {
                        clear_open_scrub_dir(&child)?;
                        drop(child);
                        remove_scrub_entry(dir, &name, true)?;
                    }
                    Err(Errno::ENOENT) => {}
                    Err(Errno::ELOOP | Errno::ENOTDIR) => remove_scrub_entry(dir, &name, false)?,
                    Err(error) => return Err(scrub_io(error)),
                }
            }
            Err(Errno::ENOENT) => {}
            Err(Errno::ELOOP | Errno::ENOTDIR) => remove_scrub_entry(dir, &name, false)?,
            Err(error) => return Err(scrub_io(error)),
        }
    }
    Ok(())
}

fn clear_scrub_tree(rt_root: &Path, relative: &str) -> std::io::Result<()> {
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::Mode;
    use std::ffi::OsStr;
    let root = open(
        rt_root,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(scrub_io)?;
    let components: Vec<&str> = relative.split('/').filter(|part| !part.is_empty()).collect();
    let Some((leaf, parents)) = components.split_last() else {
        return Ok(());
    };
    let mut parent = root;
    for component in parents {
        let Some(next) = open_scrub_child(&parent, OsStr::new(component))? else {
            return Ok(());
        };
        parent = next;
    }
    match openat(
        &parent,
        OsStr::new(leaf),
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(probe) => {
            normalize_scrub_dir(&probe)?;
            match openat(
                &parent,
                OsStr::new(leaf),
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            ) {
                Ok(dir) => clear_open_scrub_dir(&dir),
                Err(Errno::ENOENT) => Ok(()),
                Err(Errno::ELOOP | Errno::ENOTDIR) => {
                    remove_scrub_entry(&parent, OsStr::new(leaf), false)
                }
                Err(error) => Err(scrub_io(error)),
            }
        }
        Err(Errno::ENOENT) => Ok(()),
        Err(Errno::ELOOP | Errno::ENOTDIR) => {
            remove_scrub_entry(&parent, OsStr::new(leaf), false)
        }
        Err(error) => Err(scrub_io(error)),
    }
}

impl RoleRuntimeHost {
    fn scrub_ephemeral_turn_state(&self) -> Result<(), String> {
        let canonical = fs::canonicalize(&self.rt_root)
            .map_err(|error| format!("runtime root cannot be resolved for cleanup: {error}"))?;
        if canonical != self.rt_root {
            return Err("runtime root changed identity; refusing cleanup".to_owned());
        }
        let mut trees = vec!["tmp".to_owned(), "home".to_owned()];
        match self.program {
            Program::Dsh => trees.extend(
                [
                    "dsh/sessions",
                    "dsh/spill",
                    "dsh/storages",
                    "dsh/attachments",
                    "dsh/office-kit",
                    "dsh/logs",
                ]
                .into_iter()
                .map(str::to_owned),
            ),
            Program::Pi => trees.extend(["pi/sessions".to_owned(), "pi/cache".to_owned()]),
            Program::Codex => trees.extend(
                ["codex/sessions", "codex/archived_sessions", "codex/tmp", "codex/log"]
                    .into_iter()
                    .map(str::to_owned),
            ),
            Program::Opencode => trees.extend(
                ["xdg/cache", "xdg/data", "xdg/state"]
                    .into_iter()
                    .map(str::to_owned),
            ),
            Program::Builtin => {}
        }
        for tree in trees {
            clear_scrub_tree(&canonical, &tree)
                .map_err(|error| format!("runtime cleanup failed for {tree}: {error}"))?;
        }
        Ok(())
    }

    fn boot(
        spec: &RoleRuntimeSpec,
        program: Program,
        protocol: Protocol,
        rt_root: &Path,
    ) -> Result<Self, String> {
        fs::create_dir_all(rt_root)
            .map_err(|e| format!("{} cannot be created: {e}", rt_root.display()))?;
        let _ = crate::mode::set_mode(rt_root, crate::mode::PRIVATE_DIR_MODE);
        let rt_root = fs::canonicalize(rt_root)
            .map_err(|e| format!("{} cannot be resolved: {e}", rt_root.display()))?;
        let ws_meta = fs::symlink_metadata(&spec.workspace)
            .map_err(|e| format!("workspace {} cannot be inspected: {e}", spec.workspace.display()))?;
        if ws_meta.file_type().is_symlink() || !ws_meta.file_type().is_dir() {
            return Err("role workspace must be a regular directory (not a symlink)".to_owned());
        }
        let workspace = fs::canonicalize(&spec.workspace)
            .map_err(|e| format!("workspace {} cannot be resolved: {e}", spec.workspace.display()))?;
        let install_root = fs::canonicalize(&spec.install_root).unwrap_or_else(|_| spec.install_root.clone());

        let host_dir = rt_root.join("host");
        let ro_dir = rt_root.join("ro");
        let home = rt_root.join("home");
        let tmp = rt_root.join("tmp");
        let config = rt_root.join("xdg");
        for d in [&host_dir, &ro_dir, &home, &tmp, &config] {
            crate::mode::ensure_dir_nofollow_under(&rt_root, d)
                .map_err(|e| format!("{} cannot be created: {e}", d.display()))?;
        }
        for sub in ["config", "state", "cache", "run", "data"] {
            let d = config.join(sub);
            crate::mode::ensure_dir_nofollow_under(&rt_root, &d)
                .map_err(|e| format!("{} cannot be created: {e}", d.display()))?;
        }

        let model_secret = credentials::model_key(&spec.credentials, &spec.agent)
            .map_err(|e| format!("model key cannot be read: {e}"))?;
        let model_proxy = crate::model_proxy::ModelProxy::start_secure(
            &spec.base_url,
            Duration::from_secs(spec.timeout_secs.max(30)),
            crate::model_proxy::IDLE_TIMEOUT,
            model_secret.clone(),
            protocol,
            program == Program::Codex && protocol == Protocol::Responses,
            spec.tool_profile == "mcp-only",
        )?;
        let proxy_secret = Secret::new(model_proxy.proxy_secret().to_owned());
        let redactor = model_secret
            .clone()
            .with_extra_redactions(credentials::all_secret_values(&spec.credentials))
            .with_extra_redactions([proxy_secret.clone()]);
        let key_file = ro_dir.join("model.key");
        crate::mode::write_private_nofollow_under(&rt_root, &key_file, proxy_secret.expose().as_bytes())
            .map_err(|e| format!("runtime model key cannot be written: {e}"))?;
        let git_config = ro_dir.join(".gitconfig");
        crate::mode::write_private_nofollow_under(&rt_root, &git_config, b"")
            .map_err(|e| format!("runtime .gitconfig cannot be initialized: {e}"))?;

        let exe = std::env::current_exe()
            .and_then(fs::canonicalize)
            .map_err(|e| format!("product executable cannot be found: {e}"))?;

        let mut external_env = BTreeMap::new();
        for (k, v) in &spec.role_env {
            crate::engine::settings::validate_external_env_key(k)?;
            external_env.insert(k.clone(), v.clone());
        }
        // Fail CLOSED if credentials.toml contains any forbidden env secret key (e.g. HOME, LD_PRELOAD).
        let external_secrets = credentials::agent_env_secrets(&spec.credentials, &spec.agent)
            .map_err(|e| format!("role external secrets invalid: {e}"))?;
        for k in external_secrets.keys() {
            crate::engine::settings::validate_external_env_key(k)?;
        }
        let role_mcp_servers = match spec.role_mcp_config.as_deref() {
            Some(path) => role_mcp::load_role_mcp_servers(path, &external_env, &external_secrets)?,
            None => Vec::new(),
        };

        let mut skills = Vec::new();
        if let Ok(entries) = fs::read_dir(&spec.skills_dir) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    skills.push(entry.path());
                }
            }
        }
        skills.sort();

        // Start supervisor-owned Forgejo MCP server + GitProxy when Forgejo is configured.
        let mut mcp_state = None;
        let mut mcp_socket = None;
        let mut mcp_cookie = None;
        let mut mcp_child = None;
        let mut git_proxy = None;

        if let Some(fj) = spec.forgejo.as_ref()
            && credentials::forgejo_agent_token(&spec.credentials, &spec.agent).is_ok()
        {
            crate::run::write_forgejo_context(&host_dir, fj)
                .map_err(|e| format!("runtime forgejo context cannot be written: {e}"))?;
            let role_stub = crate::run::RoleRunPlan {
                permissions: Some(spec.permissions.clone()),
                ..crate::run::RoleRunPlan::default()
            };
            let _ = role_stub.write(&host_dir);

            let state_dir = host_dir.join("mcp-state");
            fs::create_dir_all(&state_dir)
                .map_err(|e| format!("runtime MCP state dir cannot be created: {e}"))?;
            let _ = crate::mode::set_mode(&state_dir, crate::mode::PRIVATE_DIR_MODE);
            let cookie_val = crate::mode::random_hex_256()
                .map_err(|e| format!("runtime MCP cookie cannot be generated: {e}"))?;
            crate::mode::write_private_nofollow(
                state_dir.join(crate::mcp_forgejo::MCP_COOKIE_FILE),
                cookie_val.as_bytes(),
            )
            .map_err(|e| format!("runtime MCP cookie cannot be written: {e}"))?;
            let ro_cookie = ro_dir.join(crate::mcp_forgejo::MCP_COOKIE_FILE);
            crate::mode::write_private_nofollow(&ro_cookie, cookie_val.as_bytes())
                .map_err(|e| format!("runtime role MCP cookie cannot be written: {e}"))?;
            let sock = state_dir.join("mcp.sock");
            let _ = fs::remove_file(&sock);

            let child = Command::new(&exe)
                .arg("--mcp-forgejo-serve")
                .arg(&sock)
                .arg(&state_dir)
                .arg(&host_dir)
                .arg(&spec.credentials)
                .arg(&spec.agent)
                .arg(&spec.workspace)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("runtime Forgejo MCP server cannot start: {e}"))?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && !sock.exists() {
                std::thread::sleep(Duration::from_millis(20));
            }
            if !sock.exists() {
                let mut c = child;
                let _ = c.kill();
                let _ = c.wait();
                return Err("runtime Forgejo MCP server did not become ready".to_owned());
            }
            mcp_state = Some(state_dir);
            mcp_socket = Some(sock);
            mcp_cookie = Some(ro_cookie);
            mcp_child = Some(ChildGuard(child));

            git_proxy =
                crate::git_proxy::GitProxy::start(&host_dir, &spec.agent, &spec.credentials)?;
            if let Some(proxy) = git_proxy.as_ref() {
                let text = format!("[http]\n\tproxy = {}\n", proxy.url());
                crate::mode::write_private_nofollow(&git_config, text.as_bytes())
                    .map_err(|e| format!("runtime .gitconfig cannot be written: {e}"))?;
            }
        }

        let model_url = Some(model_proxy.url());
        let model_catalog = if program == Program::Codex && protocol == Protocol::Responses {
            write_codex_catalog(
                &ro_dir,
                &home,
                &spec.program,
                &spec.model,
                spec.vision,
                spec.tool_profile == "mcp-only",
            )?
        } else {
            None
        };

        let mut host = Self {
            spec: spec.clone(),
            program,
            protocol,
            exe,
            rt_root,
            ro_dir,
            home,
            tmp,
            config,
            workspace,
            install_root,
            proxy_secret,
            key_file,
            git_config,
            skills,
            external_env,
            external_secrets,
            role_mcp_servers,
            redactor,
            mcp_state,
            mcp_socket,
            mcp_cookie,
            _mcp_child: mcp_child,
            _git_proxy: git_proxy,
            _model_proxy: Some(model_proxy),
            model_url,
            model_catalog,
            driver: None,
            exit_after_turn: false,
        };
        host.ensure_driver()?;
        Ok(host)
    }

    fn ensure_driver(&mut self) -> Result<(), String> {
        if let Some(driver) = self.driver.as_mut()
            && driver.is_alive()
        {
            return Ok(());
        }
        self.recycle_driver();
        let driver: Box<dyn ResidentDriver> = match self.program {
            Program::Dsh => Box::new(DshSdkDriver::spawn(self)?),
            Program::Pi => Box::new(PiRpcDriver::spawn(self)?),
            Program::Codex => Box::new(CodexAppServerDriver::spawn(self)?),
            Program::Opencode => Box::new(OpencodeServeDriver::spawn(self)?),
            Program::Builtin => {
                return Err("built-in engine does not use resident harness runtime".to_owned());
            }
        };
        self.driver = Some(driver);
        Ok(())
    }

    fn recycle_driver(&mut self) {
        if let Some(mut driver) = self.driver.take() {
            driver.shutdown();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_execute(
        &mut self,
        stream: &mut UnixStream,
        run_id: &str,
        run_dir: &Path,
        prompt: &str,
        timeout: Duration,
        ledger: &Path,
        counter: &Path,
        ctrl_rx: &mpsc::Receiver<ControlTask>,
    ) {
        // Strictly validate that `run_dir`, `ledger`, and `counter` live inside this
        // role's authoritative `<state-root>/<agent>/` tree with zero symlink escapes.
        let validated = match validate_run_paths(&self.spec.runs_root, run_dir, ledger, counter) {
            Ok(paths) => paths,
            Err(reason) => {
                let _ = send_frame(stream, &RuntimeFrame::Error { message: reason });
                return;
            }
        };
        if let Err(error) = self.scrub_ephemeral_turn_state() {
            self.recycle_driver();
            self.exit_after_turn = true;
            let _ = send_frame(
                stream,
                &RuntimeFrame::Error {
                    message: self.redactor.redact(&format!(
                        "pre-turn runtime cleanup failed; turn aborted: {error}"
                    )),
                },
            );
            return;
        }
        // Point the persistent MCP bridge at this exact validated run's ledger/counter
        // using ONLY the immutable `self.spec.permissions` booted by the Engine.
        if let Some(state_dir) = self.mcp_state.as_deref() {
            let ptr = ActiveRunPointer {
                run_dir: validated.0,
                ledger: validated.1,
                counter: validated.2,
                permissions: self.spec.permissions.clone(),
            };
            if let Err(e) = ptr.write(state_dir) {
                let _ = send_frame(
                    stream,
                    &RuntimeFrame::Error {
                        message: format!("cannot switch MCP active run: {e}"),
                    },
                );
                return;
            }
        }
        if let Err(e) = self.ensure_driver() {
            let _ = send_frame(
                stream,
                &RuntimeFrame::Error {
                    message: self.redactor.redact(&e),
                },
            );
            return;
        }
        let redactor = self.redactor.clone();
        let result = match self.driver.as_mut() {
            Some(driver) => {
                driver.run_ephemeral_turn(run_id, prompt, timeout, &redactor, stream, ctrl_rx)
            }
            None => Err("resident harness driver unavailable".to_owned()),
        };
        if result.is_err() {
            self.recycle_driver();
        }
        if let Err(error) = self.scrub_ephemeral_turn_state() {
            self.recycle_driver();
            self.exit_after_turn = true;
            let _ = send_frame(
                stream,
                &RuntimeFrame::Stderr {
                    line: self.redactor.redact(&format!(
                        "post-turn runtime cleanup failed; runtime will be replaced: {error}"
                    )),
                },
            );
        }
        match result {
            Ok(outcome) => {
                let _ = send_frame(
                    stream,
                    &RuntimeFrame::Done {
                        exit_code: outcome.exit_code,
                        interrupted: outcome.interrupted,
                    },
                );
            }
            Err(e) => {
                let _ = send_frame(
                    stream,
                    &RuntimeFrame::Error {
                        message: self.redactor.redact(&e),
                    },
                );
            }
        }
    }

    fn shutdown(&mut self) {
        self.recycle_driver();
    }

    fn base_confined_command(
        &self,
        spec_name: &str,
        program_path: &Path,
        args: &[String],
        extra_env: &[(String, String)],
        extra_write: &[&Path],
    ) -> Result<Command, String> {
        let mut read_paths = vec![
            self.install_root.display().to_string(),
            self.ro_dir.display().to_string(),
        ];
        if let Some(exe_parent) = self.exe.parent() {
            read_paths.push(exe_parent.display().to_string());
        }
        if let Some(sock_parent) = self.mcp_socket.as_ref().and_then(|s| s.parent()) {
            read_paths.push(sock_parent.display().to_string());
        }
        // Grant ONLY leaf directories directly under non-writable `self.rt_root`
        // (`home`, `tmp`, `xdg`, and the program's own state leaf) — NEVER `rt_root`
        // itself — so a confined harness can never rmdir/replace any of them with a symlink.
        let mut write_paths = vec![
            self.home.display().to_string(),
            self.tmp.display().to_string(),
            self.config.display().to_string(),
        ];
        for dir in extra_write {
            write_paths.push(dir.display().to_string());
        }
        let spec_file = self.ro_dir.join(spec_name);
        write_json_under(
            &self.rt_root,
            &spec_file,
            &json!({
                "workspace": self.workspace.display().to_string(),
                "workspace_read_only": self.spec.workspace_read_only,
                "program": program_path.display().to_string(),
                "args": args,
                "read": read_paths,
                "write": write_paths,
            }),
        )?;
        let mut cmd = Command::new(&self.exe);
        cmd.arg("--confined-program")
            .arg(&spec_file)
            .current_dir(&self.workspace);
        cmd.env_clear();
        for (k, v) in crate::confinement::safe_environment(std::env::vars_os()) {
            cmd.env(k, v);
        }
        cmd.env("HOME", &self.home)
            .env("TMPDIR", &self.tmp)
            .env("XDG_CONFIG_HOME", self.config.join("config"))
            .env("XDG_DATA_HOME", self.config.join("data"))
            .env("XDG_STATE_HOME", self.config.join("state"))
            .env("XDG_CACHE_HOME", self.config.join("cache"))
            .env("XDG_RUNTIME_DIR", self.config.join("run"))
            .env("GIT_CONFIG_GLOBAL", &self.git_config)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GEWU_AGENT", &self.spec.agent)
            .env("GEWU_WORKSPACE", &self.workspace);
        if self.spec.workspace_read_only {
            cmd.env("GIT_OPTIONAL_LOCKS", "0");
        }
        for (k, v) in &self.external_env {
            crate::engine::settings::validate_external_env_key(k)?;
            cmd.env(k, v);
        }
        for (k, secret) in &self.external_secrets {
            crate::engine::settings::validate_external_env_key(k)?;
            cmd.env(k, secret.expose());
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        Ok(cmd)
    }
}

/// Validate that `run_dir` is a real non-symlink directory beneath `runs_root`, and
/// that `ledger` and `counter` live directly under `<run_dir>/mcp-state/` without
/// any symlink traversal.
fn validate_run_paths(
    runs_root: &Path,
    run_dir: &Path,
    ledger: &Path,
    counter: &Path,
) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    let canon_root = fs::canonicalize(runs_root)
        .map_err(|e| format!("role runs_root cannot be resolved: {e}"))?;
    let run_meta = fs::symlink_metadata(run_dir)
        .map_err(|e| format!("run_dir cannot be inspected: {e}"))?;
    if run_meta.file_type().is_symlink() || !run_meta.file_type().is_dir() {
        return Err("run_dir must be a regular directory (not a symlink)".to_owned());
    }
    let canon_run =
        fs::canonicalize(run_dir).map_err(|e| format!("run_dir cannot be resolved: {e}"))?;
    if !canon_run.starts_with(&canon_root) || canon_run == canon_root {
        return Err("run_dir resolves outside this role's state directory".to_owned());
    }
    let expected_mcp_state = canon_run.join("mcp-state");
    let mcp_meta = fs::symlink_metadata(&expected_mcp_state)
        .map_err(|e| format!("run mcp-state cannot be inspected: {e}"))?;
    if mcp_meta.file_type().is_symlink() || !mcp_meta.file_type().is_dir() {
        return Err("run mcp-state must be a regular directory".to_owned());
    }
    let canon_mcp = fs::canonicalize(&expected_mcp_state)
        .map_err(|e| format!("run mcp-state cannot be resolved: {e}"))?;
    if !canon_mcp.starts_with(&canon_run) {
        return Err("run mcp-state resolves outside run_dir".to_owned());
    }
    let check_child = |p: &Path, expected_name: &str| -> Result<PathBuf, String> {
        let parent = p
            .parent()
            .ok_or_else(|| format!("{} has no parent", p.display()))?;
        let canon_parent = fs::canonicalize(parent)
            .map_err(|e| format!("{} parent cannot be resolved: {e}", p.display()))?;
        if canon_parent != canon_mcp {
            return Err(format!(
                "{} must live directly inside <run_dir>/mcp-state",
                p.display()
            ));
        }
        if p.file_name().and_then(|n| n.to_str()) != Some(expected_name) {
            return Err(format!("unexpected MCP state filename {}", p.display()));
        }
        if let Ok(meta) = fs::symlink_metadata(p)
            && meta.file_type().is_symlink()
        {
            return Err(format!("{} must not be a symlink", p.display()));
        }
        Ok(canon_mcp.join(expected_name))
    };
    let clean_ledger = check_child(ledger, "calls.jsonl")?;
    let clean_counter = check_child(counter, "writes")?;
    Ok((canon_run, clean_ledger, clean_counter))
}

// ============================================================================
// 1. DeepSeek Harness (`dsh --profile sdk`) Resident Driver
// ============================================================================

struct DshBridgeConn {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl DshBridgeConn {
    fn connect_and_handshake(sock_path: &Path, nonce: &str) -> Result<Self, String> {
        let deadline = Instant::now() + Duration::from_secs(4);
        let stream = loop {
            if sock_path.exists()
                && let Ok(s) = connect_unix_safe(sock_path)
            {
                break s;
            }
            if Instant::now() >= deadline {
                return Err("DSH steer bridge socket did not become ready".to_owned());
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let reader_stream = stream
            .try_clone()
            .map_err(|e| format!("DSH steer bridge clone failed: {e}"))?;
        let mut conn = Self {
            stream,
            reader: BufReader::new(reader_stream),
        };
        let resp = conn.call(&json!({ "op": "hello", "nonce": nonce }))?;
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("handshake rejected");
            return Err(format!("DSH steer bridge handshake failed: {err}"));
        }
        Ok(conn)
    }

    fn call(&mut self, req: &Value) -> Result<Value, String> {
        writeln!(self.stream, "{req}")
            .and_then(|()| self.stream.flush())
            .map_err(|e| format!("DSH steer bridge write failed: {e}"))?;
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .map_err(|e| format!("DSH steer bridge read failed: {e}"))?;
        if n == 0 {
            return Err("DSH steer bridge closed unexpectedly".to_owned());
        }
        serde_json::from_str(line.trim())
            .map_err(|e| format!("DSH steer bridge invalid JSON: {e}"))
    }
}

struct FileRemoveGuard(PathBuf);
impl Drop for FileRemoveGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

const DSH_STEER_BRIDGE_MJS: &str = r#"import net from "node:net";
import fs from "node:fs";
import crypto from "node:crypto";

export const name = "gewu-steer-bridge";
export const inject = ["agents"];

function makeUserMessage(text) {
  return {
    id: `msg_${crypto.randomUUID()}`,
    role: "user",
    content: [{ type: "text", text }],
    createdAt: new Date().toISOString(),
    source: { kind: "user" },
  };
}

function findAgent(agents, sessionId) {
  const direct = agents.get?.(sessionId);
  if (direct && String(direct.session?.id ?? "") === sessionId) return direct;
  if (typeof agents.values === "function") {
    for (const a of agents.values()) {
      if (String(a.session?.id ?? "") === sessionId) return a;
    }
  }
  if (typeof agents.list === "function") {
    for (const a of agents.list()) {
      if (String(a.session?.id ?? "") === sessionId) return a;
    }
  }
  return direct ?? null;
}

function timingSafeEq(a, b) {
  const ba = Buffer.from(String(a));
  const bb = Buffer.from(String(b));
  if (ba.length !== bb.length) return false;
  return crypto.timingSafeEqual(ba, bb);
}

export function apply(ctx, config) {
  const socketPath = config?.socketPath;
  const noncePath = config?.noncePath;
  if (!socketPath || !noncePath) return;
  let expectedNonce = "";
  try {
    expectedNonce = fs.readFileSync(noncePath, "utf8").trim();
  } catch {
    return;
  }
  if (!expectedNonce) return;
  try { fs.unlinkSync(socketPath); } catch {}
  let authedConn = null;
  const pendingConns = new Set();
  const server = net.createServer((conn) => {
    if (authedConn) {
      conn.destroy();
      return;
    }
    pendingConns.add(conn);
    conn.on("close", () => pendingConns.delete(conn));
    conn.on("error", () => pendingConns.delete(conn));
    let buf = "";
    let authed = false;
    conn.setEncoding("utf8");
    conn.on("data", (chunk) => {
      buf += chunk;
      while (true) {
        const nl = buf.indexOf("\n");
        if (nl < 0) break;
        const line = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        if (!line) continue;
        let req;
        try {
          req = JSON.parse(line);
        } catch {
          conn.end(JSON.stringify({ ok: false, error: "invalid_json" }) + "\n");
          return;
        }
        if (!authed) {
          if (authedConn) {
            conn.destroy();
            return;
          }
          if (req.op !== "hello" || !timingSafeEq(req.nonce ?? "", expectedNonce)) {
            conn.end(JSON.stringify({ ok: false, error: "unauthorized" }) + "\n");
            conn.destroy();
            return;
          }
          authed = true;
          authedConn = conn;
          pendingConns.delete(conn);
          for (const other of pendingConns) {
            try { other.destroy(); } catch {}
          }
          pendingConns.clear();
          // Zero-residue: stop listening and unlink socket before any turn starts.
          try { server.close(); } catch {}
          try { fs.unlinkSync(socketPath); } catch {}
          conn.write(JSON.stringify({ ok: true, status: "ready" }) + "\n");
          continue;
        }
        if (conn !== authedConn) {
          conn.destroy();
          return;
        }
        let resp;
        try {
          const agent = findAgent(ctx.agents, String(req.sessionId ?? ""));
          if (!agent) {
            resp = { ok: false, error: "session_not_found" };
          } else if (req.op === "steer") {
            if (agent.status === "idle") {
              resp = { ok: false, error: "agent_idle" };
            } else {
              const msg = makeUserMessage(String(req.text ?? ""));
              agent.steer(msg);
              resp = { ok: true, op: "steer", status: agent.status, messageId: msg.id };
            }
          } else if (req.op === "cancel") {
            agent.cancel({ kind: "user" }, { keepInbox: false });
            resp = { ok: true, op: "cancel", status: agent.status };
          } else {
            resp = { ok: false, error: "unknown_op" };
          }
        } catch (err) {
          resp = { ok: false, error: String(err?.message ?? err) };
        }
        conn.write(JSON.stringify(resp) + "\n");
      }
    });
  });
  server.listen(socketPath, () => {
    try { fs.chmodSync(socketPath, 0o600); } catch {}
  });
  ctx.on("dispose", () => {
    try { authedConn?.destroy(); } catch {}
    try { server.close(); } catch {}
    try { fs.unlinkSync(socketPath); } catch {}
  });
}
"#;

struct DshSdkDriver {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<(bool, String)>,
    bridge: Option<DshBridgeConn>,
    bridge_error: Option<String>,
    next_id: u64,
}

/// Shared DSH bounded attachment limits used by both resident and one-shot launches.
pub(crate) const DSH_MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub(crate) const DSH_MAX_IMAGES_PER_MESSAGE: u64 = 8;
pub(crate) const DSH_MAX_MESSAGE_IMAGE_BYTES: u64 = 24 * 1024 * 1024;

/// Shared YAML `models[].input` modality array for DSH `llm-pi-ai`.
pub(crate) fn dsh_model_input_yaml(vision: bool) -> &'static str {
    if vision { "['text', 'image']" } else { "['text']" }
}

pub(crate) fn codex_mcp_only_feature_flags(mcp_only: bool) -> &'static str {
    if mcp_only {
        "shell_tool = false\nunified_exec = false\nview_image = false\n"
    } else {
        ""
    }
}

pub(crate) fn apply_opencode_tool_policy(
    config: &mut Value,
    mcp_only: bool,
    role_servers: &[ExternalMcpServer],
) {
    if !mcp_only {
        return;
    }
    config["permission"] = json!({
        "bash": "deny",
        "edit": "deny",
        "write": "deny",
        "webfetch": "deny",
        "question": "deny"
    });
    let mut tools = json!({"*": false, "gewu_forgejo_*": true});
    for server in role_servers {
        tools[format!("{}_*", server.name)] = Value::Bool(true);
    }
    config["tools"] = tools;
    if let Some(servers) = config.get_mut("mcp").and_then(Value::as_object_mut) {
        for server in servers.values_mut() {
            server["codemode"] = Value::Bool(false);
        }
    }
}

pub(crate) fn dsh_hardening_overlay(mcp_only: bool) -> String {
    let mut overlay = String::new();
    for plugin in [
        "session-persistence-jsonl",
        "session-projection-cache",
        "session-checkpoint-policy",
    ] {
        overlay.push_str(&format!("- id: {plugin}\n  disabled: true\n"));
    }
    if mcp_only {
        for plugin in [
            "tool-bash",
            "tool-pwsh",
            "tool-jobs",
            "tool-fs",
            "tool-fs-search",
            "tool-working-directory",
            "tool-workflow",
            "tool-office",
            "tool-web",
            "tool-subagent",
            "tool-subagent-fork",
            "tool-subagent-control",
            "tool-agent-team",
            "agent-team",
        ] {
            overlay.push_str(&format!("- id: {plugin}\n  disabled: true\n"));
        }
    }
    overlay
}

/// Shared JSON `input_modalities` array for Codex `model-catalog.json`.
pub(crate) fn codex_input_modalities(vision: bool) -> Value {
    if vision {
        json!(["text", "image"])
    } else {
        json!(["text"])
    }
}

/// Render the DSH `attachment-local` overlay YAML fragment, installing the
/// read-only Landlock-bounded `gewu-attachment-local.mjs` plugin into `ro_dir`
/// whenever the pinned upstream `@deepseek-ai/dsh-attachment-local` module is
/// present under `install_root`. Shared by resident and one-shot DSH launches.
pub(crate) fn dsh_attachment_overlay(
    ro_dir: &Path,
    rt_root: Option<&Path>,
    install_root: &Path,
) -> Result<String, String> {
    let attachment_local_entry =
        install_root.join("node_modules/@deepseek-ai/dsh-attachment-local/lib/index.js");
    if attachment_local_entry.is_file() {
        let plugin_path = ro_dir.join("gewu-attachment-local.mjs");
        let plugin_src = render_dsh_confined_attachment_plugin(&attachment_local_entry);
        match rt_root {
            Some(root) => {
                crate::mode::write_private_nofollow_under(root, &plugin_path, plugin_src.as_bytes())
            }
            None => crate::mode::write_private_nofollow(&plugin_path, plugin_src.as_bytes()),
        }
        .map_err(|e| format!("DSH confined attachment plugin cannot be written: {e}"))?;
        Ok(format!(
            "- id: attachment-local\n  disabled: true\n- insert:\n    - id: gewu-attachment-local\n      name: {}\n      config:\n        maxImageBytes: {}\n        maxImagesPerMessage: {}\n        maxMessageImageBytes: {}\n",
            yaml_esc(&plugin_path.display().to_string()),
            DSH_MAX_IMAGE_BYTES,
            DSH_MAX_IMAGES_PER_MESSAGE,
            DSH_MAX_MESSAGE_IMAGE_BYTES,
        ))
    } else {
        Ok(format!(
            "- id: attachment-local\n  config:\n    maxImageBytes: {}\n    maxImagesPerMessage: {}\n    maxMessageImageBytes: {}\n",
            DSH_MAX_IMAGE_BYTES,
            DSH_MAX_IMAGES_PER_MESSAGE,
            DSH_MAX_MESSAGE_IMAGE_BYTES,
        ))
    }
}

/// Build a read-only Cordis plugin that extends DSH's `LocalAttachmentStore`
/// while bounding directory `fsync` strictly inside `DSH_HOME`.
///
/// Upstream `@deepseek-ai/dsh-attachment-local` walks ancestors all the way up
/// to `/` calling `open(dir, O_RDONLY)` + `fsync()`, which fails with `EACCES`
/// under strict Landlock confinement because neither `<rt_root>`, `/tmp`, nor
/// `/` is ever granted `ReadDir` access. Extending `LocalAttachmentStore`
/// preserves all upstream image decoding, normalization (`2048×2048` / `4 MiB`),
/// compression concurrency limits, UTF-8 byte leaf truncation, pixel/byte caps,
/// and read/cache semantics without weakening Landlock.
pub fn render_dsh_confined_attachment_plugin(entry_path: &Path) -> String {
    let entry_json =
        serde_json::to_string(&entry_path.display().to_string()).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        r#"import {{ createHash, randomUUID }} from "node:crypto";
import {{ constants, createReadStream }} from "node:fs";
import {{ chmod, link, mkdir, open, unlink }} from "node:fs/promises";
import {{ dirname, join, resolve }} from "node:path";
import {{ pathToFileURL }} from "node:url";

const upstream = await import(pathToFileURL({entry_json}).href);
const LocalAttachmentStore = upstream.default;
const {{ prepareImageFile }} = upstream;

const ID_RE = /^sha256:([a-f0-9]{{64}})$/;
const WIN_DEV = /^(?:con|prn|aux|nul|com[1-9]|lpt[1-9])$/iu;

function makeAttachmentError(message, code, cause) {{
  const err = new Error(message, cause !== undefined ? {{ cause }} : undefined);
  err.name = "AttachmentError";
  err.code = code;
  return err;
}}

async function syncDir(dir) {{
  const h = await open(dir, constants.O_RDONLY);
  try {{
    await h.sync();
  }} finally {{
    await h.close();
  }}
}}

async function ensureWithinBoundary(targetPath, boundaryPath) {{
  const target = resolve(targetPath);
  const stop = resolve(boundaryPath);
  await mkdir(target, {{ recursive: true, mode: 0o700 }});
  await chmod(target, 0o700);
  let level = target;
  while (level !== stop) {{
    const parent = dirname(level);
    if (parent === level) break;
    await syncDir(parent);
    level = parent;
  }}
}}

async function digestFile(filePath) {{
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(filePath)) hash.update(chunk);
  return hash.digest("hex");
}}

async function publishWithinRoot(root, target, chunks, expectedSha, signal) {{
  const dshHome = dirname(dirname(resolve(root)));
  const staging = join(root, "tmp");
  await ensureWithinBoundary(staging, dshHome);
  const tmp = join(staging, randomUUID());
  let handle;
  let sha256;
  let bytes = 0;
  try {{
    handle = await open(tmp, constants.O_CREAT | constants.O_EXCL | constants.O_WRONLY, 0o600);
    const hash = createHash("sha256");
    for await (const chunk of chunks) {{
      signal?.throwIfAborted();
      await handle.writeFile(chunk);
      hash.update(chunk);
      bytes += chunk.byteLength;
    }}
    signal?.throwIfAborted();
    await handle.sync();
    await handle.close();
    handle = undefined;
    sha256 = hash.digest("hex");
    if (expectedSha && sha256 !== expectedSha) {{
      throw makeAttachmentError("Attachment bytes do not match their publication digest.", "ATTACHMENT_CORRUPT");
    }}
    const finalTarget = typeof target === "function" ? target(sha256) : target;
    const parent = dirname(finalTarget);
    await ensureWithinBoundary(parent, dshHome);
    try {{
      await link(tmp, finalTarget);
    }} catch (err) {{
      if (err?.code !== "EEXIST") throw err;
      if ((await digestFile(finalTarget)) !== sha256) {{
        throw makeAttachmentError("Stored attachment failed integrity verification.", "ATTACHMENT_CORRUPT");
      }}
    }}
    await unlink(tmp).catch(() => {{}});
    await chmod(finalTarget, 0o400);
    const stop = resolve(root);
    for (let level = parent; level !== stop; level = dirname(level)) {{
      await syncDir(level);
      if (dirname(level) === level) break;
    }}
    return {{ sha256, bytes, target: finalTarget }};
  }} catch (err) {{
    if (handle !== undefined) await handle.close().catch(() => {{}});
    await unlink(tmp).catch(() => {{}});
    if (err?.name === "AttachmentError" || signal?.aborted === true) throw err;
    throw makeAttachmentError("Unable to persist attachment.", "ATTACHMENT_WRITE_FAILED", err);
  }}
}}

async function linkAliasWithinRoot(root, source, aliasPath, expectedSha) {{
  const dshHome = dirname(dirname(resolve(root)));
  const parent = dirname(aliasPath);
  try {{
    await ensureWithinBoundary(parent, dshHome);
    try {{
      await link(source, aliasPath);
    }} catch (err) {{
      if (err?.code !== "EEXIST") throw err;
      if ((await digestFile(aliasPath)) !== expectedSha) {{
        throw makeAttachmentError("Stored attachment failed integrity verification.", "ATTACHMENT_CORRUPT");
      }}
    }}
    await chmod(aliasPath, 0o400);
    const stop = resolve(root);
    for (let level = parent; level !== stop; level = dirname(level)) {{
      await syncDir(level);
      if (dirname(level) === level) break;
    }}
  }} catch (err) {{
    if (err?.name === "AttachmentError") throw err;
    throw makeAttachmentError("Unable to persist attachment.", "ATTACHMENT_WRITE_FAILED", err);
  }}
}}

function utf8Prefix(value, maxBytes) {{
  let bytes = 0;
  let prefix = "";
  for (const ch of Buffer.from(value).toString("utf8")) {{
    const chBytes = Buffer.byteLength(ch);
    if (bytes + chBytes > maxBytes) break;
    prefix += ch;
    bytes += chBytes;
  }}
  return prefix;
}}

function safeLeaf(value) {{
  if (value === undefined) return "file";
  const leaf = value.slice(Math.max(value.lastIndexOf("/"), value.lastIndexOf("\\")) + 1);
  let clean = leaf
    .replace(/[\u0000-\u001f\u007f]/g, "")
    .replace(/[<>:"|?*]/g, "_")
    .trim()
    .replace(/[. ]+$/u, "");
  const dot = clean.indexOf(".");
  const stem = (dot < 0 ? clean : clean.slice(0, dot)).replace(/[. ]+$/u, "");
  if (WIN_DEV.test(stem)) clean = `_${{clean}}`;
  clean = utf8Prefix(clean, 255).replace(/[. ]+$/u, "");
  return clean === "" || clean === "." || clean === ".." ? "file" : clean;
}}

export default class GewuConfinedAttachmentStore extends LocalAttachmentStore {{
  runWithCompression(task) {{
    if (this.compression && typeof this.compression.run === "function") {{
      return this.compression.run(task);
    }}
    return task();
  }}

  async saveImage(input) {{
    const prepared = await this.runWithCompression(() =>
      prepareImageFile(input, this.imageLimits, this.normalizationPolicy),
    );
    const sha = ID_RE.exec(String(prepared.ref.attachmentId))?.[1];
    if (!sha) throw makeAttachmentError("Attachment reference is invalid.", "INVALID_ATTACHMENT_REF");
    const target = join(this.root, "objects", sha.slice(0, 2), sha);
    await publishWithinRoot(this.root, target, [prepared.data], sha);
    return prepared.ref;
  }}

  async saveImages(inputs) {{
    this.validateImageBatch(inputs);
    const prepared = await Promise.all(
      inputs.map((input) =>
        this.runWithCompression(() =>
          prepareImageFile(input, this.imageLimits, this.normalizationPolicy),
        ),
      ),
    );
    const refs = [];
    for (const item of prepared) {{
      const sha = ID_RE.exec(String(item.ref.attachmentId))?.[1];
      if (!sha) throw makeAttachmentError("Attachment reference is invalid.", "INVALID_ATTACHMENT_REF");
      const target = join(this.root, "objects", sha.slice(0, 2), sha);
      await publishWithinRoot(this.root, target, [item.data], sha);
      refs.push(item.ref);
    }}
    return refs;
  }}

  async saveFile(input) {{
    const sha256 = createHash("sha256").update(input.data).digest("hex");
    const name = safeLeaf(input.name);
    const objectPath = join(this.root, "file-objects", sha256.slice(0, 2), sha256);
    const aliasPath = join(this.root, "files", sha256.slice(0, 2), sha256, name);
    await publishWithinRoot(this.root, objectPath, [input.data], sha256);
    await linkAliasWithinRoot(this.root, objectPath, aliasPath, sha256);
    return {{ attachmentId: `sha256:${{sha256}}`, name, bytes: input.data.byteLength }};
  }}

  async saveFileStream(input) {{
    const name = safeLeaf(input.name);
    const stored = await publishWithinRoot(
      this.root,
      (sha) => join(this.root, "file-objects", sha.slice(0, 2), sha),
      input.data,
      null,
      input.signal,
    );
    input.signal?.throwIfAborted();
    const aliasPath = join(this.root, "files", stored.sha256.slice(0, 2), stored.sha256, name);
    await linkAliasWithinRoot(this.root, stored.target, aliasPath, stored.sha256);
    input.signal?.throwIfAborted();
    return {{ attachmentId: `sha256:${{stored.sha256}}`, name, bytes: stored.bytes }};
  }}
}}
"#
    )
}

impl DshSdkDriver {
    fn spawn(host: &RoleRuntimeHost) -> Result<Self, String> {
        let dir = host.rt_root.join("dsh");
        crate::mode::ensure_dir_nofollow_under(&host.rt_root, &dir)
            .map_err(|e| format!("{} cannot be created: {e}", dir.display()))?;
        let api = match host.protocol {
            Protocol::ChatCompletions => "openai-completions",
            Protocol::Responses => "openai-responses",
            Protocol::AnthropicMessages => "anthropic-messages",
        };
        let (request_ms, retry_delay_ms) = launch_budget(host.spec.timeout_secs);
        let dsh_input = dsh_model_input_yaml(host.spec.vision);
        let attachment_overlay =
            dsh_attachment_overlay(&host.ro_dir, Some(&host.rt_root), &host.install_root)?;
        let mut overlay = format!(
            "- id: agent-default-model\n  config:\n    provider: gewu\n    model: {}\n- id: llm-pi-ai\n  config:\n    providers:\n      gewu:\n        apiKeyEnv: GEWU_NATIVE_KEY\n        api: {}\n        baseURL: {}\n        timeoutMs: {}\n        streamIdleTimeoutMs: {}\n        retryPolicy:\n          mode: normal\n          maxRetries: 2\n          backoff:\n            initialDelayMs: {}\n            maxDelayMs: {}\n        models:\n          - id: {}\n            input: {}\n{}- id: session-title-llm\n  disabled: true\n- id: tool-ask-user\n  disabled: true\n- id: user-questions\n  disabled: true\n- id: present\n  disabled: true\n- id: tool-schedule\n  disabled: true\n- id: schedule\n  disabled: true\n- id: tool-plugin-manager\n  disabled: true\n",
            yaml_esc(&host.spec.model),
            yaml_esc(api),
            yaml_esc(host.model_url.as_deref().unwrap_or(&host.spec.base_url)),
            request_ms,
            request_ms,
            retry_delay_ms,
            retry_delay_ms.saturating_mul(4),
            yaml_esc(&host.spec.model),
            dsh_input,
            attachment_overlay,
        );
        overlay.insert_str(
            0,
            &dsh_hardening_overlay(host.spec.tool_profile == "mcp-only"),
        );
        if let Some(socket) = host.mcp_socket.as_ref() {
            let exe_str = host.exe.display().to_string();
            let sock_str = socket.display().to_string();
            let mcp_args = match host.mcp_cookie.as_ref() {
                Some(cookie) => format!(
                    "[{}, {}, {}]",
                    yaml_esc("--mcp-forgejo-connect"),
                    yaml_esc(&sock_str),
                    yaml_esc(&cookie.display().to_string()),
                ),
                None => format!(
                    "[{}, {}]",
                    yaml_esc("--mcp-forgejo-connect"),
                    yaml_esc(&sock_str),
                ),
            };
            overlay.push_str(&format!(
                "- insert:\n    - id: gewu-forgejo\n      name: '@deepseek-ai/dsh-mcp-client'\n      config:\n        serverName: gewu_forgejo\n        transport: stdio\n        command: {}\n        args: {}\n        failOnStartupError: true\n",
                yaml_esc(&exe_str),
                mcp_args,
            ));
        }
        if !host.role_mcp_servers.is_empty() {
            overlay.push_str(&role_mcp::render_dsh_overlay_servers(&host.role_mcp_servers));
        }
        // Zero-residue read-only steer bridge plugin: boots once, authenticates via
        // one-shot 256-bit nonce, then closes & unlinks both socket and nonce BEFORE
        // any agent turn starts.
        let bridge_plugin_path = host.ro_dir.join("gewu-steer-bridge.mjs");
        crate::mode::write_private_nofollow_under(
            &host.rt_root,
            &bridge_plugin_path,
            DSH_STEER_BRIDGE_MJS.as_bytes(),
        )
        .map_err(|e| format!("DSH steer bridge plugin cannot be written: {e}"))?;
        let bridge_nonce = crate::mode::random_hex_256()
            .map_err(|e| format!("DSH steer bridge nonce cannot be generated: {e}"))?;
        let bridge_nonce_path = host.ro_dir.join("dsh-bridge.nonce");
        crate::mode::write_private_nofollow_under(
            &host.rt_root,
            &bridge_nonce_path,
            bridge_nonce.as_bytes(),
        )
        .map_err(|e| format!("DSH steer bridge nonce cannot be written: {e}"))?;
        let _nonce_guard = FileRemoveGuard(bridge_nonce_path.clone());
        let bridge_sock_path = dir.join("steer.sock");
        let _ = fs::remove_file(&bridge_sock_path);
        let _sock_guard = FileRemoveGuard(bridge_sock_path.clone());
        overlay.push_str(&format!(
            "- insert:
    - id: gewu-steer-bridge
      name: {}
      config:
        socketPath: {}
        noncePath: {}
",
            yaml_esc(&bridge_plugin_path.display().to_string()),
            yaml_esc(&bridge_sock_path.display().to_string()),
            yaml_esc(&bridge_nonce_path.display().to_string()),
        ));
        // Write overlay.yml into Landlock read-only `ro_dir` (never harness-writable `dir`)
        // and read the per-boot proxy token strictly from supervisor memory.
        let overlay_path = host.ro_dir.join("dsh-overlay.yml");
        crate::mode::write_private_nofollow_under(&host.rt_root, &overlay_path, overlay.as_bytes())
            .map_err(|e| format!("DSH overlay.yml cannot be written: {e}"))?;
        crate::mode::write_private_nofollow_under(
            &host.rt_root,
            dir.join(".env"),
            format!("GEWU_NATIVE_KEY={}\n", host.proxy_secret.expose().trim_end()).as_bytes(),
        )
        .map_err(|e| format!("DSH .env cannot be written: {e}"))?;
        for skill in &host.skills {
            if let Some(name) = skill.file_name() {
                copy_tree_under(&host.rt_root, skill, &dir.join("skills").join(name))?;
            }
        }
        let args = vec![
            "--profile".to_owned(),
            "sdk".to_owned(),
            "--patch".to_owned(),
            overlay_path.display().to_string(),
        ];
        let envs = vec![
            ("DSH_HOME".to_owned(), dir.display().to_string()),
            (
                "DSH_PERMISSION_MODE".to_owned(),
                if host.spec.workspace_read_only {
                    "read-only"
                } else {
                    "workspace-write"
                }
                .to_owned(),
            ),
        ];
        let mut cmd =
            host.base_confined_command("dsh-sdk.json", &host.spec.program, &args, &envs, &[&dir])?;
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("DSH SDK resident server failed to start: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "DSH SDK stdin unavailable".to_owned())?;
        let rx = spawn_stdio_readers(&mut child);
        let mut driver = Self {
            child,
            stdin,
            rx,
            bridge: None,
            bridge_error: None,
            next_id: 1,
        };
        // Perform SDK handshake once (boots Cordis plugins including gewu-steer-bridge).
        let init_id = driver.send_rpc(
            "initialize",
            json!({
                "cwd": host.spec.workspace.display().to_string(),
                "provider": "gewu",
                "model": host.spec.model,
            }),
        )?;
        let mut boot_stderr = Vec::new();
        driver.wait_rpc_response(init_id, Duration::from_secs(20), None, &mut |ev| {
            if let DshWaitEvent::Msg(RpcSideMsg::Stderr(line)) = ev {
                boot_stderr.push(line.to_owned());
            }
        })?;
        // Connect once to the boot-time bridge socket, complete hello/nonce handshake,
        // and immediately drop guards so both socket and nonce file are unlinked before
        // any turn can ever execute.
        match DshBridgeConn::connect_and_handshake(&bridge_sock_path, &bridge_nonce) {
            Ok(conn) => driver.bridge = Some(conn),
            Err(err) => {
                driver.bridge_error = Some(format!(
                    "{err} (boot stderr: {})",
                    boot_stderr.join(" | ")
                ));
            }
        }
        drop(_nonce_guard);
        drop(_sock_guard);
        Ok(driver)
    }

    fn send_rpc(&mut self, method: &str, params: Value) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{frame}")
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("DSH SDK write failed: {e}"))?;
        Ok(id)
    }

    fn wait_rpc_response(
        &mut self,
        target_id: u64,
        timeout: Duration,
        ctrl_rx: Option<&mpsc::Receiver<ControlTask>>,
        on_event: &mut impl FnMut(DshWaitEvent<'_>),
    ) -> Result<Value, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(rx) = ctrl_rx {
                while let Ok(task) = rx.try_recv() {
                    on_event(DshWaitEvent::Ctrl(&mut self.bridge, task));
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!("DSH SDK request {target_id} timed out"));
            }
            match self.rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
                Ok((true, line)) => {
                    let Ok(val) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if val.get("id").and_then(Value::as_u64) == Some(target_id) {
                        if let Some(err) = val.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("DSH SDK error");
                            return Err(msg.to_owned());
                        }
                        return Ok(val.get("result").cloned().unwrap_or(Value::Null));
                    }
                    if val.get("method").is_some() {
                        on_event(DshWaitEvent::Msg(RpcSideMsg::Notification(&val)));
                    }
                }
                Ok((false, line)) => {
                    on_event(DshWaitEvent::Msg(RpcSideMsg::Stderr(&line)));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !self.is_alive() {
                        return Err("DSH SDK resident process exited unexpectedly".to_owned());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("DSH SDK stdout closed unexpectedly".to_owned());
                }
            }
        }
    }
}

enum RpcSideMsg<'a> {
    Notification(&'a Value),
    Stderr(&'a str),
}

enum DshWaitEvent<'a> {
    Msg(RpcSideMsg<'a>),
    Ctrl(&'a mut Option<DshBridgeConn>, ControlTask),
}

impl ResidentDriver for DshSdkDriver {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn run_ephemeral_turn(
        &mut self,
        run_id: &str,
        prompt: &str,
        timeout: Duration,
        redactor: &Secret,
        stream: &mut UnixStream,
        ctrl_rx: &mpsc::Receiver<ControlTask>,
    ) -> Result<RuntimeTurnOutcome, String> {
        let mut saw_terminal_error = false;
        let mut was_interrupted = false;
        let mut client_broken = false;
        let session_id = run_id.to_owned();

        let prompt_id = self.send_rpc(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "contentBlocks": [{"type": "text", "text": prompt}],
            }),
        )?;

        let handle_msg = |msg: RpcSideMsg<'_>,
                          session_id: &str,
                          redactor: &Secret,
                          stream: &mut UnixStream,
                          client_broken: &mut bool,
                          saw_terminal_error: &mut bool| match msg {
            RpcSideMsg::Notification(val) => {
                for mapped in translate_dsh_sdk_notification(val, session_id) {
                    if mapped.get("type").and_then(Value::as_str) == Some("status")
                        && mapped
                            .get("reason")
                            .and_then(|r| r.get("kind"))
                            .and_then(Value::as_str)
                            != Some("completed")
                    {
                        *saw_terminal_error = true;
                    }
                    let line = redactor.redact(&mapped.to_string());
                    if !send_frame(stream, &RuntimeFrame::Event { line }) {
                        *client_broken = true;
                    }
                }
            }
            RpcSideMsg::Stderr(err_line) => {
                let cleaned = redactor.redact(err_line);
                if !cleaned.trim().is_empty()
                    && !send_frame(stream, &RuntimeFrame::Stderr { line: cleaned })
                {
                    *client_broken = true;
                }
            }
        };

        let bridge_error = self.bridge_error.clone();
        let handle_ctrl = |bridge: &mut Option<DshBridgeConn>,
                           task: ControlTask,
                           session_id: &str,
                           redactor: &Secret,
                           stream: &mut UnixStream,
                           was_interrupted: &mut bool,
                           client_broken: &mut bool| match task {
            ControlTask::Steer {
                run_id: req_run,
                steer_id,
                mode,
                source,
                text,
                reply,
            } => {
                if !req_run.is_empty() && req_run != session_id {
                    let _ = reply.send(Err("run_id mismatch: turn already changed".to_owned()));
                    return;
                }
                let Some(conn) = bridge.as_mut() else {
                    let _ = reply.send(Err(format!("DSH mid-turn steer bridge is unavailable: {}", bridge_error.as_deref().unwrap_or("unknown"))));
                    return;
                };
                let formatted = crate::steer::format_mid_turn_steer(&steer_id, &text, Some(redactor));
                match conn.call(&json!({
                    "op": "steer",
                    "sessionId": session_id,
                    "text": formatted,
                })) {
                    Ok(resp) if resp.get("ok").and_then(Value::as_bool) == Some(true) => {
                        let redacted_text = redactor.redact(&text);
                        if !send_frame(
                            stream,
                            &RuntimeFrame::SteerApplied {
                                steer_id,
                                mode,
                                source,
                                text: redacted_text,
                            },
                        ) {
                            *client_broken = true;
                        }
                        let _ = reply.send(Ok(crate::steer::SteerDelivery::InjectedMidTurn));
                    }
                    Ok(resp) => {
                        let err = resp
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("DSH steer refused");
                        let _ = reply.send(Err(err.to_owned()));
                    }
                    Err(e) => {
                        *bridge = None;
                        let _ = reply.send(Err(e));
                    }
                }
            }
            ControlTask::Interrupt {
                run_id: req_run,
                reply,
            } => {
                if !req_run.is_empty() && req_run != session_id {
                    let _ = reply.send(Err("run_id mismatch: turn already changed".to_owned()));
                    return;
                }
                let Some(conn) = bridge.as_mut() else {
                    let _ = reply.send(Err("DSH cancel bridge is unavailable".to_owned()));
                    return;
                };
                match conn.call(&json!({
                    "op": "cancel",
                    "sessionId": session_id,
                })) {
                    Ok(resp) if resp.get("ok").and_then(Value::as_bool) == Some(true) => {
                        *was_interrupted = true;
                        let _ = reply.send(Ok(()));
                    }
                    Ok(resp) => {
                        let err = resp
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("DSH cancel refused");
                        let _ = reply.send(Err(err.to_owned()));
                    }
                    Err(e) => {
                        *bridge = None;
                        let _ = reply.send(Err(e));
                    }
                }
            }
            ControlTask::Shutdown => {}
        };

        self.wait_rpc_response(
            prompt_id,
            timeout.min(Duration::from_secs(30)),
            Some(ctrl_rx),
            &mut |ev| match ev {
                DshWaitEvent::Msg(msg) => handle_msg(
                    msg,
                    &session_id,
                    redactor,
                    stream,
                    &mut client_broken,
                    &mut saw_terminal_error,
                ),
                DshWaitEvent::Ctrl(bridge, task) => handle_ctrl(
                    bridge,
                    task,
                    &session_id,
                    redactor,
                    stream,
                    &mut was_interrupted,
                    &mut client_broken,
                ),
            },
        )?;
        if client_broken {
            return Err("client disconnected during DSH prompt".to_owned());
        }

        let wait_id = self.send_rpc("session/wait", json!({ "sessionId": session_id }))?;
        self.wait_rpc_response(
            wait_id,
            timeout,
            Some(ctrl_rx),
            &mut |ev| match ev {
                DshWaitEvent::Msg(msg) => handle_msg(
                    msg,
                    &session_id,
                    redactor,
                    stream,
                    &mut client_broken,
                    &mut saw_terminal_error,
                ),
                DshWaitEvent::Ctrl(bridge, task) => handle_ctrl(
                    bridge,
                    task,
                    &session_id,
                    redactor,
                    stream,
                    &mut was_interrupted,
                    &mut client_broken,
                ),
            },
        )?;
        if client_broken {
            return Err("client disconnected during DSH wait".to_owned());
        }
        if was_interrupted {
            return Ok(RuntimeTurnOutcome {
                exit_code: 0,
                interrupted: true,
            });
        }
        Ok(RuntimeTurnOutcome {
            exit_code: if saw_terminal_error { 1 } else { 0 },
            interrupted: false,
        })
    }

    fn shutdown(&mut self) {
        let _ = self.send_rpc("shutdown", json!({}));
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !self.is_alive() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for DshSdkDriver {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Translate one DSH SDK `session.event` JSON-RPC notification into canonical
/// DSH headless JSON events understood by `agent_run/native/outcome.rs`.
pub(crate) fn translate_dsh_sdk_notification(val: &Value, expected_session: &str) -> Vec<Value> {
    if val.get("method").and_then(Value::as_str) != Some("session.event") {
        return Vec::new();
    }
    let Some(params) = val.get("params") else {
        return Vec::new();
    };
    if params.get("sessionId").and_then(Value::as_str) != Some(expected_session) {
        return Vec::new();
    }
    let Some(ev) = params.get("event") else {
        return Vec::new();
    };
    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or_default();
    let data = ev.get("data").unwrap_or(&Value::Null);
    match ev_type {
        "tool/call" => {
            let call_id = data.get("callId").and_then(Value::as_str).unwrap_or_default();
            let name = data.get("name").and_then(Value::as_str).unwrap_or("tool");
            let raw_args = data
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let input: Value = serde_json::from_str(raw_args)
                .unwrap_or_else(|_| Value::String(raw_args.to_owned()));
            vec![json!({
                "type": "tool_call",
                "callId": call_id,
                "tool": name,
                "input": input,
            })]
        }
        "tool/result" => {
            let msg = data.get("message").unwrap_or(&Value::Null);
            let call_id = msg
                .get("toolCallId")
                .or_else(|| msg.get("callId"))
                .or_else(|| data.get("callId"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let is_error = msg.get("isError").and_then(Value::as_bool).unwrap_or(false)
                || data.get("error").is_some();
            let mut text = extract_content_text(msg.get("content"));
            if text.is_empty()
                && let Some(reason) = data
                    .get("error")
                    .and_then(|e| e.get("reason").or_else(|| e.get("name")))
                    .and_then(Value::as_str)
            {
                text = reason.to_owned();
            }
            vec![json!({
                "type": "tool_result",
                "callId": call_id,
                "status": if is_error { "error" } else { "completed" },
                "result": text,
            })]
        }
        "assistant/message" => {
            let msg = data.get("message").unwrap_or(&Value::Null);
            let text = extract_content_text(msg.get("content"));
            if text.trim().is_empty() {
                Vec::new()
            } else {
                vec![json!({
                    "type": "text",
                    "text": text,
                })]
            }
        }
        "turn/end" => {
            let turn = data.get("turn").and_then(Value::as_u64).unwrap_or(1);
            let reason = data.get("reason").cloned().unwrap_or_else(|| json!({"kind": "completed"}));
            vec![json!({
                "type": "status",
                "phase": "turn_end",
                "turn": turn,
                "reason": reason,
            })]
        }
        _ => Vec::new(),
    }
}

fn extract_content_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    let Some(arr) = content.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for item in arr {
        if let Some(t) = item.get("text").and_then(Value::as_str) {
            out.push_str(t);
        }
    }
    out
}

// ============================================================================
// 2. Pi (`pi --mode rpc --no-session`) Resident Driver
// ============================================================================

struct PiRpcDriver {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<(bool, String)>,
}

impl PiRpcDriver {
    fn spawn(host: &RoleRuntimeHost) -> Result<Self, String> {
        let dir = host.rt_root.join("pi");
        crate::mode::ensure_dir_nofollow_under(&host.rt_root, &dir)
            .map_err(|e| format!("{} cannot be created: {e}", dir.display()))?;
        let api = match host.protocol {
            Protocol::ChatCompletions => "openai-completions",
            Protocol::Responses => "openai-responses",
            Protocol::AnthropicMessages => "anthropic-messages",
        };
        let (request_ms, retry_delay_ms) = launch_budget(host.spec.timeout_secs);
        let pi_input = if host.spec.vision {
            json!(["text", "image"])
        } else {
            json!(["text"])
        };
        write_json_under(
            &host.rt_root,
            &dir.join("models.json"),
            &json!({
                "providers": {
                    "gewu": {
                        "baseUrl": host.model_url.as_deref().unwrap_or(&host.spec.base_url),
                        "api": api,
                        "apiKey": format!("!{} --print-native-key {}", host.exe.display(), host.key_file.display()),
                        "models": [{"id": host.spec.model, "name": host.spec.model, "input": pi_input}]
                    }
                }
            }),
        )?;
        write_json_under(
            &host.rt_root,
            &dir.join("settings.json"),
            &json!({
                "httpIdleTimeoutMs": request_ms,
                "retry": { "maxRetries": 2, "baseDelayMs": retry_delay_ms }
            }),
        )?;
        let mut servers = serde_json::Map::new();
        if let Some(socket) = host.mcp_socket.as_ref() {
            let mut mcp_args = vec![
                "--mcp-forgejo-connect".to_owned(),
                socket.display().to_string(),
            ];
            if let Some(cookie) = host.mcp_cookie.as_ref() {
                mcp_args.push(cookie.display().to_string());
            }
            servers.insert(
                "gewu_forgejo".to_owned(),
                json!({
                    "command": host.exe.display().to_string(),
                    "args": mcp_args,
                    "exposure": "direct",
                    "description": "gewu-multiverse Forgejo tools for this agent"
                }),
            );
        }
        role_mcp::insert_pi_servers(&mut servers, &host.role_mcp_servers);
        if !servers.is_empty() {
            write_json_under(
                &host.rt_root,
                &dir.join("mcp.json"),
                &json!({ "mcpServers": servers }),
            )?;
        }

        let mut args = vec![
            "--mode".to_owned(),
            "rpc".to_owned(),
            "--no-session".to_owned(),
            "--provider".to_owned(),
            "gewu".to_owned(),
            "--model".to_owned(),
            host.spec.model.clone(),
        ];
        if host.spec.tool_profile == "mcp-only" {
            args.push("--no-builtin-tools".to_owned());
        }
        let skills_dir = host.ro_dir.join("pi-skills");
        for skill in &host.skills {
            if let Some(name) = skill.file_name() {
                copy_tree_under(&host.rt_root, skill, &skills_dir.join(name))?;
                args.push("--skill".to_owned());
                args.push(skills_dir.join(name).display().to_string());
            }
        }
        let envs = vec![
            ("PI_CODING_AGENT_DIR".to_owned(), dir.display().to_string()),
            ("PI_OFFLINE".to_owned(), "1".to_owned()),
        ];
        let mut cmd =
            host.base_confined_command("pi-rpc.json", &host.spec.program, &args, &envs, &[&dir])?;
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Pi RPC resident process failed to start: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Pi RPC stdin unavailable".to_owned())?;
        let rx = spawn_stdio_readers(&mut child);
        Ok(Self { child, stdin, rx })
    }
}

impl ResidentDriver for PiRpcDriver {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn run_ephemeral_turn(
        &mut self,
        run_id: &str,
        prompt: &str,
        timeout: Duration,
        redactor: &Secret,
        stream: &mut UnixStream,
        ctrl_rx: &mpsc::Receiver<ControlTask>,
    ) -> Result<RuntimeTurnOutcome, String> {
        let deadline = Instant::now() + timeout;
        // 1. Reset to a completely fresh ephemeral session before every wakeup.
        let new_id = format!("new-{run_id}");
        let new_cmd = json!({ "id": new_id, "type": "new_session" });
        writeln!(self.stdin, "{new_cmd}")
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("Pi RPC new_session write failed: {e}"))?;

        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("Pi RPC new_session timed out".to_owned());
            }
            match self.rx.recv_timeout(rem.min(Duration::from_millis(50))) {
                Ok((true, line)) => {
                    let Ok(val) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if val.get("type").and_then(Value::as_str) == Some("response")
                        && val.get("id").and_then(Value::as_str) == Some(new_id.as_str())
                    {
                        if val.get("success").and_then(Value::as_bool) != Some(true) {
                            let err = val
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("new_session failed");
                            return Err(format!("Pi RPC new_session refused: {err}"));
                        }
                        break;
                    }
                }
                Ok((false, line)) => {
                    let cleaned = redactor.redact(&line);
                    if !cleaned.trim().is_empty() {
                        let _ = send_frame(stream, &RuntimeFrame::Stderr { line: cleaned });
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !self.is_alive() {
                        return Err("Pi RPC process exited during new_session".to_owned());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("Pi RPC closed during new_session".to_owned());
                }
            }
        }

        // 2. Dispatch prompt and stream verbatim Pi JSON events until `agent_settled`.
        let prompt_id = format!("prompt-{run_id}");
        let prompt_cmd = json!({
            "id": prompt_id,
            "type": "prompt",
            "message": prompt,
        });
        writeln!(self.stdin, "{prompt_cmd}")
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("Pi RPC prompt write failed: {e}"))?;

        let mut pending_steers: HashMap<String, PendingSteerAck> = HashMap::new();
        let mut pending_interrupt: Option<(String, mpsc::Sender<Result<(), String>>)> = None;
        let mut steer_seq: u64 = 0;
        let mut was_interrupted = false;
        let mut interrupt_deadline: Option<Instant> = None;

        loop {
            while let Ok(task) = ctrl_rx.try_recv() {
                match task {
                    ControlTask::Steer {
                        run_id: req_run,
                        steer_id,
                        mode,
                        source,
                        text,
                        reply,
                    } => {
                        if !req_run.is_empty() && req_run != run_id {
                            let _ =
                                reply.send(Err("run_id mismatch: turn already changed".to_owned()));
                            continue;
                        }
                        steer_seq += 1;
                        let rpc_id = format!("steer-{run_id}-{steer_seq}");
                        let formatted =
                            crate::steer::format_mid_turn_steer(&steer_id, &text, Some(redactor));
                        let cmd = json!({
                            "id": rpc_id,
                            "type": "steer",
                            "message": formatted,
                        });
                        if let Err(e) =
                            writeln!(self.stdin, "{cmd}").and_then(|()| self.stdin.flush())
                        {
                            let _ = reply.send(Err(format!("Pi RPC steer write failed: {e}")));
                        } else {
                            pending_steers.insert(
                                rpc_id,
                                PendingSteerAck {
                                    steer_id,
                                    mode,
                                    source,
                                    redacted_text: redactor.redact(&text),
                                    reply,
                                },
                            );
                        }
                    }
                    ControlTask::Interrupt {
                        run_id: req_run,
                        reply,
                    } => {
                        if !req_run.is_empty() && req_run != run_id {
                            let _ =
                                reply.send(Err("run_id mismatch: turn already changed".to_owned()));
                            continue;
                        }
                        steer_seq += 1;
                        let clear_cmd = json!({
                            "id": format!("clear-{run_id}-{steer_seq}"),
                            "type": "clear_queue",
                        });
                        let abort_id = format!("abort-{run_id}-{steer_seq}");
                        let abort_cmd = json!({
                            "id": abort_id,
                            "type": "abort",
                        });
                        let res = writeln!(self.stdin, "{clear_cmd}")
                            .and_then(|()| writeln!(self.stdin, "{abort_cmd}"))
                            .and_then(|()| self.stdin.flush());
                        match res {
                            Ok(()) => {
                                if let Some((_, prev)) = pending_interrupt.replace((abort_id, reply)) {
                                    let _ = prev.send(Err("superseded by a newer interrupt request".to_owned()));
                                }
                            }
                            Err(e) => {
                                let _ = reply.send(Err(format!("Pi RPC abort write failed: {e}")));
                            }
                        }
                    }
                    ControlTask::Shutdown => {}
                }
            }
            if let Some(id_dl) = interrupt_deadline
                && Instant::now() >= id_dl
            {
                return Err("Pi RPC did not settle after abort".to_owned());
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("Pi RPC turn timed out".to_owned());
            }
            match self.rx.recv_timeout(rem.min(Duration::from_millis(50))) {
                Ok((true, line)) => {
                    let Ok(val) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if val.get("type").and_then(Value::as_str) == Some("response") {
                        let resp_id = val.get("id").and_then(Value::as_str).unwrap_or_default();
                        if resp_id == prompt_id.as_str() {
                            if val.get("success").and_then(Value::as_bool) != Some(true) {
                                let err = val
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("prompt rejected");
                                return Err(format!("Pi RPC prompt failed: {err}"));
                            }
                            if val
                                .get("data")
                                .and_then(|d| d.get("disposition"))
                                .and_then(Value::as_str)
                                == Some("handled")
                            {
                                for (_, pending) in pending_steers.drain() {
                                    let _ = pending.reply.send(Err(
                                        "Pi turn settled before steer was acknowledged".to_owned(),
                                    ));
                                }
                                if let Some((_, reply)) = pending_interrupt.take() {
                                    let _ = reply.send(Err(
                                        "Pi turn settled before abort was acknowledged".to_owned(),
                                    ));
                                }
                                return Ok(RuntimeTurnOutcome {
                                    exit_code: 0,
                                    interrupted: was_interrupted,
                                });
                            }
                            continue;
                        }
                        if pending_interrupt
                            .as_ref()
                            .is_some_and(|(id, _)| id == resp_id)
                            && let Some((_, reply)) = pending_interrupt.take()
                        {
                            if val.get("success").and_then(Value::as_bool) == Some(true) {
                                was_interrupted = true;
                                interrupt_deadline = Some(Instant::now() + Duration::from_secs(6));
                                let _ = reply.send(Ok(()));
                            } else {
                                let err = val
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Pi abort rejected");
                                let _ = reply.send(Err(err.to_owned()));
                            }
                            continue;
                        }
                        if let Some(pending) = pending_steers.remove(resp_id) {
                            if val.get("success").and_then(Value::as_bool) == Some(true) {
                                let _ = send_frame(
                                    stream,
                                    &RuntimeFrame::SteerApplied {
                                        steer_id: pending.steer_id,
                                        mode: pending.mode,
                                        source: pending.source,
                                        text: pending.redacted_text,
                                    },
                                );
                                let _ = pending
                                    .reply
                                    .send(Ok(crate::steer::SteerDelivery::InjectedMidTurn));
                            } else {
                                let err = val
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Pi steer rejected");
                                let _ = pending.reply.send(Err(err.to_owned()));
                            }
                            continue;
                        }
                        continue;
                    }
                    let is_settled =
                        val.get("type").and_then(Value::as_str) == Some("agent_settled");
                    let cleaned = redactor.redact(&line);
                    if !send_frame(stream, &RuntimeFrame::Event { line: cleaned }) {
                        return Err("client disconnected during Pi turn".to_owned());
                    }
                    if is_settled {
                        for (_, pending) in pending_steers.drain() {
                            let _ = pending.reply.send(Err(
                                "Pi turn settled before steer was acknowledged".to_owned(),
                            ));
                        }
                        if let Some((_, reply)) = pending_interrupt.take() {
                            let _ = reply.send(Err(
                                "Pi turn settled before abort was acknowledged".to_owned(),
                            ));
                        }
                        return Ok(RuntimeTurnOutcome {
                            exit_code: 0,
                            interrupted: was_interrupted,
                        });
                    }
                }
                Ok((false, line)) => {
                    let cleaned = redactor.redact(&line);
                    if !cleaned.trim().is_empty()
                        && !send_frame(stream, &RuntimeFrame::Stderr { line: cleaned })
                    {
                        return Err("client disconnected during Pi stderr".to_owned());
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !self.is_alive() {
                        return Err("Pi RPC process exited mid-turn".to_owned());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("Pi RPC closed mid-turn".to_owned());
                }
            }
        }
    }

    fn shutdown(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for PiRpcDriver {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ============================================================================
// 3. Codex (`codex app-server --listen stdio://`) Resident Driver
// ============================================================================

struct CodexAppServerDriver {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<(bool, String)>,
    next_id: u64,
    workspace: String,
    model: String,
    sandbox: String,
}

impl CodexAppServerDriver {
    fn spawn(host: &RoleRuntimeHost) -> Result<Self, String> {
        let dir = host.rt_root.join("codex");
        crate::mode::ensure_dir_nofollow_under(&host.rt_root, &dir)
            .map_err(|e| format!("{} cannot be created: {e}", dir.display()))?;
        let sandbox = if host.spec.codex_sandbox == "full-access" {
            "danger-full-access".to_owned()
        } else if host.spec.workspace_read_only {
            "read-only".to_owned()
        } else {
            "workspace-write".to_owned()
        };
        let (request_ms, _) = launch_budget(host.spec.timeout_secs);
        let base_url = host.model_url.as_deref().unwrap_or(&host.spec.base_url);
        let catalog = host
            .model_catalog
            .as_ref()
            .map(|p| format!("model_catalog_json = {}\n", toml_esc(&p.display().to_string())))
            .unwrap_or_default();
        let mut config = format!(
            "{}model = {}\nmodel_provider = \"gewu\"\napproval_policy = \"never\"\nsandbox_mode = {}\nweb_search = \"disabled\"\n\n[sandbox_workspace_write]\nnetwork_access = true\n\n[features]\n{}plugins = false\nrecommended_plugins = false\nmulti_agent = false\ntool_call_mcp_elicitation = false\n\n[model_providers.gewu]\nname = \"gewu\"\nbase_url = {}\nwire_api = \"responses\"\nrequest_max_retries = 2\nstream_max_retries = 2\nstream_idle_timeout_ms = {}\n\n[model_providers.gewu.auth]\ncommand = {}\nargs = [\"--print-native-key\", {}]\n",
            catalog,
            toml_esc(&host.spec.model),
            toml_esc(&sandbox),
            codex_mcp_only_feature_flags(host.spec.tool_profile == "mcp-only"),
            toml_esc(base_url),
            request_ms,
            toml_esc(&host.exe.display().to_string()),
            toml_esc(&host.key_file.display().to_string()),
        );
        if let Some(socket) = host.mcp_socket.as_ref() {
            let mcp_args = match host.mcp_cookie.as_ref() {
                Some(cookie) => format!(
                    "[\"--mcp-forgejo-connect\", {}, {}]",
                    toml_esc(&socket.display().to_string()),
                    toml_esc(&cookie.display().to_string()),
                ),
                None => format!(
                    "[\"--mcp-forgejo-connect\", {}]",
                    toml_esc(&socket.display().to_string()),
                ),
            };
            config.push_str(&format!(
                "\n[mcp_servers.gewu_forgejo]\ncommand = {}\nargs = {}\nrequired = true\nstartup_timeout_sec = 20\ntool_timeout_sec = 120\n",
                toml_esc(&host.exe.display().to_string()),
                mcp_args,
            ));
            for tool in crate::forgejo_tools::allowed_tool_names(&host.spec.permissions) {
                config.push_str(&format!(
                    "\n[mcp_servers.gewu_forgejo.tools.{tool}]\napproval_mode = \"approve\"\n"
                ));
            }
        }
        if !host.role_mcp_servers.is_empty() {
            config.push_str(&role_mcp::render_codex_toml_servers(&host.role_mcp_servers));
        }
        crate::mode::write_private_nofollow_under(&host.rt_root, dir.join("config.toml"), config.as_bytes())
            .map_err(|e| format!("Codex config.toml cannot be written: {e}"))?;
        for skill in &host.skills {
            if let Some(name) = skill.file_name() {
                copy_tree_under(&host.rt_root, skill, &dir.join("skills").join(name))?;
            }
        }
        let args = vec![
            "app-server".to_owned(),
            "--listen".to_owned(),
            "stdio://".to_owned(),
        ];
        let envs = vec![
            ("CODEX_HOME".to_owned(), dir.display().to_string()),
            (
                "RUST_LOG".to_owned(),
                "codex_core=warn,codex_otel=info".to_owned(),
            ),
        ];
        let mut cmd = host.base_confined_command(
            "codex-app-server.json",
            &host.spec.program,
            &args,
            &envs,
            &[&dir],
        )?;
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Codex app-server failed to start: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Codex app-server stdin unavailable".to_owned())?;
        let rx = spawn_stdio_readers(&mut child);
        let mut driver = Self {
            child,
            stdin,
            rx,
            next_id: 1,
            workspace: host.spec.workspace.display().to_string(),
            model: host.spec.model.clone(),
            sandbox,
        };
        let init_id = driver.send_rpc(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "gewu-multiverse",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )?;
        driver.wait_rpc(init_id, Duration::from_secs(20), &mut |_| {})?;
        // Send initialized notification.
        let notif = json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} });
        let _ = writeln!(driver.stdin, "{notif}");
        let _ = driver.stdin.flush();
        Ok(driver)
    }

    fn send_rpc(&mut self, method: &str, params: Value) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{frame}")
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("Codex app-server write failed: {e}"))?;
        Ok(id)
    }

    fn wait_rpc(
        &mut self,
        target_id: u64,
        timeout: Duration,
        on_msg: &mut impl FnMut(RpcSideMsg<'_>),
    ) -> Result<Value, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(format!("Codex app-server request {target_id} timed out"));
            }
            match self.rx.recv_timeout(rem.min(Duration::from_millis(200))) {
                Ok((true, line)) => {
                    let Ok(val) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if val.get("id").and_then(Value::as_u64) == Some(target_id) {
                        if let Some(err) = val.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("Codex app-server error");
                            return Err(msg.to_owned());
                        }
                        return Ok(val.get("result").cloned().unwrap_or(Value::Null));
                    }
                    if val.get("method").is_some() {
                        on_msg(RpcSideMsg::Notification(&val));
                    }
                }
                Ok((false, line)) => on_msg(RpcSideMsg::Stderr(&line)),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !self.is_alive() {
                        return Err("Codex app-server exited unexpectedly".to_owned());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("Codex app-server stdout closed unexpectedly".to_owned());
                }
            }
        }
    }
}

impl ResidentDriver for CodexAppServerDriver {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn run_ephemeral_turn(
        &mut self,
        run_id: &str,
        prompt: &str,
        timeout: Duration,
        redactor: &Secret,
        stream: &mut UnixStream,
        ctrl_rx: &mpsc::Receiver<ControlTask>,
    ) -> Result<RuntimeTurnOutcome, String> {
        let deadline = Instant::now() + timeout;
        let thread_start_id = self.send_rpc(
            "thread/start",
            json!({
                "cwd": self.workspace,
                "model": self.model,
                "modelProvider": "gewu",
                "approvalPolicy": "never",
                "sandbox": self.sandbox,
                "ephemeral": true,
            }),
        )?;
        let thread_res = self.wait_rpc(
            thread_start_id,
            Duration::from_secs(20),
            &mut |msg| {
                if let RpcSideMsg::Stderr(err) = msg {
                    let cleaned = redactor.redact(err);
                    if !cleaned.trim().is_empty() {
                        let _ = send_frame(stream, &RuntimeFrame::Stderr { line: cleaned });
                    }
                }
            },
        )?;
        let thread_id = thread_res
            .get("thread")
            .and_then(|t| t.get("id"))
            .or_else(|| thread_res.get("threadId"))
            .and_then(Value::as_str)
            .ok_or_else(|| "Codex thread/start returned no thread.id".to_owned())?
            .to_owned();

        let turn_start_id = self.send_rpc(
            "turn/start",
            json!({
                "threadId": thread_id,
                "input": [{ "type": "text", "text": prompt }],
            }),
        )?;

        let mut turn_id: Option<String> = None;
        let mut turn_done: Option<i32> = None;
        let mut was_interrupted = false;
        let mut client_broken = false;
        let handle = |msg: RpcSideMsg<'_>,
                      thread_id: &str,
                      redactor: &Secret,
                      stream: &mut UnixStream,
                      turn_id: &mut Option<String>,
                      turn_done: &mut Option<i32>,
                      was_interrupted: bool,
                      client_broken: &mut bool| match msg {
            RpcSideMsg::Notification(val) => {
                if turn_id.is_none()
                    && val.get("method").and_then(Value::as_str) == Some("turn/started")
                    && let Some(tid) = val
                        .get("params")
                        .and_then(|p| p.get("turn"))
                        .and_then(|t| t.get("id"))
                        .and_then(Value::as_str)
                {
                    *turn_id = Some(tid.to_owned());
                }
                // Recognize intentional operator redirect interrupt cleanly without emitting turn.failed.
                if was_interrupted
                    && val.get("method").and_then(Value::as_str) == Some("turn/completed")
                    && val
                        .get("params")
                        .and_then(|p| p.get("turn"))
                        .and_then(|t| t.get("status"))
                        .and_then(Value::as_str)
                        == Some("interrupted")
                {
                    *turn_done = Some(0);
                    return;
                }
                for mapped in translate_codex_v2_notification(val, thread_id) {
                    match mapped.get("type").and_then(Value::as_str) {
                        Some("turn.completed") => *turn_done = Some(0),
                        Some("turn.failed") => *turn_done = Some(1),
                        _ => {}
                    }
                    let cleaned = redactor.redact(&mapped.to_string());
                    if !send_frame(stream, &RuntimeFrame::Event { line: cleaned }) {
                        *client_broken = true;
                    }
                }
            }
            RpcSideMsg::Stderr(err) => {
                let cleaned = redactor.redact(err);
                if !cleaned.trim().is_empty()
                    && !send_frame(stream, &RuntimeFrame::Stderr { line: cleaned })
                {
                    *client_broken = true;
                }
            }
        };

        let turn_res = self.wait_rpc(turn_start_id, Duration::from_secs(20), &mut |msg| {
            handle(
                msg,
                &thread_id,
                redactor,
                stream,
                &mut turn_id,
                &mut turn_done,
                was_interrupted,
                &mut client_broken,
            )
        })?;
        if turn_id.is_none() {
            turn_id = turn_res
                .get("turn")
                .and_then(|t| t.get("id"))
                .or_else(|| turn_res.get("turnId"))
                .and_then(Value::as_str)
                .map(str::to_owned);
        }

        let mut pending_steers: HashMap<u64, PendingSteerAck> = HashMap::new();
        let mut pending_interrupt: Option<(u64, mpsc::Sender<Result<(), String>>)> = None;
        let mut interrupt_deadline: Option<Instant> = None;

        while turn_done.is_none() && !client_broken {
            while let Ok(task) = ctrl_rx.try_recv() {
                match task {
                    ControlTask::Steer {
                        run_id: req_run,
                        steer_id,
                        mode,
                        source,
                        text,
                        reply,
                    } => {
                        if !req_run.is_empty() && req_run != run_id {
                            let _ =
                                reply.send(Err("run_id mismatch: turn already changed".to_owned()));
                            continue;
                        }
                        let Some(tid) = turn_id.clone() else {
                            let _ = reply.send(Err("Codex turn id not yet active".to_owned()));
                            continue;
                        };
                        let formatted =
                            crate::steer::format_mid_turn_steer(&steer_id, &text, Some(redactor));
                        match self.send_rpc(
                            "turn/steer",
                            json!({
                                "threadId": thread_id,
                                "expectedTurnId": tid,
                                "input": [{ "type": "text", "text": formatted }],
                            }),
                        ) {
                            Ok(rpc_id) => {
                                pending_steers.insert(
                                    rpc_id,
                                    PendingSteerAck {
                                        steer_id,
                                        mode,
                                        source,
                                        redacted_text: redactor.redact(&text),
                                        reply,
                                    },
                                );
                            }
                            Err(e) => {
                                let _ = reply.send(Err(e));
                            }
                        }
                    }
                    ControlTask::Interrupt {
                        run_id: req_run,
                        reply,
                    } => {
                        if !req_run.is_empty() && req_run != run_id {
                            let _ =
                                reply.send(Err("run_id mismatch: turn already changed".to_owned()));
                            continue;
                        }
                        let Some(tid) = turn_id.clone() else {
                            let _ = reply.send(Err("Codex turn id not yet active".to_owned()));
                            continue;
                        };
                        match self.send_rpc(
                            "turn/interrupt",
                            json!({
                                "threadId": thread_id,
                                "turnId": tid,
                            }),
                        ) {
                            Ok(rpc_id) => {
                                if let Some((_, prev)) = pending_interrupt.replace((rpc_id, reply)) {
                                    let _ = prev.send(Err("superseded by a newer interrupt request".to_owned()));
                                }
                            }
                            Err(e) => {
                                let _ = reply.send(Err(e));
                            }
                        }
                    }
                    ControlTask::Shutdown => {}
                }
            }
            if let Some(id_dl) = interrupt_deadline
                && Instant::now() >= id_dl
            {
                let _ = self.send_rpc("thread/unsubscribe", json!({ "threadId": thread_id }));
                return Err("Codex app-server did not complete after turn/interrupt".to_owned());
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                let _ = self.send_rpc("thread/unsubscribe", json!({ "threadId": thread_id }));
                return Err("Codex app-server turn timed out".to_owned());
            }
            match self.rx.recv_timeout(rem.min(Duration::from_millis(50))) {
                Ok((true, line)) => {
                    if let Ok(val) = serde_json::from_str::<Value>(&line) {
                        if let Some(rpc_id) = val.get("id").and_then(Value::as_u64)
                            && pending_interrupt
                                .as_ref()
                                .is_some_and(|(id, _)| *id == rpc_id)
                            && let Some((_, reply)) = pending_interrupt.take()
                        {
                            if let Some(err) = val.get("error") {
                                let msg = err
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Codex turn/interrupt refused");
                                let _ = reply.send(Err(msg.to_owned()));
                            } else {
                                was_interrupted = true;
                                interrupt_deadline = Some(Instant::now() + Duration::from_secs(6));
                                let _ = reply.send(Ok(()));
                            }
                            continue;
                        }
                        if let Some(rpc_id) = val.get("id").and_then(Value::as_u64)
                            && let Some(pending) = pending_steers.remove(&rpc_id)
                        {
                            if let Some(err) = val.get("error") {
                                let msg = err
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Codex turn/steer refused");
                                let _ = pending.reply.send(Err(msg.to_owned()));
                            } else {
                                if !send_frame(
                                    stream,
                                    &RuntimeFrame::SteerApplied {
                                        steer_id: pending.steer_id,
                                        mode: pending.mode,
                                        source: pending.source,
                                        text: pending.redacted_text,
                                    },
                                ) {
                                    client_broken = true;
                                }
                                let _ = pending
                                    .reply
                                    .send(Ok(crate::steer::SteerDelivery::InjectedMidTurn));
                            }
                            continue;
                        }
                        if val.get("method").is_some() {
                            handle(
                                RpcSideMsg::Notification(&val),
                                &thread_id,
                                redactor,
                                stream,
                                &mut turn_id,
                                &mut turn_done,
                                was_interrupted,
                                &mut client_broken,
                            );
                        }
                    }
                }
                Ok((false, line)) => {
                    handle(
                        RpcSideMsg::Stderr(&line),
                        &thread_id,
                        redactor,
                        stream,
                        &mut turn_id,
                        &mut turn_done,
                        was_interrupted,
                        &mut client_broken,
                    );
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !self.is_alive() {
                        return Err("Codex app-server exited mid-turn".to_owned());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("Codex app-server stdout closed mid-turn".to_owned());
                }
            }
        }

        for (_, pending) in pending_steers.drain() {
            let _ = pending
                .reply
                .send(Err("Codex turn ended before steer was acknowledged".to_owned()));
        }
        if let Some((_, reply)) = pending_interrupt.take() {
            let _ = reply.send(Err(
                "Codex turn ended before turn/interrupt was acknowledged".to_owned(),
            ));
        }
        // Release ephemeral thread resources cleanly.
        let _ = self.send_rpc("thread/unsubscribe", json!({ "threadId": thread_id }));
        if client_broken {
            return Err("client disconnected during Codex turn".to_owned());
        }
        Ok(RuntimeTurnOutcome {
            exit_code: turn_done.unwrap_or(1),
            interrupted: was_interrupted,
        })
    }

    fn shutdown(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for CodexAppServerDriver {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Translate one Codex `app-server` v2 notification into the canonical Codex JSON
/// event format already handled by `agent_run/native/outcome.rs`.
pub(crate) fn translate_codex_v2_notification(val: &Value, expected_thread: &str) -> Vec<Value> {
    let Some(method) = val.get("method").and_then(Value::as_str) else {
        return Vec::new();
    };
    let Some(params) = val.get("params") else {
        return Vec::new();
    };
    if let Some(tid) = params.get("threadId").and_then(Value::as_str)
        && tid != expected_thread
    {
        return Vec::new();
    }
    match method {
        "item/started" | "item/completed" => {
            let Some(item) = params.get("item") else {
                return Vec::new();
            };
            let ev_type = if method == "item/started" {
                "item.started"
            } else {
                "item.completed"
            };
            let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
            let mapped = match kind {
                "commandExecution" => json!({
                    "type": "command_execution",
                    "id": item.get("id").and_then(Value::as_str).unwrap_or_default(),
                    "command": item.get("command").and_then(Value::as_str).unwrap_or_default(),
                    "exit_code": item.get("exitCode"),
                    "aggregated_output": item.get("aggregatedOutput").and_then(Value::as_str).unwrap_or_default(),
                }),
                "mcpToolCall" => json!({
                    "type": "mcp_tool_call",
                    "id": item.get("id").and_then(Value::as_str).unwrap_or_default(),
                    "tool": item.get("tool").and_then(Value::as_str).unwrap_or("forgejo"),
                    "arguments": item.get("arguments").cloned().unwrap_or(Value::Null),
                    "status": item.get("status").and_then(Value::as_str).unwrap_or_default(),
                    "result": item.get("result").cloned().unwrap_or(Value::Null),
                    "error": item.get("error").cloned().unwrap_or(Value::Null),
                }),
                "fileChange" => json!({
                    "type": "file_change",
                    "id": item.get("id").and_then(Value::as_str).unwrap_or_default(),
                    "status": item.get("status").and_then(Value::as_str).unwrap_or_default(),
                }),
                "agentMessage" => {
                    let text = item
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| extract_content_text(item.get("content")));
                    json!({
                        "type": "agent_message",
                        "id": item.get("id").and_then(Value::as_str).unwrap_or_default(),
                        "text": text,
                    })
                }
                _ => return Vec::new(),
            };
            vec![json!({ "type": ev_type, "item": mapped })]
        }
        "error" => {
            let msg = params
                .get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .and_then(Value::as_str)
                .unwrap_or("Codex app-server error");
            vec![json!({ "type": "error", "message": msg })]
        }
        "turn/completed" => {
            let turn = params.get("turn").unwrap_or(&Value::Null);
            let status = turn
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            if status == "completed" {
                vec![json!({ "type": "turn.completed" })]
            } else {
                let err_msg = turn
                    .get("error")
                    .and_then(|e| e.get("message").or(Some(e)))
                    .and_then(Value::as_str)
                    .unwrap_or("the native turn failed");
                vec![json!({
                    "type": "turn.failed",
                    "error": { "message": err_msg }
                })]
            }
        }
        _ => Vec::new(),
    }
}

// ============================================================================
// 4. OpenCode (`opencode serve` + ephemeral `opencode run --server`) Driver
// ============================================================================

struct OpencodeServeDriver {
    server: Child,
    url: String,
    password: String,
    auth: String,
    config_dir: PathBuf,
    workspace: PathBuf,
    program: PathBuf,
    install_root: PathBuf,
    exe: PathBuf,
    rt_root: PathBuf,
    ro_dir: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    config: PathBuf,
    git_config: PathBuf,
    mcp_socket: Option<PathBuf>,
    external_env: BTreeMap<String, String>,
    external_secrets: BTreeMap<String, Secret>,
    model: String,
    workspace_read_only: bool,
}

impl OpencodeServeDriver {
    fn spawn(host: &RoleRuntimeHost) -> Result<Self, String> {
        // Place OpenCode's generated config and skills strictly inside read-only `ro_dir`.
        let dir = host.ro_dir.join("opencode-cfg");
        let cfg = dir.join("opencode");
        crate::mode::ensure_dir_nofollow_under(&host.rt_root, &cfg)
            .map_err(|e| format!("{} cannot be created: {e}", cfg.display()))?;
        let npm = match host.protocol {
            Protocol::ChatCompletions => "@ai-sdk/openai-compatible",
            Protocol::Responses => "@ai-sdk/openai",
            Protocol::AnthropicMessages => "@ai-sdk/anthropic",
        };
        let total_ms = host.spec.timeout_secs.max(1).saturating_mul(1000);
        let req_ms = (total_ms.saturating_sub(total_ms / 5) / 12).clamp(1_000, 45_000);
        let mut mcp_map = serde_json::Map::new();
        if let Some(socket) = host.mcp_socket.as_ref() {
            let mut mcp_cmd = vec![
                host.exe.display().to_string(),
                "--mcp-forgejo-connect".to_owned(),
                socket.display().to_string(),
            ];
            if let Some(cookie) = host.mcp_cookie.as_ref() {
                mcp_cmd.push(cookie.display().to_string());
            }
            mcp_map.insert(
                "gewu_forgejo".to_owned(),
                json!({
                    "type": "local",
                    "command": mcp_cmd,
                    "enabled": true
                }),
            );
        }
        role_mcp::insert_opencode_servers(&mut mcp_map, &host.role_mcp_servers);
        let oc_input = if host.spec.vision {
            json!(["text", "image"])
        } else {
            json!(["text"])
        };
        let mut oc_cfg = json!({
            "$schema": "https://opencode.ai/config.json",
            "provider": {
                "gewu": {
                    "npm": npm,
                    "name": "gewu",
                    "options": {
                        "baseURL": host.model_url.as_deref().unwrap_or(&host.spec.base_url),
                        "apiKey": format!("{{file:{}}}", host.key_file.display()),
                        "timeout": req_ms,
                        "maxRetries": 2
                    },
                    "models": {
                        host.spec.model.clone(): {
                            "name": host.spec.model.clone(),
                            "attachment": host.spec.vision,
                            "modalities": {
                                "input": oc_input,
                                "output": ["text"]
                            },
                            "limit": {"context": 32000, "output": 4096}
                        }
                    }
                }
            },
            "model": format!("gewu/{}", host.spec.model),
            "permission": {
                "question": "deny"
            },
        });
        if !mcp_map.is_empty() {
            oc_cfg["mcp"] = Value::Object(mcp_map);
        }
        apply_opencode_tool_policy(
            &mut oc_cfg,
            host.spec.tool_profile == "mcp-only",
            &host.role_mcp_servers,
        );
        write_json_under(&host.rt_root, &cfg.join("opencode.json"), &oc_cfg)?;
        for skill in &host.skills {
            if let Some(name) = skill.file_name() {
                copy_tree_under(&host.rt_root, skill, &cfg.join("skills").join(name))?;
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("OpenCode port cannot be allocated: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("OpenCode port cannot be read: {e}"))?
            .port();
        drop(listener);
        let url = format!("http://127.0.0.1:{port}");
        let password = crate::mode::random_hex_256()
            .map_err(|e| format!("OpenCode password cannot be generated: {e}"))?;
        let auth = format!("Basic {}", base64_encode(format!("opencode:{password}").as_bytes()));

        let args = vec![
            "serve".to_owned(),
            "--hostname".to_owned(),
            "127.0.0.1".to_owned(),
            "--port".to_owned(),
            port.to_string(),
        ];
        let envs = vec![
            ("XDG_CONFIG_HOME".to_owned(), dir.display().to_string()),
            ("OPENCODE_PASSWORD".to_owned(), password.clone()),
        ];
        let mut cmd = host.base_confined_command(
            "opencode-serve.json",
            &host.spec.program,
            &args,
            &envs,
            &[],
        )?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut server = cmd
            .spawn()
            .map_err(|e| format!("OpenCode resident server failed to start: {e}"))?;

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut ready = false;
        while Instant::now() < deadline {
            if TcpStream::connect_timeout(
                &format!("127.0.0.1:{port}").parse().expect("loopback"),
                Duration::from_millis(100),
            )
            .is_ok()
            {
                ready = true;
                break;
            }
            if matches!(server.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !ready {
            let _ = server.kill();
            let _ = server.wait();
            return Err("OpenCode resident server did not open its loopback port".to_owned());
        }
        std::thread::sleep(Duration::from_millis(600));

        // Register gewu_forgejo MCP once at resident server boot (eliminates per-wake cold boot).
        if let (Some(sock), Some(state_dir)) = (host.mcp_socket.as_ref(), host.mcp_state.as_ref()) {
            let http = ureq::Agent::config_builder()
                .http_status_as_error(false)
                .build()
                .new_agent();
            let _ = http
                .post(format!("{url}/api/session"))
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .send(
                    serde_json::to_vec(&json!({
                        "title": "warm",
                        "location": { "directory": host.spec.workspace }
                    }))
                    .expect("json"),
                );
            let mut mcp_cmd = vec![
                host.exe.display().to_string(),
                "--mcp-forgejo-connect".to_owned(),
                sock.display().to_string(),
            ];
            if let Some(cookie) = host.mcp_cookie.as_ref() {
                mcp_cmd.push(cookie.display().to_string());
            }
            let body = json!({"config": {
                "type": "local",
                "command": mcp_cmd,
                "codemode": host.spec.tool_profile != "mcp-only",
                "timeout": {"startup": 20000, "catalog": 20000, "execution": 120000}
            }});
            let _ = http
                .put(format!("{url}/api/experimental/mcp/gewu_forgejo"))
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .send(serde_json::to_vec(&body).expect("json"));
            let mcp_deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < mcp_deadline && !state_dir.join("tools-ready-6").is_file() {
                if matches!(server.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        Ok(Self {
            server,
            url,
            password,
            auth,
            config_dir: dir,
            workspace: host.workspace.clone(),
            program: host.spec.program.clone(),
            install_root: host.install_root.clone(),
            exe: host.exe.clone(),
            rt_root: host.rt_root.clone(),
            ro_dir: host.ro_dir.clone(),
            home: host.home.clone(),
            tmp: host.tmp.clone(),
            config: host.config.clone(),
            git_config: host.git_config.clone(),
            mcp_socket: host.mcp_socket.clone(),
            external_env: host.external_env.clone(),
            external_secrets: host.external_secrets.clone(),
            model: host.spec.model.clone(),
            workspace_read_only: host.spec.workspace_read_only,
        })
    }
}

impl OpencodeServeDriver {
    fn resolve_session_id(&self, cached: &mut Option<String>, run_id: &str) -> Option<String> {
        if let Some(sid) = cached.as_ref() {
            return Some(sid.clone());
        }
        let target_title = format!("gewu-{run_id}");
        let http = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(2)))
            .http_status_as_error(false)
            .build()
            .new_agent();
        let resp = http
            .get(format!("{}/api/session", self.url))
            .header("Authorization", &self.auth)
            .call()
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body = resp.into_body().read_to_string().ok()?;
        let val: Value = serde_json::from_str(&body).ok()?;
        let items = val
            .as_array()
            .or_else(|| val.get("sessions").and_then(Value::as_array))
            .or_else(|| val.get("data").and_then(Value::as_array))?;
        for item in items {
            if item.get("title").and_then(Value::as_str) == Some(target_title.as_str())
                && let Some(id) = item
                    .get("id")
                    .or_else(|| item.get("sessionID"))
                    .and_then(Value::as_str)
            {
                *cached = Some(id.to_owned());
                return Some(id.to_owned());
            }
        }
        None
    }
}

impl ResidentDriver for OpencodeServeDriver {
    fn is_alive(&mut self) -> bool {
        matches!(self.server.try_wait(), Ok(None))
    }

    fn run_ephemeral_turn(
        &mut self,
        run_id: &str,
        prompt: &str,
        timeout: Duration,
        redactor: &Secret,
        stream: &mut UnixStream,
        ctrl_rx: &mpsc::Receiver<ControlTask>,
    ) -> Result<RuntimeTurnOutcome, String> {
        let args = vec![
            "run".to_owned(),
            "--server".to_owned(),
            self.url.clone(),
            "--format".to_owned(),
            "json".to_owned(),
            "--auto".to_owned(),
            "--archived".to_owned(),
            "--title".to_owned(),
            format!("gewu-{run_id}"),
            "--model".to_owned(),
            format!("gewu/{}", self.model),
        ];
        let mut read_paths = vec![
            self.install_root.display().to_string(),
            self.ro_dir.display().to_string(),
        ];
        if let Some(exe_parent) = self.exe.parent() {
            read_paths.push(exe_parent.display().to_string());
        }
        if let Some(p) = self.mcp_socket.as_ref().and_then(|s| s.parent()) {
            read_paths.push(p.display().to_string());
        }
        let spec_file = self.ro_dir.join("opencode-run.json");
        write_json_under(
            &self.rt_root,
            &spec_file,
            &json!({
                "workspace": self.workspace.display().to_string(),
                "workspace_read_only": self.workspace_read_only,
                "program": self.program.display().to_string(),
                "args": args,
                "read": read_paths,
                "write": [
                    self.home.display().to_string(),
                    self.tmp.display().to_string(),
                    self.config.display().to_string(),
                ],
            }),
        )?;
        let mut cmd = Command::new(&self.exe);
        cmd.arg("--confined-program")
            .arg(&spec_file)
            .current_dir(&self.workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.env_clear();
        for (k, v) in crate::confinement::safe_environment(std::env::vars_os()) {
            cmd.env(k, v);
        }
        cmd.env("HOME", &self.home)
            .env("TMPDIR", &self.tmp)
            .env("XDG_CONFIG_HOME", &self.config_dir)
            .env("XDG_DATA_HOME", self.config.join("data"))
            .env("XDG_STATE_HOME", self.config.join("state"))
            .env("XDG_CACHE_HOME", self.config.join("cache"))
            .env("XDG_RUNTIME_DIR", self.config.join("run"))
            .env("GIT_CONFIG_GLOBAL", &self.git_config)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("OPENCODE_PASSWORD", &self.password);
        if self.workspace_read_only {
            cmd.env("GIT_OPTIONAL_LOCKS", "0");
        }
        for (k, v) in &self.external_env {
            crate::engine::settings::validate_external_env_key(k)?;
            cmd.env(k, v);
        }
        for (k, s) in &self.external_secrets {
            crate::engine::settings::validate_external_env_key(k)?;
            cmd.env(k, s.expose());
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("OpenCode run client failed to start: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(prompt.as_bytes());
        }
        let rx = spawn_stdio_readers(&mut child);
        let deadline = Instant::now() + timeout;
        let mut session_id: Option<String> = None;
        let mut was_interrupted = false;
        let mut interrupt_deadline: Option<Instant> = None;
        let http = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(3)))
            .http_status_as_error(false)
            .build()
            .new_agent();

        let exit_code = loop {
            while let Ok((is_stdout, line)) = rx.try_recv() {
                if is_stdout {
                    if session_id.is_none()
                        && let Ok(val) = serde_json::from_str::<Value>(&line)
                        && let Some(sid) = val
                            .get("sessionID")
                            .or_else(|| val.get("sessionId"))
                            .and_then(Value::as_str)
                    {
                        session_id = Some(sid.to_owned());
                    }
                    let cleaned = redactor.redact(&line);
                    if !send_frame(stream, &RuntimeFrame::Event { line: cleaned }) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("client disconnected during OpenCode run".to_owned());
                    }
                } else {
                    let cleaned = redactor.redact(&line);
                    if !cleaned.trim().is_empty() {
                        let _ = send_frame(stream, &RuntimeFrame::Stderr { line: cleaned });
                    }
                }
            }
            while let Ok(task) = ctrl_rx.try_recv() {
                match task {
                    ControlTask::Steer {
                        run_id: req_run,
                        steer_id,
                        mode,
                        source,
                        text,
                        reply,
                    } => {
                        if !req_run.is_empty() && req_run != run_id {
                            let _ =
                                reply.send(Err("run_id mismatch: turn already changed".to_owned()));
                            continue;
                        }
                        let Some(sid) = self.resolve_session_id(&mut session_id, run_id) else {
                            let _ = reply
                                .send(Err("OpenCode session is not ready for steering yet".to_owned()));
                            continue;
                        };
                        let formatted =
                            crate::steer::format_mid_turn_steer(&steer_id, &text, Some(redactor));
                        let payload = json!({
                            "text": formatted,
                            "delivery": "steer",
                        });
                        match http
                            .post(format!("{}/api/session/{sid}/prompt", self.url))
                            .header("Authorization", &self.auth)
                            .header("Content-Type", "application/json")
                            .send(serde_json::to_vec(&payload).expect("json"))
                        {
                            Ok(resp) if resp.status().is_success() => {
                                let redacted_text = redactor.redact(&text);
                                let _ = send_frame(
                                    stream,
                                    &RuntimeFrame::SteerApplied {
                                        steer_id,
                                        mode,
                                        source,
                                        text: redacted_text,
                                    },
                                );
                                let _ =
                                    reply.send(Ok(crate::steer::SteerDelivery::InjectedMidTurn));
                            }
                            Ok(resp) => {
                                let _ = reply.send(Err(format!(
                                    "OpenCode steer failed (HTTP {})",
                                    resp.status()
                                )));
                            }
                            Err(e) => {
                                let _ = reply.send(Err(format!("OpenCode steer failed: {e}")));
                            }
                        }
                    }
                    ControlTask::Interrupt {
                        run_id: req_run,
                        reply,
                    } => {
                        if !req_run.is_empty() && req_run != run_id {
                            let _ =
                                reply.send(Err("run_id mismatch: turn already changed".to_owned()));
                            continue;
                        }
                        let resolve_deadline = Instant::now() + Duration::from_millis(400);
                        let mut resolved = self.resolve_session_id(&mut session_id, run_id);
                        while resolved.is_none() && Instant::now() < resolve_deadline {
                            while let Ok((is_stdout, line)) = rx.try_recv() {
                                if is_stdout
                                    && session_id.is_none()
                                    && let Ok(val) = serde_json::from_str::<Value>(&line)
                                    && let Some(sid) = val
                                        .get("sessionID")
                                        .or_else(|| val.get("sessionId"))
                                        .and_then(Value::as_str)
                                {
                                    session_id = Some(sid.to_owned());
                                }
                                let cleaned = redactor.redact(&line);
                                if is_stdout {
                                    let _ = send_frame(stream, &RuntimeFrame::Event { line: cleaned });
                                } else if !cleaned.trim().is_empty() {
                                    let _ = send_frame(stream, &RuntimeFrame::Stderr { line: cleaned });
                                }
                            }
                            resolved = self.resolve_session_id(&mut session_id, run_id);
                            if resolved.is_none() {
                                std::thread::sleep(Duration::from_millis(40));
                            }
                        }
                        if let Some(sid) = resolved {
                            match http
                                .post(format!(
                                    "{}/api/session/{sid}/interrupt?resume=false",
                                    self.url
                                ))
                                .header("Authorization", &self.auth)
                                .send(&[][..])
                            {
                                Ok(resp) if resp.status().is_success() => {
                                    was_interrupted = true;
                                    interrupt_deadline =
                                        Some(Instant::now() + Duration::from_secs(5));
                                    let _ = reply.send(Ok(()));
                                }
                                Ok(resp) => {
                                    let _ = reply.send(Err(format!(
                                        "OpenCode interrupt failed (HTTP {})",
                                        resp.status()
                                    )));
                                }
                                Err(e) => {
                                    let _ =
                                        reply.send(Err(format!("OpenCode interrupt failed: {e}")));
                                }
                            }
                        } else {
                            // Server-side session cannot be observed yet; do NOT claim a clean
                            // redirect because a server session could still be starting. Kill the
                            // ephemeral client and return Err so Engine falls back to stop_agent.
                            let _ = child.kill();
                            let _ = reply.send(Err(
                                "OpenCode session id not yet observable; falling back to clean process stop"
                                    .to_owned(),
                            ));
                        }
                    }
                    ControlTask::Shutdown => {}
                }
            }
            if let Ok(Some(status)) = child.try_wait() {
                while let Ok((is_stdout, line)) = rx.recv_timeout(Duration::from_millis(100)) {
                    let cleaned = redactor.redact(&line);
                    if is_stdout {
                        let _ = send_frame(stream, &RuntimeFrame::Event { line: cleaned });
                    } else if !cleaned.trim().is_empty() {
                        let _ = send_frame(stream, &RuntimeFrame::Stderr { line: cleaned });
                    }
                }
                break status.code().unwrap_or(1);
            }
            if let Some(id_dl) = interrupt_deadline
                && Instant::now() >= id_dl
            {
                let _ = child.kill();
                let _ = child.wait();
                break 0;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err("OpenCode ephemeral run timed out".to_owned());
            }
            std::thread::sleep(Duration::from_millis(20));
        };

        if let Some(sid) = session_id {
            let _ = http
                .delete(format!("{}/api/session/{sid}", self.url))
                .header("Authorization", &self.auth)
                .call();
        }
        self.shutdown();
        Ok(RuntimeTurnOutcome {
            exit_code: if was_interrupted { 0 } else { exit_code },
            interrupted: was_interrupted,
        })
    }

    fn shutdown(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

impl Drop for OpencodeServeDriver {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

// ============================================================================
// Shared helpers
// ============================================================================

fn spawn_stdio_readers(child: &mut Child) -> mpsc::Receiver<(bool, String)> {
    let (tx, rx) = mpsc::channel::<(bool, String)>();
    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx_out.send((true, line)).is_err() {
                    break;
                }
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx;
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if tx_err.send((false, line)).is_err() {
                    break;
                }
            }
        });
    }
    rx
}

fn launch_budget(timeout_secs: u64) -> (u64, u64) {
    let total_ms = timeout_secs.max(1).saturating_mul(1000);
    let usable = total_ms.saturating_sub(total_ms / 5);
    let request_ms = (usable / 3).clamp(1_000, 120_000);
    let retry_delay_ms = (request_ms / 10).clamp(200, 4_000);
    (request_ms, retry_delay_ms)
}

fn write_codex_catalog(
    native_root: &Path,
    home: &Path,
    program: &Path,
    model: &str,
    vision: bool,
    mcp_only: bool,
) -> Result<Option<PathBuf>, String> {
    let codex_home = native_root.join("codex");
    fs::create_dir_all(&codex_home)
        .map_err(|e| format!("Codex catalog home cannot be created: {e}"))?;
    let output = Command::new(program)
        .arg("debug")
        .arg("models")
        .env_clear()
        .env("HOME", home)
        .env("CODEX_HOME", &codex_home)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .map_err(|e| format!("Codex debug models failed: {e}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let catalog: Value = match serde_json::from_slice(&output.stdout) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    let models = catalog
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let template = models
        .iter()
        .find(|e| e.get("slug").and_then(Value::as_str) == Some(model))
        .or_else(|| {
            models.iter().find(|e| {
                e.get("tool_mode").is_none_or(Value::is_null)
                    && e.get("use_responses_lite") != Some(&Value::Bool(true))
            })
        })
        .or_else(|| models.first());
    let Some(mut obj) = template.and_then(Value::as_object).cloned() else {
        return Ok(None);
    };
    for (k, v) in [
        ("slug", json!(model)),
        ("display_name", json!(model)),
        ("description", json!(model)),
        ("visibility", json!("list")),
        ("supported_in_api", json!(true)),
        ("priority", json!(1)),
        (
            "apply_patch_tool_type",
            if mcp_only { Value::Null } else { json!("freeform") },
        ),
        (
            "shell_type",
            if mcp_only {
                Value::Null
            } else {
                json!("unified_exec")
            },
        ),
        ("web_search_tool_type", json!("text")),
        ("supports_search_tool", json!(false)),
        ("use_responses_lite", json!(false)),
        ("tool_mode", Value::Null),
        ("multi_agent_version", Value::Null),
        ("supports_experimental_context", json!(false)),
        (
            "input_modalities",
            codex_input_modalities(vision),
        ),
    ] {
        obj.insert(k.to_owned(), v);
    }
    let path = codex_home.join("model-catalog.json");
    let bytes = serde_json::to_vec(&json!({ "models": [Value::Object(obj)] }))
        .map_err(|e| format!("Codex catalog JSON failed: {e}"))?;
    crate::mode::write_private_nofollow(&path, &bytes)
        .map_err(|e| format!("Codex catalog write failed: {e}"))?;
    Ok(Some(path))
}

fn write_json_under(root: &Path, path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| format!("{} cannot be encoded: {e}", path.display()))?;
    crate::mode::write_private_nofollow_under(root, path, text.as_bytes())
        .map_err(|e| format!("{} cannot be written: {e}", path.display()))
}

fn copy_tree_under(root: &Path, src: &Path, dst: &Path) -> Result<(), String> {
    crate::mode::ensure_dir_nofollow_under(root, dst)
        .map_err(|e| format!("{} cannot be created: {e}", dst.display()))?;
    for entry in fs::read_dir(src)
        .map_err(|e| format!("{} cannot be read: {e}", src.display()))?
        .flatten()
    {
        let p = entry.path();
        let target = dst.join(entry.file_name());
        if let Ok(meta) = fs::symlink_metadata(&p)
            && meta.file_type().is_symlink()
        {
            continue;
        }
        if p.is_dir() {
            copy_tree_under(root, &p, &target)?;
        } else if p.is_file() {
            let bytes = fs::read(&p).map_err(|e| format!("{} cannot be read: {e}", p.display()))?;
            crate::mode::write_private_nofollow_under(root, &target, &bytes)
                .map_err(|e| format!("{} cannot be written: {e}", target.display()))?;
        }
    }
    Ok(())
}

fn toml_esc(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn yaml_esc(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn base64_encode(input: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (chunk.get(1).copied().unwrap_or(0) as u32) << 8
            | chunk.get(2).copied().unwrap_or(0) as u32;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsh_sdk_events_translate_to_canonical_headless_shape() {
        let call = json!({
            "jsonrpc": "2.0",
            "method": "session.event",
            "params": {
                "sessionId": "run-1",
                "event": {
                    "type": "tool/call",
                    "data": { "callId": "c1", "name": "bash", "arguments": "{\"command\":\"ls\"}" }
                }
            }
        });
        let out = translate_dsh_sdk_notification(&call, "run-1");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["type"], "tool_call");
        assert_eq!(out[0]["callId"], "c1");
        assert_eq!(out[0]["tool"], "bash");
        assert_eq!(out[0]["input"]["command"], "ls");
        // Different sessionId is ignored (strict per-wake isolation).
        assert!(translate_dsh_sdk_notification(&call, "run-2").is_empty());

        let turn_end = json!({
            "jsonrpc": "2.0",
            "method": "session.event",
            "params": {
                "sessionId": "run-1",
                "event": {
                    "type": "turn/end",
                    "data": { "turn": 1, "reason": { "kind": "completed" } }
                }
            }
        });
        let end = translate_dsh_sdk_notification(&turn_end, "run-1");
        assert_eq!(end.len(), 1);
        assert_eq!(end[0]["type"], "status");
        assert_eq!(end[0]["phase"], "turn_end");
        assert_eq!(end[0]["reason"]["kind"], "completed");
    }

    #[test]
    fn codex_v2_events_translate_to_canonical_exec_shape() {
        let started = json!({
            "jsonrpc": "2.0",
            "method": "item/started",
            "params": {
                "threadId": "th-1",
                "item": { "type": "commandExecution", "id": "i1", "command": "git status" }
            }
        });
        let out = translate_codex_v2_notification(&started, "th-1");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["type"], "item.started");
        assert_eq!(out[0]["item"]["type"], "command_execution");
        assert_eq!(out[0]["item"]["command"], "git status");
        assert!(translate_codex_v2_notification(&started, "th-other").is_empty());

        let done = json!({
            "jsonrpc": "2.0",
            "method": "turn/completed",
            "params": { "threadId": "th-1", "turn": { "id": "t1", "status": "completed" } }
        });
        let out = translate_codex_v2_notification(&done, "th-1");
        assert_eq!(out[0]["type"], "turn.completed");
    }

    #[test]
    fn scrub_tree_removes_locked_children_without_following_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = crate::test_support::scratch_root("rt-scrub-nofollow");
        let root = fs::canonicalize(&root).expect("canonical root");
        let outside = root.join("outside");
        let tmp = root.join("tmp");
        fs::create_dir_all(&outside).expect("outside");
        fs::create_dir_all(tmp.join("locked/child")).expect("locked tree");
        fs::write(outside.join("canary"), "untouched").expect("canary");
        fs::write(tmp.join("locked/child/marker"), "old").expect("marker");
        symlink(&outside, tmp.join("escape")).expect("symlink");
        fs::set_permissions(tmp.join("locked/child"), fs::Permissions::from_mode(0o000))
            .expect("chmod child");
        fs::set_permissions(tmp.join("locked"), fs::Permissions::from_mode(0o500))
            .expect("chmod parent");
        clear_scrub_tree(&root, "tmp").expect("scrub");
        assert_eq!(fs::read_to_string(outside.join("canary")).expect("canary"), "untouched");
        assert_eq!(fs::read_dir(&tmp).expect("tmp").count(), 0);

        let dsh = root.join("dsh");
        fs::create_dir_all(&dsh).expect("dsh");
        symlink(&outside, dsh.join("sessions")).expect("sessions symlink");
        clear_scrub_tree(&root, "dsh/sessions").expect("scrub top symlink");
        assert!(!dsh.join("sessions").exists());
        assert_eq!(fs::read_to_string(outside.join("canary")).expect("canary"), "untouched");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fingerprint_changes_when_permissions_or_role_env_change() {
        let base_perm = RolePermissions::default();
        let review_perm = RolePermissions {
            review: true,
            ..RolePermissions::default()
        };
        let empty_env = BTreeMap::new();
        let empty_sec = BTreeMap::new();
        let a = compute_fingerprint(
            "coder",
            Program::Dsh,
            "0.2.2-rc.5",
            Path::new("/bin/dsh"),
            Protocol::ChatCompletions,
            "http://127.0.0.1:1/v1",
            "m1",
            false,
            "",
            false,
            "",
            &base_perm,
            &empty_env,
            &empty_sec,
            Path::new("/nonexistent"),
            None,
            None,
        );
        let b = compute_fingerprint(
            "coder",
            Program::Dsh,
            "0.2.2-rc.5",
            Path::new("/bin/dsh"),
            Protocol::ChatCompletions,
            "http://127.0.0.1:1/v1",
            "m1",
            false,
            "",
            false,
            "",
            &review_perm,
            &empty_env,
            &empty_sec,
            Path::new("/nonexistent"),
            None,
            None,
        );
        let c = compute_fingerprint(
            "coder",
            Program::Dsh,
            "0.2.2-rc.5",
            Path::new("/bin/dsh"),
            Protocol::ChatCompletions,
            "http://127.0.0.1:1/v1",
            "m1",
            true,
            "",
            false,
            "",
            &base_perm,
            &empty_env,
            &empty_sec,
            Path::new("/nonexistent"),
            None,
            None,
        );
        let d = compute_fingerprint(
            "coder",
            Program::Dsh,
            "0.2.2-rc.5",
            Path::new("/bin/dsh"),
            Protocol::ChatCompletions,
            "http://127.0.0.1:1/v1",
            "m1",
            false,
            "",
            true,
            "",
            &base_perm,
            &empty_env,
            &empty_sec,
            Path::new("/nonexistent"),
            None,
            None,
        );
        let e = compute_fingerprint(
            "coder",
            Program::Dsh,
            "0.2.2-rc.5",
            Path::new("/bin/dsh"),
            Protocol::ChatCompletions,
            "http://127.0.0.1:1/v1",
            "m1",
            false,
            "",
            false,
            "mcp-only",
            &base_perm,
            &empty_env,
            &empty_sec,
            Path::new("/nonexistent"),
            None,
            None,
        );
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert_ne!(a, e);
    }

    #[test]
    fn validate_run_paths_rejects_escape_and_symlink() {
        let root = crate::test_support::scratch_root("rt-validate-paths");
        let runs_root = root.join("agent-a");
        let other = root.join("agent-b/run-1/mcp-state");
        fs::create_dir_all(&runs_root).unwrap();
        fs::create_dir_all(&other).unwrap();
        let outside_run = root.join("agent-b/run-1");
        assert!(
            validate_run_paths(
                &runs_root,
                &outside_run,
                &other.join("calls.jsonl"),
                &other.join("writes"),
            )
            .is_err(),
            "cross-role run_dir must be rejected"
        );
        // Symlinked run_dir under runs_root pointing outside must be rejected.
        let link_run = runs_root.join("run-link");
        std::os::unix::fs::symlink(&outside_run, &link_run).unwrap();
        assert!(
            validate_run_paths(
                &runs_root,
                &link_run,
                &link_run.join("mcp-state/calls.jsonl"),
                &link_run.join("mcp-state/writes"),
            )
            .is_err(),
            "symlinked run_dir must be rejected"
        );
        // Valid run_dir under runs_root succeeds.
        let good_run = runs_root.join("run-good");
        let good_mcp = good_run.join("mcp-state");
        fs::create_dir_all(&good_mcp).unwrap();
        assert!(
            validate_run_paths(
                &runs_root,
                &good_run,
                &good_mcp.join("calls.jsonl"),
                &good_mcp.join("writes"),
            )
            .is_ok()
        );
    }

    #[test]
    fn recover_stale_runtimes_sweeps_non_marker_descendant_of_dead_leader() {
        fn spawn_orphan_group(child_pid_file: &Path, reap_leader: bool) -> (Option<Child>, u32, u32) {
            let mut leader = Command::new("/bin/sh")
                .arg("-c")
                .arg(format!(
                    "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}'; exit 0",
                    child_pid_file.display()
                ))
                .process_group(0)
                .spawn()
                .expect("spawn leader");
            let pgid = leader.id();
            let leader_opt = if reap_leader {
                let _ = leader.wait();
                None
            } else {
                // Leave leader unreaped so it sits in zombie ('Z') state during recovery.
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline && !process_is_dead_or_zombie(pgid) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Some(leader)
            };
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && !child_pid_file.exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
            let desc_pid: u32 = fs::read_to_string(child_pid_file)
                .expect("descendant pid")
                .trim()
                .parse()
                .expect("numeric pid");
            assert!(
                !process_is_dead_or_zombie(desc_pid),
                "non-marker descendant {desc_pid} should be alive before recovery"
            );
            (leader_opt, pgid, desc_pid)
        }

        fn assert_swept(desc_pid: u32, label: &str) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && !process_is_dead_or_zombie(desc_pid) {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                process_is_dead_or_zombie(desc_pid),
                "{label}: non-marker descendant {desc_pid} survived recover_stale_runtimes"
            );
        }

        // Case 1: reaped dead leader with `runtime.pid`.
        {
            let root = crate::test_support::scratch_root("rt-h8-reaped");
            let rt_dir = root.join("coder/runtime");
            fs::create_dir_all(&rt_dir).unwrap();
            let (_leader, pgid, desc_pid) =
                spawn_orphan_group(&root.join("desc1.pid"), true);
            fs::write(rt_dir.join(RUNTIME_PID_FILE), pgid.to_string()).unwrap();
            HarnessPool::recover_stale_runtimes(&root);
            assert_swept(desc_pid, "reaped leader");
        }

        // Case 2: unreaped zombie ('Z') leader with `runtime.pid`.
        {
            let root = crate::test_support::scratch_root("rt-h8-zombie");
            let rt_dir = root.join("coder/runtime");
            fs::create_dir_all(&rt_dir).unwrap();
            let (mut leader, pgid, desc_pid) =
                spawn_orphan_group(&root.join("desc2.pid"), false);
            assert!(
                Path::new(&format!("/proc/{pgid}")).exists(),
                "unreaped leader should still have a zombie /proc entry"
            );
            fs::write(rt_dir.join(RUNTIME_PID_FILE), pgid.to_string()).unwrap();
            HarnessPool::recover_stale_runtimes(&root);
            assert_swept(desc_pid, "zombie leader");
            if let Some(mut c) = leader.take() {
                let _ = c.wait();
            }
        }

        // Case 3: `runtime.pid` removed on clean self-exit, only `runtime.meta` tombstone remains.
        {
            let root = crate::test_support::scratch_root("rt-h8-meta-only");
            let rt_dir = root.join("coder/runtime");
            fs::create_dir_all(&rt_dir).unwrap();
            let (_leader, pgid, desc_pid) =
                spawn_orphan_group(&root.join("desc3.pid"), true);
            let meta = RuntimeMeta {
                pid: pgid,
                boot_id: current_boot_id().unwrap_or_default(),
                start_time: 0,
            };
            crate::mode::write_private_nofollow(
                rt_dir.join(RUNTIME_META_FILE),
                &serde_json::to_vec(&meta).unwrap(),
            )
            .unwrap();
            assert!(!rt_dir.join(RUNTIME_PID_FILE).exists());
            HarnessPool::recover_stale_runtimes(&root);
            assert_swept(desc_pid, "meta-only tombstone");
        }
    }

    #[test]
    fn real_runtime_host_enforces_peercred_cookie_and_handles_duplex_steer_interrupt_shutdown() {
        let my_uid = rustix::process::geteuid().as_raw();
        let valid_cookie = crate::mode::random_hex_256().unwrap();

        // 1. Direct production authorization gate checks (wrong UID, empty, forged, valid).
        assert!(authorize_runtime_request(my_uid.wrapping_add(1), my_uid, &valid_cookie, &valid_cookie).is_err());
        assert!(authorize_runtime_request(my_uid, my_uid, "", &valid_cookie).is_err());
        assert!(authorize_runtime_request(my_uid, my_uid, "forged-cookie", &valid_cookie).is_err());
        assert!(authorize_runtime_request(my_uid, my_uid, &valid_cookie, "").is_err());
        assert!(authorize_runtime_request(my_uid, my_uid, &valid_cookie, &valid_cookie).is_ok());

        // 2. Boot the REAL production `run_runtime_socket_loop` on a real Unix socket!
        let root = crate::test_support::short_scratch_root("rt-auth");
        let sock = root.join("runtime.sock");
        let pid_file = root.join("runtime.pid");
        fs::write(&pid_file, "999999\n").unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();

        let (turn_started_tx, turn_started_rx) = mpsc::channel::<()>();
        struct TestExecutor {
            started_tx: Option<mpsc::Sender<()>>,
            steers_seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
            shutdown_called: std::sync::Arc<std::sync::atomic::AtomicBool>,
        }
        impl RuntimeExecutor for TestExecutor {
            fn handle_execute(
                &mut self,
                stream: &mut UnixStream,
                run_id: &str,
                _run_dir: &Path,
                _prompt: &str,
                _timeout: Duration,
                _ledger: &Path,
                _counter: &Path,
                ctrl_rx: &mpsc::Receiver<ControlTask>,
            ) {
                if let Some(tx) = self.started_tx.take() {
                    let _ = tx.send(());
                }
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut interrupted = false;
                while Instant::now() < deadline {
                    match ctrl_rx.recv_timeout(Duration::from_millis(20)) {
                        Ok(ControlTask::Steer {
                            run_id: req_run,
                            steer_id,
                            mode,
                            source,
                            text,
                            reply,
                        }) => {
                            assert_eq!(req_run, run_id);
                            self.steers_seen.lock().unwrap().push(text.clone());
                            let _ = send_frame(
                                stream,
                                &RuntimeFrame::SteerApplied {
                                    steer_id,
                                    mode,
                                    source,
                                    text,
                                },
                            );
                            let _ = reply.send(Ok(crate::steer::SteerDelivery::InjectedMidTurn));
                        }
                        Ok(ControlTask::Interrupt { run_id: req_run, reply }) => {
                            assert_eq!(req_run, run_id);
                            interrupted = true;
                            let _ = reply.send(Ok(()));
                            break;
                        }
                        Ok(ControlTask::Shutdown) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                let _ = send_frame(
                    stream,
                    &RuntimeFrame::Done {
                        exit_code: 0,
                        interrupted,
                    },
                );
            }

            fn shutdown(&mut self) {
                self.shutdown_called
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let steers_seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let shutdown_called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let host_sock = sock.clone();
        let host_pid = pid_file.clone();
        let host_cookie = valid_cookie.clone();
        let steers_seen_bg = std::sync::Arc::clone(&steers_seen);
        let shutdown_bg = std::sync::Arc::clone(&shutdown_called);
        let host_thread = std::thread::spawn(move || {
            let mut exec = TestExecutor {
                started_tx: Some(turn_started_tx),
                steers_seen: steers_seen_bg,
                shutdown_called: shutdown_bg,
            };
            run_runtime_socket_loop(
                listener,
                &host_sock,
                &host_pid,
                host_cookie,
                rustix::process::geteuid(),
                Duration::from_secs(30),
                std::sync::Arc::new(std::sync::Mutex::new(None)),
                std::sync::Arc::new(std::sync::Mutex::new(Instant::now())),
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                &mut exec,
            );
        });

        let send_raw = |req: &RuntimeRequest| -> RuntimeFrame {
            let mut s = UnixStream::connect(&sock).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let line = serde_json::to_string(req).unwrap();
            writeln!(s, "{line}").unwrap();
            s.flush().unwrap();
            let mut resp = String::new();
            BufReader::new(s).read_line(&mut resp).unwrap();
            serde_json::from_str(resp.trim()).unwrap()
        };

        // Forged & empty cookies must be rejected on EVERY RuntimeRequest variant.
        for bad in ["", "forged-cookie-hex"] {
            for req in [
                RuntimeRequest::Ping { cookie: bad.to_owned() },
                RuntimeRequest::Shutdown { cookie: bad.to_owned() },
                RuntimeRequest::Steer {
                    cookie: bad.to_owned(),
                    run_id: "r1".to_owned(),
                    steer_id: "s1".to_owned(),
                    mode: "steer".to_owned(),
                    source: "control_cli".to_owned(),
                    text: "evil".to_owned(),
                },
                RuntimeRequest::Interrupt {
                    cookie: bad.to_owned(),
                    run_id: "r1".to_owned(),
                },
                RuntimeRequest::Execute {
                    cookie: bad.to_owned(),
                    run_id: "r1".to_owned(),
                    run_dir: root.clone(),
                    prompt: "evil".to_owned(),
                    timeout_secs: 5,
                    ledger: root.join("ledger.jsonl"),
                    counter: root.join("counter"),
                },
            ] {
                match send_raw(&req) {
                    RuntimeFrame::Error { message } => {
                        assert!(message.contains("unauthorized"), "got: {message}");
                    }
                    other => panic!("expected unauthorized Error, got {other:?}"),
                }
            }
        }
        // Forged Shutdown must NOT have stopped the real host.
        assert!(matches!(
            send_raw(&RuntimeRequest::Ping {
                cookie: valid_cookie.clone()
            }),
            RuntimeFrame::Pong
        ));

        // 3. Valid duplex Execute + concurrent Steer + Interrupt on the real host.
        let exec_sock = sock.clone();
        let exec_cookie = valid_cookie.clone();
        let exec_root = root.clone();
        let exec_thread = std::thread::spawn(move || -> Vec<RuntimeFrame> {
            let mut s = UnixStream::connect(&exec_sock).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let req = RuntimeRequest::Execute {
                cookie: exec_cookie,
                run_id: "run-duplex-1".to_owned(),
                run_dir: exec_root.clone(),
                prompt: "hello".to_owned(),
                timeout_secs: 5,
                ledger: exec_root.join("ledger.jsonl"),
                counter: exec_root.join("counter"),
            };
            writeln!(s, "{}", serde_json::to_string(&req).unwrap()).unwrap();
            s.flush().unwrap();
            let mut frames = Vec::new();
            let mut reader = BufReader::new(s);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let frame: RuntimeFrame = serde_json::from_str(line.trim()).unwrap();
                let done = matches!(frame, RuntimeFrame::Done { .. });
                frames.push(frame);
                if done {
                    break;
                }
            }
            frames
        });

        turn_started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("turn started");

        // Forged Steer/Interrupt during active turn must still be rejected!
        assert!(steer_on_runtime(
            &sock,
            "wrong-cookie",
            "run-duplex-1",
            "s-bad",
            crate::steer::SteerMode::Steer,
            crate::steer::SteerSource::ControlCli,
            "nope",
        )
        .is_err());
        assert!(interrupt_on_runtime(&sock, "wrong-cookie", "run-duplex-1").is_err());

        // Valid Steer + Interrupt succeed cleanly!
        let delivery = steer_on_runtime(
            &sock,
            &valid_cookie,
            "run-duplex-1",
            "s-good",
            crate::steer::SteerMode::Steer,
            crate::steer::SteerSource::ControlCli,
            "focus on auth",
        )
        .expect("valid mid-turn steer");
        assert_eq!(delivery, crate::steer::SteerDelivery::InjectedMidTurn);

        interrupt_on_runtime(&sock, &valid_cookie, "run-duplex-1")
            .expect("valid mid-turn interrupt");

        let frames = exec_thread.join().unwrap();
        assert!(frames.iter().any(|f| matches!(
            f,
            RuntimeFrame::SteerApplied { steer_id, text, .. }
                if steer_id == "s-good" && text == "focus on auth"
        )));
        assert!(frames.iter().any(|f| matches!(
            f,
            RuntimeFrame::Done {
                exit_code: 0,
                interrupted: true
            }
        )));
        assert_eq!(*steers_seen.lock().unwrap(), vec!["focus on auth".to_owned()]);

        // 4. Valid Shutdown tears down host and unlinks socket & pid file.
        let mut s = UnixStream::connect(&sock).unwrap();
        writeln!(
            s,
            "{}",
            serde_json::to_string(&RuntimeRequest::Shutdown {
                cookie: valid_cookie,
            })
            .unwrap()
        )
        .unwrap();
        s.flush().unwrap();
        drop(s);
        host_thread.join().unwrap();
        assert!(shutdown_called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!sock.exists());
        assert!(!pid_file.exists());
    }

    #[test]
    fn dsh_steer_bridge_destroys_pre_auth_concurrent_connection_on_first_hello() {
        let Some(node) = Command::new("node").arg("--version").output().ok().filter(|o| o.status.success()).map(|_| "node") else {
            // Skip only if node is absent in minimal container.
            return;
        };
        let root = crate::test_support::short_scratch_root("dsh-br");
        let plugin = root.join("gewu-steer-bridge.mjs");
        fs::write(&plugin, DSH_STEER_BRIDGE_MJS).unwrap();
        let sock = root.join("steer.sock");
        let nonce_file = root.join("dsh-bridge.nonce");
        fs::write(&nonce_file, "nonce-secret-12345\n").unwrap();

        let script = r#"
import net from "node:net";
import fs from "node:fs";
import { apply } from "./gewu-steer-bridge.mjs";

const sock = process.argv[2];
const nonce = process.argv[3];
let steers = [];
let cancels = 0;
const fakeAgent = {
  status: "running",
  steer(msg) { steers.push(msg.content[0].text); },
  cancel() { cancels += 1; },
};
const ctx = {
  agents: { get: (id) => (id === "sess-1" ? fakeAgent : null) },
  on() {},
};
apply(ctx, { socketPath: sock, noncePath: process.argv[4] });

await new Promise((r) => setTimeout(r, 80));

// Open attacker pre-auth connection FIRST (before legit client authenticates).
const attacker = net.createConnection(sock);
let attackerClosed = false;
let attackerData = "";
attacker.setEncoding("utf8");
attacker.on("data", (d) => { attackerData += d; });
attacker.on("close", () => { attackerClosed = true; });
await new Promise((r) => attacker.once("connect", r));

// Open legitimate host connection and authenticate with hello.
const legit = net.createConnection(sock);
legit.setEncoding("utf8");
await new Promise((r) => legit.once("connect", r));
const readLine = (c) => new Promise((resolve, reject) => {
  let buf = "";
  const onData = (d) => {
    buf += d;
    const nl = buf.indexOf("\n");
    if (nl >= 0) {
      c.off("data", onData);
      resolve(JSON.parse(buf.slice(0, nl)));
    }
  };
  c.on("data", onData);
  c.once("error", reject);
});

const helloP = readLine(legit);
legit.write(JSON.stringify({ op: "hello", nonce }) + "\n");
const helloResp = await helloP;
if (!helloResp.ok) throw new Error("legit hello failed");

await new Promise((r) => setTimeout(r, 80));
if (!attackerClosed) throw new Error("pre-auth attacker socket was NOT destroyed on first hello");
if (fs.existsSync(sock)) throw new Error("steer.sock still exists after hello");

// Verify attacker cannot write or authenticate anymore, while legit steer+cancel succeed.
const steerP = readLine(legit);
legit.write(JSON.stringify({ op: "steer", sessionId: "sess-1", text: "ok-steer" }) + "\n");
const steerResp = await steerP;
if (!steerResp.ok || steers[0] !== "ok-steer") throw new Error("legit steer failed");

const cancelP = readLine(legit);
legit.write(JSON.stringify({ op: "cancel", sessionId: "sess-1" }) + "\n");
const cancelResp = await cancelP;
if (!cancelResp.ok || cancels !== 1) throw new Error("legit cancel failed");

legit.destroy();
process.exit(0);
"#;
        let runner = root.join("test-bridge.mjs");
        fs::write(&runner, script).unwrap();
        let output = Command::new(&node)
            .arg(&runner)
            .arg(&sock)
            .arg("nonce-secret-12345")
            .arg(&nonce_file)
            .current_dir(&root)
            .env("GEWU_DSH_STEER_SOCK", &sock)
            .env("GEWU_DSH_STEER_NONCE_FILE", &nonce_file)
            .output()
            .expect("node ran bridge test");
        assert!(
            output.status.success(),
            "DSH bridge pre-auth test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn pi_and_codex_interrupt_rejection_returns_err_and_does_not_mark_interrupted() {
        let Some(python) = Command::new("python3").arg("--version").output().ok().filter(|o| o.status.success()).map(|_| "python3") else {
            return;
        };
        let root = crate::test_support::scratch_root("pi-codex-int-reject");
        let redactor = Secret::new("secret-token".to_owned());

        // 1. Fake Pi RPC server that rejects `abort` (`success: false`) and settles naturally.
        let pi_script = root.join("fake_pi.py");
        fs::write(
            &pi_script,
            r#"import json, sys, time
for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t in ("new_session", "prompt"):
        print(json.dumps({"type": "response", "id": msg["id"], "success": True}), flush=True)
    elif t == "clear_queue":
        print(json.dumps({"type": "response", "id": msg["id"], "success": True}), flush=True)
    elif t == "abort":
        print(json.dumps({"type": "response", "id": msg["id"], "success": False, "error": "turn already finishing"}), flush=True)
        time.sleep(0.05)
        print(json.dumps({"type": "agent_settled"}), flush=True)
        break
"#,
        )
        .unwrap();
        let mut child = Command::new(&python)
            .arg("-u")
            .arg(&pi_script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let rx = spawn_stdio_readers(&mut child);
        let mut driver = PiRpcDriver { child, stdin, rx };
        let (ctrl_tx, ctrl_rx) = mpsc::channel();
        let (int_tx, int_rx) = mpsc::channel();
        ctrl_tx
            .send(ControlTask::Interrupt {
                run_id: "pi-r1".to_owned(),
                reply: int_tx,
            })
            .unwrap();
        let (mut client_stream, _peer) = UnixStream::pair().unwrap();
        let outcome = driver
            .run_ephemeral_turn(
                "pi-r1",
                "hi",
                Duration::from_secs(5),
                &redactor,
                &mut client_stream,
                &ctrl_rx,
            )
            .expect("Pi turn finishes");
        assert!(
            int_rx.recv_timeout(Duration::from_secs(2)).unwrap().is_err(),
            "rejected Pi abort must reply Err"
        );
        assert!(
            !outcome.interrupted,
            "rejected Pi abort must NOT mark outcome.interrupted = true"
        );

        // 2. Fake Codex app-server that rejects `turn/interrupt` with JSON-RPC error and completes naturally.
        let codex_script = root.join("fake_codex.py");
        fs::write(
            &codex_script,
            r#"import json, sys, time
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    rid = msg.get("id")
    if method == "thread/start":
        print(json.dumps({"id": rid, "result": {"thread": {"id": "th-1"}}}), flush=True)
    elif method == "turn/start":
        print(json.dumps({"id": rid, "result": {"turn": {"id": "turn-1"}}}), flush=True)
    elif method == "turn/interrupt":
        print(json.dumps({"id": rid, "error": {"code": -32000, "message": "turn already ended"}}), flush=True)
        time.sleep(0.05)
        print(json.dumps({"method": "turn/completed", "params": {"threadId": "th-1", "turn": {"id": "turn-1", "status": "completed"}}}), flush=True)
    elif method == "thread/unsubscribe":
        print(json.dumps({"id": rid, "result": {}}), flush=True)
        break
"#,
        )
        .unwrap();
        let mut child2 = Command::new(&python)
            .arg("-u")
            .arg(&codex_script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin2 = child2.stdin.take().unwrap();
        let rx2 = spawn_stdio_readers(&mut child2);
        let mut codex = CodexAppServerDriver {
            child: child2,
            stdin: stdin2,
            rx: rx2,
            next_id: 1,
            workspace: root.display().to_string(),
            model: "m".to_owned(),
            sandbox: "workspace-write".to_owned(),
        };
        let (ctrl_tx2, ctrl_rx2) = mpsc::channel();
        let (int_tx2, int_rx2) = mpsc::channel();
        ctrl_tx2
            .send(ControlTask::Interrupt {
                run_id: "cx-r1".to_owned(),
                reply: int_tx2,
            })
            .unwrap();
        let (mut client_stream2, _peer2) = UnixStream::pair().unwrap();
        let outcome2 = codex
            .run_ephemeral_turn(
                "cx-r1",
                "hi",
                Duration::from_secs(5),
                &redactor,
                &mut client_stream2,
                &ctrl_rx2,
            )
            .expect("Codex turn finishes");
        assert!(
            int_rx2
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .is_err(),
            "rejected Codex turn/interrupt must reply Err"
        );
        assert!(
            !outcome2.interrupted,
            "rejected Codex turn/interrupt must NOT mark outcome.interrupted = true"
        );
    }
}
