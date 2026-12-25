<div align="center">

<img src="docs/assets/hero-banner.jpg" alt="gewu-multiverse — Define long-lived AI roles, not one-off tasks" width="100%" />

<br />

# gewu-multiverse

**Define long-lived AI roles, not one-off tasks.**<br />
A private local GitHub (bundled loopback Forgejo) + a Landlock-confined team of AI role agents—shipped in **one Linux binary**.

[![Release](https://img.shields.io/github/v/release/Callo42/gewu-multiverse?style=flat-square&label=release&color=fb923c)](https://github.com/Callo42/gewu-multiverse/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Linux%20x86__64-0f172a?style=flat-square&logo=linux&logoColor=white)](https://github.com/Callo42/gewu-multiverse/releases/latest)
[![Confinement](https://img.shields.io/badge/sandbox-Linux%20Landlock-22d3ee?style=flat-square)](docs/agent-execution.md)
[![Reproducible](https://img.shields.io/badge/supply%20chain-dual--runner%20reproducible-4ade80?style=flat-square)](.github/workflows/release.yml)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-94a3b8?style=flat-square)](LICENSE-MIT)

[**English**](README.md) · [**简体中文**](README.zh-CN.md) · [Why Role-Defined?](#chat-threads-drift-role-teams-compound) · [4 Native Harnesses](#four-pinned-open-source-harnesses--opt-in-vision) · [Mid-Run Steer](#agile-mid-run-steering) · [Quick Start](#quick-start) · [Security](#security-boundaries--supply-chain) · [Docs](#engineering-documentation)

</div>

```sh
curl -fsSL https://raw.githubusercontent.com/Callo42/gewu-multiverse/main/install.sh | sh
```

---

## Live Terminal Workbench

<div align="center">
  <img src="docs/assets/tui-board.svg" alt="gewu-multiverse live terminal board with Forgejo 17.0.0 wired to pm, coder, reviewer and mid-run steer composer" width="100%" />
</div>

- **One live topology screen:** Bundled Forgejo `17.0.0` (`127.0.0.1` only) sits at the top, continuously wired to every role card (`pm`, `coder`, `reviewer`, `ops`, ...) with real-time tool activity, run history marks, and repository events.
- **Auto-attaching TUI + `--headless` server:** Run `gewu-multiverse --headless` under `systemd` or in the background; opening `gewu-multiverse` automatically attaches over its authenticated Unix socket (`q` detaches cleanly without interrupting runs; `Q` stops the daemon).
- **Single-key mid-run steering (`g`):** Intervene directly inside an active harness turn (`steer`), enqueue follow-up directives (`queue`), or interrupt-and-pivot while preserving `workspace/` edits (`redirect`).

---

## Chat Threads Drift. Role Teams Compound.

Single-agent CLIs are built around one human babysitting one task inside one ever-growing chat thread. As context balloons, instructions decay, responsibilities blur, and multi-agent workflows degenerate into copy-paste glue.

`gewu-multiverse` replaces ad-hoc chat threads with **persistent roles coordinating around one local GitHub source of truth**:

| Dimension | Traditional Task-Bound Agent CLIs | `gewu-multiverse` Role-Defined Workbench |
| :--- | :--- | :--- |
| **Coordination state** | Long, drifting chat history & hidden memory | **Loopback Forgejo `17.0.0`** (repos, issues, branches, PRs, reviews) |
| **Context lifecycle** | Accumulates until compaction loses constraints | **Stateless per-wake closure** (fresh ephemeral session every wake) |
| **Team separation** | Shared shell, shared tokens, blurred duties | **1 role = 1 Forgejo account (`gewu-<role>`) + 1 Landlock sandbox** |
| **Code review & merge** | Same agent can rubber-stamp its own diff | **Supervisor hard-blocks self-review and unapproved/stale self-merge** |
| **Mid-run intervention** | Kill process, edit prompt, lose warm state | **Unified `steer` / `queue` / `redirect`** across TUI (`g`) and CLI |
| **Idle cost** | Background polling or wasted heartbeats | **Instant local HMAC webhooks (`hybrid`/`event`); stopped roles = 0 calls** |

<br />

<div align="center">
  <img src="docs/assets/architecture-flow.jpg" alt="gewu-multiverse two-layer daemon architecture and 4-step stateless per-wake closure" width="100%" />
</div>

### How Every Wakeup Works (Stateless Closure)

1. **Wake Trigger (`hybrid` | `event` | `periodic`):** Instant loopback Forgejo HMAC-SHA256 webhooks (with delivery deduplication, debounce, cooldown, and anti-echo) plus a `300s` fallback check. **Stopped roles (`desired = "stopped"`) are strictly silent: `0` wakes and `0` model calls.**
2. **Mechanical `<environment-snapshot>`:** Before calling any model, the supervisor assembles a deterministic snapshot—wake cause, local Git branch/dirty status, assigned open issues, the role's own open PRs, optional team views (`unassigned_issues`, `open_pulls`), and optional sandboxed `hydrate_cmd` output.
3. **Fresh Ephemeral Session on a Warm `HarnessRuntime`:** Dispatches a brand-new session against the role's `instruction.md`, `skills/`, and `mcp.json` inside its dedicated Landlock-confined resident runtime (recycling automatically after `runtime_idle_secs`, default `300s`)—fast warm execution with **zero cross-round chat carryover**.
4. **Objective Action Ledger:** Outcomes (`✓ succeeded`, `∅ no_work`, `⚠ warned`, `⊘ refused`, `✗ failed`) are classified from objective supervisor facts—verified Git pushes, Forgejo MCP writes, and shell exit witnesses—identically across English and Chinese prompts.

---

## Core Capabilities

### Four Pinned Open-Source Harnesses + Opt-In Vision

Mix and match the right open-source harness per role while keeping a single supervision, confinement, steering, and credential model:

| Program ID | Pinned Version | Protocols | Resident Mode | Multimodal `vision = true` |
| :--- | :--- | :--- | :--- | :--- |
| **`dsh`** *(fresh default)* | `0.2.2-rc.5` | Chat Completions, Responses, Anthropic Messages | `dsh --profile sdk` | MCP `image` + local image read (Landlock-bounded `10 MiB` / `8` / `24 MiB` store) |
| **`pi`** | `1.8.0` | Chat Completions, Responses, Anthropic Messages | `pi --mode rpc --no-session` | MCP `image` + local `read` (`["text", "image"]`) |
| **`codex`** | `0.174.0` | Responses (auto-bridged for plain function endpoints) | `codex app-server` | MCP `image` + local `view_image` (`input_modalities`) |
| **`opencode`** | `2.4.5` | Chat Completions, Responses, Anthropic Messages | `opencode serve` | MCP `image` + local `read` (`attachment` + `modalities`) |
| **`built-in`** *(legacy)* | Frozen | Chat Completions | One-shot supervisor loop | Text-only (`vision = true` refused cleanly) |

- **Opt-in multimodal image input (`vision = false` by default):** Enable globally at `[endpoint]` (inherited by new native roles) or per role at `[agents.provider]`, via CLI `--configure [--agent <role>] --vision` / `--no-vision`, or via `←→` on `image input: off / on` directly below `model` on the TUI Model screen (`m`). When `vision = false`, all four harnesses explicitly lock to `["text"]` so text-only endpoints never receive stray images.
- **Live `32×32` PNG vision probe:** When `vision = true`, pressing `t` in the TUI or passing `--configure --test-model` sends a real 99-byte `32×32` PNG over the configured protocol (`chat-completions`, `responses`, or `anthropic-messages`), verifying `vision verified` on HTTP 200 and giving actionable guidance on HTTP 400/422.
- **Lossless redacted event stream:** `transcript.jsonl` stays compact and text-only, while `native-events.jsonl` preserves complete redacted raw harness JSON lines verbatim.

### Agile Mid-Run Steering

Guide live agents without stopping Forgejo, rewriting `instruction.md`, or polluting future rounds:

| Mode | TUI (`g` then `Tab`) / CLI (`--mode`) | Behavior |
| :--- | :--- | :--- |
| **`steer`** *(default)* | `gewu-multiverse --control --steer coder --message "..."` | Injects a one-shot `<operator-directive>` directly into the active resident turn before the next model step (falls back to the durable queue if idle). |
| **`queue`** | `gewu-multiverse --control --steer coder --mode queue --message "..."` | Persists in `<state-dir>/<role>/steers/` (`0700`/`0600`, `O_NOFOLLOW`, up to 16 items / 16 KiB each) and launches immediately after the active turn finishes. |
| **`redirect`** | `gewu-multiverse --control --steer coder --mode redirect --message "..."` | Prioritizes at the front of the queue, gracefully interrupts the active turn while **preserving all `workspace/` edits and the warm runtime**, and relaunches immediately. |

Stopped roles refuse steers by default unless explicitly woken (`--wake` on CLI or `y` confirmation in TUI). Unapplied queued steers automatically restore if a launch is cancelled or times out before prompt delivery.

### Tiered Internal GitHub Governance

Every role starts with least privilege and no raw Forgejo token in its shell (Git pushes authenticate through a supervisor-owned loopback `GitProxy`):

- **Base (every role):** List assigned issues, paginated UTF-8-safe issue/PR reading, comment, list/open/update own PRs, push branches to `team/*` clones (bounded to 8 writes per run by default, configurable `1..64`).
- **`triage = true`:** List, create, update, assign, label, close, and reopen team issues.
- **`review = true`:** List open PRs, stream-read bounded diffs, and submit formal `APPROVED` / `REQUEST_CHANGES` / `COMMENT` reviews (**supervisor verifies live identity and hard-blocks self-review**).
- **`maintain = true`:** Merge approved non-own PRs (**supervisor hard-blocks self-merge and enforces a current, non-stale, non-dismissed approval pinned to `head_commit_id` with zero unresolved `REQUEST_CHANGES`**) and create private `team/*` repositories. Repository deletion and org admin remain human `owner`-only.

---

## Quick Start

### 1. Install (Linux `x86_64`, glibc 2.39+)

```sh
# Standard one-line install (bundles GPG-verified Forgejo 17.0.0 + default DeepSeek Harness):
curl -fsSL https://raw.githubusercontent.com/Callo42/gewu-multiverse/main/install.sh | sh

# Choose specific native agent programs:
sh install.sh --harness dsh,pi,codex,opencode

# Air-gapped / offline install from a downloaded release archive (zero network calls):
sh install.sh --tarball ./gewu-multiverse-*-x86_64-linux.tar.gz \
  --checksum ./gewu-multiverse-*-x86_64-linux.tar.gz.sha256 \
  --harness none
```

`--harness none` installs no native agent program: a new agent still starts as DeepSeek Harness, which is not installed until you install it from the Program screen (`p` → `i`) or switch the agent to another installed program or the legacy built-in engine. DeepSeek Harness (`dsh 0.2.2-rc.5`) requires Node.js `24.9+` and npm `11.16.0+` (`npm ci --ignore-scripts` + selective rebuild of only the 3 reviewed native helpers).

Build from source (Rust `1.85+`):

```sh
cargo install --git https://github.com/Callo42/gewu-multiverse
```

### 2. Interactive Terminal Board

```sh
gewu-multiverse          # launches TUI (or auto-attaches if --headless is already running)
gewu-multiverse --demo   # instant scripted preview without starting Forgejo
```

1. Accept host confinement terms (`y`), configure your model endpoint (toggle `image input` with `←→` under `model` for multimodal endpoints; press `t` to test), and create your initial agents.
2. Select any role card (`←→`), press `⏎` → `e` to write its `instruction.md`, `p` to switch or install harnesses, `s` to start/stop, `g` to steer live, `f` for local Forgejo web login/password reset, and `?` for the complete key map.

### 3. Headless Daemon & Server Automation (`systemd` / CI)

```sh
# 1. Configure roles non-interactively (secrets are read only from files or stdin, never argv):
gewu-multiverse --configure \
  --accept-terms \
  --add-role coder \
  --agent coder \
  --program dsh \
  --wake-mode hybrid \
  --context-mode self \
  --base-url https://api.example.com/v1 \
  --model your-model-id \
  --vision \
  --api-key-file /run/secrets/model.key \
  --instruction-file ./coder.md \
  --test-model

# 2. Add a reviewer with review + merge authority and a role-scoped external secret:
gewu-multiverse --configure \
  --add-role reviewer \
  --agent reviewer \
  --allow-review \
  --allow-maintain \
  --context-view open_pulls \
  --secret-env-file WEBHOOK_TOKEN=/run/secrets/external.token

# 3. Run foreground daemon (or `--allow-idle` for zero-LLM-call warm Forgejo standby):
gewu-multiverse --configure --start-all
gewu-multiverse --headless

# 4. Steer, inspect, and control live roles without restarting Forgejo:
gewu-multiverse --control --steer coder --message "Prioritize PR #42" --json
gewu-multiverse --control --steer coder --mode redirect --message "Hotfix issue #19"
gewu-multiverse --status --json
```

### 4. Team Configuration Layout

```text
~/.config/gewu-multiverse/
├── multiverse.toml          # Team topology, wake modes, context views, permissions & vision
├── credentials.toml         # Mode 0600: model keys, Forgejo tokens, per-role external secrets
└── agents/
    ├── pm/                  # instruction.md · skills/ · mcp.json · workspace/ (Landlock writable)
    ├── coder/
    └── reviewer/
```

<details>
<summary><strong>View complete 4-role <code>multiverse.toml</code> example</strong></summary>

```toml
terms_acknowledged = true
terms_version = 2
default_harness = "dsh"
wake_mode = "hybrid"          # periodic | event | hybrid
default_context = "self"      # none | self
runtime_idle_secs = 300

[endpoint]
base_url = "https://api.example.com/v1"
protocol = "chat-completions"
model = "your-model-id"
vision = false                # set true (or override per agent) for multimodal models
max_turns = 24

[[agents]]
name = "pm"
desired = "started"
harness = "dsh"
wake_mode = "hybrid"
[agents.context]
mode = "self"
views = ["unassigned_issues", "open_pulls"]
[agents.permissions]
triage = true

[[agents]]
name = "coder"
desired = "started"
harness = "codex"
wake_mode = "event"
[agents.provider]
protocol = "responses"
base_url = "https://api.example.com/v1"
model = "your-coding-vision-model"
vision = true

[[agents]]
name = "reviewer"
desired = "started"
harness = "opencode"
wake_mode = "event"
[agents.context]
mode = "self"
views = ["open_pulls"]
[agents.permissions]
review = true
maintain = true               # merges approved non-own PRs; self-review & self-merge hard-blocked

[[agents]]
name = "ops"
desired = "stopped"           # strictly 0 wakes and 0 model calls while stopped
harness = "pi"
wake_mode = "hybrid"
wake_interval_secs = 600
workspace_access = "read-only"  # optional: read-write (default) | read-only
tool_profile = "mcp-only"       # optional: default | mcp-only (implies read-only)
[agents.context]
mode = "self"
hydrate_cmd = "python3 scripts/check_alerts.py --summary"  # runs inside same Landlock sandbox
[agents.env]
SERVICE_ENV = "staging"       # paired with 0600 [agent_env_secrets.ops] in credentials.toml
```

</details>

---

## Security Boundaries & Supply Chain

- **Verified kernel Landlock sandbox (not a VM/container):** Runs as your local OS user under `#![forbid(unsafe_code)]`. Landlock is claimed only after a live child probe proves enforcement, opening writable grants (`workspace/` plus isolated per-role runtime leaf directories under a non-writable parent) component-by-component with `O_NOFOLLOW` so symlinks can never escape to `$HOME`, `credentials.toml`, `headless.sock.cookie`, Forgejo data, `/run/user/*`, `/dev/shm`, or sibling workspaces. Automatically enables `Scope::Signal` and `Scope::AbstractUnixSocket` on Linux kernels with Landlock ABI v6+ (on older Landlock kernels, filesystem confinement still applies, while same-UID signal isolation is not enforced by Landlock and `/proc` visibility follows host `hidepid` / Yama `ptrace_scope` settings; opt-in `GEWU_CONFINEMENT=bwrap` or `unshare` is also supported).
- **Capability-authenticated IPC & zero secrets in `argv`/logs:** Every supervisor channel (`headless.sock`, `runtime.sock`, `mcp.sock`, loopback `GitProxy`) enforces `SO_PEERCRED` and/or a 256-bit `0600` cookie or per-instance proxy credential. `mcp.json` forbids `${SECRET}` interpolation in `command`/`args`/`url` (allowing only `env` and HTTP `headers`). All logs, transcripts, and `native-events.jsonl` scrub raw, JSON-escaped, URL-percent-encoded, and Base64 secret forms via unified `Secret::redaction_patterns()`.
- **Universal zero-key model transport:** Every native harness and protocol uses a supervisor-owned loopback `ModelProxy`. Only a fresh random proxy token reaches mode-0600 harness files; the upstream key stays in supervisor memory, is injected only on the fixed upstream hop, and is never exposed through redirects or the confined environment.
- **Cross-turn isolation & anti-spin scheduling:** DSH disk persistence is disabled and runtime scratch/session trees are scrubbed before and after every turn with symlink-safe `O_NOFOLLOW` cleanup. Optional `workspace_access = "read-only"` and `tool_profile = "mcp-only"` add kernel-enforced workspace and local-tool restrictions. Failures always back off exponentially, while repeated no-progress autonomous runs slow down and event-only roles park until fresh work arrives.
- **Loopback-only Forgejo & byte-identical reproducible releases:** Forgejo binds exclusively to `127.0.0.1` with zero external port or cloud dependency. Official releases build across two independent clean runners at distinct filesystem paths (`ci/verify-reproducible.sh --self-test`) and verify bundled Forgejo `17.0.0` against both its pinned SHA-256 and upstream PGP signing key.

---

## Compatibility, File Map & Uninstall

Upgrading from earlier `multiverse.toml` installations is **non-breaking**: existing files keep their prior engine, schedule, `vision = false`, `workspace_access = "read-write"`, and `tool_profile = "default"` when those fields are absent (`sh install.sh <tag>` pins or rolls back to any published release deterministically). Invalid hardening values fail closed instead of silently becoming writable.

| Purpose | Default Path (relocatable via `--config-dir` / `--state-dir` / `--data-dir`) |
| :--- | :--- |
| Executable | `~/.local/bin/gewu-multiverse` |
| Team & role config / `0600` secrets | `~/.config/gewu-multiverse/{multiverse.toml,credentials.toml}` |
| Per-role files & workspace | `~/.config/gewu-multiverse/agents/<role>/{instruction.md,skills/,mcp.json,workspace/}` |
| Run records, transcripts & control socket | `~/.local/state/gewu-multiverse/` |
| Bundled Forgejo & pinned harnesses | `~/.local/share/gewu-multiverse/{forgejo,harnesses}/` |

Uninstall completely: `rm -f ~/.local/bin/gewu-multiverse && rm -rf ~/.config/gewu-multiverse ~/.local/state/gewu-multiverse ~/.local/share/gewu-multiverse`

---

## Engineering Documentation

- [docs/native-programs.md](docs/native-programs.md) — Pinned harnesses (`dsh`, `pi`, `codex`, `opencode`), per-role `HarnessRuntime`, steering bridges, and multimodal `vision` wiring
- [docs/engine.md](docs/engine.md) — Engine lifecycle, wake scheduling, headless daemon, `pidfd`/`memfd` process ownership, and crash recovery
- [docs/agent-execution.md](docs/agent-execution.md) — Landlock confinement ruleset, run directory layout, and objective outcome classification
- [docs/forgejo.md](docs/forgejo.md) — Bundled Forgejo `17.0.0` provisioning, tiered MCP tools, and loopback Git authentication
- [docs/board.md](docs/board.md) — Terminal UI layout geometry (`72×18`–`200×60`), colour palette, keybindings, and status vocabulary

## License

Dual-licensed under either [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT), at your option.
