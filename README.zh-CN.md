<div align="center">

<img src="docs/assets/hero-banner.jpg" alt="gewu-multiverse — 定义长期运转的 AI 角色，而非一次性任务" width="100%" />

<br />

# gewu-multiverse

**定义长期运转的 AI 角色，而非一次性任务。**<br />
团队私有的本机内部 GitHub（内置仅监听本机的 Forgejo）+ Landlock 内核沙盒隔离的自定义 AI 角色团队——**全部浓缩在单个 Linux 二进制中**。

[![Release](https://img.shields.io/github/v/release/Callo42/gewu-multiverse?style=flat-square&label=release&color=fb923c)](https://github.com/Callo42/gewu-multiverse/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Linux%20x86__64-0f172a?style=flat-square&logo=linux&logoColor=white)](https://github.com/Callo42/gewu-multiverse/releases/latest)
[![Confinement](https://img.shields.io/badge/sandbox-Linux%20Landlock-22d3ee?style=flat-square)](docs/agent-execution.md)
[![Reproducible](https://img.shields.io/badge/supply%20chain-dual--runner%20reproducible-4ade80?style=flat-square)](.github/workflows/release.yml)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-94a3b8?style=flat-square)](LICENSE-MIT)

[**English**](README.md) · [**简体中文**](README.zh-CN.md) · [为什么定义角色？](#长对话终会漂移角色团队持续复利) · [四款锁定开源引擎](#四款锁定开源引擎与按需多模态看图) · [运行中敏捷 Steer](#运行中敏捷引导steer) · [60 秒快速上手](#60-秒快速上手) · [安全与供应链](#安全隔离边界与可复现供应链) · [工程文档](#深入工程文档)

</div>

```sh
curl -fsSL https://raw.githubusercontent.com/Callo42/gewu-multiverse/main/install.sh | sh
```

---

## 实时终端工作台

<div align="center">
  <img src="docs/assets/tui-board.svg" alt="gewu-multiverse 实时终端看板：Forgejo 17.0.0 连接 pm、coder、reviewer 角色卡片与底部实时 steer 输入栏" width="100%" />
</div>

- **一屏掌控全局拓扑：** 顶部是内置 Forgejo `17.0.0`（严格绑定 `127.0.0.1`），通过连续总线实时连接每一张角色卡片（`pm`、`coder`、`reviewer`、`ops`……），直观呈现工具执行耗时、历史运行结果标记与最新仓库动态。
- **TUI 自动附着 + `--headless` 后台服务：** 支持以 `systemd` 或后台方式常驻运行 `gewu-multiverse --headless`；直接执行 `gewu-multiverse` 会通过受 Cookie 保护的私有 Unix Socket **自动附着**为实时控制台（按 `q` 仅退出界面、不中断后台运行；按 `Q` 停止守护进程）。
- **单键运行中实时引导（`g`）：** 无需停机或改写长期 `instruction.md`，一键向正在执行的轮次实时注入指令（`steer`）、排入下一轮队列（`queue`），或保留 `workspace/` 改动立即中断转向（`redirect`）。

---

## 长对话终会漂移，角色团队持续复利

传统单 Agent CLI 围绕“人类守着一个越来越长的聊天窗口推一次任务”而建。随着上下文膨胀，指令约束不断衰减、职责边界模糊，多角色协作最终退化为手工复制粘贴。

`gewu-multiverse` 用 **“唯一本机 GitHub 事实源 + 职责清晰的隔离角色团队”** 重构协作范式：

| 维度 | 传统任务型单 Agent CLI | `gewu-multiverse` 角色定义型多代理工作台 |
| :--- | :--- | :--- |
| **协作事实源** | 不断膨胀漂移的聊天记录与隐式记忆 | **本机内置 Forgejo `17.0.0`**（仓库、Issue、分支、PR、正式评审） |
| **上下文生命周期** | 越滚越长，压缩后频繁遗忘早期红线 | **单轮无状态完备闭包**（每次唤醒均为全新临时 Session，跨轮零历史污染） |
| **团队权限隔离** | 共用宿主目录与凭据，职责混杂 | **1 个角色 = 1 个独立 Forgejo 账号（`gewu-<role>`）+ 1 套独占 Landlock 沙盒** |
| **代码评审与合入** | 同一 Agent 可自写自审自合 | **Supervisor 层核验实时身份，硬拦截自审与未过审/过期 SHA 的自合** |
| **运行中人工介入** | 强杀进程、改提示词重跑，丢失热状态 | **TUI（`g`）与 CLI 统一 `steer` / `queue` / `redirect` 原语** |
| **空闲待命成本** | 后台盲轮询或无效心跳消耗 Token | **本机 HMAC Webhook 即时事件驱动（`hybrid`/`event`）；停止角色严格 0 调用** |

<br />

<div align="center">
  <img src="docs/assets/architecture-flow.jpg" alt="gewu-multiverse 双层守护架构与四步无状态唤醒闭环" width="100%" />
</div>

### 每次唤醒如何运转（四步无状态闭环）

1. **按需唤醒触发（`hybrid` | `event` | `periodic`）：** 全新安装默认 `hybrid`（内置 Forgejo 本机 HMAC-SHA256 Webhook，具备投递去重、防抖、冷却限频与防回声 + `300s` 兜底巡检）。**处于 `desired = "stopped"` 的角色在任何模式下绝对静默：`0` 次唤醒、`0` 次模型调用。**
2. **机械构建 `<environment-snapshot>`：** 调用模型前，Supervisor 确定性拼接当前唤醒原因、本地 Git 分支与工作区状态、指派给该角色的开放 Issue、该角色自己的开放 PR、按需订阅的团队视图（`unassigned_issues` / `open_pulls`）以及同沙盒 `hydrate_cmd` 输出。
3. **热驻 `HarnessRuntime` 上的全新临时 Session：** 每个角色在自身 Landlock 沙盒内独占一套热驻运行时（空闲超 `runtime_idle_secs` 默认 `300s` 自动回收），每次唤醒在其上开启全新临时 Session 执行 `instruction.md`、`skills/` 与 `mcp.json`——兼具热启动速度与**跨轮零聊天残留**。
4. **客观动作账本判定终态：** 完全依据 Supervisor 客观账本（经核验的 Git 推送、Forgejo MCP 写入与 Shell 退出状态见证，中英文 Prompt 一视同仁）判定 `✓ succeeded`、`∅ no_work`、`⚠ warned`、`⊘ refused` 或 `✗ failed`，随后销毁临时 Session。

---

## 核心能力矩阵

### 四款锁定开源引擎与按需多模态看图

按角色职责自由选用最合适的开源执行引擎，同时共享同一套沙盒隔离、权限治理、运行中引导与凭据脱敏底座：

| 引擎 ID | 锁定版本 | 支持协议 | 常驻运行模式 | 开启 `vision = true` 多模态能力 |
| :--- | :--- | :--- | :--- | :--- |
| **`dsh`** *(新装默认)* | `0.2.2-rc.5` | Chat Completions、Responses、Anthropic Messages | `dsh --profile sdk` | 外部 MCP `image` + 工作区本地读图（Landlock 有界附件库 `10 MiB` / `8` 张 / `24 MiB`） |
| **`pi`** | `1.8.0` | Chat Completions、Responses、Anthropic Messages | `pi --mode rpc --no-session` | 外部 MCP `image` + 工作区本地 `read`（`["text", "image"]`） |
| **`codex`** | `0.174.0` | Responses（自动桥接普通 Function 接口） | `codex app-server` | 外部 MCP `image` + 工作区本地 `view_image`（`input_modalities`） |
| **`opencode`** | `2.4.5` | Chat Completions、Responses、Anthropic Messages | `opencode serve` | 外部 MCP `image` + 工作区本地 `read`（`attachment` + `modalities`） |
| **`built-in`** *(兼容保留)* | 冻结维护 | Chat Completions | 单轮内置监督循环 | 仅纯文本（显式拒绝开启 `vision = true`） |

- **按需开启图像输入（默认 `vision = false`）：** 支持在全局 `[endpoint]`（新创建的原生角色自动继承）或单角色 `[agents.provider]` 开启；支持 CLI `--configure [--agent <role>] --vision` / `--no-vision`，或在 TUI 模型配置页（按 `m`）的 `model` 正下方用 `←→` 直接切换 `image input: off / on`。当 `vision = false` 时，四款引擎全部显式锁死 `["text"]`，杜绝向纯文本模型误发图片。
- **跨协议真实 `32×32` PNG 连通探针：** 开启 `vision = true` 时，TUI 按 `t` 或 CLI `--configure --test-model` 会按当前协议（`chat-completions` / `responses` / `anthropic-messages`）实发一张合法 99 字节 `32×32` PNG；HTTP 200 回显 `vision verified`，遇到不支持看图的纯文本接口立刻给出清晰提示。
- **无损脱敏事件流：** `transcript.jsonl` 保持精简纯文本回放；`native-events.jsonl` 经统一密钥脱敏后原样无损留存完整 Harness 原始事件行。

### 运行中敏捷引导（Steer）

不停 Forgejo、不污染 `instruction.md`，随时对运行中的角色精准纠偏：

| 模式 | TUI（按 `g` 后 `Tab` 切换）/ CLI（`--mode`） | 行为语义 |
| :--- | :--- | :--- |
| **`steer`** *(默认)* | `gewu-multiverse --control --steer coder --message "..."` | 向当前正在执行的常驻轮次直接注入一次性 `<operator-directive>`，下一模型步立即生效（若空闲则自动转入持久队列）。 |
| **`queue`** | `gewu-multiverse --control --steer coder --mode queue --message "..."` | 持久化写入 `<state-dir>/<role>/steers/`（`0700`/`0600`，`O_NOFOLLOW`，上限 16 条 / 单条 16 KiB），当前轮结束后零延迟立即启动下一轮。 |
| **`redirect`** | `gewu-multiverse --control --steer coder --mode redirect --message "..."` | 置顶入队并优雅中断当前轮次，**完整保留 `workspace/` 已有代码改动与热驻运行时**，立即携带新指令重开一轮。 |

停机角色（`desired = "stopped"`）默认拒绝引导，除非显式传 `--wake`（或 TUI 按 `y` 确认唤醒）。若启动前取消或超时未送达模型，已出队指令会自动恢复回队列。

### 内部 GitHub 分层权限治理

所有角色默认遵循最小权限原则，且沙盒 Shell 内不暴露原始 Forgejo Token（Git 推送统一经由 Supervisor 持有的本地受认证 `GitProxy` 完成）：

- **基础权限（默认）：** 查看指派给自己的开放 Issue、UTF-8 边界安全分页读取 Issue/PR、发表评论、查看/发起/更新自己的 PR、向 `team/*` 克隆仓推送分支（默认每轮最多 8 次写操作，可在 `1..64` 间配置）。
- **`triage = true`：** 列举、新建、编辑、指派、打标签、关闭与重开团队 Issue。
- **`review = true`：** 列举开放 PR、流式限长读取 Diff、提交正式评审（**Supervisor 层实时校验身份并硬拦截自审**）。
- **`maintain = true`：** 合入已过审的他人 PR（**Supervisor 硬拦截自合，并强制校验绑定当前 `head_commit_id` 且未失效/未驳回的他人 `APPROVED` 评审、且零未解 `REQUEST_CHANGES`**）以及在 `team/` 下创建私有仓库。删库与组织管理权限永久仅归人类 `owner`。

---

## 60 秒快速上手

### 1. 安装（Linux `x86_64`，glibc 2.39+）

```sh
# 标准一行安装（内置经上游 GPG 验签的 Forgejo 17.0.0 + 默认安装 DeepSeek Harness）：
curl -fsSL https://raw.githubusercontent.com/Callo42/gewu-multiverse/main/install.sh | sh

# 按需同时安装多款原生开源引擎：
sh install.sh --harness dsh,pi,codex,opencode

# 离线 / 内网隔离环境直接从发布压缩包安装（零外网请求）：
sh install.sh --tarball ./gewu-multiverse-*-x86_64-linux.tar.gz \
  --checksum ./gewu-multiverse-*-x86_64-linux.tar.gz.sha256 \
  --harness none
```

`--harness none` 不预装原生引擎（全新安装新建角色仍默认指向 DeepSeek Harness，可在 TUI 按 `p` → `i` 安装或切换为其他引擎）。DeepSeek Harness（`dsh 0.2.2-rc.5`）需 Node.js `24.9+` 与 npm `11.16.0+`，安装时强制执行 `npm ci --ignore-scripts` 并仅对经审查的 3 个原生辅助包执行显式编译。

源码编译安装（Rust `1.85+`）：

```sh
cargo install --git https://github.com/Callo42/gewu-multiverse
```

### 2. 交互式终端看板

```sh
gewu-multiverse          # 启动看板（若后台已有 --headless 运行则自动附着）
gewu-multiverse --demo   # 零依赖脚本演示模式（无需启动真实 Forgejo）
```

1. 首次启动确认本机隔离说明（`y`），配置模型接口与密钥（多模态模型可在 `model` 下方按 `←→` 开启 `image input`，按 `t` 实测连通），创建初始角色。
2. 用 `←→` 选中角色卡片，按 `⏎` → `e` 编写职责说明 `instruction.md`；按 `p` 切换或安装引擎，按 `s` 启停角色，按 `g` 实时引导，按 `f` 查看本机 Forgejo 网页地址与重置管理员密码，按 `?` 查看全部快捷键。

### 3. 无头守护与服务器自动化（`systemd` / CI）

```sh
# 1. 非交互初始化配置（密钥仅从文件或 stdin 读取，严禁出现在命令行参数中）：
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

# 2. 添加拥有评审与合入权限的 reviewer 角色并挂载角色级外部密钥：
gewu-multiverse --configure \
  --add-role reviewer \
  --agent reviewer \
  --allow-review \
  --allow-maintain \
  --context-view open_pulls \
  --secret-env-file WEBHOOK_TOKEN=/run/secrets/external.token

# 3. 启动前台守护进程（或加 `--allow-idle` 进入零模型调用热备待命）：
gewu-multiverse --configure --start-all
gewu-multiverse --headless

# 4. 在线引导与只读巡检（无需重启 Forgejo，不抢占守护进程锁）：
gewu-multiverse --control --steer coder --message "优先处理 PR #42" --json
gewu-multiverse --control --steer coder --mode redirect --message "立即转去热修 #19"
gewu-multiverse --status --json
```

### 4. 团队目录结构与完整配置示例

```text
~/.config/gewu-multiverse/
├── multiverse.toml          # 团队拓扑、唤醒模式、上下文视图、分层权限与 vision 开关
├── credentials.toml         # 0600 权限：模型密钥、Forgejo Token 与角色级外部 API 密钥
└── agents/
    ├── pm/                  # instruction.md · skills/ · mcp.json · workspace/（Landlock 可写根）
    ├── coder/
    └── reviewer/
```

<details>
<summary><strong>展开查看完整的 4 角色团队 <code>multiverse.toml</code> 示例</strong></summary>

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
vision = false                # 多模态模型可设为 true（或在单角色下覆盖）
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
maintain = true               # 可合入已过审他人 PR；硬拦截自审与自合

[[agents]]
name = "ops"
desired = "stopped"           # 停止状态下严格保证 0 次唤醒、0 次模型调用
harness = "pi"
wake_mode = "hybrid"
wake_interval_secs = 600
workspace_access = "read-only"  # 可选：read-write（默认）| read-only
tool_profile = "mcp-only"       # 可选：default | mcp-only（同时强制只读工作区）
[agents.context]
mode = "self"
hydrate_cmd = "python3 scripts/check_alerts.py --summary"  # 在同一 Landlock 沙盒内执行
[agents.env]
SERVICE_ENV = "staging"       # 配合 credentials.toml 中 0600 的 [agent_env_secrets.ops]
```

</details>

---

## 安全隔离边界与可复现供应链

- **经子进程实测核验的内核 Landlock 沙盒（非虚拟机/容器）：** 全仓启用 `#![forbid(unsafe_code)]`，以当前本机用户运行；启动前经子进程真实读写探测通过后才宣告 Landlock 生效。可写路径仅限角色自身 `workspace/` 与非可写父目录下的精确运行时叶子目录，且逐级以 `O_NOFOLLOW` 打开，杜绝符号链接越狱，屏蔽 `$HOME`、`credentials.toml`、`headless.sock.cookie`、Forgejo 数据目录、`/run/user/*`、`/dev/shm` 及兄弟角色工作区。在支持 Landlock ABI v6+ 的 Linux 内核上自动开启 `Scope::Signal` 与 `Scope::AbstractUnixSocket`（在较早的 Landlock 内核上文件系统隔离同样生效，但同 UID 信号隔离不受 Landlock 限制，`/proc` 可见性取决于宿主机 `hidepid` 与 Yama `ptrace_scope` 配置；亦支持 `GEWU_CONFINEMENT=bwrap` 或 `unshare` 命名空间隔离）。
- **能力认证 IPC 与全链路凭据脱敏：** 所有 Supervisor 通信通道（`headless.sock`、`runtime.sock`、`mcp.sock`、本地 `GitProxy`）均强制核验 `SO_PEERCRED`、256 位 `0600` 随机 Cookie 或单实例代理凭据；`mcp.json` 严禁在 `command`/`args`/`url` 中展开 `${SECRET}`；所有日志、回放与 `native-events.jsonl` 均通过统一的 `Secret::redaction_patterns()` 自动抹除原始、JSON 转义、URL 百分号编码及 Base64 形式的密钥。
- **全引擎零上游密钥沙盒模型代理：** 四款原生引擎与三种协议统一经过 Supervisor 持有的本机 `ModelProxy`。只有每次启动随机生成的代理令牌会写入 `0600` 引擎配置文件；真实上游密钥仅存在 Supervisor 内存中，只在固定上游跳转时注入，绝不随重定向或受限进程环境泄露。
- **跨轮运行时隔离与防空转调度：** 禁止 DSH 会话落盘，并在每轮前后以 `O_NOFOLLOW` 安全清理运行时临时目录及会话残留，绝不跟随符号链接。可选 `workspace_access = "read-only"` 与 `tool_profile = "mcp-only"` 分别提供内核强制只读工作区与纯 MCP 工具面。所有失败均执行指数退避；连续无进展的自主运行会逐步降频，纯事件模式角色会暂停并等待新事件。
- **仅本机回环的 Forgejo 与双机字节级可复现发布：** Forgejo 仅监听 `127.0.0.1`，不暴露任何外部端口，零云端依赖。每次正式发布均在两台不同路径的独立干净 Runner 上构建并经 `ci/verify-reproducible.sh --self-test` 校验字节级一致，同时对内置 Forgejo `17.0.0` 执行固定 SHA-256 与上游 PGP 签名双重核验。

---

## 平滑升级、目录速查与完全卸载

从既有 `multiverse.toml` 配置升级至 `v0.3.3` **保持向后兼容**：未显式声明新字段的既有 `multiverse.toml` 自动保持原有引擎、周期调度、`vision = false`、`workspace_access = "read-write"` 与 `tool_profile = "default"` 最小权限集不变（执行 `sh install.sh <tag>` 可随时固定或确定性回退至任意已发布版本）。

| 用途 | 默认路径（可通过 `--config-dir` / `--state-dir` / `--data-dir` 重定向） |
| :--- | :--- |
| 主程序二进制 | `~/.local/bin/gewu-multiverse` |
| 团队配置与 `0600` 密钥文件 | `~/.config/gewu-multiverse/{multiverse.toml,credentials.toml}` |
| 角色职责、技能、MCP 与隔离工作区 | `~/.config/gewu-multiverse/agents/<role>/{instruction.md,skills/,mcp.json,workspace/}` |
| 运行记录、回放日志与守护控制套接字 | `~/.local/state/gewu-multiverse/` |
| 内置 Forgejo 与已安装开源引擎 | `~/.local/share/gewu-multiverse/{forgejo,harnesses}/` |

完全卸载：`rm -f ~/.local/bin/gewu-multiverse && rm -rf ~/.config/gewu-multiverse ~/.local/state/gewu-multiverse ~/.local/share/gewu-multiverse`

---

## 深入工程文档

- [docs/native-programs.md](docs/native-programs.md) — 四款锁定开源引擎（`dsh` / `pi` / `codex` / `opencode`）、每角色常驻 `HarnessRuntime`、转向桥接与多模态 `vision` 接线细节
- [docs/engine.md](docs/engine.md) — 引擎状态机、唤醒调度、无头守护、`pidfd`/`memfd` 进程归属证明与崩溃恢复契约
- [docs/agent-execution.md](docs/agent-execution.md) — Landlock 隔离规则集、运行目录布局与客观动作账本判定规范
- [docs/forgejo.md](docs/forgejo.md) — 内置 Forgejo `17.0.0` 初始化、分层 MCP 工具权限与本地 Git 代理认证
- [docs/board.md](docs/board.md) — 终端看板几何布局（`72×18`–`200×60`）、主题色板、快捷键与状态词表契约

## 许可证

采用 [Apache License, Version 2.0](LICENSE-APACHE) 或 [MIT License](LICENSE-MIT) 双许可，可任选其一。
