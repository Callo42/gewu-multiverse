//! The native-program branch of one run.
//!
//! The product run process stays the supervisor: it prepares a private
//! configuration, applies the product's Landlock boundary to the real program, sends
//! the instruction on stdin, records the native JSON events, and writes the same
//! durable transcript ending as the built-in loop. The native program owns its model
//! turns, tools, retries and session; this module never reimplements them.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::credentials::{self, Secret};
use crate::harness::{Program, Protocol};
use crate::model;
use crate::run::NativePlan;
use crate::transcript::{Record, Transcript};

use super::{RunEnd, RunEnding, RunEvidence, RunLog, Shell};

mod outcome;
use outcome::{Disposition, NativeEvent, NativeOutcome, SupervisorEnd};

/// The run's private native directory under the confined run temp.
struct NativeFiles {
    root: PathBuf,
    /// Read-only supervisor directory (Landlock read-only, never writable by the harness)
    /// holding `model.key`, `mcp.cookie`, `.gitconfig`, and `--confined-program` specs.
    ro_dir: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    config: PathBuf,
    key: PathBuf,
    key_helper: PathBuf,
    program: PathBuf,
    install_root: PathBuf,
    skills: Vec<PathBuf>,
    mcp_state: Option<PathBuf>,
    mcp_socket: Option<PathBuf>,
    mcp_cookie: Option<PathBuf>,
    /// The authenticated supervisor ModelProxy URL used by every native harness.
    model_url: Option<String>,
    /// The one-model catalog that keeps Codex on direct, plain-function tools.
    model_catalog: Option<PathBuf>,
    /// Validated per-role external MCP servers from `agents/<role>/mcp.json`.
    role_mcp_servers: Vec<crate::role_mcp::ExternalMcpServer>,
    /// Role-scoped tiered Forgejo permissions.
    permissions: crate::engine::settings::RolePermissions,
}

/// A supervisor-owned MCP server outside the native Landlock writable roots.
struct McpServer {
    child: Child,
    socket: PathBuf,
    cookie: PathBuf,
    state: PathBuf,
}

impl McpServer {
    fn start(
        plan: &crate::run::RunPlan,
        shell: &Shell,
        temp: &Path,
        ro_dir: &Path,
        exe: &Path,
    ) -> Result<Option<Self>, String> {
        if crate::run::read_forgejo_context(&shell.run_dir).is_none()
            || credentials::forgejo_agent_token(&plan.credentials, &plan.agent).is_err()
        {
            return Ok(None);
        }
        let state = temp.join("mcp-state");
        std::fs::create_dir_all(&state)
            .map_err(|error| format!("the MCP state directory cannot be created: {error}"))?;
        let _ = crate::mode::set_mode(&state, crate::mode::PRIVATE_DIR_MODE);
        let cookie_val = crate::mode::random_hex_256()
            .map_err(|error| format!("the MCP auth cookie cannot be generated: {error}"))?;
        crate::mode::write_private_nofollow(
            state.join(crate::mcp_forgejo::MCP_COOKIE_FILE),
            cookie_val.as_bytes(),
        )
        .map_err(|error| format!("the MCP auth cookie cannot be written: {error}"))?;
        let ro_cookie = ro_dir.join(crate::mcp_forgejo::MCP_COOKIE_FILE);
        crate::mode::write_private_nofollow(&ro_cookie, cookie_val.as_bytes())
            .map_err(|error| format!("the role MCP auth cookie cannot be written: {error}"))?;
        let socket = state.join("mcp.sock");
        let _ = std::fs::remove_file(&socket);
        let child = Command::new(exe)
            .arg("--mcp-forgejo-serve")
            .arg(&socket)
            .arg(&state)
            .arg(&shell.run_dir)
            .arg(&plan.credentials)
            .arg(&plan.agent)
            .arg(&plan.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("the Forgejo MCP server cannot start: {error}"))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if socket.exists() {
                return Ok(Some(Self {
                    child,
                    socket,
                    cookie: ro_cookie,
                    state,
                }));
            }
            if !crate::run::process_alive(child.id()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut child = child;
        let _ = child.kill();
        let _ = child.wait();
        let mut text = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            use std::io::Read;
            let _ = stderr.read_to_string(&mut text);
        }
        Err(format!(
            "the Forgejo MCP server did not become ready: {}",
            text.lines().next().unwrap_or("no diagnostic")
        ))
    }

    fn state(&self) -> &Path {
        &self.state
    }
}

impl Drop for McpServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// A run-private native helper. Dropping it closes the helper before records.
struct HelperProcess {
    child: Child,
}

impl Drop for HelperProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn base64(input: &[u8]) -> String {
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

/// Start a run-private OpenCode server, create a session at the selected
/// workspace so its MCP context is initialized, and wait for the supervisor's
/// six-tool bridge to be connected. The server and client share config/auth.
fn start_opencode_server(
    files: &NativeFiles,
    plan: &crate::run::RunPlan,
    role_plan: &crate::run::RoleRunPlan,
    external_secrets: &BTreeMap<String, Secret>,
    exe: &Path,
    _shell: &Shell,
) -> Result<Option<(HelperProcess, String, String)>, String> {
    let Some(socket_parent) = files.mcp_state.as_ref() else {
        return Ok(None);
    };
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|error| format!("OpenCode's private port cannot be chosen: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("OpenCode's private port cannot be read: {error}"))?
        .port();
    drop(listener);
    let url = format!("http://127.0.0.1:{port}");
    let password = crate::mode::random_hex_256()
        .map_err(|error| format!("OpenCode's server password cannot be generated: {error}"))?;
    let spec = files.ro_dir.join("opencode-server.json");
    let mut read_paths = vec![
        files.install_root.display().to_string(),
        files.ro_dir.display().to_string(),
        exe.display().to_string(),
    ];
    if let Some(mcp_dir) = files.mcp_socket.as_ref().and_then(|p| p.parent()) {
        read_paths.push(mcp_dir.display().to_string());
    }
    write_json(
        &spec,
        &json!({
            "workspace": plan.workspace.display().to_string(),
            "program": files.program.display().to_string(),
            "args": ["serve", "--hostname", "127.0.0.1", "--port", port.to_string()],
            "read": read_paths,
            "write": [
                files.home.display().to_string(),
                files.tmp.display().to_string(),
                files.config.display().to_string(),
            ],
        }),
    )?;
    let mut command = Command::new(exe);
    command
        .arg("--confined-program")
        .arg(&spec)
        .current_dir(&plan.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.env_clear();
    for (key, value) in crate::confinement::safe_environment(std::env::vars_os()) {
        command.env(key, value);
    }
    command
        .env("HOME", &files.home)
        .env("TMPDIR", &files.tmp)
        .env("XDG_CONFIG_HOME", files.ro_dir.join("opencode-cfg"))
        .env("XDG_DATA_HOME", files.config.join("data"))
        .env("XDG_STATE_HOME", files.config.join("state"))
        .env("XDG_CACHE_HOME", files.config.join("cache"))
        .env("XDG_RUNTIME_DIR", files.config.join("run"))
        .env("GIT_CONFIG_GLOBAL", files.ro_dir.join(".gitconfig"))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("OPENCODE_PASSWORD", &password);
    for (key, value) in &role_plan.env {
        if crate::engine::settings::validate_external_env_key(key).is_ok() {
            command.env(key, value);
        }
    }
    for (key, secret_val) in external_secrets {
        if crate::engine::settings::validate_external_env_key(key).is_ok() {
            command.env(key, secret_val.expose());
        }
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("OpenCode's private server cannot start: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut ready = false;
    while Instant::now() < deadline {
        if TcpStream::connect_timeout(
            &format!("127.0.0.1:{port}")
                .parse()
                .expect("loopback address"),
            Duration::from_millis(100),
        )
        .is_ok()
        {
            ready = true;
            break;
        }
        if !crate::run::process_alive(child.id()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !ready {
        let _ = child.kill();
        let _ = child.wait();
        return Err("OpenCode's private server did not open its loopback port".to_owned());
    }
    std::thread::sleep(Duration::from_millis(800));
    let auth = format!(
        "Basic {}",
        base64(format!("opencode:{password}").as_bytes())
    );
    let http = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let body = json!({"title": "warm", "location": {"directory": plan.workspace}});
    let response = http
        .post(format!("{url}/api/session"))
        .header("Authorization", &auth)
        .header("Content-Type", "application/json")
        .send(serde_json::to_vec(&body).expect("the warm session body"));
    match response {
        Ok(reply) if reply.status().is_success() => {}
        Ok(reply) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "OpenCode's private session could not be created (HTTP {})",
                reply.status()
            ));
        }
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "OpenCode's private session could not be created: {error}"
            ));
        }
    }
    let socket = files.mcp_socket.as_ref().ok_or_else(|| {
        "OpenCode's MCP socket is missing from the private launch files".to_owned()
    })?;
    let mut mcp_cmd = vec![
        files.key_helper.display().to_string(),
        "--mcp-forgejo-connect".to_owned(),
        socket.display().to_string(),
    ];
    if let Some(cookie) = files.mcp_cookie.as_ref() {
        mcp_cmd.push(cookie.display().to_string());
    }
    let body = json!({"config": {
        "type": "local",
        "command": mcp_cmd,
        "codemode": role_plan.tool_profile != "mcp-only",
        "timeout": {"startup": 20000, "catalog": 20000, "execution": 120000}
    }});
    let added = http
        .put(format!("{url}/api/experimental/mcp/gewu_forgejo"))
        .header("Authorization", &auth)
        .header("Content-Type", "application/json")
        .send(serde_json::to_vec(&body).expect("the MCP config body"));
    match added {
        Ok(reply) if reply.status().is_success() => {}
        Ok(reply) => {
            let status = reply.status();
            let list = http
                .get(format!("{url}/api/mcp"))
                .header("Authorization", &auth)
                .call()
                .ok()
                .and_then(|response| response.into_body().read_to_string().ok())
                .unwrap_or_default();
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "OpenCode's Forgejo MCP server could not be added (HTTP {status}; MCP list: {list})"
            ));
        }
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "OpenCode's Forgejo MCP server could not be added: {error}"
            ));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if socket_parent.join("tools-ready-6").is_file() {
            return Ok(Some((HelperProcess { child }, url, password)));
        }
        if !crate::run::process_alive(child.id()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("OpenCode's private server did not register all six MCP tools".to_owned())
}

/// One tool call still open in the native event stream.
#[derive(Debug, Clone)]
struct OpenCall {
    index: u32,
    tool: String,
    args: String,
    started: Instant,
}

/// Redact a known secret in raw, JSON-escaped and line-split forms before any
/// event or transcript persistence. Exact replacement is tried first; the escaped
/// JSON form covers a native program emitting a JSON string.
fn redact_native(secret: &Secret, text: &str) -> String {
    let mut out = secret.redact(text);
    if let Ok(quoted) = serde_json::to_string(secret.expose()) {
        let escaped = quoted.trim_matches('"');
        if escaped != secret.expose() && out.contains(escaped) {
            out = out.replace(escaped, "[redacted]");
        }
    }
    out
}

/// Streaming per-line secret redactor that preserves valid multi-megabyte JSON
/// event lines verbatim while blocking secrets split across 2+ lines across ALL
/// `Secret::redaction_patterns()` forms (primary key, `Secret::also` extra
/// credentials, JSON-escaped, URL-percent-encoded, and Base64).
///
/// A pending withheld fragment is NEVER merged onto an unrelated subsequent
/// physical line: if the next line diverges (including a multi-MB JSON event),
/// the withheld fragment is emitted separately with its trailing partial prefix
/// redacted and the new line is processed independently with zero copying into
/// `withheld`.
#[derive(Default)]
struct NativeLineRedactor {
    /// Raw text withheld because it currently ends with a `>= 4`-byte proper
    /// prefix of a known secret pattern.
    withheld: String,
    /// Rolling raw tail (at most `max_pattern_len - 1`, capped at 256 chars) of
    /// already-emitted text, used solely to detect secrets that start with a
    /// short prefix at the end of an earlier emitted line and finish on a later
    /// line, without ever duplicating previous-line bytes into the new line.
    prev_tail: String,
}

fn redact_with_patterns(text: &str, patterns: &[String]) -> String {
    let mut out = text.to_owned();
    for pat in patterns {
        if out.contains(pat.as_str()) {
            out = out.replace(pat.as_str(), crate::credentials::REDACTED);
        }
    }
    out
}

/// Length in bytes of the longest `>= 4`-byte proper prefix of any pattern in
/// `patterns` that matches a suffix of `text`, or `0` if none.
fn trailing_proper_prefix_len(text: &str, patterns: &[String]) -> usize {
    let mut best = 0usize;
    for pat in patterns {
        let max_len = pat.len().saturating_sub(1).min(text.len());
        if max_len < 4 {
            continue;
        }
        for (idx, _) in pat.char_indices() {
            if idx >= 4 && idx <= max_len && text.ends_with(&pat[..idx]) {
                best = best.max(idx);
            }
        }
    }
    best
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.is_empty() {
        return String::new();
    }
    let mut start = text.len();
    let mut count = 0usize;
    for (idx, _) in text.char_indices().rev() {
        start = idx;
        count += 1;
        if count == max_chars {
            break;
        }
    }
    text[start..].to_owned()
}

fn head_bytes_floor(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn tail_bytes_ceil(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Find the earliest start (in `prefix`) and furthest end (in `suffix`) of any
/// pattern in `patterns` that strictly straddles the boundary between `prefix`
/// and `suffix` (`start < prefix.len()` and `end > prefix.len()`).
fn straddling_match(prefix: &str, suffix_head: &str, patterns: &[String]) -> Option<(usize, usize)> {
    if prefix.is_empty() || suffix_head.is_empty() {
        return None;
    }
    let boundary = format!("{prefix}{suffix_head}");
    let split = prefix.len();
    let mut best_start: Option<usize> = None;
    let mut best_consumed = 0usize;
    for pat in patterns {
        let mut search_from = 0usize;
        while let Some(rel) = boundary[search_from..].find(pat.as_str()) {
            let start = search_from + rel;
            let end = start + pat.len();
            if start < split && end > split {
                best_start = Some(best_start.map_or(start, |cur| cur.min(start)));
                best_consumed = best_consumed.max(end - split);
            }
            search_from = start + 1;
            while search_from < boundary.len() && !boundary.is_char_boundary(search_from) {
                search_from += 1;
            }
        }
    }
    best_start.map(|s| (s, best_consumed))
}

impl NativeLineRedactor {
    /// Maximum bytes buffered in `withheld` before forcing a safe prefix-redacted flush.
    const MAX_WITHHELD_BYTES: usize = 64 * 1024;

    /// Process one native stdout/stderr line. Returns zero, one, or two physical
    /// output lines:
    /// - `[]` when the line is withheld pending disambiguation of a split secret;
    /// - `[line]` for ordinary lines or completed split secrets;
    /// - `[flushed_withheld, line]` when a pending withheld prefix diverges from
    ///   a new physical event (preserving valid multi-MB JSON on `line`).
    fn push_line(&mut self, secret: &Secret, line: &str) -> Vec<String> {
        let patterns = secret.redaction_patterns();
        if patterns.is_empty() {
            return vec![line.to_owned()];
        }
        let max_pat_bytes = patterns.iter().map(|p| p.len()).max().unwrap_or(0);
        let max_tail_chars = patterns
            .iter()
            .map(|p| p.chars().count().saturating_sub(1))
            .max()
            .unwrap_or(0)
            .min(256);

        let mut emitted = Vec::new();

        if !self.withheld.is_empty() {
            // Blank line between split fragments stays withheld without flushing.
            if line.is_empty() {
                return emitted;
            }

            // Build only a bounded suffix window of `(prev_tail + withheld)` plus a
            // bounded prefix window of `line` (never copying a multi-MB `line`).
            let raw_ctx = if self.withheld.len() >= max_pat_bytes || self.prev_tail.is_empty() {
                tail_bytes_ceil(&self.withheld, max_pat_bytes).to_owned()
            } else {
                let mut s = String::with_capacity(self.prev_tail.len() + self.withheld.len());
                s.push_str(&self.prev_tail);
                s.push_str(&self.withheld);
                tail_bytes_ceil(&s, max_pat_bytes).to_owned()
            };
            let head = head_bytes_floor(line, max_pat_bytes);

            // 1. Does `line` complete a secret strictly straddling the withheld/line boundary?
            if let Some((ctx_start, line_consumed)) = straddling_match(&raw_ctx, head, &patterns) {
                let withheld_raw = std::mem::take(&mut self.withheld);
                let tail_in_withheld = raw_ctx.len().saturating_sub(ctx_start);
                let keep_withheld = withheld_raw.len().saturating_sub(tail_in_withheld);
                let mut merged = String::with_capacity(
                    keep_withheld
                        + crate::credentials::REDACTED.len()
                        + line.len().saturating_sub(line_consumed),
                );
                merged.push_str(&redact_with_patterns(
                    &withheld_raw[..keep_withheld],
                    &patterns,
                ));
                merged.push_str(crate::credentials::REDACTED);
                let rest = &line[line_consumed..];
                let rest_redacted = redact_with_patterns(rest, &patterns);
                merged.push_str(&rest_redacted);
                self.prev_tail = tail_chars(&merged, max_tail_chars);
                emitted.push(merged);
                return emitted;
            }

            // 2. Does a short `line` genuinely continue a `>= 4`-byte proper prefix
            //    that started inside `raw_ctx`? (e.g., 3-line split middle fragment).
            if line.len() < max_pat_bytes
                && self.withheld.len().saturating_add(line.len()) < Self::MAX_WITHHELD_BYTES
            {
                let joined = format!("{raw_ctx}{line}");
                let pfx = trailing_proper_prefix_len(&joined, &patterns);
                if pfx >= 4 && joined.len().saturating_sub(pfx) < raw_ctx.len() {
                    self.withheld.push_str(line);
                    return emitted;
                }
            }

            // 3. Divergence: `line` is a separate physical event (e.g. a normal line or a
            //    multi-MB JSON event). Flush `withheld` separately with its trailing partial
            //    prefix redacted, then process `line` independently with zero merging!
            if let Some(flushed) = self.flush_withheld(&patterns, max_pat_bytes) {
                emitted.push(flushed);
            }
        }

        // Ordinary (including multi-MB) line path when `self.withheld` is empty.
        if !self.prev_tail.is_empty() && !line.is_empty() {
            let head = head_bytes_floor(line, max_pat_bytes);
            if let Some((_, line_consumed)) = straddling_match(&self.prev_tail, head, &patterns) {
                let mut out = String::with_capacity(
                    crate::credentials::REDACTED.len() + line.len().saturating_sub(line_consumed),
                );
                out.push_str(crate::credentials::REDACTED);
                out.push_str(&redact_with_patterns(&line[line_consumed..], &patterns));
                self.prev_tail = tail_chars(&out, max_tail_chars);
                emitted.push(out);
                return emitted;
            }
            if line.len() < max_pat_bytes {
                let joined = format!("{}{}", self.prev_tail, line);
                let pfx = trailing_proper_prefix_len(&joined, &patterns);
                if pfx >= 4 && joined.len().saturating_sub(pfx) < self.prev_tail.len() {
                    self.withheld.push_str(line);
                    return emitted;
                }
            }
        }

        // Check only the last `max_pat_bytes` bytes of `line` so multi-MB lines stay O(1).
        let line_tail = tail_bytes_ceil(line, max_pat_bytes);
        if line.len() < Self::MAX_WITHHELD_BYTES
            && trailing_proper_prefix_len(line_tail, &patterns) >= 4
        {
            self.withheld.push_str(line);
            return emitted;
        }

        // Standard emission: never truncates or alters valid JSON; keeps rolling raw tail
        // so any subsequent continuation line is caught via `prev_tail`.
        let out = redact_with_patterns(line, &patterns);
        if out.len() != line.len() {
            self.prev_tail = tail_chars(&out, max_tail_chars);
        } else if line.len() < max_pat_bytes && !self.prev_tail.is_empty() {
            let mut combined = String::with_capacity(self.prev_tail.len() + line.len());
            combined.push_str(&self.prev_tail);
            combined.push_str(line);
            self.prev_tail = tail_chars(&combined, max_tail_chars);
        } else {
            self.prev_tail = tail_chars(line, max_tail_chars);
        }
        emitted.push(out);
        emitted
    }

    fn flush_withheld(&mut self, patterns: &[String], max_pat_bytes: usize) -> Option<String> {
        if self.withheld.is_empty() {
            return None;
        }
        let raw = std::mem::take(&mut self.withheld);
        let mut out = redact_with_patterns(&raw, patterns);
        // Scrub any trailing partial prefix (either solely within `out` or straddling
        // `self.prev_tail` + `out`) so a diverged/EOF withheld fragment never leaks a
        // partial secret prefix.
        let mut scrub_len = trailing_proper_prefix_len(tail_bytes_ceil(&out, max_pat_bytes), patterns);
        if !self.prev_tail.is_empty() && out.len() < max_pat_bytes {
            let joined = format!("{}{}", self.prev_tail, out);
            let pfx = trailing_proper_prefix_len(&joined, patterns);
            if pfx >= 4 && joined.len().saturating_sub(pfx) < self.prev_tail.len() {
                scrub_len = scrub_len.max(out.len());
            }
        }
        if scrub_len > 0 {
            let keep = out.len().saturating_sub(scrub_len);
            out.truncate(keep);
            out.push_str(crate::credentials::REDACTED);
        }
        self.prev_tail.clear();
        Some(out)
    }

    /// Flush any withheld text at stream EOF, redacting any trailing partial
    /// secret prefix so neither raw secret fragments nor non-secret text are
    /// lost at EOF.
    fn finish(&mut self, secret: &Secret) -> Option<String> {
        if self.withheld.is_empty() {
            return None;
        }
        let patterns = secret.redaction_patterns();
        if patterns.is_empty() {
            self.prev_tail.clear();
            return Some(std::mem::take(&mut self.withheld));
        }
        let max_pat_bytes = patterns.iter().map(|p| p.len()).max().unwrap_or(0);
        self.flush_withheld(&patterns, max_pat_bytes)
    }
}

/// The facts the product reads from the native stream.
#[derive(Debug)]
struct NativeState {
    /// The per-harness terminal-outcome model. It owns the terminal decision,
    /// the ordered failure timeline and the text that is safe to commit.
    outcome: NativeOutcome,
    open: HashMap<String, OpenCall>,
    failed_call: Option<String>,
    first_failure: Option<String>,
    refused_write: Option<String>,
    wrote: bool,
    workspace_wrote: bool,
    /// The local work the workspace comparison found, when it found any.
    local_work: crate::workspace::WorkspaceChanges,
    pr_ok: bool,
    pr_updated: bool,
    comment_ok: bool,
    forgejo_write_ok: bool,
    forgejo_read_ok: bool,
    pushed: bool,
    uncertain_write: bool,
    tool_ok: bool,
    checked_empty: bool,
}

impl Default for NativeState {
    fn default() -> Self {
        Self::new(Program::Builtin)
    }
}

impl NativeState {
    fn new(program: Program) -> Self {
        Self {
            outcome: NativeOutcome::new(program),
            open: HashMap::new(),
            failed_call: None,
            first_failure: None,
            refused_write: None,
            wrote: false,
            workspace_wrote: false,
            local_work: crate::workspace::WorkspaceChanges::default(),
            pr_ok: false,
            pr_updated: false,
            comment_ok: false,
            forgejo_write_ok: false,
            forgejo_read_ok: false,
            pushed: false,
            uncertain_write: false,
            tool_ok: false,
            checked_empty: false,
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn codex_tool_approvals() -> String {
    codex_tool_approvals_for(&crate::engine::settings::RolePermissions::default())
}

fn codex_tool_approvals_for(permissions: &crate::engine::settings::RolePermissions) -> String {
    let mut text = String::new();
    for tool in crate::forgejo_tools::allowed_tool_names(permissions) {
        text.push_str(&format!(
            "\n[mcp_servers.gewu_forgejo.tools.{tool}]\napproval_mode = \"approve\"\n"
        ));
    }
    text
}

fn non_success_reason(state: &NativeState) -> String {
    if let Some(terminal) = state.outcome.terminal_failure_reason() {
        return terminal;
    }
    if let Some(first) = state
        .outcome
        .first_tool_failure()
        .or(state.first_failure.as_ref())
    {
        return first.clone();
    }
    if let Some(refused) = state.refused_write.as_ref() {
        return refused.clone();
    }
    if let Some(failed) = state.failed_call.as_ref() {
        return failed.clone();
    }
    if state.uncertain_write {
        return "the Forgejo write request was accepted but its result could not be read; the effect is uncertain".to_owned();
    }
    if observed_work(state) {
        // The run did record local work, but the requested remote work is not
        // verified. State that directly; the denial sentences below would
        // contradict the "workspace changed" clause that precedes this reason.
        return "the requested remote work was not verified; the local change is recorded"
            .to_owned();
    }
    if !state.outcome.saw_tool() {
        // Codex's in-run workspace sandbox can refuse a command without emitting a
        // JSON event at all; the refusal reaches only the model, not this stream.
        // With no supported event surface the product cannot name the denial, but
        // it must not claim success for work whose tool calls left no confirmed
        // result. Say exactly what is known — independent of prompt language.
        return match state.outcome.program() {
            Some(Program::Codex) => "the native program ended successfully but no tool call or workspace change was observed; Codex's own workspace sandbox can refuse a command without emitting an event, so the requested work is unconfirmed and this run is not a success".to_owned(),
            _ => "the native program ended successfully but no tool call or workspace change was observed, so the requested work is unconfirmed and this run is not a success".to_owned(),
        };
    }
    "the native program finished without verified success; no matching tool or work fact was recorded".to_owned()
}

/// The local work's own sentence, including the boolean-only fallback older tests
/// and records may carry.
fn local_reason(state: &NativeState) -> Option<String> {
    state.local_work.reason().or_else(|| {
        state
            .workspace_wrote
            .then(|| "workspace changed: a local change was recorded".to_owned())
    })
}

/// Whether the run recorded a failure cause worth putting beside its local work.
fn has_failure_cause(state: &NativeState) -> bool {
    state.outcome.terminal_failure_reason().is_some()
        || state.outcome.first_tool_failure().is_some()
        || state.first_failure.is_some()
        || state.refused_write.is_some()
        || state.failed_call.is_some()
        || state.uncertain_write
}

fn run_reason(ending: RunEnding, summary: &str, state: &NativeState) -> Option<String> {
    match ending {
        RunEnding::Succeeded => (!summary.trim().is_empty()).then(|| summary.to_owned()),
        RunEnding::NoWork => Some(if summary.trim().is_empty() {
            "there was no assigned work".to_owned()
        } else {
            summary.to_owned()
        }),
        RunEnding::Warned => {
            let local = local_reason(state);
            match local {
                Some(local) if has_failure_cause(state) => {
                    Some(format!("{local}; {}", non_success_reason(state)))
                }
                Some(local) => Some(local),
                None => Some(non_success_reason(state)),
            }
        }
        RunEnding::Refused => Some(non_success_reason(state)),
        RunEnding::Stopped => (!summary.trim().is_empty()).then(|| summary.to_owned()),
    }
}

/// Run one native program. The caller has already read the instruction, key, skills
/// and declared steps; this function owns the program and its records.
#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    plan: &crate::run::RunPlan,
    native: &NativePlan,
    role_plan: &crate::run::RoleRunPlan,
    external_secrets: &BTreeMap<String, Secret>,
    instruction: &[u8],
    secret: &Secret,
    mut tool_index: u32,
    shell: &Shell,
    transcript: &mut Transcript,
    log: &mut RunLog,
) -> RunEnd {
    let Some(program) = Program::parse(&native.harness) else {
        return RunEnd::failed(format!(
            "the saved program `{}` is not one this product knows",
            native.harness
        ));
    };
    let Some(protocol) = Protocol::parse(&native.protocol) else {
        return RunEnd::failed(format!(
            "the saved connection type `{}` is not one this product knows",
            native.protocol
        ));
    };
    if let Some(error) = crate::harness::compatibility_error(program, protocol) {
        return RunEnd::failed(error);
    }
    if shell.method != crate::confinement::Method::Landlock {
        return RunEnd::failed(
            "native programs need the automatic file boundary; this computer does not have it"
                .to_owned(),
        );
    }
    let Some(temp) = shell.temp.as_ref() else {
        return RunEnd::failed(
            "native programs need the automatic file boundary; this computer does not have it"
                .to_owned(),
        );
    };

    // Prefer the role's warm resident HarnessRuntime when available (strictly
    // ephemeral per-wake session, authenticated with its 256-bit role cookie,
    // same Landlock boundary and objective ledger).
    if let (Some(socket), Some(cookie)) = (
        role_plan.runtime_socket.as_deref(),
        role_plan.runtime_cookie.as_deref(),
    ) && crate::harness_runtime::ping_socket(socket, cookie)
    {
        match run_via_resident_runtime(
            socket,
            cookie,
            plan,
            native,
            program,
            instruction,
            secret,
            tool_index,
            shell,
            transcript,
            log,
        ) {
            Ok(end) => return end,
            Err(reason) => {
                log.line(&format!(
                    "role runtime unavailable ({reason}); falling back to direct isolated launch"
                ));
            }
        }
    }

    let model_proxy = match crate::model_proxy::ModelProxy::start_secure(
        &native.base_url,
        Duration::from_secs(plan.timeout_secs.max(1)),
        crate::model_proxy::IDLE_TIMEOUT,
        secret.clone(),
        protocol,
        program == Program::Codex && protocol == Protocol::Responses,
        role_plan.tool_profile == "mcp-only",
    ) {
        Ok(proxy) => proxy,
        Err(reason) => return RunEnd::failed(reason),
    };
    let redacted_secret = secret
        .clone()
        .with_extra_redactions([Secret::new(model_proxy.proxy_secret().to_owned())]);
    let secret = &redacted_secret;
    let proxy_key = model_proxy.proxy_secret().to_owned();
    let mut files = match prepare_files(
        plan,
        native,
        role_plan,
        external_secrets,
        program,
        protocol,
        shell,
        temp,
        &proxy_key,
    ) {
        Ok(files) => files,
        Err(reason) => return RunEnd::failed(reason),
    };
    files.model_url = Some(model_proxy.url());
    log.line("model transport: authenticated supervisor proxy");
    log.line(&format!(
        "native program: {} {} at {}",
        program.label(),
        native.version,
        files.program.display()
    ));
    let mcp_server = match McpServer::start(plan, shell, temp, &files.ro_dir, &files.key_helper) {
        Ok(server) => server,
        Err(reason) => return RunEnd::failed(reason),
    };
    if let Some(server) = mcp_server.as_ref() {
        files.mcp_state = Some(server.state().to_path_buf());
        files.mcp_socket = Some(server.socket.clone());
        files.mcp_cookie = Some(server.cookie.clone());
        log.line(&format!("mcp bridge: {}", server.socket.display()));
    } else {
        log.line("mcp bridge: off — no Forgejo context or own token");
    }
    let _mcp_server = mcp_server;
    let git_proxy =
        match crate::git_proxy::GitProxy::start(&shell.run_dir, &plan.agent, &plan.credentials) {
            Ok(proxy) => proxy,
            Err(reason) => return RunEnd::failed(reason),
        };
    log.line(if git_proxy.is_some() {
        "native Git: fixed supervisor transport"
    } else {
        "native Git: no supervisor transport"
    });
    if let Some(proxy) = git_proxy.as_ref() {
        let path = files.ro_dir.join(".gitconfig");
        let text = format!("[http]\n\tproxy = {}\n", proxy.url());
        if let Err(error) = crate::mode::write_private_nofollow(&path, text.as_bytes()) {
            return RunEnd::failed(format!(
                "the native Git transport config cannot be written: {error}"
            ));
        }
    }

    let _model_proxy = model_proxy;

    // Codex reads model metadata by id; a known id can select Responses Lite or
    // code mode, whose tool lists are not plain functions either. A one-model
    // catalog keeps Codex's own instructions but pins the tool surface to direct
    // function tools, which is the surface the bridge presents.
    if program == Program::Codex && protocol == Protocol::Responses {
        match write_codex_catalog(
            &files,
            &native.model,
            native.vision,
            role_plan.tool_profile == "mcp-only",
        ) {
            Ok(Some(path)) => {
                files.model_catalog = Some(path);
                log.line("Codex model metadata: direct function tools");
            }
            Ok(None) => {}
            Err(reason) => log.line(&format!("Codex model metadata: {reason}")),
        }
    }

    let workspace_before = crate::workspace::snapshot_workspace(&plan.workspace);
    let (mut argv, envs, config_note) =
        match build_launch(plan, native, role_plan, program, protocol, &files) {
        Ok(launch) => launch,
        Err(reason) => return RunEnd::failed(reason),
    };
    log.line(&format!("native configuration: {config_note}"));

    let mut opencode_server = None;
    let mut opencode_password = None;
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => return RunEnd::failed(format!("this program cannot be found: {error}")),
    };
    if program == Program::Opencode {
        match start_opencode_server(&files, plan, role_plan, external_secrets, &exe, shell) {
            Ok(Some((server, url, password))) => {
                let mut adjusted = vec![
                    argv[0].clone(),
                    "run".to_owned(),
                    "--server".to_owned(),
                    url,
                ];
                adjusted.extend(
                    argv.iter()
                        .skip(2)
                        .filter(|arg| *arg != "--standalone")
                        .cloned(),
                );
                argv = adjusted;
                opencode_server = Some(server);
                opencode_password = Some(password);
                log.line("OpenCode: workspace session and MCP bridge ready");
            }
            Ok(None) => {}
            Err(reason) => return RunEnd::failed(reason),
        }
    }
    let _opencode_server = opencode_server;

    let spec = files.ro_dir.join("confined-program.json");
    let mut read_paths = vec![
        files.install_root.display().to_string(),
        files.ro_dir.display().to_string(),
    ];
    if let Some(exe_parent) = files.key_helper.parent() {
        read_paths.push(exe_parent.display().to_string());
    }
    if let Some(mcp_dir) = files.mcp_socket.as_ref().and_then(|path| path.parent()) {
        read_paths.push(mcp_dir.display().to_string());
    }
    let mut write_paths = vec![
        files.home.display().to_string(),
        files.tmp.display().to_string(),
        files.config.display().to_string(),
    ];
    match program {
        Program::Pi => write_paths.push(files.root.join("pi").display().to_string()),
        Program::Codex => write_paths.push(files.root.join("codex").display().to_string()),
        Program::Dsh => write_paths.push(files.root.join("dsh").display().to_string()),
        Program::Opencode | Program::Builtin => {}
    }
    if let Err(error) = write_json(
        &spec,
        &json!({
            "workspace": plan.workspace.display().to_string(),
            "workspace_read_only": role_plan.workspace_read_only,
            "program": argv.first().cloned().unwrap_or_default(),
            "args": argv.iter().skip(1).cloned().collect::<Vec<_>>(),
            "read": read_paths,
            "write": write_paths,
        }),
    ) {
        return RunEnd::failed(format!("the native launch plan cannot be written: {error}"));
    }

    // Open the event log strictly outside harness-writable `files.root` and BEFORE
    // spawning the child, using O_NOFOLLOW so a symlink cannot hijack the append.
    let mut event_file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(crate::mode::SECRET_FILE_MODE)
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
        .open(shell.run_dir.join("native-events.jsonl"))
    {
        Ok(file) => file,
        Err(error) => {
            return RunEnd::failed(format!("the native event record cannot be opened: {error}"));
        }
    };

    let mut command = Command::new(&exe);
    command
        .arg("--confined-program")
        .arg(&spec)
        .current_dir(&plan.workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.env_clear();
    for (key, value) in crate::confinement::safe_environment(std::env::vars_os()) {
        command.env(key, value);
    }
    command
        .env("HOME", &files.home)
        .env("TMPDIR", &files.tmp)
        .env("XDG_CONFIG_HOME", files.config.join("config"))
        .env("XDG_STATE_HOME", files.config.join("state"))
        .env("XDG_CACHE_HOME", files.config.join("cache"))
        .env("XDG_RUNTIME_DIR", files.config.join("run"))
        .env("GIT_CONFIG_GLOBAL", files.ro_dir.join(".gitconfig"))
        .env("GEWU_AGENT", &plan.agent)
        .env("GEWU_RUN_ID", &plan.run_id)
        .env("GEWU_WORKSPACE", &plan.workspace);
    for (key, value) in &role_plan.env {
        if let Err(reason) = crate::engine::settings::validate_external_env_key(key) {
            return RunEnd::failed(reason);
        }
        command.env(key, value);
    }
    for (key, secret_val) in external_secrets {
        if let Err(reason) = crate::engine::settings::validate_external_env_key(key) {
            return RunEnd::failed(reason);
        }
        command.env(key, secret_val.expose());
    }
    for (key, value) in envs {
        command.env(key, value);
    }
    if role_plan.workspace_read_only {
        command.env("GIT_OPTIONAL_LOCKS", "0");
    }
    if let Some(password) = opencode_password.as_deref() {
        command.env("OPENCODE_PASSWORD", password);
    }
    // The native program never receives the Forgejo token or an askpass path.
    // Its Git transport is a fixed-target loopback proxy owned by this supervisor.
    command.env("GIT_TERMINAL_PROMPT", "0");
    let _git_proxy = git_proxy;

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return RunEnd::failed(format!("{} could not be started: {error}", program.label()));
        }
    };
    let pid = child.id();
    if let Err(error) = crate::run::write_native_identity(shell.run_dir.as_path(), pid) {
        let _ = child.kill();
        let _ = child.wait();
        return RunEnd::failed(format!(
            "the native program started but its identity cannot be recorded: {error}"
        ));
    }
    if let Some(stdin) = child.stdin.as_mut() {
        if let Err(error) = stdin.write_all(instruction) {
            let _ = child.kill();
            let _ = child.wait();
            return RunEnd::failed(format!(
                "the instruction cannot be sent to the program: {error}"
            ));
        }
    }
    drop(child.stdin.take());

    let push_watch = crate::workspace::watch_push(&plan.workspace);
    let mut state = NativeState::new(program);
    let mut stderr_lines: Vec<String> = Vec::new();
    let mut progress_written = String::new();

    let (tx, rx) = mpsc::channel::<(bool, String)>();
    if let Some(stdout) = child.stdout.take() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let _ = tx.send((true, line));
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                let _ = tx.send((false, line));
            }
        });
    }
    drop(tx);

    let mut stdout_redactor = NativeLineRedactor::default();
    let mut stderr_redactor = NativeLineRedactor::default();
    let mut status = None;
    while status.is_none() {
        while let Ok((is_stdout, line)) = rx.try_recv() {
            if is_stdout {
                for cleaned in stdout_redactor.push_line(secret, &line) {
                    if let Err(error) = writeln!(event_file, "{cleaned}") {
                        log.line(&format!(
                            "the native event record cannot be written: {error}"
                        ));
                    }
                    handle_event(
                        &cleaned,
                        program,
                        &mut state,
                        &mut tool_index,
                        plan,
                        transcript,
                        log,
                    );
                    write_progress(shell, &state, &mut progress_written, log);
                }
            } else {
                for cleaned in stderr_redactor.push_line(secret, &line) {
                    if !cleaned.trim().is_empty() {
                        if stderr_lines.len() < 64 {
                            stderr_lines.push(cleaned.clone());
                        }
                        log.block(&cleaned);
                        // Codex's JSON stream is silent about a retry that recovers, but
                        // its own warning names the status. Surface that temporary fact
                        // while it is happening; it never decides the run's ending.
                        if state.outcome.observe_retry_text(&cleaned) {
                            write_progress(shell, &state, &mut progress_written, log);
                        }
                    }
                }
            }
        }
        status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => {
                let _ = child.kill();
                return RunEnd::failed(format!("the native program cannot be awaited: {error}"));
            }
        };
        if status.is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    // Drain lines that were already in the pipe when the process exited.
    while let Ok((is_stdout, line)) = rx.recv_timeout(Duration::from_millis(200)) {
        if is_stdout {
            for cleaned in stdout_redactor.push_line(secret, &line) {
                let _ = writeln!(event_file, "{cleaned}");
                handle_event(
                    &cleaned,
                    program,
                    &mut state,
                    &mut tool_index,
                    plan,
                    transcript,
                    log,
                );
                write_progress(shell, &state, &mut progress_written, log);
            }
        } else {
            for cleaned in stderr_redactor.push_line(secret, &line) {
                if !cleaned.trim().is_empty() {
                    if stderr_lines.len() < 64 {
                        stderr_lines.push(cleaned.clone());
                    }
                    log.block(&cleaned);
                }
            }
        }
    }
    if let Some(cleaned) = stdout_redactor.finish(secret) {
        let _ = writeln!(event_file, "{cleaned}");
        handle_event(
            &cleaned,
            program,
            &mut state,
            &mut tool_index,
            plan,
            transcript,
            log,
        );
        write_progress(shell, &state, &mut progress_written, log);
    }
    if let Some(cleaned) = stderr_redactor.finish(secret)
        && !cleaned.trim().is_empty()
    {
        if stderr_lines.len() < 64 {
            stderr_lines.push(cleaned.clone());
        }
        log.block(&cleaned);
    }

    if let Some(pushed) = crate::workspace::pushed_during(&push_watch) {
        let repository = crate::workspace::remote_full_name(&pushed.repository);
        let base = crate::workspace::default_branch_of(&pushed.repository);
        let _ = crate::run::write_push_witness_at(
            &shell.run_dir,
            &pushed.branch,
            &pushed.remote_ref,
            repository.as_deref(),
            base.as_deref(),
        );
        state.wrote = true;
        state.pushed = true;
    }
    apply_ledger(&files, transcript, &mut state);
    let local = crate::workspace::changes_since(&workspace_before, &plan.workspace);
    if !local.is_empty() {
        let _ = crate::run::write_local_work(&shell.run_dir, &local);
        state.wrote = true;
        state.workspace_wrote = true;
        state.local_work = local;
    }

    let exit = status.expect("the child exited");
    if let Some(call) = state.open.values().next().cloned() {
        finish_call(
            &call,
            Some(1),
            None,
            "the program exited before this tool finished".to_owned(),
            transcript,
            log,
            &mut state,
        );
    }
    let resolution = state.outcome.finish(exit.code(), SupervisorEnd::Natural);
    // The natural ending is the final progress state too. OpenCode has no terminal
    // event, so without this its last persisted state would remain "retrying".
    match resolution.disposition {
        Disposition::Failed => {
            if let Some(reason) = resolution.reason.as_deref() {
                let _ = crate::run::write_native_progress(
                    &shell.run_dir,
                    "failed",
                    reason,
                    true,
                    state.outcome.tool_warning().map(String::as_str),
                );
            }
        }
        Disposition::Succeeded => {
            let _ = crate::run::write_native_progress(
                &shell.run_dir,
                "succeeded",
                "",
                true,
                state.outcome.tool_warning().map(String::as_str),
            );
        }
        Disposition::Stopped | Disposition::TimedOut => {}
    }
    // Commit only the text the harness marked successful. Failed or retried
    // attempts never reach the durable transcript.
    for text in state.outcome.committed_texts() {
        let _ = transcript.append(&Record::native_text(text.clone()));
    }
    let stderr_reason = stderr_cause(&stderr_lines);
    let generic_exit = resolution.reason.as_deref().is_none_or(|reason| {
        reason.starts_with("the native program exited with code")
            || reason == "the native program was ended by a signal"
    });
    let reason = if generic_exit {
        stderr_reason
            .clone()
            .or_else(|| resolution.reason.clone())
            .or_else(|| {
                exit.signal()
                    .map(|signal| format!("the program was ended by signal {signal}"))
            })
            .unwrap_or_else(|| format!("the program exited with code {}", exit.code().unwrap_or(1)))
    } else {
        resolution
            .reason
            .clone()
            .or(stderr_reason)
            .unwrap_or_else(|| format!("the program exited with code {}", exit.code().unwrap_or(1)))
    };
    if !exit.success() {
        return RunEnd::failed(reason);
    }
    if resolution.disposition == Disposition::Failed {
        return RunEnd::failed(reason);
    }
    if resolution.disposition != Disposition::Succeeded {
        return RunEnd::failed(
            "the native program ended without a completion event; the run is not a success"
                .to_owned(),
        );
    }

    let summary = resolution
        .text
        .as_deref()
        .map(|text| model::whole_message(text, 4000))
        .unwrap_or_default();
    let evidence = RunEvidence {
        failed_call: state.failed_call.clone(),
        refused_write: state.refused_write.clone(),
        wrote: state.wrote,
        checked_empty: state.checked_empty,
        remote: state.pr_ok || state.pushed || state.comment_ok || state.forgejo_write_ok,
        read: (state.tool_ok || state.forgejo_read_ok) && state.local_work.is_empty(),
        ..RunEvidence::default()
    };
    let instruction = String::from_utf8_lossy(instruction);
    // The transcript-derived facts in `execute` decide the final mark and work
    // line purely from objective tool/MCP/Git/workspace ledgers — no English prose
    // verb classifier is consulted, so Chinese and English role prompts behave
    // identically.
    let ending = if state.uncertain_write {
        RunEnding::Warned
    } else {
        crate::agent_run::ending_for_instruction(&instruction, &summary, &evidence)
    };
    let reason = run_reason(ending, &summary, &state);
    RunEnd {
        exit_code: 0,
        reason,
        ending,
    }
}

/// Execute one stateless wakeup on this role's resident `HarnessRuntime` host.
///
/// The resident host keeps the harness runtime warm inside Landlock and opens a
/// strictly ephemeral session per wakeup (`sessionId = run_id` / `new_session` /
/// `thread/start { ephemeral: true }` / `--archived` run). All transcripts, push
/// witnesses, local diffs, MCP ledgers and outcome resolution stay owned here.
#[allow(clippy::too_many_arguments)]
fn run_via_resident_runtime(
    socket: &Path,
    cookie: &str,
    plan: &crate::run::RunPlan,
    native: &NativePlan,
    program: Program,
    instruction: &[u8],
    secret: &Secret,
    mut tool_index: u32,
    shell: &Shell,
    transcript: &mut Transcript,
    log: &mut RunLog,
) -> Result<RunEnd, String> {
    // Keep per-run MCP ledger/counter strictly beneath `shell.run_dir` (inside
    // state_root, completely inaccessible to Landlock-confined harnesses).
    let mcp_state = shell.run_dir.join("mcp-state");
    std::fs::create_dir_all(&mcp_state)
        .map_err(|e| format!("runtime mcp-state dir cannot be created: {e}"))?;
    let _ = crate::mode::set_mode(&mcp_state, crate::mode::PRIVATE_DIR_MODE);
    let ledger_path = mcp_state.join("calls.jsonl");
    let counter_path = mcp_state.join("writes");

    let mut event_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(crate::mode::SECRET_FILE_MODE)
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
        .open(shell.run_dir.join("native-events.jsonl"))
        .map_err(|e| format!("the native event record cannot be opened: {e}"))?;

    log.line(&format!(
        "native program: {} {} via per-role resident runtime {}",
        program.label(),
        native.version,
        socket.display()
    ));

    let workspace_before = crate::workspace::snapshot_workspace(&plan.workspace);
    let push_watch = crate::workspace::watch_push(&plan.workspace);
    let mut state = NativeState::new(program);
    let mut stderr_lines: Vec<String> = Vec::new();
    let mut progress_written = String::new();
    let mut stdout_redactor = NativeLineRedactor::default();
    let mut stderr_redactor = NativeLineRedactor::default();

    let prompt_text = String::from_utf8_lossy(instruction).into_owned();
    let turn_outcome_result = crate::harness_runtime::execute_on_runtime(
        socket,
        cookie,
        &plan.run_id,
        &shell.run_dir,
        &prompt_text,
        plan.timeout_secs.max(1),
        &ledger_path,
        &counter_path,
        |output| match output {
            crate::harness_runtime::RuntimeOutput::Event(line) => {
                for cleaned in stdout_redactor.push_line(secret, line) {
                    let _ = writeln!(event_file, "{cleaned}");
                    handle_event(
                        &cleaned,
                        program,
                        &mut state,
                        &mut tool_index,
                        plan,
                        transcript,
                        log,
                    );
                    write_progress(shell, &state, &mut progress_written, log);
                }
            }
            crate::harness_runtime::RuntimeOutput::Stderr(err_line) => {
                for cleaned in stderr_redactor.push_line(secret, err_line) {
                    if !cleaned.trim().is_empty() {
                        if stderr_lines.len() < 64 {
                            stderr_lines.push(cleaned.clone());
                        }
                        log.block(&cleaned);
                        if state.outcome.observe_retry_text(&cleaned) {
                            write_progress(shell, &state, &mut progress_written, log);
                        }
                    }
                }
            }
            crate::harness_runtime::RuntimeOutput::SteerApplied {
                steer_id,
                mode,
                source,
                text,
            } => {
                let cleaned = redact_native(secret, text);
                let _ = transcript.append(&Record::operator_steer(
                    steer_id,
                    mode,
                    source,
                    crate::steer::SteerDelivery::InjectedMidTurn.as_str(),
                    &cleaned,
                ));
                log.line(&format!(
                    "operator steer injected mid-turn ({mode}): {}",
                    crate::steer::summarize(&cleaned, 200)
                ));
            }
        },
    );
    if let Some(cleaned) = stdout_redactor.finish(secret) {
        let _ = writeln!(event_file, "{cleaned}");
        handle_event(
            &cleaned,
            program,
            &mut state,
            &mut tool_index,
            plan,
            transcript,
            log,
        );
        write_progress(shell, &state, &mut progress_written, log);
    }
    if let Some(cleaned) = stderr_redactor.finish(secret)
        && !cleaned.trim().is_empty()
    {
        if stderr_lines.len() < 64 {
            stderr_lines.push(cleaned.clone());
        }
        log.block(&cleaned);
    }
    let turn_outcome = turn_outcome_result?;
    let exit_code = turn_outcome.exit_code;

    if let Some(pushed) = crate::workspace::pushed_during(&push_watch) {
        let repository = crate::workspace::remote_full_name(&pushed.repository);
        let base = crate::workspace::default_branch_of(&pushed.repository);
        let _ = crate::run::write_push_witness_at(
            &shell.run_dir,
            &pushed.branch,
            &pushed.remote_ref,
            repository.as_deref(),
            base.as_deref(),
        );
        state.wrote = true;
        state.pushed = true;
    }
    apply_ledger_dir(&mcp_state, transcript, &mut state);
    let local = crate::workspace::changes_since(&workspace_before, &plan.workspace);
    if !local.is_empty() {
        let _ = crate::run::write_local_work(&shell.run_dir, &local);
        state.wrote = true;
        state.workspace_wrote = true;
        state.local_work = local;
    }
    if let Some(call) = state.open.values().next().cloned() {
        finish_call(
            &call,
            Some(1),
            None,
            "the resident runtime ended the turn before this tool finished".to_owned(),
            transcript,
            log,
            &mut state,
        );
    }

    if turn_outcome.interrupted {
        for text in state.outcome.committed_texts() {
            let _ = transcript.append(&Record::native_text(text.clone()));
        }
        let reason = "the run was redirected by operator steer";
        let _ = crate::run::write_native_progress(
            &shell.run_dir,
            "stopped",
            reason,
            true,
            state.outcome.tool_warning().map(String::as_str),
        );
        return Ok(RunEnd::stopped(reason));
    }

    let resolution = state.outcome.finish(Some(exit_code), SupervisorEnd::Natural);
    match resolution.disposition {
        Disposition::Failed => {
            if let Some(reason) = resolution.reason.as_deref() {
                let _ = crate::run::write_native_progress(
                    &shell.run_dir,
                    "failed",
                    reason,
                    true,
                    state.outcome.tool_warning().map(String::as_str),
                );
            }
        }
        Disposition::Succeeded => {
            let _ = crate::run::write_native_progress(
                &shell.run_dir,
                "succeeded",
                "",
                true,
                state.outcome.tool_warning().map(String::as_str),
            );
        }
        Disposition::Stopped | Disposition::TimedOut => {}
    }
    for text in state.outcome.committed_texts() {
        let _ = transcript.append(&Record::native_text(text.clone()));
    }
    let stderr_reason = stderr_cause(&stderr_lines);
    let generic_exit = resolution.reason.as_deref().is_none_or(|reason| {
        reason.starts_with("the native program exited with code")
            || reason == "the native program was ended by a signal"
    });
    let reason = if generic_exit {
        stderr_reason
            .clone()
            .or_else(|| resolution.reason.clone())
            .unwrap_or_else(|| format!("the resident program exited with code {exit_code}"))
    } else {
        resolution
            .reason
            .clone()
            .or(stderr_reason)
            .unwrap_or_else(|| format!("the resident program exited with code {exit_code}"))
    };
    if exit_code != 0 || resolution.disposition == Disposition::Failed {
        return Ok(RunEnd::failed(reason));
    }
    if resolution.disposition != Disposition::Succeeded {
        return Ok(RunEnd::failed(
            "the native program ended without a completion event; the run is not a success"
                .to_owned(),
        ));
    }

    let summary = resolution
        .text
        .as_deref()
        .map(|text| model::whole_message(text, 4000))
        .unwrap_or_default();
    let evidence = RunEvidence {
        failed_call: state.failed_call.clone(),
        refused_write: state.refused_write.clone(),
        wrote: state.wrote,
        checked_empty: state.checked_empty,
        remote: state.pr_ok || state.pushed || state.comment_ok || state.forgejo_write_ok,
        read: (state.tool_ok || state.forgejo_read_ok) && state.local_work.is_empty(),
        ..RunEvidence::default()
    };
    let ending = if state.uncertain_write {
        RunEnding::Warned
    } else {
        crate::agent_run::ending_for_instruction(&prompt_text, &summary, &evidence)
    };
    let reason = run_reason(ending, &summary, &state);
    Ok(RunEnd {
        exit_code: 0,
        reason,
        ending,
    })
}

/// A successful piece of work the product itself observed: an accepted Forgejo
/// write (the MCP ledger's `ok` result), a Git push proved by the remote-tracking
/// reflog, or a real workspace change.
fn observed_work(state: &NativeState) -> bool {
    state.wrote
        || state.comment_ok
        || state.pr_ok
        || state.forgejo_write_ok
        || state.pushed
        || state.workspace_wrote
}

/// The decision helper for the unit tests: the production path derives its facts
/// from the transcript in `execute`.
#[cfg(test)]
fn decide_native_ending(base: RunEnding, state: &NativeState) -> RunEnding {
    let mut local = state.local_work.clone();
    if state.workspace_wrote && local.is_empty() {
        // Older tests set only the boolean. A changed workspace is still local.
        local.committed = true;
    }
    let facts = crate::run::RunFacts {
        remote: state.pr_ok || state.pushed || state.comment_ok || state.forgejo_write_ok,
        read: state.tool_ok || state.forgejo_read_ok,
        wrote: state.wrote,
        saw_tool: state.outcome.saw_tool(),
        local,
        ..crate::run::RunFacts::default()
    };
    super::decide_ending(base, &facts)
}

/// Prepare all private native files for one harness.
#[allow(clippy::too_many_arguments)]
fn prepare_files(
    _plan: &crate::run::RunPlan,
    native: &NativePlan,
    role_plan: &crate::run::RoleRunPlan,
    external_secrets: &BTreeMap<String, Secret>,
    _program: Program,
    _protocol: Protocol,
    shell: &Shell,
    temp: &Path,
    proxy_key: &str,
) -> Result<NativeFiles, String> {
    let temp_canon = std::fs::canonicalize(temp).unwrap_or_else(|_| temp.to_path_buf());
    let root = temp_canon.join("native");
    let ro_dir = temp_canon.join("ro");
    let home = temp_canon.join("home");
    let tmp = temp_canon.join("tmp");
    let config = temp_canon.join("xdg");
    for dir in [&root, &ro_dir, &home, &tmp, &config] {
        crate::mode::ensure_dir_nofollow_under(&temp_canon, dir)
            .map_err(|error| format!("{} cannot be created: {error}", dir.display()))?;
    }
    for name in ["config", "state", "cache", "run", "data"] {
        let dir = config.join(name);
        crate::mode::ensure_dir_nofollow_under(&temp_canon, &dir)
            .map_err(|error| format!("{} cannot be created: {error}", dir.display()))?;
    }
    // Keep model.key and .gitconfig in Landlock read-only `ro_dir` (never in writable `root`).
    let key = ro_dir.join("model.key");
    crate::mode::write_private_nofollow_under(&temp_canon, &key, proxy_key.as_bytes())
        .map_err(|error| format!("the run's key file cannot be written: {error}"))?;
    let _ = crate::mode::write_private_nofollow_under(&temp_canon, ro_dir.join(".gitconfig"), b"");
    let exe = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| format!("this program cannot be found: {error}"))?;
    let install_root =
        std::fs::canonicalize(&native.install_root).unwrap_or_else(|_| native.install_root.clone());
    let mut skills = Vec::new();
    let installed_skills = shell.run_dir.join("skills");
    if let Ok(entries) = std::fs::read_dir(&installed_skills) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                skills.push(entry.path());
            }
        }
    }
    skills.sort();
    let role_mcp_servers = match role_plan.mcp_config.as_deref() {
        Some(path) => crate::role_mcp::load_role_mcp_servers(path, &role_plan.env, external_secrets)?,
        None => Vec::new(),
    };
    let permissions = role_plan.permissions.clone().unwrap_or_default();
    Ok(NativeFiles {
        root,
        ro_dir,
        home,
        tmp,
        config,
        key,
        key_helper: exe,
        program: native.program.clone(),
        install_root,
        skills,
        mcp_state: None,
        mcp_socket: None,
        mcp_cookie: None,
        model_url: None,
        model_catalog: None,
        role_mcp_servers,
        permissions,
    })
}

/// Per-launch request/retry settings that fit inside the session deadline.
///
/// The harness's own retry budget must be smaller than the product's session
/// deadline; otherwise a provider hang outlives the engine and is recorded only as
/// `timed_out`. Three attempts with a bounded request timeout and a margin leave the
/// harness time to emit its terminal event and its cause.
#[derive(Debug, Clone, Copy)]
struct LaunchBudget {
    request_ms: u64,
    retry_delay_ms: u64,
}

fn launch_budget(timeout_secs: u64) -> LaunchBudget {
    const ATTEMPTS: u64 = 3;
    let total_ms = timeout_secs.max(1).saturating_mul(1000);
    let usable = total_ms.saturating_sub(total_ms / 5);
    let request_ms = (usable / ATTEMPTS).clamp(1_000, 120_000);
    let retry_delay_ms = (request_ms / 10).clamp(200, 4_000);
    LaunchBudget {
        request_ms,
        retry_delay_ms,
    }
}

/// OpenCode 2.1.4 owns its retry loop and ignores the provider `maxRetries`
/// option, so its request timeout must fit an observed twelve attempts inside the
/// session deadline. Three attempts is the other harnesses' configured budget.
fn opencode_request_ms(timeout_secs: u64) -> u64 {
    const OBSERVED_ATTEMPTS: u64 = 12;
    let total_ms = timeout_secs.max(1).saturating_mul(1000);
    let usable = total_ms.saturating_sub(total_ms / 5);
    (usable / OBSERVED_ATTEMPTS).clamp(1_000, 45_000)
}

/// Build the program command, its extra environment and a short config description.
type Launch = (Vec<String>, Vec<(String, String)>, String);

/// Write a one-model Codex catalog that keeps the model's own instructions but
/// selects direct function tools.
///
/// Codex's bundled metadata can choose Responses Lite or code mode for a known
/// model id. Those shapes carry tools outside the plain `tools` array, so a plain
/// endpoint cannot see them. The catalog is built from Codex's own
/// `debug models` output, which keeps the base instructions and the
/// `apply_patch` tool; only the transport-shaping flags change.
fn write_codex_catalog(
    files: &NativeFiles,
    model: &str,
    vision: bool,
    mcp_only: bool,
) -> Result<Option<PathBuf>, String> {
    let home = files.root.join("codex");
    std::fs::create_dir_all(&home)
        .map_err(|error| format!("the Codex home cannot be created: {error}"))?;
    let output = Command::new(&files.program)
        .arg("debug")
        .arg("models")
        .env_clear()
        .env("HOME", &files.home)
        .env("CODEX_HOME", &home)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .map_err(|error| format!("Codex cannot list its models: {error}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let catalog: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("Codex's model list is not JSON: {error}"))?;
    let models = catalog
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let exact = models
        .iter()
        .find(|entry| entry.get("slug").and_then(Value::as_str) == Some(model));
    let direct = models.iter().find(|entry| {
        entry.get("tool_mode").is_none_or(Value::is_null)
            && entry.get("use_responses_lite") != Some(&Value::Bool(true))
            && entry
                .get("apply_patch_tool_type")
                .is_some_and(|kind| !kind.is_null())
    });
    let Some(template) = exact.or(direct).or_else(|| models.first()) else {
        return Ok(None);
    };
    let Some(entry) = template.as_object().cloned() else {
        return Ok(None);
    };
    let mut entry = Value::Object(entry);
    let object = entry.as_object_mut().expect("the entry is an object");
    for (key, value) in [
        ("slug", Value::String(model.to_owned())),
        ("display_name", Value::String(model.to_owned())),
        ("description", Value::String(model.to_owned())),
        ("visibility", Value::String("list".to_owned())),
        ("supported_in_api", Value::Bool(true)),
        ("priority", Value::from(1)),
        (
            "apply_patch_tool_type",
            if mcp_only {
                Value::Null
            } else {
                Value::String("freeform".to_owned())
            },
        ),
        (
            "shell_type",
            if mcp_only {
                Value::Null
            } else {
                Value::String("unified_exec".to_owned())
            },
        ),
        ("web_search_tool_type", Value::String("text".to_owned())),
        ("supports_search_tool", Value::Bool(false)),
        ("supports_reasoning_summary_parameter", Value::Bool(false)),
        (
            "default_reasoning_summary",
            Value::String("none".to_owned()),
        ),
        ("default_reasoning_level", Value::Null),
        ("supported_reasoning_levels", Value::Array(Vec::new())),
        ("support_verbosity", Value::Bool(false)),
        ("default_verbosity", Value::Null),
        ("use_responses_lite", Value::Bool(false)),
        ("tool_mode", Value::Null),
        ("multi_agent_version", Value::Null),
        ("multi_agent_reasoning_effort", Value::Null),
        ("supports_experimental_context", Value::Bool(false)),
        ("supports_reasoning_effort_updates", Value::Bool(false)),
        ("experimental_supported_tools", Value::Array(Vec::new())),
        ("service_tiers", Value::Array(Vec::new())),
        ("default_service_tier", Value::Null),
        ("additional_speed_tiers", Value::Array(Vec::new())),
        ("available_access_programs", Value::Null),
        ("availability_nux", Value::Null),
        ("upgrade", Value::Null),
        ("guardian", Value::Null),
        ("auto_compact_token_limit", Value::Null),
        ("comp_hash", Value::Null),
        ("node_repl_auto_review_required", Value::Bool(false)),
        ("node_repl_disabled", Value::Bool(false)),
        ("auto_review_model_override", Value::Null),
        ("model_specialty", Value::Null),
        ("include_plugin_usage_instructions", Value::Bool(false)),
        ("include_apps_usage_instructions", Value::Bool(false)),
        (
            "input_modalities",
            crate::harness_runtime::codex_input_modalities(vision),
        ),
    ] {
        object.insert(key.to_owned(), value);
    }
    let path = files.ro_dir.join("model-catalog.json");
    let text = serde_json::to_vec(&json!({"models": [entry]}))
        .map_err(|error| format!("the Codex catalog cannot be written: {error}"))?;
    crate::mode::write_private_nofollow(&path, &text)
        .map_err(|error| format!("the Codex catalog cannot be written: {error}"))?;
    Ok(Some(path))
}

fn build_launch(
    plan: &crate::run::RunPlan,
    native: &NativePlan,
    role_plan: &crate::run::RoleRunPlan,
    program: Program,
    protocol: Protocol,
    files: &NativeFiles,
) -> Result<Launch, String> {
    let mut args: Vec<String> = Vec::new();
    let mut envs: Vec<(String, String)> = Vec::new();
    let mcp = files.mcp_socket.as_ref().map(|socket| {
        let exe = files.key_helper.display().to_string();
        let mut mcp_args = vec![
            "--mcp-forgejo-connect".to_owned(),
            socket.display().to_string(),
        ];
        if let Some(cookie) = files.mcp_cookie.as_ref() {
            mcp_args.push(cookie.display().to_string());
        }
        (exe, mcp_args)
    });
    let model = native.model.clone();
    let budget = launch_budget(plan.timeout_secs);
    match program {
        Program::Pi => {
            let dir = files.root.join("pi");
            crate::mode::ensure_dir_nofollow_under(&files.root, &dir)
                .map_err(|error| format!("{} cannot be created: {error}", dir.display()))?;
            let api = match protocol {
                Protocol::ChatCompletions => "openai-completions",
                Protocol::Responses => "openai-responses",
                Protocol::AnthropicMessages => "anthropic-messages",
            };
            let pi_input = if native.vision {
                json!(["text", "image"])
            } else {
                json!(["text"])
            };
            let models = json!({
                "providers": {
                    "gewu": {
                        "baseUrl": files.model_url.as_deref().unwrap_or(&native.base_url),
                        "api": api,
                        "apiKey": format!("!{} --print-native-key {}", files.key_helper.display(), files.key.display()),
                        "models": [{"id": model, "name": model, "input": pi_input}]
                    }
                }
            });
            write_json_under(&files.root, &dir.join("models.json"), &models)?;
            write_json_under(
                &files.root,
                &dir.join("settings.json"),
                &json!({
                    "httpIdleTimeoutMs": budget.request_ms,
                    "retry": {
                        "maxRetries": 2,
                        "baseDelayMs": budget.retry_delay_ms
                    }
                }),
            )?;
            let mut servers = serde_json::Map::new();
            if let Some((exe, mcp_args)) = mcp.as_ref() {
                servers.insert(
                    "gewu_forgejo".to_owned(),
                    json!({
                        "command": exe,
                        "args": mcp_args,
                        "exposure": "direct",
                        "description": "gewu-multiverse Forgejo tools for this agent"
                    }),
                );
            }
            crate::role_mcp::insert_pi_servers(&mut servers, &files.role_mcp_servers);
            if !servers.is_empty() {
                write_json_under(
                    &files.root,
                    &dir.join("mcp.json"),
                    &json!({"mcpServers": servers}),
                )?;
            }
            envs.push(("PI_CODING_AGENT_DIR".to_owned(), dir.display().to_string()));
            envs.push(("PI_OFFLINE".to_owned(), "1".to_owned()));
            if role_plan.tool_profile == "mcp-only" {
                args.push("--no-builtin-tools".to_owned());
            }
            args.extend([
                "--mode".to_owned(),
                "json".to_owned(),
                "--no-session".to_owned(),
                "--provider".to_owned(),
                "gewu".to_owned(),
                "--model".to_owned(),
                model,
            ]);
            let skills_dir = files.ro_dir.join("pi-skills");
            for skill in &files.skills {
                let Some(name) = skill.file_name() else {
                    continue;
                };
                copy_tree(&files.ro_dir, skill, &skills_dir.join(name))?;
                args.push("--skill".to_owned());
                args.push(skills_dir.join(name).display().to_string());
            }
        }
        Program::Codex => {
            let dir = files.root.join("codex");
            std::fs::create_dir_all(&dir)
                .map_err(|error| format!("{} cannot be created: {error}", dir.display()))?;
            let _ = crate::mode::set_mode(&dir, crate::mode::PRIVATE_DIR_MODE);
            let sandbox = if native.codex_sandbox == "full-access" {
                "danger-full-access"
            } else if role_plan.workspace_read_only {
                "read-only"
            } else {
                "workspace-write"
            };
            // Codex declares MCP tools inside the Responses `namespace`
            // extension. The run's bridge presents those tools as plain functions
            // to the connection the person configured, so a plain endpoint sees
            // callable tools; the socket is this run's own loopback address.
            let base_url = files.model_url.as_deref().unwrap_or(&native.base_url);
            let catalog = files
                .model_catalog
                .as_ref()
                .map(|path| {
                    format!(
                        "model_catalog_json = {}\n",
                        toml_string(&path.display().to_string())
                    )
                })
                .unwrap_or_default();
            let mut config = format!(
                "{}model = {}\nmodel_provider = \"gewu\"\napproval_policy = \"never\"\nsandbox_mode = {}\nweb_search = \"disabled\"\n\n[sandbox_workspace_write]\nnetwork_access = true\n\n[features]\n{}plugins = false\nrecommended_plugins = false\nmulti_agent = false\ntool_call_mcp_elicitation = false\n\n[model_providers.gewu]\nname = \"gewu\"\nbase_url = {}\nwire_api = \"responses\"\nrequest_max_retries = 2\nstream_max_retries = 2\nstream_idle_timeout_ms = {}\n\n[model_providers.gewu.auth]\ncommand = {}\nargs = [\"--print-native-key\", {}]\n",
                catalog,
                toml_string(&model),
                toml_string(sandbox),
                crate::harness_runtime::codex_mcp_only_feature_flags(
                    role_plan.tool_profile == "mcp-only",
                ),
                toml_string(base_url),
                budget.request_ms,
                toml_string(&files.key_helper.display().to_string()),
                toml_string(&files.key.display().to_string())
            );
            if let Some((exe, mcp_args)) = mcp.as_ref() {
                config.push_str(&format!(
                    "\n[mcp_servers.gewu_forgejo]\ncommand = {}\nargs = [{}]\nrequired = true\nstartup_timeout_sec = 20\ntool_timeout_sec = 120\n",
                    toml_string(exe),
                    mcp_args
                        .iter()
                        .map(|arg| toml_string(arg))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                config.push_str(&codex_tool_approvals_for(&files.permissions));
            }
            if !files.role_mcp_servers.is_empty() {
                config.push_str(&crate::role_mcp::render_codex_toml_servers(
                    &files.role_mcp_servers,
                ));
            }
            crate::mode::write_private_nofollow_under(
                &files.root,
                dir.join("config.toml"),
                config.as_bytes(),
            )
                .map_err(|error| format!("the Codex configuration cannot be written: {error}"))?;
            for skill in &files.skills {
                let Some(name) = skill.file_name() else {
                    continue;
                };
                copy_tree(&files.root, skill, &dir.join("skills").join(name))?;
            }
            envs.push(("CODEX_HOME".to_owned(), dir.display().to_string()));
            // The warning is the only place Codex names a recovered 503; without it
            // the card would show `working` in silence until the retry finished.
            envs.push((
                "RUST_LOG".to_owned(),
                "codex_core=warn,codex_otel=info".to_owned(),
            ));
            args.extend([
                "exec".to_owned(),
                "--json".to_owned(),
                "--skip-git-repo-check".to_owned(),
                "--ephemeral".to_owned(),
                "-C".to_owned(),
                plan.workspace.display().to_string(),
                "--sandbox".to_owned(),
                sandbox.to_owned(),
            ]);
        }
        Program::Dsh => {
            let dir = files.root.join("dsh");
            std::fs::create_dir_all(&dir)
                .map_err(|error| format!("{} cannot be created: {error}", dir.display()))?;
            let _ = crate::mode::set_mode(&dir, crate::mode::PRIVATE_DIR_MODE);
            let api = match protocol {
                Protocol::ChatCompletions => "openai-completions",
                Protocol::Responses => "openai-responses",
                Protocol::AnthropicMessages => "anthropic-messages",
            };
            let dsh_input = crate::harness_runtime::dsh_model_input_yaml(native.vision);
            let attachment_overlay = crate::harness_runtime::dsh_attachment_overlay(
                &files.ro_dir,
                None,
                &native.install_root,
            )?;
            let mut overlay = format!(
                "- id: agent-default-model\n  config:\n    provider: gewu\n    model: {}\n- id: llm-pi-ai\n  config:\n    providers:\n      gewu:\n        apiKeyEnv: GEWU_NATIVE_KEY\n        api: {}\n        baseURL: {}\n        timeoutMs: {}\n        streamIdleTimeoutMs: {}\n        retryPolicy:\n          mode: normal\n          maxRetries: 2\n          backoff:\n            initialDelayMs: {}\n            maxDelayMs: {}\n        models:\n          - id: {}\n            input: {}\n{}- id: session-title-llm\n  disabled: true\n- id: user-questions\n  disabled: true\n- id: tool-plugin-manager\n  disabled: true\n",
                yaml(&model),
                yaml(api),
                yaml(files.model_url.as_deref().unwrap_or(&native.base_url)),
                budget.request_ms,
                budget.request_ms,
                budget.retry_delay_ms,
                budget.retry_delay_ms.saturating_mul(4),
                yaml(&model),
                dsh_input,
                attachment_overlay
            );
            overlay.insert_str(
                0,
                &crate::harness_runtime::dsh_hardening_overlay(
                    role_plan.tool_profile == "mcp-only",
                ),
            );
            if let Some((exe, mcp_args)) = mcp.as_ref() {
                overlay.push_str(&format!(
                    "- insert:\n    - id: gewu-forgejo\n      name: '@deepseek-ai/dsh-mcp-client'\n      config:\n        serverName: gewu_forgejo\n        transport: stdio\n        command: {}\n        args: [{}]\n        failOnStartupError: true\n",
                    yaml(exe),
                    mcp_args.iter().map(|arg| yaml(arg)).collect::<Vec<_>>().join(", ")
                ));
            }
            if !files.role_mcp_servers.is_empty() {
                overlay.push_str(&crate::role_mcp::render_dsh_overlay_servers(
                    &files.role_mcp_servers,
                ));
            }
            let overlay_path = files.ro_dir.join("dsh-overlay.yml");
            crate::mode::write_private_nofollow(&overlay_path, overlay.as_bytes()).map_err(
                |error| format!("the DeepSeek Harness configuration cannot be written: {error}"),
            )?;
            let key = crate::mode::read_private_regular(&files.key)
                .map_err(|error| format!("the captured run key cannot be read: {error}"))?;
            let dotenv = format!("GEWU_NATIVE_KEY={}\n", key.trim_end());
            crate::mode::write_private_nofollow_under(
                &files.root,
                dir.join(".env"),
                dotenv.as_bytes(),
            )
            .map_err(|error| {
                format!("the DeepSeek Harness key file cannot be written: {error}")
            })?;
            for skill in &files.skills {
                let Some(name) = skill.file_name() else {
                    continue;
                };
                copy_tree(&files.root, skill, &dir.join("skills").join(name))?;
            }
            envs.push(("DSH_HOME".to_owned(), dir.display().to_string()));
            envs.push((
                "DSH_PERMISSION_MODE".to_owned(),
                if role_plan.workspace_read_only {
                    "read-only"
                } else {
                    "workspace-write"
                }
                .to_owned(),
            ));
            args.extend([
                "--profile".to_owned(),
                "headless".to_owned(),
                "--patch".to_owned(),
                overlay_path.display().to_string(),
                "--json".to_owned(),
            ]);
        }
        Program::Opencode => {
            let dir = files.ro_dir.join("opencode-cfg");
            let cfg = dir.join("opencode");
            crate::mode::ensure_dir_nofollow_under(&files.ro_dir, &cfg)
                .map_err(|error| format!("{} cannot be created: {error}", cfg.display()))?;
            let npm = match protocol {
                Protocol::ChatCompletions => "@ai-sdk/openai-compatible",
                Protocol::Responses => "@ai-sdk/openai",
                Protocol::AnthropicMessages => "@ai-sdk/anthropic",
            };
            let oc_input = if native.vision {
                json!(["text", "image"])
            } else {
                json!(["text"])
            };
            let mut config = json!({
                "$schema": "https://opencode.ai/config.json",
                "provider": {
                    "gewu": {
                        "npm": npm,
                        "name": "gewu",
                        "options": {
                            "baseURL": files.model_url.as_deref().unwrap_or(&native.base_url),
                            "apiKey": format!("{{file:{}}}", files.key.display()),
                            "timeout": opencode_request_ms(plan.timeout_secs),
                            "maxRetries": 2
                        },
                        "models": {
                            model.clone(): {
                                "name": model.clone(),
                                "attachment": native.vision,
                                "modalities": {
                                    "input": oc_input,
                                    "output": ["text"]
                                },
                                "limit": {"context": 32000, "output": 4096}
                            }
                        }
                    }
                },
                "model": format!("gewu/{model}"),
                "permission": {
                    "question": "deny"
                }
            });
            let mut oc_mcp = serde_json::Map::new();
            if let Some((exe, mcp_args)) = mcp.as_ref() {
                oc_mcp.insert(
                    "gewu_forgejo".to_owned(),
                    json!({
                        "type": "local",
                        "command": std::iter::once(exe.clone()).chain(mcp_args.iter().cloned()).collect::<Vec<_>>(),
                        "enabled": true
                    }),
                );
            }
            crate::role_mcp::insert_opencode_servers(&mut oc_mcp, &files.role_mcp_servers);
            if !oc_mcp.is_empty() {
                config["mcp"] = Value::Object(oc_mcp);
            }
            crate::harness_runtime::apply_opencode_tool_policy(
                &mut config,
                role_plan.tool_profile == "mcp-only",
                &files.role_mcp_servers,
            );
            write_json(&cfg.join("opencode.json"), &config)?;
            for skill in &files.skills {
                let Some(name) = skill.file_name() else {
                    continue;
                };
                copy_tree(&files.ro_dir, skill, &cfg.join("skills").join(name))?;
            }
            envs.push(("XDG_CONFIG_HOME".to_owned(), dir.display().to_string()));
            args.extend([
                "run".to_owned(),
                "--format".to_owned(),
                "json".to_owned(),
                "--standalone".to_owned(),
                "--auto".to_owned(),
                "--model".to_owned(),
                format!("gewu/{model}"),
            ]);
        }
        Program::Builtin => return Err("the built-in engine is not a native program".to_owned()),
    }
    let mut argv = vec![files.program.display().to_string()];
    argv.extend(args);
    Ok((
        argv,
        envs,
        format!("{} on {}", program.label(), native.protocol),
    ))
}

/// Handle one native JSON event line.
fn handle_event(
    line: &str,
    program: Program,
    state: &mut NativeState,
    tool_index: &mut u32,
    plan: &crate::run::RunPlan,
    transcript: &mut Transcript,
    log: &mut RunLog,
) {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return;
    };
    for event in outcome::line_events(program, &value) {
        match event {
            NativeEvent::ToolStarted { id, tool, args } => {
                state.outcome.observe(NativeEvent::ToolStarted {
                    id: id.clone(),
                    tool: tool.clone(),
                    args: args.clone(),
                });
                start_named(&id, &tool, &args, state, tool_index, plan, transcript, log);
            }
            NativeEvent::ToolFinished {
                id,
                tool,
                exit,
                signal,
                output,
            } => {
                // The live transcript owns completion; the outcome model records
                // the result once in finish_call, through the same function the
                // replay corpus uses.
                state.outcome.forget_tool(&id);
                let id = if id.is_empty() {
                    format!("native-{}", *tool_index + 1)
                } else {
                    id
                };
                if !state.open.contains_key(&id) {
                    let name = tool.unwrap_or_else(|| "tool".to_owned());
                    start_named(&id, &name, "", state, tool_index, plan, transcript, log);
                }
                finish_call_by_id(&id, exit, signal, output, state, transcript, log);
            }
            other => state.outcome.observe(other),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn start_named(
    id: &str,
    tool: &str,
    args: &str,
    state: &mut NativeState,
    tool_index: &mut u32,
    plan: &crate::run::RunPlan,
    transcript: &mut Transcript,
    log: &mut RunLog,
) {
    if id.is_empty() || state.open.contains_key(id) {
        return;
    }
    *tool_index += 1;
    let index = *tool_index;
    let excerpt = model::excerpt(args, 2000);
    let _ = transcript.append(&Record::tool_call(
        None,
        index,
        tool,
        &excerpt,
        &plan.workspace.display().to_string(),
    ));
    log.tool_started(tool);
    state.open.insert(
        id.to_owned(),
        OpenCall {
            index,
            tool: tool.to_owned(),
            args: args.to_owned(),
            started: Instant::now(),
        },
    );
}

fn finish_call_by_id(
    id: &str,
    exit: Option<i32>,
    signal: Option<String>,
    output: String,
    state: &mut NativeState,
    transcript: &mut Transcript,
    log: &mut RunLog,
) {
    let Some(call) = state.open.remove(id) else {
        return;
    };
    finish_call(&call, exit, signal, output, transcript, log, state);
}

fn finish_call(
    call: &OpenCall,
    exit: Option<i32>,
    signal: Option<String>,
    output: String,
    transcript: &mut Transcript,
    log: &mut RunLog,
    state: &mut NativeState,
) {
    let stored_output = model::excerpt(&output, 8000);
    let duration = call.started.elapsed().as_millis() as u64;
    log.tool_finished();
    let diagnostic =
        state
            .outcome
            .record_tool(&call.tool, &call.args, exit, signal.clone(), &output);
    if let Some(diagnostic) = diagnostic {
        let detail = diagnostic
            .strip_prefix(&format!("{}: ", call.tool))
            .unwrap_or(&diagnostic)
            .to_owned();
        if state.first_failure.is_none() {
            state.first_failure = Some(diagnostic.clone());
        }
        if is_write_tool(&call.tool) {
            state.refused_write = Some(diagnostic);
        } else if state.failed_call.is_none() {
            state.failed_call = Some(diagnostic);
        }
        log.tool_failure(&call.tool, &detail);
    } else if !is_write_tool(&call.tool) {
        state.tool_ok = true;
    }
    let signal_code = signal.as_deref().and_then(signal_number);
    let _ = transcript.append(&Record::tool_result(
        None,
        call.index,
        &call.tool,
        exit.or(Some(0)),
        signal_code,
        duration,
        Some(stored_output),
    ));
}

fn signal_number(name: &str) -> Option<i32> {
    let name = name.trim().to_ascii_uppercase();
    Some(match name.as_str() {
        "SIGHUP" => 1,
        "SIGINT" => 2,
        "SIGQUIT" => 3,
        "SIGKILL" => 9,
        "SIGSEGV" => 11,
        "SIGPIPE" => 13,
        "SIGTERM" => 15,
        _ => name.strip_prefix("SIG")?.parse().ok()?,
    })
}

fn is_write_tool(tool: &str) -> bool {
    let lower = tool.to_ascii_lowercase();
    lower.contains("forgejo_comment")
        || lower.contains("forgejo_open_pull_request")
        || lower.contains("forgejo_update_pull_request")
        || lower.contains("forgejo_create_issue")
        || lower.contains("forgejo_update_issue")
        || lower.contains("forgejo_review_pull_request")
        || lower.contains("forgejo_merge_pull_request")
        || lower.contains("forgejo_create_repository")
        || matches!(
            lower.as_str(),
            "write" | "edit" | "apply_patch" | "patch" | "file_change"
        )
}

/// Read the MCP server's per-run ledger and record its facts.
fn apply_ledger(files: &NativeFiles, transcript: &mut Transcript, state: &mut NativeState) {
    let Some(dir) = files.mcp_state.as_ref() else {
        return;
    };
    apply_ledger_dir(dir, transcript, state);
}

fn apply_ledger_dir(dir: &Path, transcript: &mut Transcript, state: &mut NativeState) {
    let Ok(text) = std::fs::read_to_string(dir.join("calls.jsonl")) else {
        return;
    };
    let mut index = 0u32;
    for line in text.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        index += 1;
        let tool = record.get("tool").and_then(Value::as_str).unwrap_or("");
        let repository = record.get("repository").and_then(Value::as_str);
        let number = record.get("number").and_then(Value::as_u64);
        let ok = record.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let outcome = record.get("outcome").and_then(Value::as_str).unwrap_or("");
        let action = record.get("action").and_then(Value::as_str);
        let url = record.get("url").and_then(Value::as_str);
        let branch = record.get("branch").and_then(Value::as_str);
        // The ledger now carries the reply's own number, URL and branch. Older
        // ledgers that only carried the call's arguments leave them absent, and the
        // work line then makes no claim it cannot prove.
        let _ = transcript.append(&Record::forgejo_result_with_branch(
            0,
            index,
            tool,
            repository,
            number,
            if ok && !tool.ends_with(crate::forgejo_tools::REVIEW_PULL_REQUEST) {
                "ok"
            } else {
                outcome
            },
            url,
            action,
            branch,
        ));
        if ok && !crate::forgejo_tools::is_write_tool(tool) {
            state.forgejo_read_ok = true;
        }
        if tool.ends_with(crate::forgejo_tools::LIST_ASSIGNED_ISSUES)
            && ok
            && outcome
                .trim_start()
                .starts_with("no open issue is assigned")
        {
            // A successful empty assigned read is a no-work fact; it never erases
            // an earlier failed read or write.
            state.checked_empty = true;
        }
        if crate::forgejo_tools::is_write_tool(tool) {
            if ok && action == Some("already_open") {
                // The agent's own request is already open. The transcript names it
                // for the work block only when this run also pushed its branch or
                // commented on it; with no other work it stays a refused-write mark.
                state.refused_write = Some(format!("{tool}: {outcome}"));
            } else if ok {
                state.wrote = true;
                if tool.ends_with(crate::forgejo_tools::COMMENT) {
                    state.comment_ok = true;
                } else if tool.ends_with(crate::forgejo_tools::OPEN_PULL_REQUEST)
                    || tool.ends_with(crate::forgejo_tools::UPDATE_PULL_REQUEST)
                {
                    state.pr_ok = true;
                    if tool.ends_with(crate::forgejo_tools::UPDATE_PULL_REQUEST) {
                        state.pr_updated = true;
                    }
                } else {
                    state.forgejo_write_ok = true;
                }
            } else if record
                .get("accepted")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                // The server accepted the request (2xx) but its reply could not be
                // read: a real effect may exist, so this is warned/unknown, never a
                // clean refusal.
                state.uncertain_write = true;
            } else {
                state.refused_write = Some(format!("{tool}: {outcome}"));
            }
        }
    }
}

/// The first error sentence in a harness's stderr, with a bounded continuation.
///
/// The old adapter reported only the last non-empty line: Codex's TOML error became
/// the caret line and DSH's parse failure became `Node.js v24.19.0`. A startup
/// error's first sentence is the cause; stack frames and source markers are not.
fn stderr_cause(lines: &[String]) -> Option<String> {
    let index = lines.iter().position(|line| {
        let line = line.trim_start();
        line.starts_with("Error: ")
            || line.starts_with("Error ")
            || line.starts_with("error: ")
            || line.to_ascii_lowercase().contains("error:")
            || crate::model::provider_failure_line(line)
    })?;
    let mut out = lines[index].trim().to_owned();
    for line in lines.iter().skip(index + 1).take(4) {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with("at ")
            || line.starts_with("Node.js ")
            || line.starts_with('^')
            || line.starts_with('|')
            || line.starts_with("  ")
        {
            break;
        }
        if out.ends_with(':') {
            out.push(' ');
        } else {
            out.push_str(": ");
        }
        out.push_str(line);
    }
    Some(out)
}

/// Persist the failure model's latest state beside the run, so the engine can
/// include the last emitted cause in a stop or deadline record even after the
/// native child is gone.
fn write_progress(shell: &Shell, state: &NativeState, last: &mut String, log: &mut RunLog) {
    let Some((progress_state, cause, terminal, warning)) = state.outcome.progress() else {
        return;
    };
    let signature = format!(
        "{progress_state}\u{0}{cause}\u{0}{terminal}\u{0}{}",
        warning.as_deref().unwrap_or_default()
    );
    if signature == *last {
        return;
    }
    *last = signature;
    log.line(&format!(
        "native progress: {progress_state}{}{}",
        if cause.is_empty() { "" } else { " — " },
        cause
    ));
    if let Err(error) = crate::run::write_native_progress(
        &shell.run_dir,
        &progress_state,
        &cause,
        terminal,
        warning.as_deref(),
    ) {
        log.line(&format!(
            "the native progress record cannot be written: {error}"
        ));
    }
}

fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| format!("{} cannot be written: {error}", path.display()))?;
    crate::mode::write_private_nofollow(path, text.as_bytes())
        .map_err(|error| format!("{} cannot be written: {error}", path.display()))
}

fn write_json_under(root: &Path, path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| format!("{} cannot be written: {error}", path.display()))?;
    crate::mode::write_private_nofollow_under(root, path, text.as_bytes())
        .map_err(|error| format!("{} cannot be written: {error}", path.display()))
}

fn copy_tree(root: &Path, src: &Path, dst: &Path) -> Result<(), String> {
    crate::mode::ensure_dir_nofollow_under(root, dst)
        .map_err(|error| format!("{} cannot be created: {error}", dst.display()))?;
    for entry in std::fs::read_dir(src)
        .map_err(|error| format!("{} cannot be read: {error}", src.display()))?
        .flatten()
    {
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.file_type().is_symlink()
        {
            continue;
        }
        if path.is_dir() {
            copy_tree(root, &path, &target)?;
        } else if path.is_file() {
            let bytes = std::fs::read(&path)
                .map_err(|error| format!("{} cannot be read: {error}", path.display()))?;
            crate::mode::write_private_nofollow_under(root, &target, &bytes)
                .map_err(|error| format!("{} cannot be written: {error}", target.display()))?;
        }
    }
    Ok(())
}

fn toml_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn yaml(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_forgejo_write_tool_is_a_write_and_a_read_is_not() {
        for name in [
            "forgejo_comment",
            "forgejo_open_pull_request",
            "forgejo_update_pull_request",
            "mcp__gewu_forgejo__forgejo_comment",
            "mcp__gewu_forgejo__forgejo_open_pull_request",
            "mcp__gewu_forgejo__forgejo_update_pull_request",
        ] {
            assert!(is_write_tool(name), "{name}");
        }
        for name in [
            "bash",
            "shell",
            "exec_command",
            "forgejo_list_assigned_issues",
            "forgejo_read_issue_or_pull",
            "mcp__gewu_forgejo__forgejo_read_issue_or_pull",
        ] {
            assert!(!is_write_tool(name), "{name}");
        }
    }

    #[test]
    fn the_native_plan_round_trips_the_exact_facts() {
        let root = std::env::temp_dir().join(format!(
            "gewu-native-plan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).expect("the fixture root");
        let plan = NativePlan {
            harness: "codex".to_owned(),
            version: "0.164.0".to_owned(),
            program: PathBuf::from("/opt/gewu/codex"),
            install_root: PathBuf::from("/opt/gewu"),
            protocol: "responses".to_owned(),
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            model: "synthetic-model".to_owned(),
            vision: true,
            codex_sandbox: "full-access".to_owned(),
        };
        plan.write(&root).expect("write");
        assert_eq!(
            crate::run::NativePlan::read(&root).expect("read"),
            Some(plan)
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod native_proof_tests {
    use super::*;

    #[test]
    fn r1_a_read_only_cycle_that_writes_nothing_is_no_work() {
        let state = NativeState::default();
        assert_eq!(
            decide_native_ending(RunEnding::NoWork, &state),
            RunEnding::NoWork
        );
        let checked = NativeState {
            checked_empty: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::NoWork, &checked),
            RunEnding::NoWork
        );
        assert_eq!(
            run_reason(RunEnding::NoWork, "nothing new to add", &state).as_deref(),
            Some("nothing new to add")
        );
    }

    #[test]
    fn c1_observed_work_outranks_a_failed_test_and_a_negative_summary() {
        let work = NativeState {
            pushed: true,
            workspace_wrote: true,
            first_failure: Some("shell: exit 1 — test failed".to_owned()),
            failed_call: Some("shell: exit 1 — test failed".to_owned()),
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Warned, &work),
            RunEnding::Succeeded
        );
        let comment = NativeState {
            comment_ok: true,
            wrote: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Refused, &comment),
            RunEnding::Succeeded
        );
        let existing_branch = NativeState {
            pushed: true,
            workspace_wrote: true,
            failed_call: Some(
                "bash: exit 128 — fatal: a branch named 'fix-2' already exists".to_owned(),
            ),
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Warned, &existing_branch),
            RunEnding::Succeeded
        );
        let local_only = NativeState {
            workspace_wrote: true,
            failed_call: Some(
                "bash: exit 1 — error: failed to push some refs to 'nowhere'".to_owned(),
            ),
            ..NativeState::default()
        };
        let ending = decide_native_ending(RunEnding::Warned, &local_only);
        assert_eq!(ending, RunEnding::Warned);
        let reason = run_reason(
            ending,
            "I could not finish the task. The work is still pending.",
            &local_only,
        )
        .expect("reason");
        assert!(reason.contains("workspace changed"), "{reason}");
        assert!(reason.contains("failed to push"), "{reason}");
        assert!(
            !reason.contains("no matching tool or work fact"),
            "{reason}"
        );

        let blocked = NativeState {
            comment_ok: true,
            wrote: true,
            refused_write: Some("forgejo_update_pull_request: no open pull request".to_owned()),
            ..NativeState::default()
        };
        let ending = decide_native_ending(RunEnding::Refused, &blocked);
        assert_eq!(ending, RunEnding::Succeeded);
        let reason = run_reason(ending, "I could not update the pull request", &blocked)
            .expect("reason");
        assert_eq!(reason, "I could not update the pull request");
    }

    #[test]
    fn r2_pr_and_comment_requests_need_their_own_supervisor_facts() {
        let local = NativeState {
            workspace_wrote: true,
            wrote: true,
            ..NativeState::default()
        };
        let local_ending = decide_native_ending(RunEnding::Succeeded, &local);
        assert_eq!(
            local_ending,
            RunEnding::Warned,
            "a local-only write is not verified remote work"
        );
        let local_reason =
            run_reason(local_ending, "I could not push the branch.", &local).expect("reason");
        assert!(local_reason.contains("workspace changed"), "{local_reason}");
        assert!(
            !local_reason.contains("no tool call or workspace change"),
            "{local_reason}"
        );
        let comment = NativeState {
            comment_ok: true,
            tool_ok: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Succeeded, &comment),
            RunEnding::Succeeded
        );
    }

    #[test]
    fn c2_chinese_and_english_prompts_use_identical_objective_ledger() {
        let pushed = NativeState {
            pushed: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Succeeded, &pushed),
            RunEnding::Succeeded
        );
        let reviewed = NativeState {
            forgejo_write_ok: true,
            wrote: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Succeeded, &reviewed),
            RunEnding::Succeeded
        );
        // Chinese no-work summary with read-only tool facts resolves to NoWork cleanly.
        let cn_base = crate::agent_run::ending_for_instruction(
            "检查分配给你的 issue，如果没有任务就退出。",
            "已检查，暂无任务需要处理。",
            &RunEvidence {
                read: true,
                ..RunEvidence::default()
            },
        );
        assert_eq!(cn_base, RunEnding::NoWork);
    }

    #[test]
    fn c1_a_successful_comment_or_push_is_work_whatever_the_prose_asked() {
        let comment = NativeState {
            comment_ok: true,
            wrote: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Succeeded, &comment),
            RunEnding::Succeeded,
            "a comment the product observed was reported as no work"
        );
        let push = NativeState {
            pushed: true,
            wrote: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Succeeded, &push),
            RunEnding::Succeeded,
            "a verified push was reported as no work"
        );
        let no_work = NativeState::default();
        assert_eq!(
            decide_native_ending(RunEnding::Succeeded, &no_work),
            RunEnding::Warned,
            "with no recorded fact the requested work is unconfirmed"
        );
    }

    #[test]
    fn c3_forgejo_read_needs_the_supervisor_ledger() {
        let native_only = NativeState {
            tool_ok: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Succeeded, &native_only),
            RunEnding::NoWork,
            "a successful read with no write is no work"
        );
        let ledger = NativeState {
            forgejo_read_ok: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Succeeded, &ledger),
            RunEnding::NoWork,
            "a successful Forgejo read with no write is no work"
        );
    }

    #[test]
    fn r8_a_ledger_existing_request_is_named_but_is_not_this_runs_write() {
        // Walk A F3: the agent's own request is already open. The work block names
        // it, but the fact alone is not a write this run made. With no push or
        // comment the refused-write mark stands; a push in the same run outranks it.
        let root = crate::test_support::scratch_root("ledger-existing-pr");
        let run_dir = root.join("run-1700000000008-0001");
        std::fs::create_dir_all(&run_dir).expect("the run directory");
        let state = root.join("mcp-state");
        std::fs::create_dir_all(&state).expect("the MCP state");
        let line = serde_json::json!({
            "tool": crate::forgejo_tools::OPEN_PULL_REQUEST,
            "repository": "team/workspace",
            "number": 4,
            "ok": true,
            "outcome": "the pull request is already open",
            "action": "already_open",
            "url": "http://127.0.0.1:3000/team/workspace/pulls/4",
            "branch": "fix/readme-typo",
            "accepted": false,
        })
        .to_string();
        std::fs::write(state.join("calls.jsonl"), format!("{line}\n")).expect("the ledger");
        let files = NativeFiles {
            root: root.clone(),
            ro_dir: root.clone(),
            home: root.join("home"),
            tmp: root.join("tmp"),
            config: root.join("config"),
            key: root.join("model.key"),
            key_helper: root.join("helper"),
            program: root.join("program"),
            install_root: root.join("install"),
            skills: Vec::new(),
            mcp_state: Some(state),
            mcp_socket: None,
            mcp_cookie: None,
            model_url: None,
            model_catalog: None,
            role_mcp_servers: Vec::new(),
            permissions: crate::engine::settings::RolePermissions::default(),
        };
        let mut transcript = Transcript::open(&run_dir).expect("the transcript");
        let mut state = NativeState::default();
        apply_ledger(&files, &mut transcript, &mut state);
        assert!(
            state.refused_write.is_some(),
            "the no-op was called a write"
        );
        assert!(!state.pr_ok, "the no-op was called remote work");
        let facts = crate::run::facts_from_records(&run_dir);
        assert!(facts.existing.iter().any(|pull| pull.number == 4));
        assert!(
            facts.work_lines().is_empty(),
            "an already-open request alone is not this run's work"
        );
        // A verified push of that branch in the same run names the request.
        crate::run::write_push_witness_at(
            &run_dir,
            "fix/readme-typo",
            "refs/remotes/origin/fix/readme-typo",
            Some("team/workspace"),
            Some("main"),
        )
        .expect("the push witness");
        let facts = crate::run::facts_from_records(&run_dir);
        assert_eq!(
            facts.work_lines(),
            vec!["pull request team/workspace#4 from fix/readme-typo".to_owned()]
        );
        assert_eq!(
            crate::agent_run::decide_ending(RunEnding::Refused, &facts),
            RunEnding::Succeeded
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn r8_a_read_only_check_is_no_work_and_keeps_its_own_sentence() {
        // Walk B F2: the run listed and read its issue, wrote nothing, and said
        // `no work — ...`. The instruction's change word must not turn it into a
        // command failure; the fact that it only read makes it no work.
        let state = NativeState {
            forgejo_read_ok: true,
            ..NativeState::default()
        };
        let summary = "no work — I read issue #1 and nothing needed changing.";
        let base = crate::agent_run::ending_for_instruction(
            "Read the open issues and change what they ask. Say if nothing is needed.",
            summary,
            &RunEvidence {
                read: true,
                ..RunEvidence::default()
            },
        );
        assert_eq!(decide_native_ending(base, &state), RunEnding::NoWork);
        assert_eq!(
            run_reason(RunEnding::NoWork, summary, &state).as_deref(),
            Some(summary)
        );
    }

    #[test]
    fn r8_a_local_only_change_is_warned_and_names_the_file() {
        let state = NativeState {
            workspace_wrote: true,
            local_work: crate::workspace::WorkspaceChanges {
                files: vec!["README.md".to_owned()],
                committed: false,
                git_state: false,
            },
            ..NativeState::default()
        };
        let ending = decide_native_ending(RunEnding::Succeeded, &state);
        assert_eq!(ending, RunEnding::Warned);
        let reason = run_reason(ending, "I edited README.md locally.", &state).expect("reason");
        assert!(reason.contains("README.md"), "{reason}");
        assert!(reason.contains("workspace changed"), "{reason}");
    }

    #[test]
    fn r8_a_ledger_open_result_names_the_pull_request_and_its_branch() {
        // The MCP ledger is the supervisor's only record of a native Forgejo write.
        // A real open has no number in its arguments; the reply's number, URL and
        // branch are what make the work line say `pull request #6 from ...`.
        let root = crate::test_support::scratch_root("ledger-pr");
        let run_dir = root.join("run-1700000000005-0001");
        std::fs::create_dir_all(&run_dir).expect("the run directory");
        let state = root.join("mcp-state");
        std::fs::create_dir_all(&state).expect("the MCP state");
        let line = serde_json::json!({
            "tool": crate::forgejo_tools::OPEN_PULL_REQUEST,
            "repository": "team/workspace",
            "number": 6,
            "ok": true,
            "outcome": "opened team/workspace#6",
            "action": "opened",
            "url": "http://127.0.0.1:3000/team/workspace/pulls/6",
            "branch": "agent-1/pr-only",
            "accepted": false,
        })
        .to_string();
        std::fs::write(state.join("calls.jsonl"), format!("{line}\n")).expect("the ledger");
        let files = NativeFiles {
            root: root.clone(),
            ro_dir: root.clone(),
            home: root.join("home"),
            tmp: root.join("tmp"),
            config: root.join("config"),
            key: root.join("model.key"),
            key_helper: root.join("helper"),
            program: root.join("program"),
            install_root: root.join("install"),
            skills: Vec::new(),
            mcp_state: Some(state),
            mcp_socket: None,
            mcp_cookie: None,
            model_url: None,
            model_catalog: None,
            role_mcp_servers: Vec::new(),
            permissions: crate::engine::settings::RolePermissions::default(),
        };
        let mut transcript = Transcript::open(&run_dir).expect("the transcript");
        let mut state = NativeState::default();
        apply_ledger(&files, &mut transcript, &mut state);
        assert!(state.pr_ok);
        let facts = crate::run::facts_from_records(&run_dir);
        assert_eq!(
            facts.work_lines(),
            vec!["pull request team/workspace#6 from agent-1/pr-only".to_owned()]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn native_ledger_preserves_mutation_and_review_verdict_facts() {
        let root = crate::test_support::scratch_root("ledger-mutations");
        let run_dir = root.join("run-1700000000011-0001");
        let state_dir = root.join("mcp-state");
        std::fs::create_dir_all(&run_dir).expect("run dir");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let records = [
            json!({"tool":crate::forgejo_tools::CREATE_ISSUE,"repository":"team/repo","number":9,"ok":true,"accepted":true,"write":true,"action":"created_issue","outcome":"created team/repo#9"}),
            json!({"tool":crate::forgejo_tools::REVIEW_PULL_REQUEST,"repository":"team/repo","number":4,"ok":true,"accepted":true,"write":true,"action":"reviewed","outcome":"reviewed team/repo#4 (COMMENT)"}),
            json!({"tool":crate::forgejo_tools::REVIEW_PULL_REQUEST,"repository":"team/repo","number":4,"ok":true,"accepted":true,"write":true,"action":"reviewed","outcome":"reviewed team/repo#4 (APPROVED)"}),
        ];
        let text = records
            .iter()
            .map(|record| record.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(state_dir.join("calls.jsonl"), format!("{text}\n")).expect("ledger");
        let mut transcript = Transcript::open(&run_dir).expect("transcript");
        let mut state = NativeState::default();
        apply_ledger_dir(&state_dir, &mut transcript, &mut state);
        let facts = crate::run::facts_from_records(&run_dir);
        assert_eq!(facts.state_mutations, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn r7_native_redaction_covers_json_escaped_and_split_secrets() {
        let secret = Secret::new("sk-runtime-secret-value".to_owned());
        let escaped = serde_json::to_string(secret.expose()).expect("quoted");
        let escaped = escaped.trim_matches('"');
        let mut redactor = NativeLineRedactor::default();
        let first = redactor.push_line(&secret, "prefix sk-runtime-");
        let second = redactor.push_line(&secret, "secret-value suffix");
        assert!(first.is_empty(), "the first split line persisted: {first:?}");
        assert_eq!(second, vec!["prefix <redacted> suffix".to_owned()]);
        let line = redactor.push_line(&secret, &format!("value={escaped}"));
        assert_eq!(line, vec!["value=<redacted>".to_owned()]);
    }

    #[test]
    fn v031_native_redaction_preserves_lossless_multimegabyte_json_lines() {
        let secret = Secret::new("sk-runtime-secret-value-long-token".to_owned());
        let mut redactor = NativeLineRedactor::default();
        let line1 = redactor.push_line(&secret, r#"{"type":"session_start","ok":true}"#);
        assert_eq!(line1, vec![r#"{"type":"session_start","ok":true}"#.to_owned()]);

        // Option A lossless auditability: a >2.5 MiB base64 image payload on line 2
        // must survive intact as valid JSON while redacting embedded secrets.
        let big_b64 = "iVBORw0KGgo=".repeat(240_000); // ~2.88 MiB
        let raw_line2 = format!(
            r#"{{"type":"tool_result","secret":"{}","image":"{}"}}"#,
            secret.expose(),
            big_b64
        );
        let lines2 = redactor.push_line(&secret, &raw_line2);
        assert_eq!(lines2.len(), 1);
        let parsed: serde_json::Value =
            serde_json::from_str(&lines2[0]).expect("line 2 must stay valid JSON");
        assert_eq!(parsed["secret"], "<redacted>");
        assert_eq!(parsed["image"].as_str(), Some(big_b64.as_str()));
        assert!(!lines2[0].contains(secret.expose()));

        // A withheld prefix followed by a >2.8 MiB valid JSON event must NOT merge
        // into the JSON event or leak the partial prefix: it emits 2 separate lines
        // where line 2 stays valid JSON.
        let mut r_div = NativeLineRedactor::default();
        assert!(r_div.push_line(&secret, "prefix sk-runtime-").is_empty());
        let out_div = r_div.push_line(&secret, &raw_line2);
        assert_eq!(out_div.len(), 2, "withheld + huge JSON must emit 2 separate lines");
        assert_eq!(out_div[0], "prefix <redacted>");
        let parsed_div: serde_json::Value =
            serde_json::from_str(&out_div[1]).expect("huge JSON after withheld line must stay valid JSON");
        assert_eq!(parsed_div["secret"], "<redacted>");
        assert_eq!(parsed_div["image"].as_str(), Some(big_b64.as_str()));
    }

    #[test]
    fn v031_native_redaction_blocks_short_prefix_three_line_blank_line_extra_encoded_and_divergence() {
        let secret = Secret::new("sk-0123456789abcdef".to_owned()).with_extra_redactions([
            Secret::new("extra-secret-token".to_owned()),
            Secret::new("quote\"slash/key:99".to_owned()),
        ]);

        // 1. Short 3-character leading fragment across 2 lines.
        let mut r1 = NativeLineRedactor::default();
        let a = r1.push_line(&secret, "x sk-").join("");
        let b = r1.push_line(&secret, "0123456789abcdef").join("");
        let combined1 = format!("{a}{b}");
        assert!(
            !combined1.contains(secret.expose()),
            "short prefix split leaked secret: {combined1}"
        );
        assert!(b.contains("<redacted>"), "expected redaction marker: {b}");

        // 2. Three-line split (`x sk-0123`, `456789`, `abcdef`).
        let mut r2 = NativeLineRedactor::default();
        assert!(r2.push_line(&secret, "x sk-0123").is_empty());
        assert!(r2.push_line(&secret, "456789").is_empty());
        assert_eq!(r2.push_line(&secret, "abcdef"), vec!["x <redacted>".to_owned()]);

        // 3. Three-line split starting with a 3-char prefix (`x sk-`, `012345`, `6789abcdef`).
        let mut r3 = NativeLineRedactor::default();
        let q1 = r3.push_line(&secret, "x sk-").join("");
        assert!(r3.push_line(&secret, "012345").is_empty());
        let q3 = r3.push_line(&secret, "6789abcdef").join("");
        let combined3 = format!("{q1}{q3}");
        assert!(
            !combined3.contains(secret.expose()),
            "3-line short-prefix split leaked secret: {combined3}"
        );

        // 4. Blank line between fragments must not flush raw prefix.
        let mut r4 = NativeLineRedactor::default();
        assert!(r4.push_line(&secret, "x sk-0123").is_empty());
        assert!(r4.push_line(&secret, "").is_empty());
        assert_eq!(
            r4.push_line(&secret, "456789abcdef"),
            vec!["x <redacted>".to_owned()]
        );

        // 5. Divergent line after withheld prefix emits 2 separate lines with prefix redacted.
        let mut r_div = NativeLineRedactor::default();
        assert!(r_div.push_line(&secret, "x sk-0123").is_empty());
        let div_out = r_div.push_line(&secret, "ZZZ");
        assert_eq!(div_out, vec!["x <redacted>".to_owned(), "ZZZ".to_owned()]);

        // 6. Extra credential (`Secret::also`) split across 2 lines is redacted.
        let mut r_extra = NativeLineRedactor::default();
        assert!(r_extra.push_line(&secret, "x extra-secre").is_empty());
        let extra_out = r_extra.push_line(&secret, "t-token y");
        assert_eq!(extra_out, vec!["x <redacted> y".to_owned()]);

        // 7. Base64-encoded primary key (`c2stMDEyMzQ1Njc4OWFiY2RlZg==`) split across 2 lines.
        let mut r_b64 = NativeLineRedactor::default();
        assert!(r_b64.push_line(&secret, "b64=c2stMDEy").is_empty());
        let b64_out = r_b64.push_line(&secret, "MzQ1Njc4OWFiY2RlZg== end");
        assert_eq!(b64_out, vec!["b64=<redacted> end".to_owned()]);

        // 8. URL-percent-encoded secret (`quote%22slash%2Fkey%3A99`) split across 2 lines.
        let mut r_pct = NativeLineRedactor::default();
        assert!(r_pct.push_line(&secret, "u=quote%22slash").is_empty());
        let pct_out = r_pct.push_line(&secret, "%2Fkey%3A99!");
        assert_eq!(pct_out, vec!["u=<redacted>!".to_owned()]);

        // 9. JSON-escaped secret (`quote\"slash/key:99`) split across 2 lines.
        let mut r_json = NativeLineRedactor::default();
        assert!(r_json.push_line(&secret, r#"j=quote\"slash"#).is_empty());
        let json_out = r_json.push_line(&secret, "/key:99.");
        assert_eq!(json_out, vec!["j=<redacted>.".to_owned()]);

        // 10. EOF flush redacts trailing partial prefix instead of dropping or leaking it.
        let mut r5 = NativeLineRedactor::default();
        assert!(r5.push_line(&secret, "prefix sk-0123").is_empty());
        let eof = r5.finish(&secret).expect("eof flush");
        assert!(!eof.contains("sk-0123"), "eof leaked partial prefix: {eof}");
        assert_eq!(eof, "prefix <redacted>");
    }

    #[test]
    fn r2_read_only_and_supported_actions_use_objective_facts() {
        let read = NativeState {
            tool_ok: true,
            forgejo_read_ok: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Succeeded, &read),
            RunEnding::NoWork,
            "a read-only run is no work"
        );
        let updated = NativeState {
            pr_ok: true,
            pr_updated: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Succeeded, &updated),
            RunEnding::Succeeded
        );
        let opened = NativeState {
            pr_ok: true,
            pushed: true,
            ..NativeState::default()
        };
        assert_eq!(
            decide_native_ending(RunEnding::Succeeded, &opened),
            RunEnding::Succeeded
        );
    }

    #[test]
    fn c4_multibyte_secret_split_does_not_panic_and_is_redacted() {
        let secret = Secret::new("clé-runtime-é".to_owned());
        let mut redactor = NativeLineRedactor::default();
        let first = redactor.push_line(&secret, "prefix clé-runt");
        let second = redactor.push_line(&secret, "ime-é suffix");
        assert!(first.is_empty());
        assert_eq!(second, vec!["prefix <redacted> suffix".to_owned()]);
    }

    #[test]
    fn a1_codex_config_approves_exactly_the_six_product_tools() {
        let text = codex_tool_approvals();
        assert_eq!(
            text.matches("[mcp_servers.gewu_forgejo.tools.").count(),
            crate::forgejo_tools::TOOL_NAMES.len()
        );
        assert_eq!(text.matches("approval_mode = \"approve\"").count(), 6);
        for tool in crate::forgejo_tools::TOOL_NAMES {
            assert!(text.contains(&format!(".tools.{tool}]")), "missing {tool}");
        }
        for forbidden in [
            "default_tools_approval_mode",
            "approval_policy",
            "enabled_tools",
            "mcp_servers.gewu_forgejo.tools.default",
        ] {
            assert!(!text.contains(forbidden), "unexpected {forbidden}");
        }
    }

    #[test]
    fn a2_non_success_reason_never_repeats_success_prose() {
        let prose = "I read the issue, pushed, opened the pull request, and commented.";
        let refused = NativeState {
            refused_write: Some(
                "MCP tool call requires approval, but approval policy is never".to_owned(),
            ),
            ..NativeState::default()
        };
        assert_eq!(
            run_reason(RunEnding::Refused, prose, &refused).as_deref(),
            Some("MCP tool call requires approval, but approval policy is never")
        );
        let first = NativeState {
            first_failure: Some("shell: the native sandbox boundary refused this command (bubblewrap: Permission denied)".to_owned()),
            refused_write: Some("forgejo_update_pull_request: no open pull request".to_owned()),
            ..NativeState::default()
        };
        let first_reason = run_reason(RunEnding::Refused, prose, &first).expect("reason");
        assert!(first_reason.contains("bubblewrap"), "{first_reason}");
        assert!(
            !first_reason.contains("no open pull request"),
            "{first_reason}"
        );
        let uncertain = NativeState {
            uncertain_write: true,
            ..NativeState::default()
        };
        let reason = run_reason(RunEnding::Warned, prose, &uncertain).expect("reason");
        assert!(!reason.contains("I read the issue"));
        assert!(reason.contains("uncertain"));
        assert_eq!(
            run_reason(RunEnding::Succeeded, prose, &refused).as_deref(),
            Some(prose)
        );
        assert_eq!(
            run_reason(RunEnding::NoWork, "nothing new to add", &NativeState::default()).as_deref(),
            Some("nothing new to add")
        );
        assert!(
            !run_reason(RunEnding::Warned, prose, &NativeState::default())
                .expect("reason")
                .contains("I read the issue")
        );
    }
}

/// Replay the failure-signal inventory's probe streams through the same parser the
/// live supervisor uses. The fixture is generated from the inventory by
/// `tests/fixtures/generate_outcome_corpus.py`, which replaces private roots and
/// session ids; each entry asserts the inventory's correct terminal outcome and the
/// truthful part of its reason.
#[cfg(test)]
mod corpus_tests {
    use super::*;

    fn disposition_label(disposition: Disposition) -> &'static str {
        match disposition {
            Disposition::Succeeded => "succeeded",
            Disposition::Failed => "failed",
            Disposition::Stopped => "stopped",
            Disposition::TimedOut => "timed_out",
        }
    }

    #[test]
    fn every_inventory_probe_replays_through_the_native_outcome_parser() {
        let corpus: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/native-outcome-corpus.json"
        ))
        .expect("the inventory corpus fixture is JSON");
        let entries = corpus["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 88, "the inventory has 88 probes");
        assert_eq!(
            corpus["inventory_sha256"].as_str(),
            Some("f5460c0a5794b61a58f7ffddb49f50f439685f8e0e7691af8e1ba895c5b57d39"),
            "the corpus records the inventory it was generated from"
        );
        let mut failures = Vec::new();
        for entry in entries {
            let id = entry["probe_id"].as_str().unwrap_or("?");
            let program = Program::parse(entry["harness"].as_str().unwrap_or_default())
                .unwrap_or_else(|| panic!("{id}: known harness"));
            let mut outcome = NativeOutcome::new(program);
            for line in entry["stdout"].as_array().expect("stdout lines") {
                outcome.observe_line(line.as_str().unwrap_or_default());
            }
            let exit = entry["exit_code"].as_i64().map(|code| code as i32);
            let expected = &entry["expected"];
            let supervisor = match expected["supervisor"].as_str().unwrap_or("natural") {
                "stopped" => SupervisorEnd::Stopped,
                "deadline" => SupervisorEnd::Deadline,
                _ => SupervisorEnd::Natural,
            };
            let resolution = outcome.finish(exit, supervisor);
            let stderr: Vec<String> = entry["stderr"]
                .as_array()
                .expect("stderr lines")
                .iter()
                .map(|line| line.as_str().unwrap_or_default().to_owned())
                .collect();
            let mut reason = resolution.reason.clone();
            if reason.as_deref().is_none_or(|reason| {
                reason.starts_with("the native program exited with code")
                    || reason == "the native program was ended by a signal"
            }) {
                reason = stderr_cause(&stderr).or(reason);
            }
            let reason_lower = reason.clone().unwrap_or_default().to_ascii_lowercase();

            let want = expected["disposition"].as_str().unwrap_or_default();
            let got = disposition_label(resolution.disposition);
            if got != want {
                failures.push(format!(
                    "{id}: disposition {got}, inventory says {want} (reason {reason:?})"
                ));
                continue;
            }
            for fragment in expected["reason_contains"]
                .as_array()
                .expect("reason fragments")
            {
                let fragment = fragment.as_str().unwrap_or_default();
                if !reason_lower.contains(&fragment.to_ascii_lowercase()) {
                    failures.push(format!(
                        "{id}: reason {reason:?} does not contain {fragment:?}"
                    ));
                }
            }
            if let Some(text) = expected["text"].as_str()
                && resolution.text.as_deref() != Some(text)
            {
                failures.push(format!(
                    "{id}: committed text {:?}, expected {text:?}",
                    resolution.text
                ));
            }
            if expected["text_absent"].as_bool() == Some(true) && resolution.text.is_some() {
                failures.push(format!(
                    "{id}: text from a failed attempt was committed: {:?}",
                    resolution.text
                ));
            }
            if let Some(saw_tool) = expected["saw_tool"].as_bool()
                && resolution.saw_tool != saw_tool
            {
                failures.push(format!(
                    "{id}: saw_tool {}, expected {saw_tool}",
                    resolution.saw_tool
                ));
            }
            if let Some(fragments) = expected["tool_failure_contains"].as_array() {
                let failure = resolution
                    .first_tool_failure
                    .as_deref()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                for fragment in fragments {
                    let fragment = fragment.as_str().unwrap_or_default();
                    if !failure.contains(&fragment.to_ascii_lowercase()) {
                        failures.push(format!(
                            "{id}: tool failure {:?} does not contain {fragment:?}",
                            resolution.first_tool_failure
                        ));
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "the inventory corpus found {} mismatch(es):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}

#[cfg(test)]
mod unconfirmed_work_tests {
    use super::*;

    #[test]
    fn work_that_needs_a_tool_is_never_success_without_a_confirmed_tool_result() {
        let state = NativeState::new(Program::Codex);
        let reason = non_success_reason(&state);
        assert!(reason.contains("no tool call"), "{reason}");
        assert!(reason.contains("sandbox can refuse"), "{reason}");
        assert!(reason.contains("unconfirmed"), "{reason}");
    }

    #[test]
    fn the_stderr_cause_is_the_first_error_sentence_not_the_last_stack_line() {
        let codex = vec![
            "Error loading config.toml:".to_owned(),
            "/home/user/config.toml:1:1: invalid key-value pair, expected key".to_owned(),
            "  |".to_owned(),
            "1 | { this is not valid config [".to_owned(),
            "  | ^".to_owned(),
        ];
        let reason = stderr_cause(&codex).expect("the codex config cause");
        assert!(reason.contains("config.toml"), "{reason}");
        assert!(reason.contains("invalid key-value pair"), "{reason}");
        assert!(!reason.contains('^'), "{reason}");

        let dsh = vec![
            "file:///dsh/lib/index.js:3998".to_owned(),
            "    at parsePatchList".to_owned(),
            "Error: dsh: failed to parse overlay /tmp/overlay.yml: YAMLException".to_owned(),
            "    at loadOverlayPatches".to_owned(),
            "Node.js v24.19.0".to_owned(),
        ];
        let reason = stderr_cause(&dsh).expect("the dsh overlay cause");
        assert!(reason.contains("failed to parse overlay"), "{reason}");
        assert!(!reason.contains("Node.js"), "{reason}");
    }

    #[test]
    fn the_stderr_cause_keeps_a_dsh_provider_envelope() {
        // DSH prints its provider refusal on stderr and exits before a JSON
        // terminal event. The line is the cause, not the generic exit status.
        let dsh = vec![
            "dsh: AUTH: 401: {\"message\":\"Incorrect API key provided: <redacted>\",\"type\":\"invalid_request_error\"}"
                .to_owned(),
        ];
        let reason = stderr_cause(&dsh).expect("the provider cause");
        assert!(reason.contains("AUTH: 401"), "{reason}");
        assert!(reason.contains("Incorrect API key provided"), "{reason}");
    }
}

#[cfg(test)]
mod launch_budget_tests {
    use super::*;

    #[test]
    fn the_harness_retry_budget_fits_inside_the_session_deadline() {
        for timeout_secs in [5_u64, 30, 60, 900] {
            let budget = launch_budget(timeout_secs);
            let worst = budget.request_ms * 3 + budget.retry_delay_ms + budget.retry_delay_ms * 2;
            assert!(
                worst < timeout_secs * 1000,
                "a {timeout_secs} s session can spend {worst} ms retrying"
            );
            assert!(budget.request_ms >= 1_000);
            assert!(budget.request_ms <= 120_000);
            if timeout_secs >= 60 {
                assert!(opencode_request_ms(timeout_secs) * 12 < timeout_secs * 1000);
            }
        }
    }
}

/// Correction-1 cases at the shared parser: text and causes belong to the
/// attempt/tool that produced them. Failed-attempt text is never committed, and
/// a failed tool is a deadline warning, not a session failure.
#[cfg(test)]
mod attempt_replay_tests {
    use super::*;

    #[test]
    fn attempt_ownership_cases_replay_through_the_same_parser() {
        let corpus: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/native-outcome-attempt-cases.json"
        ))
        .expect("the attempt corpus fixture is JSON");
        let entries = corpus["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 9);
        let mut failures = Vec::new();
        for entry in entries {
            let id = entry["case"].as_str().unwrap_or("?");
            let program = Program::parse(entry["harness"].as_str().unwrap_or_default())
                .unwrap_or_else(|| panic!("{id}: known harness"));
            let mut outcome = NativeOutcome::new(program);
            for line in entry["stdout"].as_array().expect("stdout") {
                outcome.observe_line(line.as_str().unwrap_or_default());
            }
            let exit = entry["exit_code"].as_i64().map(|code| code as i32);
            let supervisor = match entry["supervisor"].as_str().unwrap_or("natural") {
                "deadline" => SupervisorEnd::Deadline,
                "stopped" => SupervisorEnd::Stopped,
                _ => SupervisorEnd::Natural,
            };
            let expected = &entry["expected"];
            let resolution = outcome.finish(exit, supervisor);
            let want = expected["disposition"].as_str().unwrap_or_default();
            let got = match resolution.disposition {
                Disposition::Succeeded => "succeeded",
                Disposition::Failed => "failed",
                Disposition::Stopped => "stopped",
                Disposition::TimedOut => "timed_out",
            };
            if got != want {
                failures.push(format!(
                    "{id}: disposition {got}, expected {want} (reason {:?})",
                    resolution.reason
                ));
            }
            if expected["text_absent"].as_bool() == Some(true) && resolution.text.is_some() {
                failures.push(format!(
                    "{id}: failed-attempt text was committed: {:?}",
                    resolution.text
                ));
            }
            let reason = resolution
                .reason
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase();
            for fragment in expected["reason_contains"].as_array().into_iter().flatten() {
                let fragment = fragment.as_str().unwrap_or_default().to_ascii_lowercase();
                if !reason.contains(&fragment) {
                    failures.push(format!(
                        "{id}: reason {:?} lacks {fragment:?}",
                        resolution.reason
                    ));
                }
            }
            if let Some(fragments) = expected["tool_failure_contains"].as_array() {
                let failure = resolution
                    .first_tool_failure
                    .as_deref()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                for fragment in fragments {
                    let fragment = fragment.as_str().unwrap_or_default().to_ascii_lowercase();
                    if !failure.contains(&fragment) {
                        failures.push(format!(
                            "{id}: tool warning {:?} lacks {fragment:?}",
                            resolution.first_tool_failure
                        ));
                    }
                }
            }
            if supervisor == SupervisorEnd::Deadline {
                // The deadline cause is provider/terminal only. A failed tool is
                // persisted as a warning so the engine can name it without
                // changing the TimedOut ending.
                if outcome.deadline_cause().is_some() {
                    failures.push(format!("{id}: a failed tool became the deadline cause"));
                }
                let warning = outcome
                    .progress()
                    .and_then(|(_, _, _, warning)| warning)
                    .unwrap_or_default();
                if !warning.to_ascii_lowercase().contains("exit code 1") {
                    failures.push(format!(
                        "{id}: the deadline warning is not the tool result: {warning:?}"
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "attempt ownership replay found {} mismatch(es):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    #[test]
    fn the_codex_launch_uses_the_run_bridge_and_the_catalog() {
        let root = std::env::temp_dir().join(format!(
            "gewu-codex-launch-{}-{}",
            std::process::id(),
            crate::time::now_unix_ms()
        ));
        std::fs::create_dir_all(root.join("workspace")).expect("workspace");
        let plan = crate::run::RunPlan {
            run_id: "run-1".to_owned(),
            agent: "agent-1".to_owned(),
            workspace: root.join("workspace"),
            instruction: root.join("instruction"),
            skills_dir: root.join("skills"),
            endpoint: "http://127.0.0.1:1/v1".to_owned(),
            model: "lab-model".to_owned(),
            credentials: root.join("credentials"),
            max_turns: 3,
            steps: Vec::new(),
            timeout_secs: 60,
            confinement: "landlock".to_owned(),
            hide: Vec::new(),
        };
        let native = NativePlan {
            harness: "codex".to_owned(),
            version: "0.164.0".to_owned(),
            program: root.join("codex-bin"),
            install_root: root.join("install"),
            protocol: "responses".to_owned(),
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            model: "lab-model".to_owned(),
            vision: false,
            codex_sandbox: "full-access".to_owned(),
        };
        let files = NativeFiles {
            root: root.clone(),
            ro_dir: root.clone(),
            home: root.join("home"),
            tmp: root.join("tmp"),
            config: root.join("config"),
            key: root.join("model.key"),
            key_helper: root.join("helper"),
            program: native.program.clone(),
            install_root: native.install_root.clone(),
            skills: Vec::new(),
            mcp_state: None,
            mcp_socket: None,
            mcp_cookie: None,
            model_url: Some("http://127.0.0.1:9".to_owned()),
            model_catalog: Some(root.join("catalog.json")),
            role_mcp_servers: Vec::new(),
            permissions: crate::engine::settings::RolePermissions::default(),
        };
        let (argv, _, _) = build_launch(
            &plan,
            &native,
            &crate::run::RoleRunPlan::default(),
            Program::Codex,
            Protocol::Responses,
            &files,
        )
        .expect("the Codex launch");
        let config =
            std::fs::read_to_string(root.join("codex/config.toml")).expect("the Codex config");
        assert!(
            config.contains("base_url = \"http://127.0.0.1:9\""),
            "{config}"
        );
        assert!(!config.contains("http://127.0.0.1:1/v1"), "{config}");
        assert!(config.contains("model_catalog_json = "), "{config}");
        assert!(config.contains("multi_agent = false"), "{config}");
        assert!(config.contains("web_search = \"disabled\""), "{config}");
        assert!(argv.iter().any(|arg| arg == "exec"), "{argv:?}");
        assert_eq!(argv[0], native.program.display().to_string());
        let hardened = crate::run::RoleRunPlan {
            workspace_read_only: true,
            tool_profile: "mcp-only".to_owned(),
            ..crate::run::RoleRunPlan::default()
        };
        let _ = build_launch(
            &plan,
            &native,
            &hardened,
            Program::Codex,
            Protocol::Responses,
            &files,
        )
        .expect("MCP-only Codex launch");
        let config =
            std::fs::read_to_string(root.join("codex/config.toml")).expect("MCP-only config");
        let parsed: toml::Value = toml::from_str(&config).expect("Codex config TOML");
        for flag in ["shell_tool", "unified_exec", "view_image"] {
            assert_eq!(parsed["features"][flag].as_bool(), Some(false), "{flag}: {parsed}");
            assert!(parsed["model_providers"]["gewu"]["auth"].get(flag).is_none(), "{flag} leaked into auth: {parsed}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_codex_catalog_keeps_the_base_prompt_and_selects_direct_tools() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "gewu-codex-catalog-{}-{}",
            std::process::id(),
            crate::time::now_unix_ms()
        ));
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        let program = root.join("fake-codex");
        std::fs::write(
            &program,
            "#!/bin/sh\ncat <<'EOF'\n{\"models\":[{\"slug\":\"gpt-5.6-sol\",\"tool_mode\":\"code_mode_only\",\"use_responses_lite\":true,\"apply_patch_tool_type\":\"freeform\",\"base_instructions\":\"You are Codex.\",\"model_messages\":{\"instructions_template\":\"You are Codex.\"}}]}\nEOF\n",
        )
        .expect("program");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("program mode");
        let files = NativeFiles {
            root: root.clone(),
            ro_dir: root.clone(),
            home,
            tmp: root.join("tmp"),
            config: root.join("config"),
            key: root.join("model.key"),
            key_helper: root.join("helper"),
            program,
            install_root: root.join("install"),
            skills: Vec::new(),
            mcp_state: None,
            mcp_socket: None,
            mcp_cookie: None,
            model_url: None,
            model_catalog: None,
            role_mcp_servers: Vec::new(),
            permissions: crate::engine::settings::RolePermissions::default(),
        };
        let path = write_codex_catalog(&files, "gpt-5.6-sol", false, false)
            .expect("catalog")
            .expect("one model");
        let catalog: Value =
            serde_json::from_slice(&std::fs::read(path).expect("catalog file")).expect("json");
        let model = &catalog["models"][0];
        assert_eq!(model["slug"], "gpt-5.6-sol");
        assert_eq!(model["use_responses_lite"], false);
        assert_eq!(model["tool_mode"], Value::Null);
        assert_eq!(model["apply_patch_tool_type"], "freeform");
        assert_eq!(model["input_modalities"], json!(["text"]));
        assert_eq!(
            model["model_messages"]["instructions_template"],
            "You are Codex."
        );
        let path_vis = write_codex_catalog(&files, "gpt-5.6-sol", true, false)
            .expect("catalog vision")
            .expect("one model");
        let catalog_vis: Value =
            serde_json::from_slice(&std::fs::read(path_vis).expect("catalog file")).expect("json");
        assert_eq!(
            catalog_vis["models"][0]["input_modalities"],
            json!(["text", "image"])
        );
        let path_mcp = write_codex_catalog(&files, "gpt-5.6-sol", true, true)
            .expect("MCP-only catalog")
            .expect("one model");
        let catalog_mcp: Value =
            serde_json::from_slice(&std::fs::read(path_mcp).expect("catalog file")).expect("json");
        assert_eq!(catalog_mcp["models"][0]["apply_patch_tool_type"], Value::Null);
        assert_eq!(catalog_mcp["models"][0]["shell_type"], Value::Null);
        assert_eq!(
            catalog_mcp["models"][0]["input_modalities"],
            json!(["text", "image"])
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
