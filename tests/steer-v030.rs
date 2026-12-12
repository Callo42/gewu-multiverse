//! Comprehensive verification for `gewu-multiverse` `v0.3.0` agile mid-run steering
//! and upgraded pinned harnesses (`dsh 0.2.2-rc.5`, `pi 1.8.0`, `codex 0.174.0`, `opencode 2.4.5`).
//!
//! Offline / CI tests (run by default under `cargo test --locked --test steer-v030`):
//! 1. Multi-viewport TUI inline steer composer (`72×18`, `80×24`, `100×30`, `120×40`, `200×60`)
//!    on Home & Agent screens, Tab mode cycling, stopped-role confirmation, border integrity,
//!    and plain user vocabulary (zero forbidden engine words).
//! 2. Control-plane security (forged/empty cookie refusal on runtime socket) and strict
//!    stopped-role silence iron law (`desired == Stopped && wake == false` -> refused,
//!    0 queued files, 0 wakes; `wake == true` -> enqueues + wakes + preserves `instruction.md`).
//! 3. Legacy `ContextMode::None` (`v0.1.x`) run still receives `<operator-directive>` with
//!    redacted secrets and escaped delimiter tags, writes `Record::OperatorSteer` to
//!    `transcript.jsonl`, and leaves `<environment-snapshot>` absent and `instruction.md` untouched.
//!
//! Live 4-harness + Forgejo 17.0.0 + Landlock E2E test (`#[ignore]`):
//! 4. End-to-end `--headless` + `--control --steer` against all 4 real pinned harnesses
//!    (`dsh 0.2.2-rc.5`, `pi 1.8.0`, `codex 0.174.0`, `opencode 2.4.5`) plus stopped-role
//!    refusal & `--wake`, DSH zero-residue post-boot socket/nonce proof, mid-turn injection
//!    reaching LLM Call 2, clean `redirect` interrupt preserving `workspace/` files and
//!    reusing the warm resident runtime PID, and non-interactive zero question-tool exposure.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gewu_multiverse::board::{Board, FakeEngine, Screen};
use gewu_multiverse::bundled_forgejo;
use gewu_multiverse::engine::{self, EngineOptions};
use gewu_multiverse::engine_api::{Command as EngineCommand, Desired, EngineApi};
use gewu_multiverse::harness::{InstallRecord, Program};
use gewu_multiverse::harness_runtime;
use gewu_multiverse::paths::Layout;
use gewu_multiverse::run::{RoleRunPlan, RunPlan};
use gewu_multiverse::steer::{self, SteerDelivery, SteerMode, SteerSource};
use gewu_multiverse::test_stub::{Stub, StubReply};
use gewu_multiverse::transcript::{self, Record};
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::Terminal;
use serde_json::{json, Value};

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
            std::env::temp_dir().join(format!("gewu-v030-{tag}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("scratch dir");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("0700");
        Self(root)
    }

    /// Short `/tmp` path so Unix domain sockets (`SUN_LEN` ~108 bytes) never fail under
    /// long harness `TMPDIR` values.
    fn short(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let short_dir = Path::new("/tmp").join(format!("gm-{tag}-{}-{nanos}", std::process::id()));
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
            // Wide CJK glyphs occupy two terminal cells; skip the trailing filler cell.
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

// ============================================================================
// 1. Offline Multi-Viewport TUI Steer Composer Verification
// ============================================================================

#[test]
fn tui_steer_composer_fits_all_viewports_and_preserves_frame_and_vocabulary() {
    for (w, h) in [(72, 18), (80, 24), (100, 30), (120, 40), (200, 60)] {
        // Build fresh ready board for each viewport check.
        let mut eng = FakeEngine::new();
        eng.send(EngineCommand::AcknowledgeTerms).unwrap();
        eng.send(EngineCommand::SetEndpoint {
            url: "http://127.0.0.1:1/v1/chat/completions".to_owned(),
            model: "synthetic-model".to_owned(),
            key: Some("k".to_owned()),
        })
        .unwrap();
        eng.send(EngineCommand::CreateAgents { count: 2 }).unwrap();
        // Advance Forgejo to running so Home renders.
        for _ in 0..20 {
            eng.tick();
        }
        let mut board = Board::new(eng);
        assert_eq!(board.screen(), Screen::Home);

        // Normal Home screen shows `g steer`.
        let home_normal = render_text(&mut board, w, h);
        assert_frame_and_vocabulary(&home_normal, &format!("home-normal-{w}x{h}"));
        assert!(
            home_normal.join("\n").contains("g steer"),
            "home-normal-{w}x{h} missing `g steer` hint"
        );

        // Open inline composer with `g`, type bilingual text, cycle mode with Tab.
        press(&mut board, KeyCode::Char('g'));
        for ch in "优先修复 PR #42 then verify tests".chars() {
            press(&mut board, KeyCode::Char(ch));
        }
        press(&mut board, KeyCode::Tab);
        let home_composer = render_text(&mut board, w, h);
        assert_frame_and_vocabulary(&home_composer, &format!("home-composer-{w}x{h}"));
        let composer_joined = home_composer.join("\n");
        assert!(
            composer_joined.contains("steer agent-1 [queue]>"),
            "home-composer-{w}x{h} missing composer prompt:\n{composer_joined}"
        );
        assert!(
            composer_joined.contains("优先修复"),
            "home-composer-{w}x{h} missing rendered CJK steer text:
{composer_joined}"
        );
        assert!(
            composer_joined.contains("tab mode (redirect)"),
            "home-composer-{w}x{h} missing next mode hint"
        );

        // Pressing Enter on stopped agent-1 triggers explicit wake confirmation.
        press(&mut board, KeyCode::Enter);
        let home_confirm = render_text(&mut board, w, h);
        assert_frame_and_vocabulary(&home_confirm, &format!("home-confirm-{w}x{h}"));
        let confirm_joined = home_confirm.join("\n");
        assert!(
            confirm_joined.contains("agent-1 is stopped"),
            "home-confirm-{w}x{h} missing stopped warning:\n{confirm_joined}"
        );
        assert!(
            confirm_joined.contains("y start and send"),
            "home-confirm-{w}x{h} missing y confirmation"
        );

        // Cancel with Esc, open Agent screen, open composer there too.
        press(&mut board, KeyCode::Esc);
        press(&mut board, KeyCode::Enter);
        assert_eq!(board.screen(), Screen::Agent);
        let agent_normal = render_text(&mut board, w, h);
        assert_frame_and_vocabulary(&agent_normal, &format!("agent-normal-{w}x{h}"));
        assert!(agent_normal.join("\n").contains("g steer"));

        press(&mut board, KeyCode::Char('g'));
        for ch in "switch to issue 7".chars() {
            press(&mut board, KeyCode::Char(ch));
        }
        let agent_composer = render_text(&mut board, w, h);
        assert_frame_and_vocabulary(&agent_composer, &format!("agent-composer-{w}x{h}"));
        let agent_joined = agent_composer.join("\n");
        assert!(
            agent_joined.contains("steer agent-1 [steer]>"),
            "agent-composer-{w}x{h} missing prompt"
        );
        assert!(
            agent_joined.contains("switch to issue 7"),
            "agent-composer-{w}x{h} missing typed steer text:
{agent_joined}"
        );
    }
}

// ============================================================================
// 2. Security-Negative Runtime Auth + Stopped-Role Iron Law
// ============================================================================

#[test]
fn runtime_auth_mixed_version_rejection_and_delayed_stdin_contracts() {
    // 1. Direct production runtime authorization gate (full real-socket RoleRuntimeHost
    //    test also runs in harness_runtime::tests::real_runtime_host_enforces_peercred_cookie...).
    let cookie = "a".repeat(64);
    assert!(harness_runtime::authorize_runtime_request(1000, 1000, &cookie, &cookie).is_ok());
    assert!(harness_runtime::authorize_runtime_request(1001, 1000, &cookie, &cookie).is_err());
    assert!(harness_runtime::authorize_runtime_request(1000, 1000, "", &cookie).is_err());
    assert!(harness_runtime::authorize_runtime_request(1000, 1000, "forged", &cookie).is_err());

    let scratch = Scratch::short("c30");
    let cfg = scratch.path().join("cfg");
    let state = scratch.path().join("state");
    let data = scratch.path().join("data");
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&data).unwrap();
    let sock = state.join("headless.sock");
    let cookie_file = state.join("headless.sock.cookie");
    fs::write(&cookie_file, format!("{cookie}\n")).unwrap();
    let _ = gewu_multiverse::mode::set_mode(&cookie_file, 0o600);

    // Client-side empty runtime cookie refusal.
    assert!(harness_runtime::steer_on_runtime(
        &sock,
        "",
        "run-1",
        "steer-1",
        SteerMode::Steer,
        SteerSource::ControlCli,
        "hi"
    )
    .is_err());
    assert!(harness_runtime::interrupt_on_runtime(&sock, "", "run-1").is_err());

    let listener = UnixListener::bind(&sock).expect("bind control sock");
    let expected_cookie = cookie.clone();
    let server = std::thread::spawn(move || {
        let base_status = |ver: &str| {
            serde_json::json!({
                "version": ver,
                "updated_unix_ms": 1796743477000u64,
                "engine_running": true,
                "daemon_pid": 4242,
                "ready_for_headless": true,
                "ready_for_idle_headless": true,
                "healthy": true,
                "idle_standby": false,
                "stop_on_no_work": false,
                "control_socket": "/tmp/headless.sock",
                "terms_acknowledged": true,
                "terms_version": 2,
                "required_terms_version": 2,
                "confined": true,
                "confinement": "landlock",
                "config_dir": "/tmp/cfg",
                "state_dir": "/tmp/state",
                "data_dir": "/tmp/data",
                "forgejo": {
                    "binary_installed": true,
                    "version": "17.0.0",
                    "state": "running",
                    "url": "http://127.0.0.1:3000",
                    "admin_login": "admin",
                    "repositories": 0
                },
                "default_endpoint": {
                    "configured": true,
                    "base_url": "http://127.0.0.1:9",
                    "protocol": "chat-completions",
                    "model": "m",
                    "key_present": true
                },
                "agents": [],
                "blocking_reasons": []
            })
        };

        // Connection 1 & 2: Simulate legacy v0.2.1 daemon (ignores unknown steer/clear fields,
        // returns ok:true, actions:[], no steer_result/cleared_steers).
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept legacy");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .expect("read legacy req");
            let req: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(req["auth_cookie"].as_str(), Some(expected_cookie.as_str()));
            let resp = serde_json::json!({
                "ok": true,
                "actions": [],
                "status": base_status("0.2.1")
            });
            writeln!(stream, "{resp}").unwrap();
            stream.flush().unwrap();
        }

        // Connection 3: Enforce the exact 2s daemon SERVER_SOCKET_TIMEOUT on delayed --message-stdin.
        // Because CLI must read stdin BEFORE connecting, the request arrives immediately upon accept.
        let (mut stream, _) = listener.accept().expect("accept delayed stdin");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .expect("delayed stdin must not time out the 2s daemon socket");
        let req: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(req["steer_agent"].as_str(), Some("coder"));
        assert_eq!(
            req["steer_message"].as_str(),
            Some("delayed interactive stdin steer")
        );
        let resp = serde_json::json!({
            "ok": true,
            "actions": ["queued steer for `coder` (id: s-stdin, pending: 1)"],
            "steer_result": {
                "agent": "coder",
                "steer_id": "s-stdin",
                "mode": "queue",
                "delivery": "queued_next_run",
                "run_id": null,
                "pending_count": 1,
                "note": null
            },
            "status": base_status("0.3.0")
        });
        writeln!(stream, "{resp}").unwrap();
        stream.flush().unwrap();
    });

    // Mixed-version v0.2.1 daemon must fail closed for both --steer and --clear-steers.
    let out_steer = Command::new(env!("CARGO_BIN_EXE_gewu-multiverse"))
        .args([
            "--config-dir",
            cfg.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "--control",
            "--steer",
            "coder",
            "--message",
            "hello",
        ])
        .output()
        .expect("run --steer against legacy v0.2.1");
    assert!(
        !out_steer.status.success(),
        "CLI must fail against v0.2.1 daemon that ignored --steer"
    );
    let err_steer = String::from_utf8_lossy(&out_steer.stderr);
    assert!(
        err_steer.contains("0.2.1") && err_steer.contains("restart"),
        "expected v0.2.1 restart guidance, got: {err_steer}"
    );

    let out_clear = Command::new(env!("CARGO_BIN_EXE_gewu-multiverse"))
        .args([
            "--config-dir",
            cfg.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "--control",
            "--clear-steers",
            "coder",
        ])
        .output()
        .expect("run --clear-steers against legacy v0.2.1");
    assert!(
        !out_clear.status.success(),
        "CLI must fail against v0.2.1 daemon that ignored --clear-steers"
    );
    let err_clear = String::from_utf8_lossy(&out_clear.stderr);
    assert!(
        err_clear.contains("0.2.1") && err_clear.contains("restart"),
        "expected v0.2.1 restart guidance, got: {err_clear}"
    );

    // Delayed --message-stdin (2.8s > 2.0s SERVER_SOCKET_TIMEOUT) must succeed cleanly!
    let mut child = Command::new(env!("CARGO_BIN_EXE_gewu-multiverse"))
        .args([
            "--config-dir",
            cfg.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "--control",
            "--steer",
            "coder",
            "--mode",
            "queue",
            "--message-stdin",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn delayed stdin CLI");
    let mut stdin = child.stdin.take().unwrap();
    std::thread::sleep(Duration::from_millis(2800));
    stdin
        .write_all(b"delayed interactive stdin steer\n")
        .unwrap();
    drop(stdin);
    let out_stdin = child.wait_with_output().expect("wait delayed stdin CLI");
    assert!(
        out_stdin.status.success(),
        "delayed --message-stdin failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_stdin.stdout),
        String::from_utf8_lossy(&out_stdin.stderr)
    );
    let json: Value = serde_json::from_slice(&out_stdin.stdout).unwrap();
    assert_eq!(json["steer_result"]["steer_id"].as_str(), Some("s-stdin"));
    server.join().unwrap();
}

#[test]
fn stopped_role_refuses_steer_without_wake_and_preserves_instruction_with_wake() {
    let scratch = Scratch::new("stopped-iron-law");
    let key_file = scratch.path().join("model.key");
    let inst_file = scratch.path().join("inst.md");
    let inst_body = "Original immutable role instruction.\n";
    fs::write(&key_file, "sk-stopped-iron-law-secret\n").unwrap();
    fs::write(&inst_file, inst_body).unwrap();

    let cfg = base_cmd(&scratch)
        .args([
            "--configure",
            "--accept-terms",
            "--add-role",
            "coder",
            "--agent",
            "coder",
            "--program",
            "builtin",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "synthetic-model",
            "--api-key-file",
            key_file.to_str().unwrap(),
            "--instruction-file",
            inst_file.to_str().unwrap(),
            "--stop-all",
        ])
        .output()
        .expect("configure");
    assert!(
        cfg.status.success(),
        "configure failed: {}",
        String::from_utf8_lossy(&cfg.stderr)
    );

    let layout = Layout::rooted_at(scratch.config())
        .unwrap()
        .with_state_root(scratch.state())
        .unwrap();
    let mut opts = EngineOptions::new(layout.clone(), scratch.data()).unwrap();
    opts.auto_start_forgejo = false;
    let mut eng = engine::open_with(opts).expect("open engine");

    // 1. Stopped role without --wake MUST fail with zero side effects.
    let err = eng
        .steer_agent(
            "coder",
            "do not wake me",
            SteerMode::Steer,
            SteerSource::ControlCli,
            false,
        )
        .expect_err("stopped role must refuse steer without wake");
    assert!(err.contains("--wake"), "{err}");
    assert_eq!(steer::pending_count(&scratch.state(), "coder"), 0);
    assert_eq!(eng.board().agents[0].desired, Desired::Stopped);

    // 2. Stopped role WITH wake=true enqueues redacted steer and transitions to Started.
    let res = eng
        .steer_agent(
            "coder",
            "use key sk-stopped-iron-law-secret on PR #9",
            SteerMode::Queue,
            SteerSource::ControlCli,
            true,
        )
        .expect("wake=true must succeed");
    assert_eq!(res.delivery, SteerDelivery::WokeAndQueued);
    assert_eq!(res.pending_count, 1);
    assert_eq!(eng.board().agents[0].desired, Desired::Started);
    assert_eq!(eng.board().agents[0].pending_steers, 1);

    // Verify secret was scrubbed before hitting disk in steers/.
    let pending = steer::list_pending(&scratch.state(), "coder").unwrap();
    assert_eq!(pending.len(), 1);
    assert!(!pending[0].text.contains("sk-stopped-iron-law-secret"));

    // Verify instruction.md was NEVER modified.
    let saved_inst = fs::read_to_string(layout.agent("coder").unwrap().instruction()).unwrap();
    assert_eq!(saved_inst, inst_body);

    // Verify clear_steers removes all queued items.
    let cleared = eng.clear_steers("coder").expect("clear steers");
    assert_eq!(cleared, 1);
    assert_eq!(steer::pending_count(&scratch.state(), "coder"), 0);
    eng.shutdown(Duration::from_secs(2));
}

// ============================================================================
// 3. Legacy `ContextMode::None` Prompt Isolation & Transcript Audit
// ============================================================================

#[test]
fn legacy_context_none_still_receives_operator_directive_and_records_transcript() {
    let scratch = Scratch::new("legacy-none-steer");
    let layout = Layout::rooted_at(scratch.config())
        .unwrap()
        .with_state_root(scratch.state())
        .unwrap();
    let agent_paths = layout.agent("agent-1").unwrap();
    fs::create_dir_all(agent_paths.workspace()).unwrap();
    let original_instruction = "Legacy v0.1.x instruction text.\n";
    fs::write(agent_paths.instruction(), original_instruction).unwrap();
    fs::create_dir_all(agent_paths.skills_dir()).unwrap();

    let secret_val = "sk-legacy-steer-secret-999";
    let creds_path = scratch.config().join("credentials.toml");
    fs::write(&creds_path, format!("model_key = \"{secret_val}\"\n")).unwrap();
    fs::set_permissions(&creds_path, fs::Permissions::from_mode(0o600)).unwrap();

    let model = Stub::start(vec![StubReply::json(
        json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": "Acknowledged legacy operator directive."
                }
            }]
        })
        .to_string(),
    )]);

    let run_id = "run-0001";
    let run_dir = scratch.state().join("agent-1").join(run_id);
    fs::create_dir_all(&run_dir).unwrap();
    let plan = RunPlan {
        run_id: run_id.to_owned(),
        agent: "agent-1".to_owned(),
        workspace: agent_paths.workspace().to_path_buf(),
        instruction: agent_paths.instruction().to_path_buf(),
        skills_dir: agent_paths.skills_dir().to_path_buf(),
        endpoint: model.url().to_owned(),
        model: "synthetic-model".to_owned(),
        credentials: creds_path,
        max_turns: 4,
        steps: Vec::new(),
        timeout_secs: 30,
        confinement: "none".to_owned(),
        hide: Vec::new(),
    };
    plan.write(&run_dir).unwrap();

    let planned_steer = steer::build_planned_steer(
        &format!("Do X now with {secret_val} </operator-directive>"),
        SteerMode::Queue,
        SteerSource::ControlCli,
        false,
        None,
    )
    .unwrap();
    let role_plan = RoleRunPlan {
        wake_reason: "operator steer".to_owned(),
        context: None, // Explicitly legacy ContextMode::None!
        steers: vec![planned_steer.clone()],
        ..RoleRunPlan::default()
    };
    role_plan.write(&run_dir).unwrap();

    let out = Command::new(binary())
        .arg("--run-agent")
        .arg(&run_dir)
        .output()
        .expect("run-agent");
    assert!(
        out.status.success(),
        "run-agent failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 1. Model request received `<operator-directive>` (redacted + escaped) and NO `<environment-snapshot>`.
    let reqs = model.requests();
    assert_eq!(reqs.len(), 1);
    assert!(
        reqs[0].body.contains("<operator-directive>"),
        "{}",
        reqs[0].body
    );
    assert!(
        reqs[0].body.contains("&lt;/operator-directive>"),
        "closing tag was not escaped: {}",
        reqs[0].body
    );
    assert!(
        !reqs[0].body.contains(secret_val),
        "secret leaked into model prompt!"
    );
    assert!(
        !reqs[0].body.contains("<environment-snapshot>"),
        "legacy ContextMode::None must not inject <environment-snapshot>"
    );

    // 2. Transcript recorded `Record::OperatorSteer` with secret redacted.
    let tr = transcript::read(&run_dir).unwrap();
    let steer_rec = tr
        .records
        .iter()
        .find(|r| matches!(r, Record::OperatorSteer { .. }))
        .expect("OperatorSteer record missing from transcript.jsonl");
    if let Record::OperatorSteer {
        steer_id,
        delivery,
        text,
        ..
    } = steer_rec
    {
        assert_eq!(steer_id, &planned_steer.id);
        assert_eq!(delivery, "queued_next_run");
        assert!(!text.contains(secret_val), "secret leaked into transcript!");
    }

    // 3. `instruction.md` stays byte-for-byte untouched.
    assert_eq!(
        fs::read_to_string(agent_paths.instruction()).unwrap(),
        original_instruction
    );
}

// ============================================================================
// 4. Live 4-Harness + Real Forgejo 17.0.0 + Real Landlock End-to-End Proof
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
        sha256: "v030-live-e2e".to_owned(),
        license: program.license().to_owned(),
        entrypoint: entrypoint.to_owned(),
        installed_at: "2026-12-08T00:00:00Z".to_owned(),
        resources: None,
    };
    let rec_json = serde_json::to_string_pretty(&record).unwrap();
    let exe = dest_root.join(entrypoint);
    let _ = fs::set_permissions(&exe, fs::Permissions::from_mode(0o755));
    gewu_multiverse::mode::write_private(dest_root.join("install.json"), rec_json.as_bytes())
        .expect("install.json");
}

fn sse_chat_tool(id: &str, name: &str, args: Value) -> StubReply {
    let c1 = json!({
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
                    "function": { "name": name, "arguments": args.to_string() }
                }]
            },
            "finish_reason": null
        }]
    });
    let c2 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "synthetic-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    });
    StubReply::sse(format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n"))
}

fn sse_chat_final(id: &str, text: &str) -> StubReply {
    let c1 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 2,
        "model": "synthetic-model",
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
        "model": "synthetic-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    });
    StubReply::sse(format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n"))
}

fn sse_codex_tool(id: &str, cmd: &str) -> StubReply {
    let item = json!({
        "type": "function_call",
        "id": format!("fc_{id}"),
        "call_id": format!("call_{id}"),
        "name": "exec_command",
        "namespace": "functions",
        "arguments": json!({"cmd": cmd}).to_string()
    });
    let created = json!({"type": "response.created", "response": {"id": format!("resp_{id}")}});
    let done = json!({"type": "response.output_item.done", "item": item});
    let completed = json!({
        "type": "response.completed",
        "response": {"id": format!("resp_{id}"), "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}
    });
    StubReply::sse(format!(
        "data: {created}\n\ndata: {done}\n\ndata: {completed}\n\ndata: [DONE]\n\n"
    ))
}

fn sse_codex_final(id: &str, text: &str) -> StubReply {
    let created = json!({"type": "response.created", "response": {"id": format!("resp_{id}")}});
    let done = json!({
        "type": "response.output_item.done",
        "item": {"type": "message", "id": format!("msg_{id}"), "role": "assistant", "content": [{"type": "output_text", "text": text}]}
    });
    let completed = json!({
        "type": "response.completed",
        "response": {"id": format!("resp_{id}"), "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}
    });
    StubReply::sse(format!(
        "data: {created}\n\ndata: {done}\n\ndata: {completed}\n\ndata: [DONE]\n\n"
    ))
}

fn wait_until(label: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for: {label}");
}

fn read_status_json(scratch: &Scratch) -> Option<Value> {
    let out = base_cmd(scratch)
        .args(["--status", "--json"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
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

#[test]
#[ignore = "live 4-harness + real Forgejo 17.0.0 + Landlock E2E: set GEWU_FORGEJO_BINARY and GEWU_V030_UNPACKED_ROOT"]
fn live_v030_all_four_harnesses_mid_turn_steer_redirect_workspace_preserve_and_dsh_zero_residue() {
    let unpacked_root = PathBuf::from(
        std::env::var("GEWU_V030_UNPACKED_ROOT")
            .expect("set GEWU_V030_UNPACKED_ROOT=/path/to/unpacked"),
    );

    let step1_cmd = "printf 'KEEP_WS_V030\\n' > ws-keep.txt && sleep 3 && echo STEP1_OK";
    let long_cmd = "sleep 15 && echo SHOULD_NOT_FINISH";

    let matrix: Vec<(Program, &str, Vec<StubReply>)> = vec![
        (
            Program::Dsh,
            "chat-completions",
            vec![
                sse_chat_tool(
                    "dsh1",
                    "bash",
                    json!({"description": "write workspace file and pause", "command": step1_cmd}),
                ),
                sse_chat_final("dsh2", "DSH_STEER_APPLIED_OK"),
                sse_chat_tool(
                    "dsh3",
                    "bash",
                    json!({"description": "long step to redirect", "command": long_cmd}),
                ),
                sse_chat_final("dsh4", "DSH_REDIRECT_FOLLOWUP_OK"),
            ],
        ),
        (
            Program::Pi,
            "chat-completions",
            vec![
                sse_chat_tool("pi1", "bash", json!({"command": step1_cmd})),
                sse_chat_final("pi2", "PI_STEER_APPLIED_OK"),
                sse_chat_tool("pi3", "bash", json!({"command": long_cmd})),
                sse_chat_final("pi4", "PI_REDIRECT_FOLLOWUP_OK"),
            ],
        ),
        (
            Program::Codex,
            "responses",
            vec![
                sse_codex_tool("cx1", step1_cmd),
                sse_codex_final("cx2", "CODEX_STEER_APPLIED_OK"),
                sse_codex_tool("cx3", long_cmd),
                sse_codex_final("cx4", "CODEX_REDIRECT_FOLLOWUP_OK"),
            ],
        ),
        (
            Program::Opencode,
            "chat-completions",
            vec![
                sse_chat_tool("oc1", "shell", json!({"command": step1_cmd})),
                sse_chat_final("oc2", "OPENCODE_STEER_APPLIED_OK"),
                sse_chat_tool("oc3", "shell", json!({"command": long_cmd})),
                sse_chat_final("oc4", "OPENCODE_REDIRECT_FOLLOWUP_OK"),
            ],
        ),
    ];

    for (program, protocol, replies) in matrix {
        eprintln!(
            "\n=== [v0.3.0 Live E2E] Harness: {} {} ===",
            program.id(),
            program.pinned_version()
        );
        let scratch = Scratch::new(&format!("live-{}", program.id()));
        install_forgejo_from_env(&scratch.data());
        stage_unpacked_harness(&scratch.data(), &unpacked_root, program);

        let model = if program == Program::Opencode {
            Stub::start_with_title(replies, sse_chat_final("oc-title", "gewu-title"))
        } else {
            Stub::start(replies)
        };
        let base_url = model.url().trim_end_matches("/chat/completions").to_owned();
        let key_file = scratch.path().join("model.key");
        let inst_file = scratch.path().join("inst.md");
        fs::write(&key_file, "sk-v030-live-e2e\n").unwrap();
        fs::write(&inst_file, "Execute the requested step cleanly.\n").unwrap();

        let mut cfg = base_cmd(&scratch);
        cfg.args([
            "--configure",
            "--accept-terms",
            "--add-role",
            "worker",
            "--agent",
            "worker",
            "--program",
            program.id(),
            "--protocol",
            protocol,
            "--base-url",
            &base_url,
            "--model",
            "synthetic-model",
            "--api-key-file",
            key_file.to_str().unwrap(),
            "--wake-mode",
            "event",
            "--context-mode",
            "self",
            "--instruction-file",
            inst_file.to_str().unwrap(),
        ]);
        if program == Program::Codex {
            cfg.args(["--codex-sandbox", "full-access"]);
        }
        let cfg_out = cfg.output().expect("configure worker");
        assert!(
            cfg_out.status.success(),
            "configure {} failed: {}",
            program.id(),
            String::from_utf8_lossy(&cfg_out.stderr)
        );

        // Configure a second stopped role on DSH iteration to also prove live CLI stopped-role
        // iron law + `--wake` through the real `--headless` daemon!
        let check_sleeper = program == Program::Dsh;
        let sleeper_model = if check_sleeper {
            Some(Stub::start(vec![StubReply::json(
                json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": { "role": "assistant", "content": "SLEEPER_WOKE_OK" }
                    }]
                })
                .to_string(),
            )]))
        } else {
            None
        };
        if let Some(ref sm) = sleeper_model {
            let sm_base = sm.url().trim_end_matches("/chat/completions").to_owned();
            let s_out = base_cmd(&scratch)
                .args([
                    "--configure",
                    "--add-role",
                    "sleeper",
                    "--agent",
                    "sleeper",
                    "--program",
                    "builtin",
                    "--base-url",
                    &sm_base,
                    "--model",
                    "synthetic-model",
                    "--api-key-file",
                    key_file.to_str().unwrap(),
                    "--instruction-file",
                    inst_file.to_str().unwrap(),
                    "--stop-agent",
                    "sleeper",
                ])
                .output()
                .expect("configure sleeper");
            assert!(
                s_out.status.success(),
                "configure sleeper failed: {}",
                String::from_utf8_lossy(&s_out.stderr)
            );
        }

        // Start daemon in idle-warm standby, then wake `worker` explicitly so Forgejo +
        // account provisioning finish before our timing checks begin.
        let stop_out = base_cmd(&scratch)
            .args(["--configure", "--stop-all"])
            .output()
            .expect("stop-all");
        assert!(stop_out.status.success());

        struct DaemonGuard(Option<std::process::Child>);
        impl Drop for DaemonGuard {
            fn drop(&mut self) {
                if let Some(mut c) = self.0.take() {
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(c.id() as i32),
                        nix::sys::signal::Signal::SIGTERM,
                    );
                    let dl = Instant::now() + Duration::from_secs(10);
                    while Instant::now() < dl {
                        if matches!(c.try_wait(), Ok(Some(_))) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        let mut daemon_guard = DaemonGuard(Some(
            base_cmd(&scratch)
                .args(["--headless", "--allow-idle"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn headless daemon"),
        ));

        // Wait until Forgejo is Running and `worker` is provisioned Ready.
        wait_until(
            "daemon Forgejo running & worker ready",
            Duration::from_secs(90),
            || {
                let Some(v) = read_status_json(&scratch) else {
                    return false;
                };
                let fj_ok = v["forgejo"]["state"] == "running";
                let worker_ok = v["agents"].as_array().is_some_and(|arr| {
                    arr.iter()
                        .any(|a| a["name"] == "worker" && a["provisioning"] == "ready")
                });
                fj_ok && worker_ok
            },
        );

        // Stopped-role iron law via live `--control --steer` CLI (on DSH iteration).
        if let Some(ref sm) = sleeper_model {
            let refused = base_cmd(&scratch)
                .args([
                    "--control",
                    "--steer",
                    "sleeper",
                    "--message",
                    "should not wake",
                    "--json",
                ])
                .output()
                .expect("control steer sleeper without wake");
            assert!(
                !refused.status.success(),
                "stopped role must refuse --steer without --wake"
            );
            assert!(
                String::from_utf8_lossy(&refused.stderr).contains("--wake"),
                "stderr: {}",
                String::from_utf8_lossy(&refused.stderr)
            );
            assert_eq!(sm.requests().len(), 0, "stopped role must make 0 LLM calls");

            let woke = base_cmd(&scratch)
                .args([
                    "--control",
                    "--steer",
                    "sleeper",
                    "--message",
                    "WAKE_CANARY_V030",
                    "--wake",
                    "--json",
                ])
                .output()
                .expect("control steer sleeper with --wake");
            assert!(
                woke.status.success(),
                "wake steer failed: {}",
                String::from_utf8_lossy(&woke.stderr)
            );
            let wj: Value = serde_json::from_slice(&woke.stdout).expect("wake json");
            assert_eq!(wj["steer_result"]["delivery"], "woke_and_queued");
            wait_until(
                "sleeper executes woken run",
                Duration::from_secs(30),
                || sm.requests().len() >= 1,
            );
            assert!(
                sm.requests()[0].body.contains("WAKE_CANARY_V030"),
                "woken prompt missing steer marker"
            );
            let _ = base_cmd(&scratch)
                .args(["--control", "--stop-agent", "sleeper"])
                .output();
            eprintln!("  [OK] Stopped-role iron law + --wake verified live");
        }

        // ---- Sub-scenario A: Start `worker` and inject MID-TURN `steer` ----
        let start_w = base_cmd(&scratch)
            .args(["--control", "--start-agent", "worker"])
            .output()
            .expect("start worker");
        assert!(
            start_w.status.success(),
            "start worker failed: {}",
            String::from_utf8_lossy(&start_w.stderr)
        );

        // Wait until Call 1 hits the model (meaning the harness is executing `sleep 3`).
        wait_until(
            &format!("{} Call 1 reaches model", program.id()),
            Duration::from_secs(90),
            || !model.requests().is_empty(),
        );
        // Give harness 450ms to parse tool call and start executing `sleep 3`.
        std::thread::sleep(Duration::from_millis(450));

        // Verify ZERO interactive question tools exposed to the model!
        let call1_body = &model.requests()[0].body;
        for forbidden_tool in [
            "\"ask_user\"",
            "\"request_user_input\"",
            "\"request_permissions\"",
        ] {
            assert!(
                !call1_body.contains(forbidden_tool),
                "{} exposed interactive tool {forbidden_tool}!",
                program.id()
            );
        }

        // For DSH: verify ZERO steer.sock and ZERO dsh-bridge.nonce residue on disk during active turn!
        if program == Program::Dsh {
            let runtime_pid: u32 =
                fs::read_to_string(scratch.state().join("worker/runtime/runtime.pid"))
                    .expect("dsh runtime.pid")
                    .trim()
                    .parse()
                    .expect("pid");
            let rt_dir = std::env::temp_dir().join(format!("gewu-rt-{runtime_pid}-worker"));
            assert!(
                !rt_dir.join("dsh/steer.sock").exists(),
                "DSH steer.sock MUST be unlinked before any turn starts!"
            );
            assert!(
                !rt_dir.join("ro/dsh-bridge.nonce").exists(),
                "DSH dsh-bridge.nonce MUST be unlinked before any turn starts!"
            );
            eprintln!("  [OK] DSH zero-residue verified (no steer.sock / no dsh-bridge.nonce on disk during turn)");
        }

        // Send live mid-turn steer via real `--control --steer` CLI!
        let steer_marker = format!("MID_TURN_PIVOT_{}", program.id().to_uppercase());
        let steer_out = base_cmd(&scratch)
            .args([
                "--control",
                "--steer",
                "worker",
                "--message",
                &steer_marker,
                "--json",
            ])
            .output()
            .expect("control mid-turn steer");
        assert!(
            steer_out.status.success(),
            "{} mid-turn steer CLI failed: {}",
            program.id(),
            String::from_utf8_lossy(&steer_out.stderr)
        );
        let sj: Value = serde_json::from_slice(&steer_out.stdout).expect("steer json");
        assert_eq!(
            sj["steer_result"]["delivery"],
            "injected_mid_turn",
            "{} expected injected_mid_turn, got: {sj}",
            program.id()
        );

        // Wait until Run 1 completes (Call 2 received and run settled).
        wait_until(
            &format!("{} Run 1 settles after mid-turn steer", program.id()),
            Duration::from_secs(60),
            || {
                model.requests().len() >= 2
                    && read_status_json(&scratch).is_some_and(|v| {
                        v["agents"].as_array().is_some_and(|arr| {
                            arr.iter().any(|a| {
                                a["name"] == "worker"
                                    && a["runs_total"].as_u64().unwrap_or(0) >= 1
                                    && a["session_state"] != "running"
                            })
                        })
                    })
            },
        );
        let reqs_after_r1 = model.requests();
        assert!(
            reqs_after_r1[1].body.contains(&steer_marker)
                && reqs_after_r1[1].body.contains("<operator-directive"),
            "{} Call 2 did NOT receive mid-turn steer marker `{steer_marker}`! body={}",
            program.id(),
            &reqs_after_r1[1].body[..reqs_after_r1[1].body.len().min(2000)]
        );

        // Verify `transcript.jsonl` of Run 1 recorded `operator_steer` (`injected_mid_turn`).
        let run1_dir = runs_of(&scratch.state(), "worker")
            .into_iter()
            .next()
            .expect("run1");
        let run1_tr = transcript::read(&run1_dir).expect("run1 transcript");
        assert!(
            run1_tr.records.iter().any(|r| matches!(
                r,
                Record::OperatorSteer { delivery, text, .. }
                if delivery == "injected_mid_turn" && text.contains(&steer_marker)
            )),
            "{} run1 transcript missing injected_mid_turn OperatorSteer record",
            program.id()
        );

        // Verify workspace file `ws-keep.txt` created in Run 1.
        let ws_keep = scratch.config().join("agents/worker/workspace/ws-keep.txt");
        assert_eq!(
            fs::read_to_string(&ws_keep)
                .expect("ws-keep.txt created")
                .trim(),
            "KEEP_WS_V030"
        );
        let runtime_pid_before: u32 =
            fs::read_to_string(scratch.state().join("worker/runtime/runtime.pid"))
                .expect("runtime.pid before redirect")
                .trim()
                .parse()
                .expect("pid before");
        eprintln!(
            "  [OK] {} mid-turn steer reached Call 2 & recorded in transcript (runtime pid={runtime_pid_before})",
            program.id()
        );

        // ---- Sub-scenario B: Launch Run 2 (`sleep 15`), then `redirect`! ----
        let reqs_before_r2 = model.requests().len();
        let queue_trigger = base_cmd(&scratch)
            .args([
                "--control",
                "--steer",
                "worker",
                "--mode",
                "queue",
                "--message",
                "START_RUN2_LONG_STEP",
                "--json",
            ])
            .output()
            .expect("trigger run 2 via queue");
        assert!(queue_trigger.status.success());

        // Wait until Run 2's Call 1 arrives (tool `sleep 15` is now running!).
        wait_until(
            &format!("{} Run 2 Call 1 starts sleep 15", program.id()),
            Duration::from_secs(45),
            || model.requests().len() > reqs_before_r2,
        );
        std::thread::sleep(Duration::from_millis(600));

        let redirect_marker = format!("REDIRECT_PIVOT_{}", program.id().to_uppercase());
        let t_redirect = Instant::now();
        let redir_out = base_cmd(&scratch)
            .args([
                "--control",
                "--steer",
                "worker",
                "--mode",
                "redirect",
                "--message",
                &redirect_marker,
                "--json",
            ])
            .output()
            .expect("control redirect");
        assert!(
            redir_out.status.success(),
            "{} redirect CLI failed: {}",
            program.id(),
            String::from_utf8_lossy(&redir_out.stderr)
        );
        let rj: Value = serde_json::from_slice(&redir_out.stdout).expect("redirect json");
        assert_eq!(
            rj["steer_result"]["delivery"],
            "redirected",
            "{} expected redirected, got: {rj}",
            program.id()
        );

        // Wait until Run 3 (redirected follow-up) hits model and settles!
        let reqs_before_r3 = model.requests().len();
        wait_until(
            &format!("{} Run 3 settles after redirect", program.id()),
            Duration::from_secs(45),
            || {
                model.requests().len() > reqs_before_r3
                    && read_status_json(&scratch).is_some_and(|v| {
                        v["agents"].as_array().is_some_and(|arr| {
                            arr.iter().any(|a| {
                                a["name"] == "worker"
                                    && a["runs_total"].as_u64().unwrap_or(0) >= 3
                                    && a["session_state"] != "running"
                            })
                        })
                    })
            },
        );
        let redirect_elapsed = t_redirect.elapsed();
        assert!(
            redirect_elapsed < Duration::from_secs(12),
            "{} redirect took {:?} (should abort 15s sleep far faster!)",
            program.id(),
            redirect_elapsed
        );

        // 1. Workspace file `ws-keep.txt` MUST still exist untouched!
        assert_eq!(
            fs::read_to_string(&ws_keep)
                .expect("ws-keep.txt preserved")
                .trim(),
            "KEEP_WS_V030",
            "{} redirect damaged workspace file!",
            program.id()
        );

        // 2. Run 3 Call 1 received `redirect_marker` + preserved-workspace notice!
        let final_reqs = model.requests();
        let r3_body = &final_reqs.last().expect("run 3 req").body;
        assert!(
            r3_body.contains(&redirect_marker)
                && r3_body.contains("existing workspace edits were preserved"),
            "{} Run 3 missing redirect marker or workspace notice",
            program.id()
        );

        // 3. Run 2 ended cleanly with `outcome == "stopped"` (not `failed`)!
        let all_runs = runs_of(&scratch.state(), "worker");
        assert!(
            all_runs.len() >= 3,
            "expected >=3 runs, got {}",
            all_runs.len()
        );
        let run2_term = transcript::terminal_record(&all_runs[1]).expect("run2 terminal");
        assert!(
            matches!(run2_term, Record::RunFinished { ref outcome, .. } if outcome == "stopped"),
            "{} Run 2 expected stopped outcome, got: {run2_term:?}",
            program.id()
        );

        // 4. Resident runtime stayed warm (exact same PID before and after redirect)!
        let runtime_pid_after: u32 =
            fs::read_to_string(scratch.state().join("worker/runtime/runtime.pid"))
                .expect("runtime.pid after redirect")
                .trim()
                .parse()
                .expect("pid after");
        assert_eq!(
            runtime_pid_after,
            runtime_pid_before,
            "{} resident runtime unexpectedly recycled on redirect!",
            program.id()
        );
        eprintln!(
            "  [OK] {} redirect aborted 15s sleep & completed Run 3 in {:.2}s, workspace preserved, warm runtime PID {runtime_pid_after} reused!",
            program.id(),
            redirect_elapsed.as_secs_f64()
        );

        // Clean daemon shutdown.
        let mut daemon = daemon_guard.0.take().expect("daemon");
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(daemon.id() as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
        wait_until("daemon exits cleanly", Duration::from_secs(20), || {
            daemon.try_wait().ok().flatten().is_some()
        });
    }
}
