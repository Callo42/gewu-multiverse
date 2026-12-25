use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gewu_multiverse::credentials::Secret;
use gewu_multiverse::engine::settings::{RolePermissions, Settings, ToolProfile, WorkspaceAccess};
use gewu_multiverse::harness::Protocol;
use gewu_multiverse::harness_runtime::{self, RoleRuntimeSpec};
use gewu_multiverse::model_proxy::ModelProxy;
use gewu_multiverse::run::{
    NativePlan, RoleRunPlan, RunForgejo, RunForgejoRepository, RunPlan, write_forgejo_context,
};
use gewu_multiverse::test_stub::{Stub, StubReply};
use serde_json::{Value, json};

const REAL_KEY: &str = "sk-real-upstream-secret-v033";
const DEFAULT_DSH_INSTALL_ROOT: &str = "/opt/harness/dsh/versions/0.2.2-rc.5/lib";
const DEFAULT_DSH_BIN: &str = "/usr/local/bin/dsh";
const DEFAULT_NODE_BIN: &str = "/usr/local/bin/node";

fn dsh_install_root() -> PathBuf {
    std::env::var_os("GEWU_DSH_INSTALL_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DSH_INSTALL_ROOT))
}

fn dsh_bin() -> PathBuf {
    std::env::var_os("GEWU_DSH_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DSH_BIN))
}

fn node_bin() -> PathBuf {
    std::env::var_os("GEWU_NODE_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_NODE_BIN))
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("gewu-v033-{tag}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("scratch");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private scratch");
        Self(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_gewu-multiverse")
}

fn wait_until(label: &str, timeout: Duration, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {label}");
}

#[test]
fn configure_and_status_round_trip_hardening_options() {
    let scratch = Scratch::new("configure");
    let config = scratch.path().join("config");
    let state = scratch.path().join("state");
    let data = scratch.path().join("data");
    let key = scratch.path().join("key");
    let instruction = scratch.path().join("instruction.md");
    fs::write(&key, format!("{REAL_KEY}\n")).expect("key");
    fs::write(&instruction, "Check assigned issues.\n").expect("instruction");
    let output = Command::new(binary())
        .args(["--config-dir"])
        .arg(&config)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--data-dir"])
        .arg(&data)
        .args([
            "--configure",
            "--accept-terms",
            "--base-url",
            "http://127.0.0.1:9/v1",
            "--model",
            "fixture",
            "--api-key-file",
        ])
        .arg(&key)
        .args(["--add-role", "worker", "--agent", "worker"])
        .args(["--instruction-file"])
        .arg(&instruction)
        .args([
            "--workspace-access",
            "read-only",
            "--tool-profile",
            "mcp-only",
        ])
        .output()
        .expect("configure");
    assert!(
        output.status.success(),
        "configure failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let settings = Settings::load(&config.join("multiverse.toml")).expect("settings");
    let agent = settings.agent("worker").expect("worker");
    assert_eq!(agent.workspace_access(), WorkspaceAccess::ReadOnly);
    assert_eq!(agent.tool_profile(), ToolProfile::McpOnly);
    assert!(agent.workspace_read_only());

    let status = Command::new(binary())
        .args(["--config-dir"])
        .arg(&config)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--data-dir"])
        .arg(&data)
        .args(["--status", "--json"])
        .output()
        .expect("status");
    assert!(status.status.success(), "status failed");
    let view: Value = serde_json::from_slice(&status.stdout).expect("status json");
    assert_eq!(view["agents"][0]["workspace_access"], "read-only");
    assert_eq!(view["agents"][0]["tool_profile"], "mcp-only");
    assert!(!String::from_utf8_lossy(&status.stdout).contains(REAL_KEY));

    let reset_access = Command::new(binary())
        .args(["--config-dir"])
        .arg(&config)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--data-dir"])
        .arg(&data)
        .args([
            "--configure",
            "--agent",
            "worker",
            "--workspace-access",
            "read-write",
        ])
        .output()
        .expect("reset workspace access");
    assert!(reset_access.status.success());
    let solo = Command::new(binary())
        .args(["--config-dir"])
        .arg(&config)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--data-dir"])
        .arg(&data)
        .args(["--configure", "--agent", "worker", "--tool-profile", "mcp-only"])
        .output()
        .expect("mcp-only only configure");
    assert!(solo.status.success());
    let solo_status = Command::new(binary())
        .args(["--config-dir"])
        .arg(&config)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--data-dir"])
        .arg(&data)
        .args(["--status", "--json"])
        .output()
        .expect("mcp-only status");
    let solo_view: Value = serde_json::from_slice(&solo_status.stdout).expect("solo status json");
    assert_eq!(solo_view["agents"][0]["workspace_access"], "read-only");
    assert_eq!(solo_view["agents"][0]["tool_profile"], "mcp-only");
    let solo_settings = Settings::load(&config.join("multiverse.toml")).expect("solo settings");
    assert_eq!(solo_settings.agent("worker").unwrap().workspace_access, None);

    for (option, value) in [
        ("--workspace-access", "writable"),
        ("--tool-profile", "everything"),
    ] {
        let rejected = Command::new(binary())
            .args(["--config-dir"])
            .arg(&config)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--data-dir"])
            .arg(&data)
            .args(["--configure", "--agent", "worker", option, value])
            .output()
            .expect("invalid configure");
        assert!(!rejected.status.success(), "{option} accepted {value}");
    }
}

fn confined_program(
    workspace: &Path,
    spec: &Path,
    read_only: bool,
    script: &str,
) -> std::process::Output {
    fs::write(
        spec,
        serde_json::to_vec_pretty(&json!({
            "workspace": workspace,
            "workspace_read_only": read_only,
            "program": "/bin/sh",
            "args": ["-c", script],
            "read": [],
            "write": [],
        }))
        .expect("spec"),
    )
    .expect("write spec");
    Command::new(binary())
        .arg("--confined-program")
        .arg(spec)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .expect("confined program")
}

#[test]
#[ignore = "requires kernel Landlock on host"]
fn real_landlock_read_only_workspace_has_a_writable_control_and_read_only_git() {
    let scratch = Scratch::new("landlock");
    let workspace = scratch.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::write(workspace.join("tracked"), "original\n").expect("tracked");
    let init = Command::new("git")
        .arg("-C")
        .arg(&workspace)
        .args(["init", "-q"])
        .output()
        .expect("git init");
    assert!(init.status.success());
    let add = Command::new("git")
        .arg("-C")
        .arg(&workspace)
        .args(["add", "tracked"])
        .output()
        .expect("git add");
    assert!(add.status.success());
    let commit = Command::new("git")
        .arg("-C")
        .arg(&workspace)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(["commit", "-qm", "initial"])
        .output()
        .expect("git commit");
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );

    let rw = confined_program(
        &workspace,
        &scratch.path().join("rw.json"),
        false,
        "printf writable > created",
    );
    assert!(
        rw.status.success(),
        "writable control failed: {}",
        String::from_utf8_lossy(&rw.stderr)
    );
    assert_eq!(
        fs::read_to_string(workspace.join("created")).expect("created"),
        "writable"
    );
    fs::remove_file(workspace.join("created")).expect("remove control");
    fs::write(workspace.join("delete-me"), "delete attempt").expect("delete fixture");

    let script = r#"
set -eu
cat tracked
if printf denied > created; then echo CREATE_WAS_ALLOWED; exit 41; fi
if printf denied > tracked; then echo MODIFY_WAS_ALLOWED; exit 42; fi
if rm delete-me; then echo DELETE_WAS_ALLOWED; exit 43; fi
git status --porcelain
git diff -- tracked
git log -1 --format=%s
"#;
    let ro = confined_program(&workspace, &scratch.path().join("ro.json"), true, script);
    let stdout = String::from_utf8_lossy(&ro.stdout);
    let stderr = String::from_utf8_lossy(&ro.stderr);
    assert!(
        ro.status.success(),
        "read-only run failed: {stdout}\n{stderr}"
    );
    assert!(stdout.contains("original"));
    assert!(stdout.contains("initial"));
    assert!(
        stderr.contains("Permission denied"),
        "kernel EACCES not observed: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(workspace.join("tracked")).expect("tracked"),
        "original\n"
    );

    let shell = Command::new(binary())
        .arg("--confined-shell")
        .env("GEWU_CONFINE_METHOD", "landlock")
        .env("GEWU_CONFINE_WORKSPACE", &workspace)
        .env("GEWU_CONFINE_WORKSPACE_RO", "1")
        .env(
            "GEWU_CONFINE_COMMAND",
            "if echo no > hydrate-denied; then exit 1; else echo hydrate-read-only; fi",
        )
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .expect("hydrate-style confined shell");
    assert!(
        shell.status.success(),
        "hydrate read-only failed: {}",
        String::from_utf8_lossy(&shell.stderr)
    );
    assert!(String::from_utf8_lossy(&shell.stdout).contains("hydrate-read-only"));
}

fn proxy_request(proxy: &ModelProxy, path: &str, token: Option<&str>, body: &str) -> (u16, String) {
    let address = proxy.url().trim_start_matches("http://").to_owned();
    let mut stream = TcpStream::connect(address).expect("proxy connection");
    let auth = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\n{auth}x-api-key: incoming-token\r\nanthropic-version: 2023-06-01\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).expect("write request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read response");
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .expect("HTTP status");
    (status, response)
}

#[test]
fn model_proxy_authenticates_all_protocols_filters_codex_and_blocks_redirects() {
    for protocol in [
        Protocol::ChatCompletions,
        Protocol::Responses,
        Protocol::AnthropicMessages,
    ] {
        let streaming = protocol == Protocol::ChatCompletions;
        let reply = if streaming {
            StubReply::sse("data: {\"choices\":[]}\n\ndata: [DONE]\n\n")
        } else {
            StubReply::json("{}")
        };
        let upstream = Stub::start(vec![reply]);
        let base = upstream
            .url()
            .trim_end_matches("/chat/completions")
            .to_owned();
        let proxy = ModelProxy::start_secure(
            &base,
            Duration::from_secs(5),
            Duration::from_secs(2),
            Secret::new(REAL_KEY),
            protocol,
            false,
            false,
        )
        .expect("secure proxy");
        let (status, response) =
            proxy_request(&proxy, "/v1/messages", Some(proxy.proxy_secret()), "{}");
        assert_eq!(status, 200, "{response}");
        if streaming {
            assert!(response.contains("data: [DONE]"));
        }
        let requests = upstream.requests();
        assert_eq!(requests.len(), 1);
        match protocol {
            Protocol::AnthropicMessages => {
                assert_eq!(requests[0].header("x-api-key").as_deref(), Some(REAL_KEY));
                assert!(requests[0].header("authorization").is_none());
                assert_eq!(
                    requests[0].header("anthropic-version").as_deref(),
                    Some("2023-06-01")
                );
            }
            Protocol::ChatCompletions | Protocol::Responses => {
                assert_eq!(
                    requests[0].header("authorization").as_deref(),
                    Some(format!("Bearer {REAL_KEY}").as_str())
                );
                assert_ne!(requests[0].header("x-api-key").as_deref(), Some(REAL_KEY));
            }
        }
        assert!(!format!("{:?}", requests[0].headers).contains(proxy.proxy_secret()));

        let before = requests.len();
        let (missing, _) = proxy_request(&proxy, "/v1/messages", None, "{}");
        let (wrong, _) = proxy_request(&proxy, "/v1/messages", Some("wrong"), "{}");
        assert_eq!(missing, 401);
        assert_eq!(wrong, 401);
        assert_eq!(upstream.requests().len(), before);
    }

    let upstream = Stub::start(vec![StubReply::json("{}")]);
    let base = upstream
        .url()
        .trim_end_matches("/chat/completions")
        .to_owned();
    let proxy = ModelProxy::start_secure(
        &base,
        Duration::from_secs(5),
        Duration::from_secs(2),
        Secret::new(REAL_KEY),
        Protocol::Responses,
        true,
        true,
    )
    .expect("Codex proxy");
    let body = json!({
        "tools": [
            {"type":"function","name":"exec_command"},
            {"type":"custom","name":"apply_patch"},
            {"type":"namespace","name":"mcp__gewu_forgejo","tools":[
                {"type":"function","name":"forgejo_list_assigned_issues","parameters":{"type":"object"}}
            ]}
        ],
        "input": []
    })
    .to_string();
    let (status, response) =
        proxy_request(&proxy, "/v1/responses", Some(proxy.proxy_secret()), &body);
    assert_eq!(status, 200, "{response}");
    let recorded = upstream.requests();
    let forwarded: Value = serde_json::from_str(&recorded[0].body).expect("forwarded body");
    let tools = forwarded["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), 1, "built-in tools survived: {tools:?}");
    assert_eq!(
        tools[0]["name"],
        "mcp__gewu_forgejo__forgejo_list_assigned_issues"
    );

    let unauthorized = json!({
        "output": [{"type":"function_call","name":"exec_command","call_id":"call-local"}]
    });
    let sse_body = format!("data: {unauthorized}\n\ndata: [DONE]\n\n");
    let typed_sse = |content_type: &str| StubReply {
        status: 200,
        body: sse_body.clone(),
        content_type: Some(content_type.to_owned()),
        retry_after_secs: None,
        delay: Duration::ZERO,
    };
    let blocked_upstream = Stub::start(vec![
        StubReply::json(unauthorized.to_string()),
        typed_sse("text/plain"),
        typed_sse("application/octet-stream"),
        StubReply {
            status: 200,
            body: "data: {not-json}\n\n".to_owned(),
            content_type: Some("text/plain".to_owned()),
            retry_after_secs: None,
            delay: Duration::ZERO,
        },
        StubReply {
            status: 200,
            body: "opaque successful payload".to_owned(),
            content_type: Some("application/octet-stream".to_owned()),
            retry_after_secs: None,
            delay: Duration::ZERO,
        },
    ]);
    let blocked_base = blocked_upstream
        .url()
        .trim_end_matches("/chat/completions")
        .to_owned();
    let blocked_proxy = ModelProxy::start_secure(
        &blocked_base,
        Duration::from_secs(5),
        Duration::from_secs(2),
        Secret::new(REAL_KEY),
        Protocol::Responses,
        true,
        true,
    )
    .expect("blocked Codex proxy");
    let (json_status, json_response) = proxy_request(
        &blocked_proxy,
        "/v1/responses",
        Some(blocked_proxy.proxy_secret()),
        &body,
    );
    assert_eq!(json_status, 502, "{json_response}");
    assert!(json_response.contains("blocked unauthorized tool call"));
    let (sse_status, sse_response) = proxy_request(
        &blocked_proxy,
        "/v1/responses",
        Some(blocked_proxy.proxy_secret()),
        &body,
    );
    assert_eq!(sse_status, 502, "{sse_response}");
    assert!(sse_response.contains("blocked unauthorized tool call"));
    for (label, expected) in [
        ("octet-stream", "blocked unauthorized tool call"),
        ("unparseable SSE", "unparseable SSE data payload"),
        ("opaque success", "opaque upstream payload"),
    ] {
        let (status, response) = proxy_request(
            &blocked_proxy,
            "/v1/responses",
            Some(blocked_proxy.proxy_secret()),
            &body,
        );
        assert_eq!(status, 502, "{label}: {response}");
        assert!(response.contains(expected), "{label}: {response}");
    }

    // Primary text/event-stream streaming path must reassemble multi-line SSE
    // events (LF and standalone CR) and fail closed on unauthorized or unparseable
    // payloads while allowing valid split MCP calls.
    let split_unauthorized_lf = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":\n",
        "data: {\"type\":\"function_call\",\"name\":\"exec_command\",\"call_id\":\"c-lf\"}}\n\n"
    );
    let split_unauthorized_cr = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":\r",
        "data: {\"type\":\"function_call\",\"name\":\"exec_command\",\"call_id\":\"c-cr\"}}\r\r"
    );
    let mid_stream_unauthorized = concat!(
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":\n",
        "data: {\"type\":\"function_call\",\"name\":\"exec_command\",\"call_id\":\"c-mid\"}}\n\n"
    );
    let split_allowed_mcp = concat!(
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":\n",
        "data: {\"type\":\"function_call\",\"name\":\"mcp__gewu_forgejo__forgejo_list_assigned_issues\",\"arguments\":\"{}\",\"call_id\":\"c-ok\"}}\n\n",
        "data: [DONE]\n\n"
    );
    let sse_stream_upstream = Stub::start(vec![
        typed_sse("text/event-stream"),
        StubReply {
            status: 200,
            body: split_unauthorized_lf.to_owned(),
            content_type: Some("text/event-stream".to_owned()),
            retry_after_secs: None,
            delay: Duration::ZERO,
        },
        StubReply {
            status: 200,
            body: split_unauthorized_cr.to_owned(),
            content_type: Some("text/event-stream".to_owned()),
            retry_after_secs: None,
            delay: Duration::ZERO,
        },
        StubReply {
            status: 200,
            body: "data: {unparseable-stream-json}\n\n".to_owned(),
            content_type: Some("text/event-stream".to_owned()),
            retry_after_secs: None,
            delay: Duration::ZERO,
        },
        StubReply {
            status: 200,
            body: mid_stream_unauthorized.to_owned(),
            content_type: Some("text/event-stream".to_owned()),
            retry_after_secs: None,
            delay: Duration::ZERO,
        },
        StubReply {
            status: 200,
            body: split_allowed_mcp.to_owned(),
            content_type: Some("text/event-stream".to_owned()),
            retry_after_secs: None,
            delay: Duration::ZERO,
        },
    ]);
    let sse_stream_base = sse_stream_upstream
        .url()
        .trim_end_matches("/chat/completions")
        .to_owned();
    let sse_stream_proxy = ModelProxy::start_secure(
        &sse_stream_base,
        Duration::from_secs(5),
        Duration::from_secs(2),
        Secret::new(REAL_KEY),
        Protocol::Responses,
        true,
        true,
    )
    .expect("streaming Codex proxy");
    for (label, expected) in [
        ("event-stream single-line", "blocked unauthorized tool call"),
        ("event-stream split LF", "blocked unauthorized tool call"),
        ("event-stream split CR", "blocked unauthorized tool call"),
        ("event-stream unparseable", "unparseable SSE data payload"),
    ] {
        let (status, response) = proxy_request(
            &sse_stream_proxy,
            "/v1/responses",
            Some(sse_stream_proxy.proxy_secret()),
            &body,
        );
        assert_eq!(status, 502, "{label}: {response}");
        assert!(response.contains(expected), "{label}: {response}");
        assert!(
            !response.contains("function_call") && !response.contains("data:"),
            "{label} forwarded raw SSE event: {response}"
        );
    }
    let (mid_status, mid_response) = proxy_request(
        &sse_stream_proxy,
        "/v1/responses",
        Some(sse_stream_proxy.proxy_secret()),
        &body,
    );
    assert!(
        mid_status == 502 || (mid_status == 200 && mid_response.contains("response.created")),
        "mid-stream unauthorized returned unexpected status/body: {mid_status} {mid_response}"
    );
    if mid_status == 502 {
        assert!(
            mid_response.contains("blocked unauthorized tool call"),
            "mid-stream 502 missing reason: {mid_response}"
        );
    }
    assert!(
        !mid_response.contains("function_call") && !mid_response.contains("c-mid"),
        "mid-stream unauthorized event was forwarded: {mid_response}"
    );
    let (ok_status, ok_response) = proxy_request(
        &sse_stream_proxy,
        "/v1/responses",
        Some(sse_stream_proxy.proxy_secret()),
        &body,
    );
    assert_eq!(ok_status, 200, "allowed split MCP stream: {ok_response}");
    assert!(
        ok_response.contains("\"namespace\":\"mcp__gewu_forgejo\"")
            && ok_response.contains("\"name\":\"forgejo_list_assigned_issues\""),
        "allowed split MCP call was not restored: {ok_response}"
    );

    let redirect = Stub::start(vec![StubReply::status(302, "redirect")]);
    let base = redirect
        .url()
        .trim_end_matches("/chat/completions")
        .to_owned();
    let proxy = ModelProxy::start_secure(
        &base,
        Duration::from_secs(5),
        Duration::from_secs(2),
        Secret::new(REAL_KEY),
        Protocol::ChatCompletions,
        false,
        false,
    )
    .expect("redirect proxy");
    let (status, _) = proxy_request(
        &proxy,
        "/v1/chat/completions",
        Some(proxy.proxy_secret()),
        "{}",
    );
    assert_eq!(status, 502);
    assert_eq!(redirect.requests().len(), 1, "redirect was followed");
}

fn sse_chat_tool(id: &str, command: &str) -> StubReply {
    let first = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "synthetic-model",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "index": 0,
                    "id": format!("call_{id}"),
                    "type": "function",
                    "function": {"name":"bash","arguments":json!({"command":command,"description":"exercise runtime isolation"}).to_string()}
                }]
            },
            "finish_reason": null
        }]
    });
    let second = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "synthetic-model",
        "choices": [{"index":0,"delta":{},"finish_reason":"tool_calls"}]
    });
    StubReply::sse(format!(
        "data: {first}\n\ndata: {second}\n\ndata: [DONE]\n\n"
    ))
}

fn sse_chat_final(id: &str, text: &str) -> StubReply {
    let first = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 2,
        "model": "synthetic-model",
        "choices": [{"index":0,"delta":{"role":"assistant","content":text},"finish_reason":null}]
    });
    let second = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 2,
        "model": "synthetic-model",
        "choices": [{"index":0,"delta":{},"finish_reason":"stop"}]
    });
    StubReply::sse(format!(
        "data: {first}\n\ndata: {second}\n\ndata: [DONE]\n\n"
    ))
}

fn role_mcp_config(scratch: &Scratch) -> PathBuf {
    let script = scratch.path().join("workspace/fixture-mcp.js");
    fs::write(
        &script,
        r#"const readline = require('node:readline');
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', (line) => {
  const request = JSON.parse(line);
  if (request.id === undefined) return;
  let result = {};
  if (request.method === 'initialize') {
    result = { protocolVersion: '2025-03-26', capabilities: { tools: {} }, serverInfo: { name: 'fixture', version: '1' } };
  } else if (request.method === 'tools/list') {
    result = { tools: [{ name: 'fixture_echo', description: 'Fixture MCP tool', inputSchema: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'], additionalProperties: false } }] };
  } else if (request.method === 'resources/list') {
    result = { resources: [] };
  } else if (request.method === 'resources/templates/list') {
    result = { resourceTemplates: [] };
  } else if (request.method === 'prompts/list') {
    result = { prompts: [] };
  }
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: request.id, result }) + '\n');
});
"#,
    )
    .expect("MCP script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("MCP mode");
    let config = scratch.path().join("mcp.json");
    fs::write(
        &config,
        serde_json::to_vec_pretty(&json!({
            "mcpServers": {
                "fixture": {"command": node_bin(), "args": [script]}
            }
        }))
        .expect("mcp config"),
    )
    .expect("write mcp config");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).expect("mcp config mode");
    config
}

fn runtime_spec(scratch: &Scratch, upstream: &Stub, profile: &str) -> RoleRuntimeSpec {
    let agent = "worker";
    let credentials = scratch.path().join("credentials.toml");
    gewu_multiverse::mode::write_private(
        &credentials,
        format!("model_key = \"{REAL_KEY}\"\n").as_bytes(),
    )
    .expect("credentials");
    let skills = scratch.path().join("skills");
    let runs_root = scratch.path().join("state/worker");
    let runtime = runs_root.join("runtime");
    fs::create_dir_all(&skills).expect("skills");
    fs::create_dir_all(&runtime).expect("runtime");
    RoleRuntimeSpec {
        agent: agent.to_owned(),
        fingerprint: format!("v033-{profile}"),
        auth_cookie: String::new(),
        runs_root,
        workspace: scratch.path().join("workspace"),
        skills_dir: skills,
        credentials,
        socket: runtime.join("runtime.sock"),
        pid_file: runtime.join("runtime.pid"),
        harness: "dsh".to_owned(),
        version: "0.2.2-rc.5".to_owned(),
        program: dsh_bin(),
        install_root: dsh_install_root(),
        protocol: "chat-completions".to_owned(),
        base_url: upstream
            .url()
            .trim_end_matches("/chat/completions")
            .to_owned(),
        model: "synthetic-model".to_owned(),
        vision: false,
        codex_sandbox: String::new(),
        workspace_read_only: profile == "mcp-only",
        tool_profile: profile.to_owned(),
        timeout_secs: 60,
        idle_secs: 60,
        permissions: RolePermissions::default(),
        role_env: BTreeMap::new(),
        role_mcp_config: None,
        forgejo: None,
    }
}

fn execute_turn(
    socket: &Path,
    cookie: &str,
    runs_root: &Path,
    run_id: &str,
    prompt: &str,
) -> Result<harness_runtime::RuntimeTurnOutcome, String> {
    let run_dir = runs_root.join(run_id);
    let state = run_dir.join("mcp-state");
    fs::create_dir_all(&state).expect("turn state");
    harness_runtime::execute_on_runtime(
        socket,
        cookie,
        run_id,
        &run_dir,
        prompt,
        60,
        &state.join("calls.jsonl"),
        &state.join("writes"),
        |_| {},
    )
}

fn files_below(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(files_below(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}

#[test]
#[ignore = "requires pinned harnesses on host"]
fn real_dsh_resident_proxy_scrub_steer_cancel_and_mcp_only() {
    assert!(dsh_bin().is_file(), "set GEWU_DSH_BIN to the installed dsh binary");
    assert!(dsh_install_root().is_dir(), "set GEWU_DSH_INSTALL_ROOT to the installed dsh lib directory");
    let scratch = Scratch::new("dsh-resident");
    let workspace = scratch.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let canary = scratch.path().join("outside-canary");
    fs::write(&canary, "outside-must-survive").expect("canary");
    let marker_script = format!(
        "mkdir -p \"$DSH_HOME/spill\" \"$TMPDIR/locked/child\"; printf old > \"$TMPDIR/marker\"; printf old > \"$HOME/marker\"; printf old > \"$DSH_HOME/spill/marker\"; ln -sf {} \"$TMPDIR/escape\"; chmod 0500 \"$TMPDIR/locked\"; chmod 0000 \"$TMPDIR/locked/child\"; env > {}",
        canary.display(),
        workspace.join("confined-env").display()
    );
    let check_script = format!(
        "for path in \"$TMPDIR/marker\" \"$HOME/marker\" \"$DSH_HOME/spill/marker\" \"$TMPDIR/escape\"; do if test -e \"$path\" || test -L \"$path\"; then printf 'stale=%s\\n' \"$path\" >> {}; fi; done; test ! -e \"$TMPDIR/marker\" && test ! -e \"$HOME/marker\" && test ! -e \"$DSH_HOME/spill/marker\" && test ! -e \"$TMPDIR/escape\" && printf clean > {}",
        workspace.join("turn-two-diagnostics").display(),
        workspace.join("turn-two-clean").display()
    );
    let upstream = Stub::start(vec![
        sse_chat_tool("dsh-1", &marker_script),
        sse_chat_final("dsh-2", "turn one complete"),
        sse_chat_tool("dsh-3", &check_script),
        sse_chat_final("dsh-4", "turn two complete"),
        sse_chat_tool("dsh-5", "sleep 20"),
        sse_chat_final("dsh-6", "cancel complete"),
    ]);
    let spec = runtime_spec(&scratch, &upstream, "");
    let runs_root = spec.runs_root.clone();
    let pid_file = spec.pid_file.clone();
    let mut pool = harness_runtime::HarnessPool::new();
    let (socket, cookie) = pool
        .ensure_ready(Path::new(binary()), &spec)
        .expect("resident DSH boot");
    let pid: u32 = fs::read_to_string(pid_file)
        .expect("runtime pid")
        .trim()
        .parse()
        .expect("pid number");
    let rt_root = std::env::temp_dir().join(format!("gewu-rt-{pid}-worker"));
    let dotenv = fs::read_to_string(rt_root.join("dsh/.env")).expect("DSH .env");
    let model_key = fs::read_to_string(rt_root.join("ro/model.key")).expect("model.key");
    assert!(!dotenv.contains(REAL_KEY));
    assert!(!model_key.contains(REAL_KEY));
    assert!(dotenv.contains("gewu-proxy-"));
    assert!(model_key.contains("gewu-proxy-"));
    assert_eq!(
        fs::metadata(rt_root.join("ro/model.key"))
            .expect("key mode")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    execute_turn(
        &socket,
        &cookie,
        &runs_root,
        "run-0001",
        "Create the isolation fixtures.",
    )
    .expect("turn one");
    assert!(
        workspace.join("confined-env").is_file(),
        "turn-one bash tool did not execute"
    );
    assert_eq!(
        fs::read_to_string(&canary).expect("outside canary"),
        "outside-must-survive"
    );
    assert!(
        !rt_root.join("tmp/escape").exists(),
        "symlink survived scrub"
    );
    assert!(
        !rt_root.join("tmp/locked").exists(),
        "locked directory survived scrub"
    );
    assert!(
        files_below(&rt_root.join("dsh/sessions"))
            .iter()
            .all(|path| !path.to_string_lossy().ends_with(".zstd"))
    );

    execute_turn(
        &socket,
        &cookie,
        &runs_root,
        "run-0002",
        "Verify the previous turn left no scratch state.",
    )
    .expect("turn two");
    assert!(
        workspace.join("turn-two-clean").is_file(),
        "turn two observed stale scratch; diagnostics: {:?}; model requests: {:#?}",
        fs::read_to_string(workspace.join("turn-two-diagnostics")),
        upstream.requests()
    );
    let confined_env = fs::read_to_string(workspace.join("confined-env")).expect("confined env");
    assert!(!confined_env.contains(REAL_KEY));
    let requests = upstream.requests();
    assert!(
        requests
            .iter()
            .all(|request| request.header("authorization").as_deref()
                == Some(format!("Bearer {REAL_KEY}").as_str()))
    );

    let socket_clone = socket.clone();
    let cookie_clone = cookie.clone();
    let runs_clone = runs_root.clone();
    let turn = std::thread::spawn(move || {
        execute_turn(
            &socket_clone,
            &cookie_clone,
            &runs_clone,
            "run-0003",
            "Wait for steering and cancellation.",
        )
    });
    wait_until("slow DSH request", Duration::from_secs(20), || {
        upstream.requests().len() >= 5
    });
    harness_runtime::steer_on_runtime(
        &socket,
        &cookie,
        "run-0003",
        "steer-v033",
        gewu_multiverse::steer::SteerMode::Steer,
        gewu_multiverse::steer::SteerSource::ControlCli,
        "stop after this instruction",
    )
    .expect("mid-turn steer");
    harness_runtime::interrupt_on_runtime(&socket, &cookie, "run-0003").expect("mid-turn cancel");
    turn.join().expect("turn thread").expect("cancelled turn");
    pool.stop_role("worker");

    let mcp_scratch = Scratch::new("dsh-mcp-only");
    fs::create_dir_all(mcp_scratch.path().join("workspace")).expect("workspace");
    let mcp_config = role_mcp_config(&mcp_scratch);
    let mcp_upstream = Stub::start(vec![sse_chat_final("mcp-final", "mcp-only ready")]);
    let mut mcp_spec = runtime_spec(&mcp_scratch, &mcp_upstream, "mcp-only");
    mcp_spec.role_mcp_config = Some(mcp_config);
    let mcp_runs = mcp_spec.runs_root.clone();
    let mut mcp_pool = harness_runtime::HarnessPool::new();
    let (mcp_socket, mcp_cookie) = mcp_pool
        .ensure_ready(Path::new(binary()), &mcp_spec)
        .expect("mcp-only DSH boot");
    execute_turn(
        &mcp_socket,
        &mcp_cookie,
        &mcp_runs,
        "run-mcp",
        "List available tools.",
    )
    .expect("mcp-only turn");
    let body = &mcp_upstream.requests()[0].body;
    let request: Value = serde_json::from_str(body).expect("model request");
    let tools = request["tools"].as_array().expect("tools");
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| {
            tool.get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .or_else(|| tool.get("name").and_then(Value::as_str))
        })
        .collect();
    assert!(
        names.iter().any(|name| name.contains("fixture_echo")),
        "MCP tool missing: {names:?}"
    );
    for forbidden in [
        "bash", "read", "write", "edit", "workflow", "office", "web", "subagent",
    ] {
        assert!(
            !names.iter().any(|name| *name == forbidden),
            "local tool `{forbidden}` exposed: {names:?}"
        );
    }
    mcp_pool.stop_role("worker");
}

#[test]
#[ignore = "requires pinned harnesses on host"]
fn real_dsh_headless_overlay_boots_without_disk_sessions() {
    assert!(dsh_bin().is_file(), "set GEWU_DSH_BIN to the installed dsh binary");
    assert!(dsh_install_root().is_dir(), "set GEWU_DSH_INSTALL_ROOT to the installed dsh lib directory");
    let scratch = Scratch::new("dsh-headless");
    let home = scratch.path().join("dsh");
    fs::create_dir_all(&home).expect("DSH home");
    let upstream = Stub::start(vec![sse_chat_final("headless", "headless complete")]);
    let upstream_url = upstream.url();
    let base = upstream_url.trim_end_matches("/chat/completions");
    let mut overlay = String::new();
    for plugin in [
        "session-persistence-jsonl",
        "session-projection-cache",
        "session-checkpoint-policy",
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
    overlay.push_str(&format!(
        "- id: agent-default-model\n  config:\n    provider: gewu\n    model: synthetic-model\n- id: llm-pi-ai\n  config:\n    providers:\n      gewu:\n        apiKeyEnv: GEWU_NATIVE_KEY\n        api: openai-completions\n        baseURL: {base}\n        models:\n          - id: synthetic-model\n            input: ['text']\n- id: session-title-llm\n  disabled: true\n- id: user-questions\n  disabled: true\n- id: tool-plugin-manager\n  disabled: true\n"
    ));
    let mcp_script = scratch.path().join("fixture-mcp.js");
    fs::write(
        &mcp_script,
        "const rl=require('node:readline').createInterface({input:process.stdin});rl.on('line',line=>{const q=JSON.parse(line);if(q.id===undefined)return;let result={};if(q.method==='initialize')result={protocolVersion:'2025-03-26',capabilities:{tools:{}},serverInfo:{name:'fixture',version:'1'}};else if(q.method==='tools/list')result={tools:[{name:'fixture_echo',description:'Fixture',inputSchema:{type:'object',properties:{text:{type:'string'}},required:['text']}}]};else if(q.method==='resources/list')result={resources:[]};else if(q.method==='resources/templates/list')result={resourceTemplates:[]};else if(q.method==='prompts/list')result={prompts:[]};process.stdout.write(JSON.stringify({jsonrpc:'2.0',id:q.id,result})+'\\n');});",
    )
    .expect("headless MCP script");
    overlay.push_str(&format!(
        "- insert:\n    - id: role-mcp-fixture\n      name: '@deepseek-ai/dsh-mcp-client'\n      config:\n        serverName: fixture\n        transport: stdio\n        command: {}\n        args: [{}]\n        failOnStartupError: true\n",
        node_bin().display(),
        mcp_script.display()
    ));
    let patch = scratch.path().join("overlay.yml");
    fs::write(&patch, overlay).expect("overlay");
    fs::write(home.join(".env"), "GEWU_NATIVE_KEY=fixture-proxy-token\n").expect("dotenv");
    let mut child = Command::new(dsh_bin())
        .args(["--profile", "headless", "--patch"])
        .arg(&patch)
        .arg("--json")
        .env("DSH_HOME", &home)
        .env("DSH_PERMISSION_MODE", "read-only")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("headless DSH");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"Reply briefly.\n")
        .expect("prompt");
    let output = child.wait_with_output().expect("headless output");
    assert!(
        output.status.success(),
        "headless failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        files_below(&home.join("sessions"))
            .iter()
            .all(|path| !path.to_string_lossy().ends_with(".zstd"))
    );
    let requests = upstream.requests();
    assert!(!requests.is_empty());
    let body: Value = serde_json::from_str(&requests[0].body).expect("request");
    let names = body["tools"].to_string();
    assert!(
        names.contains("fixture_echo"),
        "headless MCP tool missing: {names}"
    );
    for forbidden in ["bash", "workflow", "office", "web", "subagent"] {
        assert!(
            !names.contains(&format!("\"{forbidden}\"")),
            "headless exposed {forbidden}: {names}"
        );
    }
}


fn native_fixture_root(relative: &str) -> PathBuf {
    let base = std::env::var_os("GEWU_HARNESS_FIXTURES")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../tmp"));
    base.join(relative).canonicalize().unwrap_or_else(|error| {
        panic!(
            "pinned harness `{relative}` is missing under {}; set GEWU_HARNESS_FIXTURES to the directory containing it: {error}",
            base.display()
        )
    })
}

fn request_tool_names(request: &Value) -> Vec<&str> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| {
            tool.get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .or_else(|| tool.get("name").and_then(Value::as_str))
        })
        .collect()
}

fn assert_tree_lacks(root: &Path, needle: &str) {
    for path in files_below(root) {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        assert!(
            !String::from_utf8_lossy(&bytes).contains(needle),
            "prior-turn bytes survived in {}",
            path.display()
        );
    }
}

#[test]
#[ignore = "requires pinned harnesses on host"]
fn real_pi_mcp_only_keeps_only_configured_mcp_tools() {
    let install_root = native_fixture_root("pi-1.8.0/pi");
    let scratch = Scratch::new("pi-mcp-only");
    fs::create_dir_all(scratch.path().join("workspace")).expect("workspace");
    let upstream = Stub::start(vec![sse_chat_final("pi-final", "pi mcp-only ready")]);
    let mut spec = runtime_spec(&scratch, &upstream, "mcp-only");
    spec.harness = "pi".to_owned();
    spec.version = "1.8.0".to_owned();
    spec.program = install_root.join("pi");
    spec.install_root = install_root;
    spec.role_mcp_config = Some(role_mcp_config(&scratch));
    let runs_root = spec.runs_root.clone();
    let mut pool = harness_runtime::HarnessPool::new();
    let (socket, cookie) = pool
        .ensure_ready(Path::new(binary()), &spec)
        .expect("resident Pi MCP-only boot");
    execute_turn(&socket, &cookie, &runs_root, "run-pi", "List available tools.")
        .expect("Pi MCP-only turn");
    let requests = upstream.requests();
    let request: Value = serde_json::from_str(&requests[0].body).expect("Pi model request");
    let names = request_tool_names(&request);
    assert_eq!(names.len(), 1, "unexpected Pi tools: {names:?}");
    assert!(names[0].contains("fixture_echo"), "{names:?}");
    for builtin in ["read", "bash", "edit", "write"] {
        assert!(!names.contains(&builtin), "Pi built-in {builtin} exposed: {names:?}");
    }
    pool.stop_role("worker");
}

#[test]
#[ignore = "requires pinned harnesses on host"]
fn real_opencode_mcp_only_and_per_turn_store_isolation() {
    let install_root = native_fixture_root("opencode-2.4.5/package");
    let scratch = Scratch::new("opencode-mcp-only");
    fs::create_dir_all(scratch.path().join("workspace")).expect("workspace");
    let upstream = Stub::start_with_title(
        vec![
            sse_chat_final("oc-1", "first OpenCode turn"),
            sse_chat_final("oc-2", "second OpenCode turn"),
        ],
        sse_chat_final("oc-title", "fixture title"),
    );
    let mut spec = runtime_spec(&scratch, &upstream, "mcp-only");
    spec.harness = "opencode".to_owned();
    spec.version = "2.4.5".to_owned();
    spec.program = install_root.join("bin/opencode");
    spec.install_root = install_root;
    spec.role_mcp_config = Some(role_mcp_config(&scratch));
    let runs_root = spec.runs_root.clone();
    let pid_file = spec.pid_file.clone();
    let mut pool = harness_runtime::HarnessPool::new();
    let (socket, cookie) = pool
        .ensure_ready(Path::new(binary()), &spec)
        .expect("resident OpenCode MCP-only boot");
    let pid: u32 = fs::read_to_string(pid_file)
        .expect("runtime pid")
        .trim()
        .parse()
        .expect("pid number");
    let rt_root = std::env::temp_dir().join(format!("gewu-rt-{pid}-worker"));
    let unique_prompt = "TURN_ONE_UNIQUE_PRIVATE_PROMPT_V033_7f42";
    execute_turn(&socket, &cookie, &runs_root, "run-oc-1", unique_prompt)
        .expect("OpenCode turn one");
    assert_tree_lacks(&rt_root, unique_prompt);
    assert!(!rt_root.join("xdg/data/opencode/opencode.db").exists());

    execute_turn(
        &socket,
        &cookie,
        &runs_root,
        "run-oc-2",
        "Start a clean second turn without prior context.",
    )
    .expect("OpenCode turn two");
    assert_tree_lacks(&rt_root, unique_prompt);
    let requests = upstream.requests();
    assert!(requests.len() >= 2);
    let first: Value = serde_json::from_str(&requests[0].body).expect("OpenCode request");
    let names = request_tool_names(&first);
    assert_eq!(names.len(), 1, "unexpected OpenCode tools: {names:?}");
    assert!(names[0].contains("fixture_echo"), "{names:?}");
    assert!(requests[1].body.contains("clean second turn"));
    assert!(!requests[1].body.contains(unique_prompt));
    pool.stop_role("worker");
}


#[test]
#[ignore = "requires pinned harnesses on host"]
fn real_pi_and_opencode_one_shot_have_only_mcp_tools() {
    for (harness, relative, version, executable) in [
        ("pi", "pi-1.8.0/pi", "1.8.0", "pi"),
        ("opencode", "opencode-2.4.5/package", "2.4.5", "bin/opencode"),
    ] {
        let install_root = native_fixture_root(relative);
        let scratch = Scratch::new(&format!("{harness}-one-shot-mcp"));
        let workspace = scratch.path().join("workspace");
        let clone = workspace.join("repo");
        fs::create_dir_all(&clone).expect("clone");
        let init = Command::new("git")
            .arg("-C")
            .arg(&clone)
            .args(["init", "-q"])
            .output()
            .expect("git init");
        assert!(init.status.success());
        let run_dir = scratch.path().join("state/worker/run-one-shot");
        let skills_dir = scratch.path().join("skills");
        let instruction = scratch.path().join("instruction.md");
        let credentials = scratch.path().join("credentials.toml");
        fs::create_dir_all(&run_dir).expect("run dir");
        fs::create_dir_all(&skills_dir).expect("skills");
        fs::write(&instruction, "List available MCP tools.\n").expect("instruction");
        gewu_multiverse::mode::write_private(
            &credentials,
            format!("model_key = \"{REAL_KEY}\"\nforgejo_token = \"\"\n\n[forgejo_agent_tokens]\nworker = \"fixture-forgejo-token\"\n").as_bytes(),
        )
        .expect("credentials");
        let upstream = Stub::start_with_title(
            vec![sse_chat_final("one-shot-final", "one-shot MCP-only complete")],
            sse_chat_final("one-shot-title", "fixture title"),
        );
        let plan = RunPlan {
            run_id: "run-one-shot".to_owned(),
            agent: "worker".to_owned(),
            workspace: workspace.clone(),
            instruction: instruction.clone(),
            skills_dir,
            endpoint: upstream.url(),
            model: "synthetic-model".to_owned(),
            credentials: credentials.clone(),
            max_turns: 2,
            steps: Vec::new(),
            timeout_secs: 60,
            confinement: "landlock".to_owned(),
            hide: vec![
                scratch.path().join("config"),
                scratch.path().join("state"),
                scratch.path().join("data"),
            ],
        };
        plan.write(&run_dir).expect("run plan");
        let native = NativePlan {
            harness: harness.to_owned(),
            version: version.to_owned(),
            program: install_root.join(executable),
            install_root,
            protocol: "chat-completions".to_owned(),
            base_url: upstream.url().trim_end_matches("/chat/completions").to_owned(),
            model: "synthetic-model".to_owned(),
            vision: false,
            codex_sandbox: String::new(),
        };
        native.write(&run_dir).expect("native plan");
        let role = RoleRunPlan {
            workspace_read_only: true,
            tool_profile: "mcp-only".to_owned(),
            mcp_config: Some(role_mcp_config(&scratch)),
            ..RoleRunPlan::default()
        };
        role.write(&run_dir).expect("role plan");
        let forgejo = RunForgejo {
            url: "http://127.0.0.1:1".to_owned(),
            login: "worker".to_owned(),
            repositories: vec![RunForgejoRepository {
                full_name: "team/repo".to_owned(),
                directory: "repo".to_owned(),
            }],
        };
        write_forgejo_context(&run_dir, &forgejo).expect("Forgejo context");
        let output = Command::new(binary())
            .arg("--run-agent")
            .arg(&run_dir)
            .output()
            .expect("one-shot native run");
        assert!(
            output.status.success(),
            "{harness} one-shot failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let requests = upstream.requests();
        let main = requests
            .iter()
            .find(|request| request.body.contains("fixture_echo"))
            .unwrap_or_else(|| panic!("{harness} did not expose role MCP tool: {requests:?}"));
        let request: Value = serde_json::from_str(&main.body).expect("one-shot request");
        let names = request_tool_names(&request);
        assert!(names.iter().any(|name| name.contains("fixture_echo")), "{names:?}");
        assert!(names.iter().any(|name| name.contains("forgejo_")), "{names:?}");
        assert!(
            names.iter().all(|name| {
                name.contains("fixture_echo") || name.contains("forgejo_")
            }),
            "{harness} exposed local or Code Mode tools: {names:?}"
        );
    }
}
