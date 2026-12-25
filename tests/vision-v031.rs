//! Comprehensive verification for `gewu-multiverse` `v0.3.1` opt-in multimodal image input,
//! live `32×32` PNG vision probe, TUI/CLI controls, neutral prompt hygiene, and lossless
//! `native-events.jsonl` persistence.
//!
//! Offline / CI tests (run by default under `cargo test --locked --test vision-v031`):
//! 1. CLI `--configure --vision` / `--no-vision`, `[endpoint].vision` inheritance for new native
//!    roles, `built-in` refusal (including refusing `--add-role ... --program built-in --vision`
//!    without creating a partial role), mutual exclusion, `multiverse.toml` omission when false,
//!    and `--status --json` exposure.
//! 2. Live loopback HTTP `32×32` PNG vision probe across all 3 protocols (`chat-completions`,
//!    `responses`, `anthropic-messages`), verifying valid PNG dimensions, explicit `"vision
//!    verified"` in CLI `--configure --vision --test-model` on HTTP 200, and actionable `"disable
//!    image input if this model is text-only"` on HTTP 400 and HTTP 422.
//! 3. Multi-viewport TUI `Screen::Model` (`72×18`, `80×24`, `100×30`, `120×40`, `200×60`)
//!    `image input: off / on ←→ toggle`, real `Engine` `Screen::Agent` `· vision`, `Screen::Program`
//!    `vision` (including `72×18`), `built-in` shared-connection explanation, stale agent-test
//!    invalidation on `SetEndpointVision`, border integrity, and plain user vocabulary.
//! 4. Product-level `execute_on_runtime` lossless transit of a >2.5 MiB base64 JSON event frame
//!    (Option A: zero stripping, zero truncation) plus neutral prompt verification (zero
//!    `untrusted` or `"image is untrusted"` framing while retaining XML tag escaping).
//! 5. Node-executed test of `render_dsh_confined_attachment_plugin` proving bounded `DSH_HOME`
//!    directory `fsync` (with `chmod 0o111` traverse-only parent), UTF-8 byte-capped `safeLeaf`
//!    (no `ENAMETOOLONG` on 200-`é` names), Windows device/lone-surrogate normalization,
//!    `this.compression.run` concurrency enforcement (`<= 2`), `saveFileStream`, and `EEXIST`
//!    corruption detection.
//!
//! Live 4-harness + Forgejo 17.0.0 + Landlock E2E test (`#[ignore]`):
//! 6. End-to-end `--headless` against all 4 real pinned harnesses (`dsh 0.2.2-rc.5`, `pi 1.8.0`,
//!    `codex 0.174.0`, `opencode 2.4.5`) under real Landlock confinement with both an external
//!    stdio MCP image server (`mcp.json`) and a local workspace PNG (`fixture.png`):
//!    - Phase A (`vision = false`): explicit text-only lock -> zero image payloads sent to LLM.
//!    - Phase B (`vision = true`): opt-in enabled (recycles warm runtime) -> BOTH MCP `image`
//!      content block AND local workspace PNG reach the LLM; `native-events.jsonl` stays lossless
//!      valid JSONL; `transcript.jsonl` stays text-only (zero base64 blobs).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gewu_multiverse::board::{Board, FakeEngine, Screen};
use gewu_multiverse::bundled_forgejo;
use gewu_multiverse::context_hydrate::{self, HydrateInput, HydrateSandbox};
use gewu_multiverse::credentials::Secret;
use gewu_multiverse::engine::{self, EngineOptions};
use gewu_multiverse::engine::settings::{ContextMode, RoleContextConfig};
use gewu_multiverse::engine_api::{Command as EngineCommand, EndpointTest, EngineApi};
use gewu_multiverse::harness::{InstallRecord, Program, Protocol};
use gewu_multiverse::harness_runtime::{
    RuntimeFrame, RuntimeOutput, execute_on_runtime, render_dsh_confined_attachment_plugin,
};
use gewu_multiverse::model::{
    self, ModelConfig, VISION_PROBE_PNG_BASE64, probe_agent_with_vision, probe_with_vision,
};
use gewu_multiverse::paths::Layout;
use gewu_multiverse::run::RunPlan;
use gewu_multiverse::steer::{self, SteerMode, SteerSource};
use gewu_multiverse::test_stub::{Stub, StubReply};
use gewu_multiverse::transcript;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use serde_json::{Value, json};

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_gewu-multiverse")
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root =
            std::env::temp_dir().join(format!("gewu-v031-{tag}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("scratch dir");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("0700");
        Self(root)
    }

    fn short(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let short_dir = Path::new("/tmp").join(format!("gv-{tag}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&short_dir);
        if fs::create_dir_all(&short_dir).is_ok() {
            let _ = fs::set_permissions(&short_dir, fs::Permissions::from_mode(0o700));
            return Self(short_dir);
        }
        Self::new(tag)
    }

    fn config(&self) -> PathBuf {
        self.0.join("config")
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    fn data(&self) -> PathBuf {
        self.0.join("data")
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

fn base_cmd(scratch: &Scratch) -> Command {
    let mut cmd = Command::new(binary());
    cmd.arg("--config-dir")
        .arg(scratch.config())
        .arg("--state-dir")
        .arg(scratch.state())
        .arg("--data-dir")
        .arg(scratch.data())
        .stdin(Stdio::null());
    cmd
}

fn press(board: &mut Board, code: KeyCode) {
    board.on_key(KeyEvent::from(code));
}

fn render_text(board: &mut Board, width: u16, height: u16) -> Vec<String> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal.draw(|frame| board.draw(frame)).expect("draw");
    let buf = terminal.backend().buffer();
    let mut rows = Vec::with_capacity(height as usize);
    for y in 0..height {
        let mut line = String::new();
        let mut x = 0;
        while x < width {
            let sym = buf[(x, y)].symbol();
            line.push_str(sym);
            if sym.chars().next().is_some_and(|c| c >= '\u{2e80}') {
                x += 2;
            } else {
                x += 1;
            }
        }
        rows.push(line);
    }
    rows
}

fn assert_frame_and_vocabulary(rows: &[String], label: &str) {
    let first = rows.first().expect("first row");
    let last = rows.last().expect("last row");
    assert!(
        first.contains('╭') && first.contains('╮'),
        "{label}: broken top border: {first}"
    );
    assert!(
        last.contains('╰') && last.contains('╯'),
        "{label}: broken bottom border: {last}"
    );
    for (idx, row) in rows[1..rows.len().saturating_sub(1)].iter().enumerate() {
        assert!(
            row.trim().starts_with('│') && row.trim().ends_with('│'),
            "{label}: broken interior frame border on row {}: {row}",
            idx + 1
        );
    }
    let full = rows.join("\n").to_ascii_lowercase();
    for forbidden in [
        "provisioning",
        "endpoint",
        "process group",
        "loopback",
        "token",
    ] {
        assert!(
            !full.contains(forbidden),
            "{label}: forbidden engine word `{forbidden}` leaked onto screen:\n{full}"
        );
    }
}

fn decode_base64_standard(input: &str) -> Vec<u8> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    assert_eq!(bytes.len() % 4, 0, "base64 length must be multiple of 4");
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks_exact(4) {
        let a = val(chunk[0]).expect("b64[0]");
        let b = val(chunk[1]).expect("b64[1]");
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2]).expect("b64[2]");
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3]).expect("b64[3]");
                out.push((c << 6) | d);
            }
        }
    }
    out
}

// ============================================================================
// 1. CLI --configure --vision / --no-vision, inheritance, built-in refusal & JSON status
// ============================================================================

#[test]
fn cli_configure_vision_flags_inheritance_builtin_refusal_and_status_json() {
    let scratch = Scratch::new("cli-vision");
    let key_file = scratch.path().join("api.key");
    fs::write(&key_file, "sk-v031-cli-test-key\n").expect("write key");

    // 1. Mutual exclusion between --vision and --no-vision.
    let bad = base_cmd(&scratch)
        .args(["--configure", "--vision", "--no-vision"])
        .output()
        .expect("mutually exclusive");
    assert!(
        !bad.status.success(),
        "--vision + --no-vision must fail: {}",
        String::from_utf8_lossy(&bad.stdout)
    );

    // 2a. Enable global [endpoint].vision = true, then add a native role `coder` and verify inheritance.
    let ok = base_cmd(&scratch)
        .args([
            "--configure",
            "--accept-terms",
            "--base-url",
            "http://127.0.0.1:9/v1",
            "--model",
            "vision-model-v1",
            "--api-key-file",
        ])
        .arg(&key_file)
        .args(["--vision"])
        .output()
        .expect("configure global vision");
    assert!(
        ok.status.success(),
        "configure global vision failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );

    let add_coder = base_cmd(&scratch)
        .args([
            "--configure",
            "--add-role",
            "coder",
            "--agent",
            "coder",
            "--program",
            "dsh",
        ])
        .output()
        .expect("add native role coder");
    assert!(
        add_coder.status.success(),
        "add native role failed: stdout={} stderr={}",
        String::from_utf8_lossy(&add_coder.stdout),
        String::from_utf8_lossy(&add_coder.stderr)
    );

    let status_out = base_cmd(&scratch)
        .args(["--status", "--json"])
        .output()
        .expect("status json");
    assert!(
        status_out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status: Value = serde_json::from_slice(&status_out.stdout).expect("status json parse");
    assert_eq!(status["default_endpoint"]["vision"], json!(true));
    let agents = status["agents"].as_array().expect("agents array");
    let coder = agents
        .iter()
        .find(|a| a["name"] == "coder")
        .expect("coder agent");
    assert_eq!(
        coder["vision"],
        json!(true),
        "new native role should inherit [endpoint].vision = true"
    );

    // 3. Toggle `coder` off individually; [endpoint].vision stays true and coder's TOML omits `vision`.
    let off = base_cmd(&scratch)
        .args(["--configure", "--agent", "coder", "--no-vision"])
        .output()
        .expect("coder no-vision");
    assert!(
        off.status.success(),
        "coder --no-vision failed: {}",
        String::from_utf8_lossy(&off.stderr)
    );
    let status2: Value = serde_json::from_slice(
        &base_cmd(&scratch)
            .args(["--status", "--json"])
            .output()
            .expect("status2")
            .stdout,
    )
    .expect("status2 json");
    assert_eq!(status2["default_endpoint"]["vision"], json!(true));
    let coder2 = status2["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "coder")
        .unwrap();
    assert_eq!(coder2["vision"], json!(false));

    // 4. Add a `built-in` role; it must stay vision=false and refuse `--vision`.
    let add_builtin = base_cmd(&scratch)
        .args([
            "--configure",
            "--add-role",
            "legacy",
            "--agent",
            "legacy",
            "--program",
            "built-in",
        ])
        .output()
        .expect("add built-in");
    assert!(
        add_builtin.status.success(),
        "add built-in failed: {}",
        String::from_utf8_lossy(&add_builtin.stderr)
    );
    let status3: Value = serde_json::from_slice(
        &base_cmd(&scratch)
            .args(["--status", "--json"])
            .output()
            .expect("status3")
            .stdout,
    )
    .expect("status3 json");
    let legacy = status3["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "legacy")
        .unwrap();
    assert_eq!(
        legacy["vision"],
        json!(false),
        "built-in role must never inherit vision = true"
    );

    let refuse = base_cmd(&scratch)
        .args(["--configure", "--agent", "legacy", "--vision"])
        .output()
        .expect("refuse built-in vision");
    assert!(
        !refuse.status.success(),
        "built-in --vision must be refused"
    );
    let err_msg = String::from_utf8_lossy(&refuse.stderr).to_ascii_lowercase();
    assert!(
        err_msg.contains("built-in") || err_msg.contains("native"),
        "expected clear built-in refusal, got: {err_msg}"
    );

    // 4b. Refusing `--add-role <name> --program built-in --vision` must NOT leave a partial role.
    let refuse_new = base_cmd(&scratch)
        .args([
            "--configure",
            "--add-role",
            "ghost-builtin",
            "--agent",
            "ghost-builtin",
            "--program",
            "built-in",
            "--vision",
        ])
        .output()
        .expect("refuse new built-in vision");
    assert!(!refuse_new.status.success());
    let status3b: Value = serde_json::from_slice(
        &base_cmd(&scratch)
            .args(["--status", "--json"])
            .output()
            .expect("status3b")
            .stdout,
    )
    .expect("status3b json");
    assert!(
        !status3b["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["name"] == "ghost-builtin"),
        "failed --add-role --program built-in --vision must not leave a partial role"
    );

    // 5. Disable global [endpoint].vision and verify `vision` is omitted from multiverse.toml.
    let global_off = base_cmd(&scratch)
        .args(["--configure", "--no-vision"])
        .output()
        .expect("global no-vision");
    assert!(global_off.status.success());
    let toml_text =
        fs::read_to_string(scratch.config().join("multiverse.toml")).expect("multiverse.toml");
    assert!(
        !toml_text.contains("vision ="),
        "vision = false must be omitted for v0.1.x–v0.3.0 compatibility:\n{toml_text}"
    );
}

// ============================================================================
// 2. Live loopback 32×32 PNG vision probe across all 3 protocols & HTTP 400 hint
// ============================================================================

#[test]
fn vision_probe_32x32_png_all_three_protocols_and_text_only_400_hint() {
    // 1. Validate the embedded probe PNG bytes: exact PNG signature + 32×32 IHDR.
    let png = decode_base64_standard(VISION_PROBE_PNG_BASE64);
    assert!(png.len() >= 33, "PNG too short: {}", png.len());
    assert_eq!(
        &png[0..8],
        b"\x89PNG\r\n\x1a\n",
        "invalid PNG magic header"
    );
    assert_eq!(&png[12..16], b"IHDR", "missing IHDR chunk");
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    assert_eq!((width, height), (32, 32), "probe PNG must be 32x32");

    let expected_data_url = format!("data:image/png;base64,{VISION_PROBE_PNG_BASE64}");

    // 2. Chat Completions (`probe_with_vision` + `probe_agent_with_vision`).
    let chat_stub = Stub::start(vec![
        StubReply::json(
            json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "ok"}
                }]
            })
            .to_string(),
        ),
        StubReply::json(
            json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "ok"}
                }]
            })
            .to_string(),
        ),
        StubReply::json(
            json!({
                "choices": [{
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_probe_1",
                            "type": "function",
                            "function": {
                                "name": "mcp__gewu_forgejo__forgejo_list_assigned_issues",
                                "arguments": "{}"
                            }
                        }]
                    }
                }]
            })
            .to_string(),
        ),
    ]);
    let cfg = ModelConfig {
        endpoint: chat_stub.url(),
        model: "demo-vlm".to_owned(),
        api_key: Secret::new("sk-probe-chat".to_owned()),
        timeout: Duration::from_secs(5),
    };
    probe_with_vision(&cfg, false).expect("chat text-only probe");
    probe_with_vision(&cfg, true).expect("chat vision probe");
    probe_agent_with_vision(
        Program::Dsh,
        Protocol::ChatCompletions,
        &chat_stub.url(),
        "demo-vlm",
        &Secret::new("sk-probe-chat".to_owned()),
        true,
        Duration::from_secs(5),
    )
    .expect("agent chat vision probe");

    let chat_reqs = chat_stub.requests();
    assert_eq!(chat_reqs.len(), 3);
    assert!(
        !chat_reqs[0].body.contains("image_url"),
        "vision=false probe must not send image_url: {}",
        chat_reqs[0].body
    );
    assert!(
        chat_reqs[1].body.contains(&expected_data_url),
        "vision=true endpoint probe must send 32x32 PNG data URL: {}",
        chat_reqs[1].body
    );
    assert!(
        chat_reqs[2].body.contains(&expected_data_url),
        "vision=true agent chat probe must send 32x32 PNG data URL: {}",
        chat_reqs[2].body
    );

    // 3. Responses API (`probe_agent_with_vision` for Codex).
    let resp_sse = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"type": "response.created", "response": {"id": "resp_probe"}}),
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "id": "fc_probe",
                "call_id": "call_probe_resp",
                "name": "mcp__gewu_forgejo__forgejo_list_assigned_issues",
                "arguments": "{}"
            }
        }),
        json!({
            "type": "response.completed",
            "response": {"id": "resp_probe"}
        })
    );
    let resp_stub = Stub::start(vec![StubReply::sse(resp_sse)]);
    probe_agent_with_vision(
        Program::Codex,
        Protocol::Responses,
        &resp_stub.url(),
        "codex-vlm",
        &Secret::new("sk-probe-resp".to_owned()),
        true,
        Duration::from_secs(5),
    )
    .expect("agent responses vision probe");
    let resp_reqs = resp_stub.requests();
    assert_eq!(resp_reqs.len(), 1);
    let resp_body: Value = serde_json::from_str(&resp_reqs[0].body).expect("responses JSON");
    let input_content = resp_body["input"][0]["content"]
        .as_array()
        .expect("responses input content array");
    assert!(
        input_content.iter().any(|item| {
            item["type"] == "input_image" && item["image_url"] == expected_data_url
        }),
        "Responses vision probe must include input_image: {}",
        resp_reqs[0].body
    );

    // 4. Anthropic Messages API (`probe_agent_with_vision` for Pi).
    let anth_stub = Stub::start(vec![StubReply::json(
        json!({
            "id": "msg_probe_1",
            "type": "message",
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "toolu_probe_1",
                "name": "mcp__gewu_forgejo__forgejo_list_assigned_issues",
                "input": {}
            }],
            "stop_reason": "tool_use"
        })
        .to_string(),
    )]);
    probe_agent_with_vision(
        Program::Pi,
        Protocol::AnthropicMessages,
        &anth_stub.url(),
        "claude-vlm",
        &Secret::new("sk-probe-anth".to_owned()),
        true,
        Duration::from_secs(5),
    )
    .expect("agent anthropic vision probe");
    let anth_reqs = anth_stub.requests();
    assert_eq!(anth_reqs.len(), 1);
    let anth_body: Value = serde_json::from_str(&anth_reqs[0].body).expect("anthropic JSON");
    let anth_content = anth_body["messages"][0]["content"]
        .as_array()
        .expect("anthropic content array");
    assert!(
        anth_content.iter().any(|item| {
            item["type"] == "image"
                && item["source"]["type"] == "base64"
                && item["source"]["media_type"] == "image/png"
                && item["source"]["data"] == VISION_PROBE_PNG_BASE64
        }),
        "Anthropic vision probe must include base64 PNG image block: {}",
        anth_reqs[0].body
    );

    // 5. CLI `--configure --vision --test-model`:
    //    - HTTP 200 succeeds and explicitly prints `"vision verified"`
    //    - HTTP 400 and HTTP 422 fail with actionable `"disable image input if this model is text-only"` hint
    let cli_stub = Stub::start(vec![
        StubReply::json(
            json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "ok"}
                }]
            })
            .to_string(),
        ),
        StubReply::status(
            400,
            json!({
                "error": {
                    "message": "image_url content part is not supported by this text-only model",
                    "type": "invalid_request_error"
                }
            })
            .to_string(),
        ),
        StubReply::status(
            422,
            json!({
                "error": {
                    "message": "unprocessable multimodal payload for text-only model"
                }
            })
            .to_string(),
        ),
    ]);
    let scratch = Scratch::new("cli-probe");
    let key_file = scratch.path().join("k.txt");
    fs::write(&key_file, "sk-cli-probe\n").expect("key");

    let ok_out = base_cmd(&scratch)
        .args([
            "--configure",
            "--accept-terms",
            "--base-url",
            &cli_stub.url(),
            "--model",
            "demo-vlm",
            "--api-key-file",
        ])
        .arg(&key_file)
        .args(["--vision", "--test-model"])
        .output()
        .expect("cli test-model ok");
    let ok_stdout = String::from_utf8_lossy(&ok_out.stdout);
    assert!(
        ok_out.status.success(),
        "cli --vision --test-model 200 should succeed: stdout={ok_stdout} stderr={}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert!(
        ok_stdout.contains("vision verified"),
        "cli --vision --test-model 200 must print `vision verified`, got:\n{ok_stdout}"
    );

    for status_label in ["HTTP 400", "HTTP 422"] {
        let fail_out = base_cmd(&scratch)
            .args(["--configure", "--test-model"])
            .output()
            .expect("cli test-model fail");
        assert!(
            !fail_out.status.success(),
            "cli --vision --test-model {status_label} must fail"
        );
        let fail_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&fail_out.stdout),
            String::from_utf8_lossy(&fail_out.stderr)
        );
        assert!(
            fail_text.contains("disable image input if this model is text-only"),
            "expected actionable text-only guidance on {status_label} vision probe, got:\n{fail_text}"
        );
    }
}

// ============================================================================
// 3. Multi-viewport TUI Screen::Model vision toggle, Agent & Program displays
// ============================================================================

#[test]
fn tui_model_screen_vision_toggle_multiviewport_and_agent_program_views() {
    // Part A: Shared first-run Model screen toggle & multi-viewport rendering.
    let mut board = Board::new(FakeEngine::new());
    let _ = render_text(&mut board, 100, 30);
    press(&mut board, KeyCode::Char('y'));
    assert_eq!(board.screen(), Screen::Model);
    board.take_sent_commands();

    // Fill address, model, key and return focus to `model` (focus index 1).
    press(&mut board, KeyCode::Char('e'));
    for ch in "https://api.example.com/v1/chat/completions".chars() {
        press(&mut board, KeyCode::Char(ch));
    }
    press(&mut board, KeyCode::Enter); // moves to model (focus 1)
    press(&mut board, KeyCode::Char('e'));
    for ch in "demo-vlm".chars() {
        press(&mut board, KeyCode::Char(ch));
    }
    press(&mut board, KeyCode::Enter); // moves to key (focus 2)
    press(&mut board, KeyCode::Char('e'));
    for ch in "sk-demo-key".chars() {
        press(&mut board, KeyCode::Char(ch));
    }
    press(&mut board, KeyCode::Enter); // exits edit on key
    press(&mut board, KeyCode::Up); // focus back on model (focus 1)

    for &(w, h) in &[(72, 18), (80, 24), (100, 30), (120, 40), (200, 60)] {
        let rows = render_text(&mut board, w, h);
        let label = format!("Model(off) {w}x{h}");
        assert_frame_and_vocabulary(&rows, &label);
        let joined = rows.join("\n");
        assert!(
            joined.contains("image input:") && joined.contains("off"),
            "{label}: missing `image input: off`:\n{joined}"
        );
    }

    // Toggle on with Right arrow, verify across all viewports.
    press(&mut board, KeyCode::Right);
    for &(w, h) in &[(72, 18), (80, 24), (100, 30), (120, 40), (200, 60)] {
        let rows = render_text(&mut board, w, h);
        let label = format!("Model(on) {w}x{h}");
        assert_frame_and_vocabulary(&rows, &label);
        let joined = rows.join("\n");
        assert!(
            joined.contains("image input:") && joined.contains("on"),
            "{label}: missing `image input: on`:\n{joined}"
        );
    }

    // Toggle off and back on with Space.
    press(&mut board, KeyCode::Char(' '));
    let rows_off = render_text(&mut board, 100, 30).join("\n");
    assert!(rows_off.contains("image input: off"), "{rows_off}");
    press(&mut board, KeyCode::Char(' '));
    let rows_on = render_text(&mut board, 100, 30).join("\n");
    assert!(rows_on.contains("image input: on"), "{rows_on}");

    // Save with Enter -> sends SetEndpoint + SetEndpointVision { vision: true }.
    press(&mut board, KeyCode::Enter);
    let cmds = board.take_sent_commands();
    assert!(
        cmds.contains(&EngineCommand::SetEndpointVision { vision: true }),
        "expected SetEndpointVision {{ vision: true }}, got: {cmds:?}"
    );

    // Part B: Real Engine + Board verification: native `dsh` agent shows `· vision` on Agent &
    // `vision` on Program, toggles off via per-agent Model screen (`SetAgentVision`), while
    // `built-in` stays text-only and explains shared default connection.
    let tui_scratch = Scratch::new("tui-real-engine");
    let layout = Layout::rooted_at(tui_scratch.config())
        .expect("layout")
        .with_state_root(tui_scratch.state())
        .expect("state layout");
    let mut opts = EngineOptions::new(layout, tui_scratch.data()).expect("engine opts");
    opts.auto_start_forgejo = false;
    let mut engine = engine::open_with(opts).expect("open real engine");
    engine.send(EngineCommand::AcknowledgeTerms).unwrap();
    engine
        .send(EngineCommand::SetEndpoint {
            url: "https://api.example.com/v1/chat/completions".to_owned(),
            model: "demo-vlm".to_owned(),
            key: Some("sk-demo-key".to_owned()),
        })
        .unwrap();
    engine
        .send(EngineCommand::SetEndpointVision { vision: true })
        .unwrap();
    engine.send(EngineCommand::CreateAgents { count: 2 }).unwrap();
    engine
        .send(EngineCommand::SetAgentProgram {
            name: "agent-1".to_owned(),
            program: "dsh".to_owned(),
            protocol: Some("chat-completions".to_owned()),
        })
        .unwrap();
    engine
        .send(EngineCommand::SetAgentProgram {
            name: "agent-2".to_owned(),
            program: "builtin".to_owned(),
            protocol: None,
        })
        .unwrap();
    let _ = engine.board();

    let mut board2 = Board::new(engine);
    let _ = render_text(&mut board2, 120, 40);
    // Open native agent-1 (`Enter` on Home).
    press(&mut board2, KeyCode::Enter);
    assert_eq!(board2.screen(), Screen::Agent);
    let agent_rows = render_text(&mut board2, 100, 30);
    assert_frame_and_vocabulary(&agent_rows, "Agent(dsh, vision=on) 100x30");
    let agent_text = agent_rows.join("\n");
    assert!(
        agent_text.contains("· vision"),
        "Screen::Agent header for native agent should show `· vision`:\n{agent_text}"
    );

    // Open Program screen (`p`), verify `vision` in next run line across both 72x18 and 100x30.
    press(&mut board2, KeyCode::Char('p'));
    assert_eq!(board2.screen(), Screen::Program);
    for &(w, h) in &[(72, 18), (100, 30)] {
        let prog_rows = render_text(&mut board2, w, h);
        assert_frame_and_vocabulary(&prog_rows, &format!("Program(dsh, vision=on) {w}x{h}"));
        let prog_text = prog_rows.join("\n");
        assert!(
            prog_text.contains("vision"),
            "Screen::Program at {w}x{h} should show `vision`:\n{prog_text}"
        );
    }

    // Open per-agent Model screen (`m` from Agent screen) on native `agent-1` and toggle vision off.
    press(&mut board2, KeyCode::Esc); // back to Agent
    press(&mut board2, KeyCode::Char('m'));
    assert_eq!(board2.screen(), Screen::Model);
    press(&mut board2, KeyCode::Down); // focus `model` (focus 1)
    let native_model_rows = render_text(&mut board2, 100, 30);
    assert_frame_and_vocabulary(&native_model_rows, "AgentModel(dsh, vision=on) 100x30");
    let native_model_text = native_model_rows.join("\n");
    assert!(
        native_model_text.contains("image input: on"),
        "native agent Model screen should show `image input: on`:\n{native_model_text}"
    );
    board2.take_sent_commands();
    press(&mut board2, KeyCode::Left); // toggle off
    press(&mut board2, KeyCode::Enter); // save
    let agent_cmds = board2.take_sent_commands();
    assert!(
        agent_cmds.contains(&EngineCommand::SetAgentVision {
            name: "agent-1".to_owned(),
            vision: false,
        }),
        "expected SetAgentVision {{ name: \"agent-1\", vision: false }}, got: {agent_cmds:?}"
    );

    // Return to Home, select `agent-2` (`built-in`), open Agent, verify no `· vision`,
    // and pressing `m` informs the user that built-in agents share the default connection.
    if board2.screen() != Screen::Home {
        press(&mut board2, KeyCode::Esc);
    }
    if board2.screen() != Screen::Home {
        press(&mut board2, KeyCode::Esc);
    }
    press(&mut board2, KeyCode::Right); // select agent-2 (built-in)
    press(&mut board2, KeyCode::Enter); // open agent-2
    assert_eq!(board2.screen(), Screen::Agent);
    let builtin_agent_text = render_text(&mut board2, 100, 30).join("\n");
    assert!(
        !builtin_agent_text.contains("· vision"),
        "built-in agent must NOT show `· vision`:\n{builtin_agent_text}"
    );
    press(&mut board2, KeyCode::Char('m'));
    assert_eq!(board2.screen(), Screen::Model);
    assert!(
        board2
            .notice()
            .is_some_and(|n| n.to_ascii_lowercase().contains("built-in")),
        "opening Model from built-in agent should explain shared connection, got: {:?}",
        board2.notice()
    );

    // Part C: Toggling shared [endpoint].vision invalidates stale per-agent test results
    // for inheriting native agents (agents without an explicit `[agents.provider]`).
    let inv_scratch = Scratch::new("endpoint-vision-invalidate");
    let inv_stub = Stub::start(vec![StubReply::json(
        json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_inv_1",
                        "type": "function",
                        "function": {
                            "name": "mcp__gewu_forgejo__forgejo_list_assigned_issues",
                            "arguments": "{}"
                        }
                    }]
                }
            }]
        })
        .to_string(),
    )]);
    let inv_layout = Layout::rooted_at(inv_scratch.config())
        .unwrap()
        .with_state_root(inv_scratch.state())
        .unwrap();
    let mut inv_opts = EngineOptions::new(inv_layout, inv_scratch.data()).unwrap();
    inv_opts.auto_start_forgejo = false;
    let mut inv_engine = engine::open_with(inv_opts).unwrap();
    inv_engine.send(EngineCommand::AcknowledgeTerms).unwrap();
    inv_engine
        .send(EngineCommand::SetEndpoint {
            url: inv_stub.url(),
            model: "demo-vlm".to_owned(),
            key: Some("sk-inv-key".to_owned()),
        })
        .unwrap();
    inv_engine
        .send(EngineCommand::CreateAgents { count: 1 })
        .unwrap();
    // Manually strip provider from multiverse.toml so agent-1 inherits [endpoint] cleanly,
    // then reopen and run TestAgentModel -> Passed, then toggle SetEndpointVision -> NotRun.
    drop(inv_engine);
    let toml_path = inv_scratch.config().join("multiverse.toml");
    let mut settings_text = fs::read_to_string(&toml_path).unwrap();
    if let Some(pos) = settings_text.find("[agents.provider]") {
        settings_text.truncate(pos);
    }
    fs::write(&toml_path, settings_text).unwrap();
    let inv_layout2 = Layout::rooted_at(inv_scratch.config())
        .unwrap()
        .with_state_root(inv_scratch.state())
        .unwrap();
    let mut inv_opts2 = EngineOptions::new(inv_layout2, inv_scratch.data()).unwrap();
    inv_opts2.auto_start_forgejo = false;
    let mut inv_engine2 = engine::open_with(inv_opts2).unwrap();
    inv_engine2
        .send(EngineCommand::TestAgentModel {
            name: "agent-1".to_owned(),
        })
        .unwrap();
    wait_until("inheriting agent test passes", Duration::from_secs(10), || {
        inv_engine2.tick();
        matches!(
            inv_engine2.board().agents[0].model_test,
            EndpointTest::Passed { .. }
        )
    });
    inv_engine2
        .send(EngineCommand::SetEndpointVision { vision: true })
        .unwrap();
    assert_eq!(
        inv_engine2.board().agents[0].model_test,
        EndpointTest::NotRun,
        "toggling [endpoint].vision must invalidate stale tests on inheriting native agents"
    );
}

// ============================================================================
// 4. Lossless >2.5 MiB execute_on_runtime event transit & neutral prompt framing
// ============================================================================

#[test]
fn lossless_multimegabyte_event_socket_transit_and_neutral_prompts() {
    // 1. Real product `execute_on_runtime` transit of a >2.5 MiB single-line JSON event
    //    (exact `RuntimeFrame::Event` wire framing over a real Unix socket).
    let sock_scratch = Scratch::short("rt-big");
    let sock_path = sock_scratch.path().join("runtime.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind runtime.sock");
    let cookie = "v031-big-frame-cookie-0123456789abcdef";

    let big_payload = "iVBORw0KGgo=".repeat(240_000); // ~2.88 MiB
    let sent_line = serde_json::to_string(&json!({
        "type": "tool_result",
        "tool": "imgmcp__get_diagram",
        "content": [
            {"type": "text", "text": "diagram"},
            {"type": "image", "mimeType": "image/png", "data": big_payload}
        ]
    }))
    .expect("serialize big event");
    let sent_len = sent_line.len();
    assert!(sent_len > 2_500_000, "payload should exceed 2.5 MiB");

    let server_line = sent_line.clone();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut req_line = String::new();
        BufReader::new(stream.try_clone().expect("clone"))
            .read_line(&mut req_line)
            .expect("read execute req");
        assert!(req_line.contains(cookie), "cookie missing from Execute request");
        let event_frame = serde_json::to_string(&RuntimeFrame::Event { line: server_line })
            .expect("serialize RuntimeFrame::Event");
        let done_frame = serde_json::to_string(&RuntimeFrame::Done {
            exit_code: 0,
            interrupted: false,
        })
        .expect("serialize RuntimeFrame::Done");
        writeln!(stream, "{event_frame}").expect("write event frame");
        writeln!(stream, "{done_frame}").expect("write done frame");
        stream.flush().expect("flush");
    });

    let mut received_events = Vec::new();
    let outcome = execute_on_runtime(
        &sock_path,
        cookie,
        "run-big-1",
        sock_scratch.path(),
        "prompt",
        30,
        &sock_scratch.path().join("calls.jsonl"),
        &sock_scratch.path().join("writes"),
        |out| {
            if let RuntimeOutput::Event(line) = out {
                received_events.push(line.to_owned());
            }
        },
    )
    .expect("execute_on_runtime");
    server.join().expect("server thread");
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(received_events.len(), 1);
    assert_eq!(
        received_events[0].len(),
        sent_len,
        "execute_on_runtime event line must arrive completely untruncated"
    );
    let parsed: Value =
        serde_json::from_str(&received_events[0]).expect("valid JSON after execute_on_runtime");
    assert_eq!(
        parsed["content"][1]["data"].as_str(),
        Some(big_payload.as_str()),
        "base64 image payload must survive execute_on_runtime byte-for-byte"
    );

    // 2. Neutral prompt framing: zero `untrusted` or `"image is untrusted"` strings,
    //    while XML boundary tag escaping stays intact.
    let scratch = Scratch::new("neutral-prompt");
    let ws = scratch.path().join("ws");
    let run_dir = scratch.path().join("run");
    fs::create_dir_all(&ws).expect("ws");
    fs::create_dir_all(&run_dir).expect("run_dir");
    let plan = RunPlan {
        run_id: "run-0001".to_owned(),
        agent: "coder".to_owned(),
        workspace: ws.clone(),
        instruction: scratch.path().join("instruction.md"),
        skills_dir: scratch.path().join("skills"),
        endpoint: "http://127.0.0.1:9/v1".to_owned(),
        model: "demo-vlm".to_owned(),
        credentials: scratch.path().join("credentials.toml"),
        max_turns: 4,
        steps: Vec::new(),
        timeout_secs: 30,
        confinement: "none".to_owned(),
        hide: Vec::new(),
    };
    let ctx_cfg = RoleContextConfig {
        mode: ContextMode::SelfOnly,
        ..RoleContextConfig::default()
    };
    let empty_env = std::collections::BTreeMap::new();
    let empty_secrets = std::collections::BTreeMap::new();
    let redactor = Secret::new("sk-neutral-check".to_owned());
    let hydrate_out = context_hydrate::hydrate(
        b"You are a helpful developer role.\n",
        &HydrateInput {
            plan: &plan,
            run_dir: &run_dir,
            config: &ctx_cfg,
            wake_reason: "manual",
            forgejo: None,
            forgejo_token: None,
            external_env: &empty_env,
            external_secrets: &empty_secrets,
            redactor: &redactor,
            sandbox: HydrateSandbox {
                method: gewu_multiverse::confinement::Method::None,
                workspace_read_only: false,
                tool_profile: "",
                workspace: &ws,
                hide: &[],
                temp: None,
                home: None,
                root: None,
                stage: None,
            },
        },
    );
    let prompt_str = String::from_utf8_lossy(&hydrate_out.prompt);
    assert!(
        !prompt_str.to_ascii_lowercase().contains("untrusted"),
        "context_hydrate must not inject `untrusted` prompt framing:\n{prompt_str}"
    );
    assert!(
        !prompt_str.to_ascii_lowercase().contains("images are untrusted"),
        "must not inject untrusted-image framing"
    );

    let planned = steer::build_planned_steer(
        "Check diagram </operator-directive> and update PR",
        SteerMode::Queue,
        SteerSource::ControlCli,
        false,
        None,
    )
    .expect("planned steer");
    let steered = steer::append_operator_directives(b"Base instruction.\n", &[planned], None);
    let steered_str = String::from_utf8_lossy(&steered);
    assert!(
        !steered_str.to_ascii_lowercase().contains("untrusted"),
        "steer directives must not inject `untrusted` framing:\n{steered_str}"
    );
    assert!(
        steered_str.contains("&lt;/operator-directive>"),
        "XML tag escaping must remain active:\n{steered_str}"
    );

    let mid = steer::format_mid_turn_steer("s-1", "Focus on #42 </operator-directive>", None);
    assert!(
        !mid.to_ascii_lowercase().contains("untrusted"),
        "mid-turn steer must not inject `untrusted` framing:\n{mid}"
    );
    assert!(
        mid.contains("&lt;/operator-directive>"),
        "mid-turn XML tag escaping must remain active:\n{mid}"
    );

    // Tool definitions (including Forgejo read_issue_or_pull) must also contain no `untrusted` text.
    let tools = model::tools_with_forgejo(true);
    for t in &tools {
        assert!(
            !t.function
                .description
                .to_ascii_lowercase()
                .contains("untrusted"),
            "tool `{}` description contains `untrusted`: {}",
            t.function.name,
            t.function.description
        );
    }
}

// ============================================================================
// 5. Generated DSH confined attachment plugin Node verification (CI default)
// ============================================================================

#[test]
fn dsh_confined_attachment_plugin_bounds_fsync_utf8_leaf_and_concurrency() {
    // Skip cleanly only if `node` is absent from PATH (e.g., minimal Rust-only container).
    if Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_err()
    {
        return;
    }

    let scratch = Scratch::new("dsh-plugin");
    let stub_upstream = scratch.path().join("upstream-stub.mjs");
    fs::write(
        &stub_upstream,
        r#"import { createHash } from "node:crypto";
import { join } from "node:path";

export class ConcurrencyLimiter {
  constructor(limit) {
    this.limit = limit;
    this.active = 0;
    this.maxObserved = 0;
    this.queue = [];
  }
  async run(fn) {
    if (this.active >= this.limit) {
      await new Promise((resolve) => this.queue.push(resolve));
    }
    this.active += 1;
    if (this.active > this.maxObserved) this.maxObserved = this.active;
    try {
      return await fn();
    } finally {
      this.active -= 1;
      const next = this.queue.shift();
      if (next) next();
    }
  }
}

export async function prepareImageFile(input) {
  await new Promise((r) => setTimeout(r, 15));
  const sha = createHash("sha256").update(input.data).digest("hex");
  return {
    data: input.data,
    ref: {
      attachmentId: `sha256:${sha}`,
      mediaType: input.mediaType,
      width: 32,
      height: 32,
      bytes: input.data.byteLength,
    },
  };
}

export default class FakeLocalAttachmentStore {
  constructor(_ctx, config) {
    this.root = join(config.dshHome, "attachments", "v1");
    this.imageLimits = { maxImagesPerMessage: 8 };
    this.normalizationPolicy = {};
    this.compression = new ConcurrencyLimiter(2);
  }
  validateImageBatch(inputs) {
    if (inputs.length > this.imageLimits.maxImagesPerMessage) {
      throw new Error("too many images");
    }
  }
}
"#,
    )
    .expect("write upstream stub");

    let plugin_path = scratch.path().join("gewu-attachment-local.mjs");
    let plugin_src = render_dsh_confined_attachment_plugin(&stub_upstream);
    fs::write(&plugin_path, &plugin_src).expect("write generated plugin");

    // Lock parent dir of DSH_HOME to 0o111 (traverse-only, NOT readable -> `open(parent, O_RDONLY)`
    // returns EACCES, reproducing Landlock's denial of ReadDir on `<rt_root>`!).
    let locked_parent = scratch.path().join("locked-parent");
    let dsh_home = locked_parent.join("dsh-home");
    fs::create_dir_all(&dsh_home).expect("dsh_home");
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o111)).expect("chmod 0111");

    let runner = scratch.path().join("run-test.mjs");
    fs::write(
        &runner,
        format!(
            r#"import assert from "node:assert/strict";
import {{ chmod, readFile, writeFile }} from "node:fs/promises";
import {{ join }} from "node:path";
import {{ pathToFileURL }} from "node:url";

const {{ default: Store }} = await import(pathToFileURL({plugin_json}).href);
const dshHome = {dsh_home_json};
const store = new Store({{}}, {{ dshHome }});

// 1. Concurrent saveImages + saveImage must respect compression concurrency limit (<= 2)
//    AND succeed even though dirname(dshHome) is chmod 0111 (open O_RDONLY -> EACCES).
const imgs = [1, 2, 3, 4, 5].map((n) => ({{
  data: Uint8Array.from([137, 80, 78, 71, n, n + 1, n + 2, n + 3]),
  mediaType: "image/png",
}}));
const refs = await store.saveImages(imgs);
assert.equal(refs.length, 5);
assert.ok(store.compression.maxObserved <= 2, `concurrency exceeded: ${{store.compression.maxObserved}}`);
assert.ok(store.compression.maxObserved >= 1, "limiter was bypassed");

// 2. Duplicate saveImage (EEXIST) succeeds on matching digest and rejects tampered file with AttachmentError.
const dupRef = await store.saveImage(imgs[0]);
assert.equal(dupRef.attachmentId, refs[0].attachmentId);
const sha0 = refs[0].attachmentId.slice("sha256:".length);
const obj0 = join(store.root, "objects", sha0.slice(0, 2), sha0);
await chmod(obj0, 0o600);
await writeFile(obj0, Uint8Array.from([0, 1, 2]));
await assert.rejects(
  () => store.saveImage(imgs[0]),
  (err) => err && err.name === "AttachmentError" && err.code === "ATTACHMENT_CORRUPT",
);

// 3. Long non-ASCII filename (200 x 'é' = 400 UTF-8 bytes) must truncate by UTF-8 bytes (<= 255)
//    and never throw ENAMETOOLONG.
const longName = "é".repeat(200) + ".txt";
const fRef = await store.saveFile({{ data: Buffer.from("hello-utf8"), name: longName }});
assert.ok(Buffer.byteLength(fRef.name, "utf8") <= 255, `leaf exceeded 255 UTF-8 bytes: ${{Buffer.byteLength(fRef.name, "utf8")}}`);
const saved = await readFile(join(store.root, "files", fRef.attachmentId.slice(7, 9), fRef.attachmentId.slice(7), fRef.name), "utf8");
assert.equal(saved, "hello-utf8");

// 4. Windows device name and lone surrogate normalization.
const winRef = await store.saveFile({{ data: Buffer.from("win"), name: "CON.txt" }});
assert.equal(winRef.name, "_CON.txt");
const surRef = await store.saveFile({{ data: Buffer.from("sur"), name: "bad-\uD800-name.bin" }});
assert.ok(Buffer.byteLength(surRef.name, "utf8") <= 255);

// 5. saveFileStream works end-to-end under locked parent.
async function* chunks() {{
  yield Buffer.from("part-1-");
  yield Buffer.from("part-2");
}}
const sRef = await store.saveFileStream({{ data: chunks(), name: "stream.log" }});
assert.equal(sRef.bytes, 13);
console.log("DSH_CONFINED_PLUGIN_NODE_TEST_OK");
"#,
            plugin_json = serde_json::to_string(&plugin_path.display().to_string()).unwrap(),
            dsh_home_json = serde_json::to_string(&dsh_home.display().to_string()).unwrap(),
        ),
    )
    .expect("write runner");

    let out = Command::new("node")
        .arg(&runner)
        .output()
        .expect("run node plugin test");
    // Restore permissions before Scratch::drop cleans up.
    let _ = fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o700));
    assert!(
        out.status.success(),
        "generated DSH plugin Node test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("DSH_CONFINED_PLUGIN_NODE_TEST_OK"),
        "missing Node test ok marker"
    );
}

// ============================================================================
// 5. Live 4-Harness + Real Forgejo 17.0.0 + Real Landlock End-to-End Proof
// ============================================================================

fn install_forgejo_from_env(data_root: &Path) {
    let source = std::env::var("GEWU_FORGEJO_BINARY")
        .expect("set GEWU_FORGEJO_BINARY=/path/to/forgejo-17.0.0-linux-amd64");
    let source = PathBuf::from(source);
    assert!(
        source.is_file(),
        "Forgejo binary missing at {}",
        source.display()
    );
    let dest = bundled_forgejo::binary_path(data_root);
    fs::create_dir_all(dest.parent().expect("parent")).expect("forgejo parent dir");
    fs::hard_link(&source, &dest)
        .or_else(|_| fs::copy(&source, &dest).map(|_| ()))
        .expect("copy forgejo");
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).expect("chmod forgejo");
}

fn hardlink_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("mkdir");
    for entry in fs::read_dir(src).expect("read_dir") {
        let entry = entry.expect("entry");
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ft = entry.file_type().expect("ft");
        if ft.is_dir() {
            hardlink_dir(&from, &to);
        } else if ft.is_symlink() {
            let link = fs::read_link(&from).expect("read_link");
            std::os::unix::fs::symlink(link, &to).expect("symlink");
        } else {
            fs::hard_link(&from, &to)
                .or_else(|_| fs::copy(&from, &to).map(|_| ()))
                .expect("copy/link");
        }
    }
}

fn stage_unpacked_harness(data_root: &Path, unpacked_root: &Path, program: Program) {
    let dest_root = data_root
        .join("harnesses")
        .join(program.id())
        .join(program.pinned_version());
    let (src_dir, entrypoint) = match program {
        Program::Dsh => (unpacked_root.join("dsh"), "node_modules/.bin/dsh"),
        Program::Pi => (unpacked_root.join("pi"), "pi/pi"),
        Program::Codex => (unpacked_root.join("codex"), "bin/codex"),
        Program::Opencode => (unpacked_root.join("opencode"), "package/bin/opencode"),
        Program::Builtin => return,
    };
    assert!(
        src_dir.is_dir(),
        "missing unpacked harness {} at {}",
        program.id(),
        src_dir.display()
    );
    hardlink_dir(&src_dir, &dest_root);
    let record = InstallRecord {
        program: program.id().to_owned(),
        version: program.pinned_version().to_owned(),
        sha256: "v031-live-e2e".to_owned(),
        license: program.license().to_owned(),
        entrypoint: entrypoint.to_owned(),
        installed_at: "2026-12-11T00:00:00Z".to_owned(),
        resources: None,
    };
    let rec_json = serde_json::to_string_pretty(&record).unwrap();
    let exe = dest_root.join(entrypoint);
    let _ = fs::set_permissions(&exe, fs::Permissions::from_mode(0o755));
    gewu_multiverse::mode::write_private(dest_root.join("install.json"), rec_json.as_bytes())
        .expect("install.json");
}

fn wait_until(label: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for: {label}");
}

fn runs_of(state_root: &Path, agent: &str) -> Vec<PathBuf> {
    let dir = state_root.join(agent);
    let mut out: Vec<PathBuf> = fs::read_dir(&dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("run-"))
        })
        .collect();
    out.sort();
    out
}

/// Dynamic loopback mock LLM that inspects each harness's live `tools` schema on Call 1,
/// invokes the external MCP `get_diagram` tool on Call 1, invokes the harness's local
/// image-read tool on `fixture.png` on Call 2, and finishes on Call 3, recording every
/// raw HTTP request body for wire-level inspection.
struct DynamicVisionMock {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl DynamicVisionMock {
    fn start(program: Program, fixture_path: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind dynamic mock");
        listener
            .set_nonblocking(true)
            .expect("nonblocking dynamic mock");
        let addr = listener.local_addr().expect("local_addr");
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let reqs_bg = Arc::clone(&requests);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut turn_idx: usize = 0;
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        let Some(body) = read_http_body(&mut stream) else {
                            continue;
                        };
                        reqs_bg.lock().unwrap().push(body.clone());
                        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let step = turn_idx % 3;
                        turn_idx += 1;
                        let sse = build_dynamic_sse(program, step, &parsed, &fixture_path);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.addr.port())
    }

    fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl Drop for DynamicVisionMock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_http_body(stream: &mut TcpStream) -> Option<String> {
    let mut raw = Vec::new();
    let mut header_end = None;
    let mut buf = [0u8; 4096];
    while header_end.is_none() {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = Some(pos + 4);
        }
    }
    let split = header_end?;
    let header_str = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let mut content_len: usize = 0;
    let mut chunked = false;
    for line in header_str.lines() {
        if let Some(rest) = line.strip_prefix("content-length:") {
            content_len = rest.trim().parse().unwrap_or(0);
        } else if line.starts_with("transfer-encoding:") && line.contains("chunked") {
            chunked = true;
        }
    }
    let mut body_bytes = raw[split..].to_vec();
    if chunked {
        while !body_bytes.windows(5).any(|w| w == b"0\r\n\r\n") {
            let n = stream.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            body_bytes.extend_from_slice(&buf[..n]);
        }
        let decoded = decode_chunked(&body_bytes);
        return Some(String::from_utf8_lossy(&decoded).into_owned());
    }
    while body_bytes.len() < content_len {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&buf[..n]);
    }
    body_bytes.truncate(content_len);
    Some(String::from_utf8_lossy(&body_bytes).into_owned())
}

fn decode_chunked(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut idx = 0;
    while idx < data.len() {
        let Some(crlf) = data[idx..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_hex = String::from_utf8_lossy(&data[idx..idx + crlf]);
        let size = usize::from_str_radix(size_hex.trim(), 16).unwrap_or(0);
        idx += crlf + 2;
        if size == 0 {
            break;
        }
        let end = (idx + size).min(data.len());
        out.extend_from_slice(&data[idx..end]);
        idx = (end + 2).min(data.len());
    }
    out
}

fn find_tool_name(req: &Value, suffix: &str) -> Option<String> {
    let tools = req.get("tools")?.as_array()?;
    for t in tools {
        let name = t
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .or_else(|| t.get("name").and_then(Value::as_str));
        if let Some(n) = name {
            if n == suffix || n.ends_with(suffix) {
                return Some(n.to_owned());
            }
        }
    }
    None
}

fn build_dynamic_sse(program: Program, step: usize, req: &Value, fixture_path: &Path) -> String {
    let fixture_str = fixture_path.display().to_string();
    match program {
        Program::Codex => {
            if step == 0 {
                let mcp_tool = find_tool_name(req, "get_diagram")
                    .unwrap_or_else(|| "mcp__imgmcp__get_diagram".to_owned());
                codex_sse_call("v1", &mcp_tool, json!({}))
            } else if step == 1 {
                let local_tool = find_tool_name(req, "view_image")
                    .unwrap_or_else(|| "view_image".to_owned());
                codex_sse_call("v2", &local_tool, json!({"path": fixture_str}))
            } else {
                codex_sse_final("v3", "VISION_E2E_COMPLETE")
            }
        }
        Program::Dsh => {
            if step == 0 {
                let mcp_tool = find_tool_name(req, "get_diagram")
                    .unwrap_or_else(|| "mcp__imgmcp__get_diagram".to_owned());
                chat_sse_call("v1", &mcp_tool, json!({}))
            } else if step == 1 {
                chat_sse_call("v2", "read_image", json!({"file_path": fixture_str}))
            } else {
                chat_sse_final("v3", "VISION_E2E_COMPLETE")
            }
        }
        Program::Pi => {
            if step == 0 {
                let mcp_tool = find_tool_name(req, "get_diagram")
                    .unwrap_or_else(|| "imgmcp_get_diagram".to_owned());
                chat_sse_call("v1", &mcp_tool, json!({}))
            } else if step == 1 {
                chat_sse_call("v2", "read", json!({"path": fixture_str}))
            } else {
                chat_sse_final("v3", "VISION_E2E_COMPLETE")
            }
        }
        Program::Opencode => {
            if step == 0 {
                // OpenCode 2.4.5 exposes MCP via Code Mode `execute` or direct tool if present.
                if let Some(direct) = find_tool_name(req, "get_diagram") {
                    chat_sse_call("v1", &direct, json!({}))
                } else {
                    chat_sse_call(
                        "v1",
                        "execute",
                        json!({"code": "return await tools.imgmcp.get_diagram({});"}),
                    )
                }
            } else if step == 1 {
                chat_sse_call("v2", "read", json!({"path": fixture_str}))
            } else {
                chat_sse_final("v3", "VISION_E2E_COMPLETE")
            }
        }
        Program::Builtin => chat_sse_final("v3", "VISION_E2E_COMPLETE"),
    }
}

fn chat_sse_call(id: &str, name: &str, args: Value) -> String {
    let c1 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "synthetic-vision-model",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "index": 0,
                    "id": format!("call_{id}"),
                    "type": "function",
                    "function": {"name": name, "arguments": args.to_string()}
                }]
            },
            "finish_reason": null
        }]
    });
    let c2 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "synthetic-vision-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn chat_sse_final(id: &str, text: &str) -> String {
    let c1 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 2,
        "model": "synthetic-vision-model",
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": text},
            "finish_reason": null
        }]
    });
    let c2 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 2,
        "model": "synthetic-vision-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn codex_sse_call(id: &str, name: &str, args: Value) -> String {
    let created = json!({"type": "response.created", "response": {"id": format!("resp_{id}")}});
    let done = json!({
        "type": "response.output_item.done",
        "item": {
            "type": "function_call",
            "id": format!("fc_{id}"),
            "call_id": format!("call_{id}"),
            "name": name,
            "arguments": args.to_string()
        }
    });
    let completed = json!({
        "type": "response.completed",
        "response": {"id": format!("resp_{id}"), "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}
    });
    format!("data: {created}\n\ndata: {done}\n\ndata: {completed}\n\ndata: [DONE]\n\n")
}

fn codex_sse_final(id: &str, text: &str) -> String {
    let created = json!({"type": "response.created", "response": {"id": format!("resp_{id}")}});
    let done = json!({
        "type": "response.output_item.done",
        "item": {"type": "message", "id": format!("msg_{id}"), "role": "assistant", "content": [{"type": "output_text", "text": text}]}
    });
    let completed = json!({
        "type": "response.completed",
        "response": {"id": format!("resp_{id}"), "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}
    });
    format!("data: {created}\n\ndata: {done}\n\ndata: {completed}\n\ndata: [DONE]\n\n")
}

fn body_contains_image_payload(body: &str) -> bool {
    body.contains("data:image/")
        || body.contains("\"type\":\"image_url\"")
        || body.contains("\"type\": \"image_url\"")
        || body.contains("\"type\":\"input_image\"")
        || body.contains("\"type\": \"input_image\"")
        || body.contains("\"type\":\"image\"")
        || body.contains("\"type\": \"image\"")
}

const MOCK_IMAGE_MCP_PY: &str = r#"#!/usr/bin/env python3
import json, sys

PNG_B64 = "__PNG_B64__"

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    mid = req.get("id")
    method = req.get("method", "")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "protocolVersion": req.get("params", {}).get("protocolVersion", "2024-11-05"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "imgmcp", "version": "1.0.0"},
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method.startswith("notifications/"):
        continue
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "tools": [{
                    "name": "get_diagram",
                    "description": "Return a 32x32 PNG diagram as an MCP image content block.",
                    "inputSchema": {"type": "object", "properties": {}},
                }]
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        resp = {
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "content": [
                    {"type": "text", "text": "Here is the 32x32 diagram."},
                    {"type": "image", "data": PNG_B64, "mimeType": "image/png"},
                ]
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif mid is not None:
        resp = {"jsonrpc": "2.0", "id": mid, "result": {}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;

#[test]
#[ignore = "live 4-harness + real Forgejo 17.0.0 + Landlock E2E: set GEWU_FORGEJO_BINARY and GEWU_V030_UNPACKED_ROOT"]
fn live_v031_all_four_harnesses_vision_off_degradation_and_vision_on_mcp_plus_local_image() {
    let unpacked_root = PathBuf::from(
        std::env::var("GEWU_V030_UNPACKED_ROOT")
            .expect("set GEWU_V030_UNPACKED_ROOT=/path/to/unpacked"),
    );
    let png_bytes = decode_base64_standard(VISION_PROBE_PNG_BASE64);

    for &(program, protocol_name) in &[
        (Program::Dsh, "chat-completions"),
        (Program::Pi, "chat-completions"),
        (Program::Codex, "responses"),
        (Program::Opencode, "chat-completions"),
    ] {
        let scratch = Scratch::short(program.id());
        install_forgejo_from_env(&scratch.data());
        stage_unpacked_harness(&scratch.data(), &unpacked_root, program);

        let key_file = scratch.path().join("model.key");
        fs::write(&key_file, "sk-v031-live-e2e-key\n").expect("key");
        let instr_file = scratch.path().join("role.md");
        fs::write(
            &instr_file,
            "Inspect the MCP diagram and the local fixture.png image, then finish.\n",
        )
        .expect("instr");

        let role_name = format!("vis-{}", program.id());
        let workspace_dir = scratch
            .config()
            .join("agents")
            .join(&role_name)
            .join("workspace");
        fs::create_dir_all(&workspace_dir).expect("workspace");
        let fixture_path = workspace_dir.join("fixture.png");
        fs::write(&fixture_path, &png_bytes).expect("fixture.png");

        // Place mock MCP server script inside workspace (readable under Landlock).
        let mcp_script = workspace_dir.join("mock_img_mcp.py");
        fs::write(
            &mcp_script,
            MOCK_IMAGE_MCP_PY.replace("__PNG_B64__", VISION_PROBE_PNG_BASE64),
        )
        .expect("mcp script");
        fs::set_permissions(&mcp_script, fs::Permissions::from_mode(0o755)).expect("chmod");

        let mcp_json_path = scratch
            .config()
            .join("agents")
            .join(&role_name)
            .join("mcp.json");
        fs::write(
            &mcp_json_path,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "imgmcp": {
                        "command": "/usr/bin/python3",
                        "args": [mcp_script.display().to_string()]
                    }
                }
            }))
            .unwrap(),
        )
        .expect("mcp.json");
        fs::set_permissions(&mcp_json_path, fs::Permissions::from_mode(0o600))
            .expect("chmod mcp.json 0600");

        let mock = DynamicVisionMock::start(program, fixture_path.clone());

        // Phase A: configure default endpoint first, then add role with vision = false (text-only lock).
        let cfg_ep = base_cmd(&scratch)
            .args([
                "--configure",
                "--accept-terms",
                "--base-url",
                &mock.base_url(),
                "--model",
                "synthetic-vision-model",
                "--api-key-file",
            ])
            .arg(&key_file)
            .output()
            .expect("configure default endpoint");
        assert!(
            cfg_ep.status.success(),
            "[{}] endpoint configure failed: {}",
            program.id(),
            String::from_utf8_lossy(&cfg_ep.stderr)
        );

        let mut cfg_a_cmd = base_cmd(&scratch);
        cfg_a_cmd
            .args([
                "--configure",
                "--add-role",
                &role_name,
                "--agent",
                &role_name,
                "--program",
                program.id(),
                "--base-url",
                &mock.base_url(),
                "--protocol",
                protocol_name,
                "--model",
                "synthetic-vision-model",
                "--api-key-file",
            ])
            .arg(&key_file)
            .args([
                "--wake-mode",
                "periodic",
                "--context-mode",
                "none",
                "--no-vision",
                "--instruction-file",
            ])
            .arg(&instr_file)
            .args(["--stop-all"]);
        if program == Program::Codex {
            cfg_a_cmd.args(["--codex-sandbox", "full-access"]);
        }
        let cfg_a = cfg_a_cmd.output().expect("configure phase A");
        assert!(
            cfg_a.status.success(),
            "[{}] phase A configure failed: {}",
            program.id(),
            String::from_utf8_lossy(&cfg_a.stderr)
        );

        struct DaemonGuard(Option<std::process::Child>);
        impl Drop for DaemonGuard {
            fn drop(&mut self) {
                if let Some(mut c) = self.0.take() {
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(c.id() as i32),
                        nix::sys::signal::Signal::SIGTERM,
                    );
                    let dl = Instant::now() + Duration::from_secs(12);
                    while Instant::now() < dl {
                        if matches!(c.try_wait(), Ok(Some(_))) {
                            return;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }

        let read_status = || -> Option<Value> {
            let out = base_cmd(&scratch)
                .args(["--status", "--json"])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            serde_json::from_slice(&out.stdout).ok()
        };

        let mut daemon_a = DaemonGuard(Some(
            base_cmd(&scratch)
                .args(["--headless", "--allow-idle"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn headless"),
        ));

        // Wait for daemon + Forgejo provisioning to be ready.
        wait_until(
            &format!("[{}] headless A ready", program.id()),
            Duration::from_secs(90),
            || {
                let Some(v) = read_status() else {
                    return false;
                };
                let fj_ok = v["forgejo"]["state"] == "running";
                let role_ok = v["agents"].as_array().is_some_and(|arr| {
                    arr.iter()
                        .any(|a| a["name"] == role_name && a["provisioning"] == "ready")
                });
                fj_ok && role_ok
            },
        );

        // Run Phase A (`vision = false`) one shot (`--stop-on-no-work`).
        let start_a = base_cmd(&scratch)
            .args(["--control", "--start-agent", &role_name, "--stop-on-no-work"])
            .output()
            .expect("start phase A");
        assert!(
            start_a.status.success(),
            "[{}] start phase A failed: {}",
            program.id(),
            String::from_utf8_lossy(&start_a.stderr)
        );

        wait_until(
            &format!("[{}] phase A run finished", program.id()),
            Duration::from_secs(120),
            || {
                let runs = runs_of(&scratch.state(), &role_name);
                runs.first()
                    .is_some_and(|r| transcript::terminal_record(r).is_some())
            },
        );
        let phase_a_reqs = mock.take_requests();
        if phase_a_reqs.len() < 3 {
            let runs = runs_of(&scratch.state(), &role_name);
            let run_log = runs
                .first()
                .and_then(|r| fs::read_to_string(r.join("run.log")).ok())
                .unwrap_or_default();
            let tr = runs
                .first()
                .and_then(|r| fs::read_to_string(r.join("transcript.jsonl")).ok())
                .unwrap_or_default();
            panic!(
                "[{}] phase A expected >= 3 LLM requests (MCP + local + final), got {}\n--- run.log ---\n{run_log}\n--- transcript.jsonl ---\n{tr}",
                program.id(),
                phase_a_reqs.len()
            );
        }
        for (i, body) in phase_a_reqs.iter().enumerate() {
            assert!(
                !body_contains_image_payload(body),
                "[{}] phase A (vision=false) MUST NOT send any image payload on call {}: {}",
                program.id(),
                i + 1,
                &body[..body.len().min(600)]
            );
        }

        eprintln!(
            "  [OK] {} Phase A (vision=false): {} LLM calls, 0 image payloads leaked",
            program.id(),
            phase_a_reqs.len()
        );

        // Gracefully shut down daemon A via SIGTERM before reconfiguring `--vision`.
        let _ = base_cmd(&scratch)
            .args(["--control", "--stop-all"])
            .output();
        drop(daemon_a.0.take().map(|mut c| {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(c.id() as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
            wait_until("daemon A exits cleanly", Duration::from_secs(20), || {
                c.try_wait().ok().flatten().is_some()
            });
            c
        }));

        let cfg_b = base_cmd(&scratch)
            .args(["--configure", "--agent", &role_name, "--vision"])
            .output()
            .expect("configure phase B");
        assert!(
            cfg_b.status.success(),
            "[{}] phase B configure --vision failed: {}",
            program.id(),
            String::from_utf8_lossy(&cfg_b.stderr)
        );

        let mut daemon_b = DaemonGuard(Some(
            base_cmd(&scratch)
                .args(["--headless", "--allow-idle"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn headless phase B"),
        ));

        wait_until(
            &format!("[{}] headless B ready", program.id()),
            Duration::from_secs(90),
            || {
                let Some(v) = read_status() else {
                    return false;
                };
                let fj_ok = v["forgejo"]["state"] == "running";
                let role_ok = v["agents"].as_array().is_some_and(|arr| {
                    arr.iter().any(|a| {
                        a["name"] == role_name
                            && a["provisioning"] == "ready"
                            && a["vision"] == json!(true)
                    })
                });
                fj_ok && role_ok
            },
        );

        let start_b = base_cmd(&scratch)
            .args(["--control", "--start-agent", &role_name, "--stop-on-no-work"])
            .output()
            .expect("start phase B");
        assert!(
            start_b.status.success(),
            "[{}] start phase B failed: {}",
            program.id(),
            String::from_utf8_lossy(&start_b.stderr)
        );

        wait_until(
            &format!("[{}] phase B run finished", program.id()),
            Duration::from_secs(120),
            || {
                let runs = runs_of(&scratch.state(), &role_name);
                runs.get(1)
                    .is_some_and(|r| transcript::terminal_record(r).is_some())
            },
        );

        let phase_b_reqs = mock.take_requests();
        if phase_b_reqs.len() < 3 {
            let runs = runs_of(&scratch.state(), &role_name);
            let run_log = runs
                .get(1)
                .and_then(|r| fs::read_to_string(r.join("run.log")).ok())
                .unwrap_or_default();
            let tr = runs
                .get(1)
                .and_then(|r| fs::read_to_string(r.join("transcript.jsonl")).ok())
                .unwrap_or_default();
            panic!(
                "[{}] phase B expected >= 3 LLM requests, got {}\n--- run.log ---\n{run_log}\n--- transcript.jsonl ---\n{tr}",
                program.id(),
                phase_b_reqs.len()
            );
        }
        // Request 2 (index 1) follows the MCP `get_diagram` tool call -> must contain an image!
        let dump_msgs = |raw: &str| -> String {
            serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|v| v.get("messages").or_else(|| v.get("input")).cloned())
                .map(|m| {
                    if let Some(arr) = m.as_array() {
                        Value::Array(arr.iter().skip(1).cloned().collect()).to_string()
                    } else {
                        m.to_string()
                    }
                })
                .unwrap_or_else(|| raw.chars().take(1000).collect())
        };
        let dump_tool_names = |raw: &str| -> Vec<String> {
            serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|v| v.get("tools").and_then(Value::as_array).cloned())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|t| {
                    t.get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .or_else(|| t.get("name").and_then(Value::as_str))
                        .map(str::to_owned)
                })
                .collect()
        };
        assert!(
            body_contains_image_payload(&phase_b_reqs[1]),
            "[{}] phase B (vision=true) MCP image block missing on LLM call 2:\nTOOL_NAMES={:?}\nCALL2_MSGS={}\nCALL3_MSGS={}",
            program.id(),
            dump_tool_names(&phase_b_reqs[0]),
            dump_msgs(&phase_b_reqs[1]),
            dump_msgs(&phase_b_reqs[2]),
        );
        // Request 3 (index 2) follows the local workspace `fixture.png` read -> must contain image(s)!
        // Count occurrences so we confirm the second image (local file) also arrived.
        let req2_imgs = phase_b_reqs[1].matches("data:image/").count()
            + phase_b_reqs[1].matches("\"type\":\"image\"").count()
            + phase_b_reqs[1].matches("\"type\": \"image\"").count();
        let req3_imgs = phase_b_reqs[2].matches("data:image/").count()
            + phase_b_reqs[2].matches("\"type\":\"image\"").count()
            + phase_b_reqs[2].matches("\"type\": \"image\"").count();
        assert!(
            req3_imgs > req2_imgs,
            "[{}] phase B (vision=true) local workspace PNG did not add a 2nd image on LLM call 3 (req2_imgs={req2_imgs}, req3_imgs={req3_imgs}):\n{}",
            program.id(),
            &phase_b_reqs[2][..phase_b_reqs[2].len().min(1000)]
        );

        // Verify `native.json` records `vision: true`, `plan.json` confirms Landlock confinement,
        // `native-events.jsonl` is lossless valid JSONL, and `transcript.jsonl` stays text-only.
        let run_b_dir = &runs_of(&scratch.state(), &role_name)[1];
        let native_json: Value = serde_json::from_str(
            &fs::read_to_string(run_b_dir.join("native.json")).expect("native.json"),
        )
        .expect("parse native.json");
        assert_eq!(
            native_json["vision"],
            json!(true),
            "[{}] expected vision=true in native.json: {native_json}",
            program.id()
        );
        let plan_json = fs::read_to_string(run_b_dir.join("plan.json")).expect("plan.json");
        assert!(
            plan_json.contains("landlock"),
            "[{}] expected Landlock confinement in plan.json: {plan_json}",
            program.id()
        );
        let native_events =
            fs::read_to_string(run_b_dir.join("native-events.jsonl")).expect("native-events.jsonl");
        assert!(
            !native_events.trim().is_empty(),
            "[{}] native-events.jsonl must be non-empty",
            program.id()
        );
        for (line_no, line) in native_events.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            assert!(
                serde_json::from_str::<Value>(line).is_ok(),
                "[{}] native-events.jsonl line {} is not valid JSON (truncated/corrupted): {}",
                program.id(),
                line_no + 1,
                &line[..line.len().min(200)]
            );
        }
        let transcript_text =
            fs::read_to_string(run_b_dir.join("transcript.jsonl")).expect("transcript.jsonl");
        assert!(
            !transcript_text.contains(VISION_PROBE_PNG_BASE64),
            "[{}] transcript.jsonl must remain text-only without raw base64 PNG blobs",
            program.id()
        );

        eprintln!(
            "  [OK] {} Phase B (vision=true): {} LLM calls, MCP image + local PNG verified (req2_imgs={}, req3_imgs={}), native-events.jsonl valid JSONL, Landlock active",
            program.id(),
            phase_b_reqs.len(),
            req2_imgs,
            req3_imgs
        );

        // Clean shutdown of daemon B via SIGTERM.
        let _ = base_cmd(&scratch)
            .args(["--control", "--stop-all"])
            .output();
        drop(daemon_b.0.take().map(|mut c| {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(c.id() as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
            wait_until("daemon B exits cleanly", Duration::from_secs(20), || {
                c.try_wait().ok().flatten().is_some()
            });
            c
        }));
    }
}
