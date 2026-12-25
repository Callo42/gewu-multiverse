//! The engine's states in the words a first-time user reads.
//!
//! Every screen takes its state words from here, so a state is renamed in one place
//! and the board, the agent card, the Forgejo box and the panel cannot drift apart.
//! Colour is decided here too; every face also carries a symbol and a word, so a
//! colour-blind reader loses nothing.

use crate::board::theme;
use crate::engine_api::{AgentView, Desired, ForgejoState, Provisioning, SessionEnd, SessionState};
use crate::run::{comment_work_reference, pull_work_reference, push_work_reference, work_identity};
use ratatui::style::Color;
use std::time::SystemTime;

/// The symbol, word, colour and one-line status of a state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Face {
    pub symbol: char,
    pub word: String,
    pub colour: Color,
    pub status: String,
}

/// Remove the engine's technical words from text the product itself wrote.
///
/// The engine contract is allowed to say `endpoint`, `token`, `session` and the rest;
/// the person is not. This is the translation point for an engine-authored notice or
/// state reason. It is deliberately **not** applied to a run's own final summary: the
/// model's words are kept unchanged apart from the existing credential masking, so a
/// sentence containing an ordinary word like "missing" is never rewritten. The
/// visible row may still be shortened with an explicit ellipsis; the full sentence is
/// in the transcript.
pub fn plain(text: &str) -> String {
    text.replace("endpoint", "model")
        .replace("provisioning", "setting up")
        .replace("token", "login")
        .replace("session", "run")
        .replace("blocked", "stopped")
        .replace('`', "")
}

/// A tool's own failure line, kept as the tool printed it.
///
/// The run record already redacts the run's key. The engine's word list is not
/// applied here: a tool that says `cat: missing.txt: …` names the file it tried to
/// read, and `cat: not set up.txt: …` would name a different file (correction 8,
/// NB1). The row is a tool's evidence, not engine prose.
pub fn tool_failure(text: &str) -> String {
    text.to_owned()
}

/// A tool failure fitted to the one cause row the card can show.
///
/// The record keeps the tool's full line. At a narrow card, a long POSIX diagnostic
/// can otherwise be cut at the first space after the program (`cat:…`) and lose the
/// actual error. When that would happen, keep a truthful compact form
/// `<program>: …: <error>`; the path is still in the full record and transcript.
pub fn fit_tool_failure(text: &str, width: usize) -> String {
    if super::text::width(text) <= width {
        return text.to_owned();
    }
    let (lead, body) = match text.strip_prefix("write refused: ") {
        Some(body) => ("write refused: ", body),
        None => ("", text),
    };
    let parts: Vec<&str> = body.split(": ").collect();
    let start = if parts.len() >= 3 && parts[0] == "shell" && parts[1].starts_with("exit ") {
        2
    } else {
        0
    };
    if start >= parts.len() {
        return text.to_owned();
    }
    let diagnostic = parts[start..].join(": ");
    let Some(compact) = crate::agent_run::compact_diagnostic(&diagnostic) else {
        return text.to_owned();
    };
    let prefix = parts[..start].join(": ");
    if prefix.is_empty() {
        format!("{lead}{compact}")
    } else {
        format!("{lead}{prefix}: {compact}")
    }
}

/// The blocked reason in the words the card uses.
///
/// Unknown reasons are shortened rather than shown raw: a reason is one short line,
/// and it must not carry an engine word onto the screen.
pub fn blocked_words(reason: &str) -> &'static str {
    let reason = reason.to_ascii_lowercase();
    // The three cleanup states keep their own words, so an unfinished stop never
    // reads as a generic `needs help` or as a live process when it is only unproven.
    if reason.trim_start().starts_with("cleanup unverified:") {
        "cleanup unverified"
    } else if reason.trim_start().starts_with("unverified leftover:") {
        "unverified leftover"
    } else if reason.trim_start().starts_with("live leftover:") {
        "live leftover"
    } else if reason.contains("instruction") {
        "needs an instruction"
    } else if reason.contains("unknown saved program") {
        "unknown saved program"
    } else if reason.contains("not installed") {
        "program not installed"
    } else if reason.contains("sandbox") {
        "Codex sandbox unavailable"
    } else if reason.contains("node.js") || reason.contains("npm") {
        "needs Node 24.9+ / npm 11.16+"
    } else if reason.contains("model key") {
        "needs a model key"
    } else if reason.contains("connection and model") {
        "choose connection and model"
    } else if reason.contains("model") || reason.contains("endpoint") || reason.contains("key") {
        "needs a model"
    } else if reason.contains("account") {
        "account not ready"
    } else if reason.contains("forgejo") {
        "waiting for Forgejo"
    } else {
        "needs help"
    }
}

/// The newest activity, in the words the card uses.
///
/// Only the product's own activity prefix is rewritten (`opened PR #4` becomes the
/// same sentence at every size); the repository or branch text that follows it is
/// kept as the record wrote it. This is not the engine-word map: an activity is a
/// fact about the run, not engine prose.
pub fn activity_words(activity: &str) -> String {
    if let Some(rest) = activity.strip_prefix("commented #") {
        return format!("commented on #{rest}");
    }
    if let Some(rest) = activity.strip_prefix("opened PR #") {
        return format!("opened pull request #{rest}");
    }
    if let Some(rest) = activity.strip_prefix("opened pr #") {
        return format!("opened pull request #{rest}");
    }
    if let Some(rest) = activity.strip_prefix("opened #") {
        return format!("opened pull request #{rest}");
    }
    if let Some(rest) = activity.strip_prefix("updated #") {
        return format!("updated pull request #{rest}");
    }
    activity.to_owned()
}

/// The Forgejo box's face.
pub fn forgejo_face(state: &ForgejoState) -> Face {
    match state {
        ForgejoState::Missing => Face {
            symbol: '○',
            word: "not set up yet".to_owned(),
            colour: theme::GREY,
            status: "not set up yet".to_owned(),
        },
        ForgejoState::Fetching { percent } => {
            let status = match percent {
                Some(percent) => format!("downloading {percent}%"),
                None => "downloading".to_owned(),
            };
            Face {
                symbol: '◐',
                word: status.clone(),
                colour: theme::AMBER,
                status,
            }
        }
        ForgejoState::Preparing => Face {
            symbol: '◐',
            word: "setting up".to_owned(),
            colour: theme::AMBER,
            status: "setting up".to_owned(),
        },
        ForgejoState::Starting => Face {
            symbol: '◐',
            word: "starting".to_owned(),
            colour: theme::AMBER,
            status: "starting".to_owned(),
        },
        ForgejoState::Running => Face {
            symbol: '●',
            word: "running".to_owned(),
            colour: theme::RUNNING,
            status: "running".to_owned(),
        },
        ForgejoState::Stopped => Face {
            symbol: '○',
            word: "stopped".to_owned(),
            colour: theme::GREY,
            status: "stopped".to_owned(),
        },
        ForgejoState::Failed { reason } => {
            let status = format!("stopped: {}", plain(reason));
            Face {
                symbol: '●',
                word: status.clone(),
                colour: theme::RED,
                status,
            }
        }
    }
}

/// The agent's face, with the state word and the one status line.
pub fn agent_face(agent: &AgentView) -> Face {
    if agent.provisioning == Provisioning::Pending {
        return Face {
            symbol: '○',
            word: "connecting".to_owned(),
            colour: theme::GREY,
            status: "waiting for Forgejo".to_owned(),
        };
    }
    if let Provisioning::Failed { reason } = &agent.provisioning {
        let _ = reason;
        return Face {
            symbol: '●',
            word: "login failed".to_owned(),
            colour: theme::RED,
            status: "login failed".to_owned(),
        };
    }
    match &agent.session {
        SessionState::Running { since, .. } => {
            // DeepSeek Harness and OpenCode retry or wait inside their own process
            // without a status event. Their card still shows honest elapsed working
            // time from the run's start, without inventing a provider status.
            let silent_native = matches!(agent.program.as_str(), "dsh" | "opencode")
                && agent.retrying.is_none()
                && agent.current_tool.is_none();
            let word = if silent_native {
                SystemTime::now()
                    .duration_since(*since)
                    .ok()
                    .map(|elapsed| format!("working {}", elapsed_words(elapsed)))
                    .unwrap_or_else(|| "working".to_owned())
            } else {
                "working".to_owned()
            };
            Face {
                symbol: '●',
                word: word.clone(),
                colour: theme::RUNNING,
                status: word,
            }
        }
        SessionState::Restarting { next_at, last } => {
            let seconds = next_at
                .duration_since(SystemTime::now())
                .map(|left| left.as_secs().max(1))
                .unwrap_or(1);
            // A no-work run backs off further than an ordinary idle. The card says
            // why in the same line, so the longer wait is never a mystery (W67-12).
            let status = if matches!(last, SessionEnd::NoWork { .. }) {
                format!("next run in {seconds}s · no work")
            } else {
                format!("next run in {seconds}s")
            };
            Face {
                symbol: '◐',
                word: status.clone(),
                colour: theme::AMBER,
                status,
            }
        }
        SessionState::Blocked { reason } => {
            let status = blocked_words(reason).to_owned();
            Face {
                // An unfilled ring: a blocked agent is not working, and must not wear
                // the filled circle a working run wears (F6).
                symbol: '○',
                word: status.clone(),
                colour: theme::RED,
                status,
            }
        }
        SessionState::Idle => {
            if agent.desired == Desired::Started {
                Face {
                    symbol: '◐',
                    word: "starting".to_owned(),
                    colour: theme::AMBER,
                    status: "starting".to_owned(),
                }
            } else {
                Face {
                    symbol: '○',
                    word: "stopped".to_owned(),
                    colour: theme::GREY,
                    status: "stopped".to_owned(),
                }
            }
        }
    }
}

/// A temporary model failure the running program is retrying.
///
/// The run is still `● working`: this line names the provider's condition while the
/// program's own retry loop waits, before any run-level `✗ failed` exists. It uses
/// the `◐` waiting mark, never the failure mark, because the condition is temporary
/// and the outcome is not decided yet.
pub fn retry_line(agent: &AgentView) -> Option<String> {
    if !matches!(agent.session, SessionState::Running { .. }) {
        return None;
    }
    let cause = agent.retrying.as_deref()?.trim();
    if cause.is_empty() {
        return None;
    }
    // The card has one short row. Keep the status the person needs: the HTTP
    // class and the fact that it is being retried. The full provider sentence is
    // still in the run reason once the program gives up.
    let lower = cause.to_ascii_lowercase();
    let word = if lower.contains("503") {
        "◐ HTTP 503 — retrying"
    } else if lower.contains("429") || lower.contains("rate limit") {
        "◐ rate limited — retrying"
    } else if lower.contains("502") || lower.contains("504") {
        "◐ temporary model outage — retrying"
    } else {
        "◐ model retrying"
    };
    Some(word.to_owned())
}

/// The newest activity of a running agent, in the card's words, if it has one.
///
/// While a tool call is in flight that is what the card says, with the seconds it has
/// been waiting (P2). After the run ends the line is marked `last:` with its age, so
/// it cannot read as the current thing (P10).
pub fn activity(agent: &AgentView) -> Option<String> {
    if matches!(agent.session, SessionState::Running { .. }) {
        if let Some(tool) = agent
            .current_tool
            .as_deref()
            .filter(|tool| !tool.trim().is_empty())
        {
            return Some(format!(
                "{} · {}s",
                tool.trim(),
                agent.current_tool_seconds.max(1)
            ));
        }
        return agent.activity.as_deref().map(activity_words);
    }
    let activity = agent.activity.as_deref().map(activity_words)?;
    match agent.activity_at {
        Some(at) => {
            let age = SystemTime::now()
                .duration_since(at)
                .map(age_words)
                .unwrap_or_else(|_| "just now".to_owned());
            Some(format!("last: {activity} · {age}"))
        }
        None => Some(format!("last: {activity}")),
    }
}

/// The shortest activity words for a card row while keeping the action and number.
fn compact_activity_words(activity: &str) -> String {
    if let Some(rest) = activity.strip_prefix("opened pull request ") {
        return format!("opened {rest}");
    }
    if let Some(rest) = activity.strip_prefix("updated pull request ") {
        return format!("updated {rest}");
    }
    if let Some(rest) = activity.strip_prefix("commented on ") {
        return format!("comment {rest}");
    }
    activity.to_owned()
}

/// The newest activity and its age, fitted to a roomy card's body row.
///
/// The full documented form (`last: … · 2m ago`) is used when the card has room. A
/// narrower card (the 120×40 and 200×60 twelve-agent grids) takes the compact action
/// words, and only the action is cut when even that is too wide: the age suffix is
/// reserved first, so a truthful age is never ellipsized away from its action.
pub fn activity_in(agent: &AgentView, width: usize) -> Option<String> {
    let full = activity(agent)?;
    if super::text::width(&full) <= width {
        return Some(full);
    }
    if matches!(agent.session, SessionState::Running { .. }) {
        // A running tool row is `shell · 3s`; there is no separate age suffix.
        return Some(super::text::ellipsize_words(&full, width));
    }
    let words = agent
        .activity
        .as_deref()
        .map(activity_words)
        .map(|activity| compact_activity_words(&activity))?;
    let suffix = match agent.activity_at {
        Some(at) => {
            let age = SystemTime::now()
                .duration_since(at)
                .map(age_words_short)
                .unwrap_or_else(|_| "now".to_owned());
            format!(" · {age}")
        }
        None => String::new(),
    };
    Some(fit_activity(&words, &suffix, width))
}

/// Fit an activity action while reserving the age suffix at the end.
///
/// The candidates give up only words, never the action's number or the age: first
/// the full `last: …` form, then the shorter `last …` label, then the unlabelled
/// action, then just its verb and number. A final ellipsis may shorten the action,
/// but the suffix width is always subtracted first. The resulting line is always
/// within `width` cells and, whenever the suffix itself fits, still carries the age.
fn fit_activity(words: &str, suffix: &str, width: usize) -> String {
    let tight = tight_activity_words(words);
    let number = words
        .split_whitespace()
        .find(|word| word.starts_with('#'))
        .unwrap_or("");
    let candidates = [
        format!("last: {words}{suffix}"),
        format!("last {words}{suffix}"),
        format!("{words}{suffix}"),
        format!("{tight}{suffix}"),
        if number.is_empty() {
            format!("{words}{suffix}")
        } else {
            format!("{number}{suffix}")
        },
    ];
    for candidate in candidates {
        if super::text::width(&candidate) <= width {
            return candidate;
        }
    }
    let room = width.saturating_sub(super::text::width(suffix));
    if room == 0 {
        return super::text::ellipsize(suffix.trim_start(), width);
    }
    let action = super::text::ellipsize_words(&format!("last: {words}"), room);
    format!("{action}{suffix}")
}

/// The verb and numeric identity of an activity, without the longer object words.
fn tight_activity_words(words: &str) -> String {
    let mut parts = words.split_whitespace();
    let Some(verb) = parts.next() else {
        return String::new();
    };
    match parts.find(|word| word.starts_with('#')) {
        Some(number) => format!("{verb} {number}"),
        None => verb.to_owned(),
    }
}

/// An age in the card's few words.
fn age_words_short(age: std::time::Duration) -> String {
    let seconds = age.as_secs();
    if seconds < 10 {
        "now".to_owned()
    } else if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h", seconds / 3600)
    }
}

/// Elapsed working time with both minutes and seconds, so a silent retry never
/// hides how long the run has really been going.
fn elapsed_words(age: std::time::Duration) -> String {
    let seconds = age.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

fn age_words(age: std::time::Duration) -> String {
    let seconds = age.as_secs();
    if seconds < 10 {
        "just now".to_owned()
    } else if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else {
        format!("{}h ago", seconds / 3600)
    }
}

/// The first clause of a run's own sentence, as a card line.
///
/// The words are kept unchanged (apart from the credential masking the run already
/// did) and only the tail after the first sentence is dropped. The engine-word map is
/// not applied here: a model that wrote "the missing file" keeps those exact words
/// (F3). The display row may shorten the result with an explicit ellipsis; the
/// transcript keeps the whole sentence.
pub fn first_clause(text: &str) -> String {
    let mut cut = text.len();
    for needle in [" — ", ". ", "; ", "\n"] {
        if let Some(at) = text.find(needle) {
            cut = cut.min(at);
        }
    }
    let clause = text[..cut].trim().trim_end_matches('.');
    if clause.chars().count() <= 90 {
        return clause.to_owned();
    }
    let whole: String = clause.chars().take(89).collect();
    let cut = whole.rfind(' ').unwrap_or(whole.len());
    format!("{}…", whole[..cut].trim_end())
}

/// The run count shown on the agent panel: `run 4`.
///
/// This is the total from the run records, not the session counter: it does not reset
/// when the agent starts again or the program reopens (W31-5, F5).
pub fn run_count(agent: &AgentView) -> String {
    format!("run {}", agent.runs_total)
}

/// The symbol and colour of one finished run.
pub fn session_symbol(end: &SessionEnd) -> (char, Color) {
    match end {
        SessionEnd::Succeeded => ('✓', theme::RUNNING),
        SessionEnd::Refused { .. } => ('⊘', theme::RED),
        SessionEnd::NoWork { .. } => ('∅', theme::AMBER),
        // A clean run whose tool results include a failed command: never a green
        // tick, and not a refusal either (correction 4).
        SessionEnd::Warned { .. } => ('⚠', theme::AMBER),
        SessionEnd::Failed { .. } => ('✗', theme::RED),
        SessionEnd::TimedOut => ('◷', theme::AMBER),
        SessionEnd::Stopped { .. } => ('■', theme::GREY),
    }
}

/// The mark beside the newest failed tool call.
///
/// `✗` belongs to a run that itself failed. A refused **write** is the strip's `⊘`,
/// so its cause row wears the same mark: `⊘ write refused: …`. Every other failed
/// command inside a clean (or refused) run is a `⚠`; a refused read is never the
/// write mark (F-02, U6). The strip still shows the history, so a previous run's `✓`
/// may stand beside the newest run's `✗ shell: …`; the newest mark and its row are
/// what the failed call gets (correction 5, N2).
pub fn failure_mark(agent: &AgentView) -> char {
    if agent.leftover.is_some() {
        // A cleanup that could not be proven is not the run's own `✗`; the card
        // names it separately so an old failed mark is never borrowed for it.
        '⚠'
    } else if matches!(agent.recent.last(), Some(SessionEnd::Refused { .. }))
        && agent
            .last_failure
            .as_deref()
            .is_some_and(|failure| failure.trim_start().starts_with("write refused:"))
    {
        '⊘'
    } else if matches!(agent.recent.last(), Some(SessionEnd::Failed { .. })) {
        '✗'
    } else {
        '⚠'
    }
}

/// The category the recovery boundary wrote in the reason.
///
/// Only the exact category prefix decides the state. A phrase such as "cannot be
/// verified" can occur in all three reasons; ordinary substrings must never relabel
/// record uncertainty as a proven live leftover.
fn leftover_category(reason: &str) -> u8 {
    let reason = reason.trim_start();
    if reason.starts_with("live leftover:") {
        0
    } else if reason.starts_with("unverified leftover:") {
        1
    } else {
        2
    }
}

/// The card's word for a cleanup the engine could not finish.
///
/// Three states are kept apart: a known-live process that resisted stopping is
/// `live leftover`; a live process whose ownership could not be proven is
/// `unverified leftover`; a run that left no ownership record is `cleanup
/// unverified`. None of them is a plain `stopped` or the run's own failure mark.
pub fn leftover_words(leftover: &str) -> &'static str {
    match leftover_category(leftover) {
        0 => "⚠ live leftover",
        1 => "⚠ unverified leftover",
        _ => "⚠ cleanup unverified",
    }
}

/// The one-letter cleanup category used on a mixed compact line; the list legend
/// expands `u`/`o`/`l`.
pub fn leftover_letter(leftover: &str) -> &'static str {
    match leftover_category(leftover) {
        0 => "l",
        1 => "o",
        _ => "u",
    }
}

/// A two-cell cleanup category for the floor list when a persisted login takes the
/// remaining room. The list legend expands it to the full short word.
pub fn leftover_code(leftover: &str) -> &'static str {
    match leftover_category(leftover) {
        0 => "⚠l",
        1 => "⚠o",
        _ => "⚠u",
    }
}

/// The shortest form of [`leftover_words`] that keeps the three states apart on a
/// tight card border.
pub fn leftover_short(leftover: &str) -> &'static str {
    match leftover_category(leftover) {
        0 => "⚠ live",
        1 => "⚠ unowned",
        _ => "⚠ unverified",
    }
}

/// The one-word label for a run mark, used beside the newest mark so the two circle
/// glyphs never have to be told apart from the legend alone (F-04).
/// A warning's own reason decides the word: a change left only in the workspace is
/// not a failed command, even though both are `⚠`.
pub fn session_label(end: &SessionEnd) -> &'static str {
    match end {
        SessionEnd::Succeeded => "ok",
        SessionEnd::Refused { .. } => "refused",
        SessionEnd::NoWork { .. } => "no work",
        SessionEnd::Warned { reason } if local_change_warning(reason) => "local change",
        SessionEnd::Warned { .. } => "cmd failed",
        SessionEnd::Failed { .. } => "failed",
        SessionEnd::TimedOut => "timed out",
        SessionEnd::Stopped { .. } => "stopped",
    }
}

/// Whether a warned run's reason is the workspace change, not a failed command.
pub fn local_change_warning(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("workspace changed")
        || lower.contains("local change")
        || lower.contains("local commit")
        || lower.contains("local git change")
}

/// The stopped run's own ending: how long ago it ended and why.
///
/// This is drawn in place of the older `result:`/`last work` headline when the
/// newest run was stopped, so the screen describes the run the person just ended
/// rather than the successful work before it.
pub fn stopped_ending_line(end: &SessionEnd) -> Option<String> {
    let SessionEnd::Stopped { reason, at } = end else {
        return None;
    };
    let age = at.and_then(|at| SystemTime::now().duration_since(at).ok());
    let reason = first_clause(reason);
    Some(match (age, reason.is_empty()) {
        (Some(age), false) => format!("stopped {} — {reason}", age_words(age)),
        (Some(age), true) => format!("stopped {}", age_words(age)),
        (None, false) => format!("stopped — {reason}"),
        (None, true) => "stopped".to_owned(),
    })
}

/// The newest finished run's line, labelled by what it is.
///
/// The line prefers the newest run that did work: a later check run's no-op reason
/// must not stand for the agent's whole work (F-10). A no-op's own reason is labelled
/// `no work:` instead of being presented as the result. The line is drawn beside
/// every finished mark — `✓` included — so the symbol is never the whole claim
/// (review B2).
pub fn run_result_line(agent: &AgentView) -> Option<String> {
    if matches!(agent.session, SessionState::Running { .. }) {
        return None;
    }
    let newest = agent.recent.last()?;
    // A stopped run has its own ending; the work before it is not this run's result.
    if let Some(line) = stopped_ending_line(newest) {
        return Some(line);
    }
    // The row labelled `last work` carries work, never a warning sentence. The
    // warning keeps its mark and its own row; the newest work stays here until a
    // later run does new work (which is exactly what the work block says).
    if let Some(work) = newest_work_phrase(agent) {
        // A stop, refusal, no-op, failure or timeout did no work this time: the
        // block is the earlier completed work, and the label must say so.
        let label = match newest {
            SessionEnd::Succeeded | SessionEnd::Warned { .. } => "last work",
            _ => "last completed work",
        };
        return Some(format!("{label}: {work}"));
    }
    let result = agent.last_result.as_deref().map(first_clause);
    match newest {
        SessionEnd::Succeeded | SessionEnd::Warned { .. } => {
            result.map(|result| format!("result: {result}"))
        }
        SessionEnd::Refused { reason } => Some(format!(
            "result: {}",
            result.unwrap_or_else(|| first_clause(reason))
        )),
        SessionEnd::NoWork { reason } => Some(format!(
            "no work: {}",
            result.unwrap_or_else(|| first_clause(reason))
        )),
        _ => None,
    }
}

/// The role one row plays for the Agent screen. The order of these variants is the
/// one priority order every Agent layout uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentRowKind {
    /// The run's own ending or result.
    EndingOrResult,
    /// The `last completed work` (or `work`) heading.
    Heading,
    /// A pull request, push or comment.
    Remote,
    /// Failure detail, after the work it must not hide.
    Failure,
    /// A read-only work line.
    Read,
    /// Lower-priority facts: the work summary, activity, active/next.
    Extra,
}

/// One Agent-screen row, already ordered and fitted to the card width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRow {
    pub kind: AgentRowKind,
    pub text: String,
}

/// The one ordered row plan for the Agent screen. Every Agent layout asks this
/// function instead of building its own order: ending/result, completed-work heading,
/// remote work, failure detail, reads, then lower-priority facts.
pub fn agent_rows(agent: &AgentView, width: usize) -> Vec<AgentRow> {
    let mut rows = Vec::new();
    let newest = agent.recent.last();
    let running = matches!(agent.session, SessionState::Running { .. });
    let mut own: Option<String> = None;

    if running {
        if let Some(retrying) = retry_line(agent) {
            own = Some(retrying);
        } else if let Some(activity) = activity(agent) {
            own = Some(activity);
        } else if let Some(changed) = active_next_line(agent) {
            own = Some(changed);
        }
    } else if newest.is_some() {
        let result = if matches!(
            newest,
            Some(SessionEnd::Succeeded | SessionEnd::Warned { .. })
        ) && agent.last_result_is_work
        {
            agent
                .last_work_result
                .as_deref()
                .or(agent.last_result.as_deref())
                .map(|summary| format!("result: {}", first_clause(summary)))
        } else {
            None
        };
        own = result.or_else(|| run_result_line(agent));
    }
    if let Some(line) = own.clone() {
        rows.push(AgentRow {
            kind: AgentRowKind::EndingOrResult,
            text: line,
        });
    }

    let stopped = matches!(newest, Some(SessionEnd::Stopped { .. }));
    if !agent.last_work.is_empty() {
        let newest_work = if stopped {
            newest_work_phrase(agent)
        } else {
            None
        };
        let heading = match newest_work.as_deref() {
            Some(work) => format!("last completed work: {work}"),
            None if stopped => "last completed work".to_owned(),
            None => "work".to_owned(),
        };
        rows.push(AgentRow {
            kind: AgentRowKind::Heading,
            text: heading,
        });
        let work = ordered_work_lines(agent);
        let mut remote = Vec::new();
        let mut reads = Vec::new();
        for line in work {
            if is_read_work_line(&line) {
                reads.push(line);
            } else {
                remote.push(line);
            }
        }
        // The stopped heading already names the newest work word; do not spend a
        // second row repeating that same request/comment when another remote row
        // still identifies the rest of the work.
        if stopped
            && remote.len() >= 2
            && newest_work.as_deref().is_some_and(|work| {
                work.starts_with("PR ")
                    || work.starts_with("comment on ")
                    || work.starts_with("branch ")
            })
        {
            remote.pop();
        }
        for line in remote {
            rows.push(AgentRow {
                kind: AgentRowKind::Remote,
                text: display_work_line(agent, &line),
            });
        }
        // Failure follows the remote work it must not hide. Reads stay below it so a
        // read can never take the row of the run's own result or of a failure.
        for line in failure_rows(agent, width) {
            rows.push(AgentRow {
                kind: AgentRowKind::Failure,
                text: line,
            });
        }
        for line in reads {
            rows.push(AgentRow {
                kind: AgentRowKind::Read,
                text: line,
            });
        }
    } else {
        if agent.no_assigned_work {
            rows.push(AgentRow {
                kind: AgentRowKind::Remote,
                text: format!("no issues assigned to {} yet", agent.login),
            });
        }
        for line in failure_rows(agent, width) {
            rows.push(AgentRow {
                kind: AgentRowKind::Failure,
                text: line,
            });
        }
    }

    // Lower-priority facts. The `last work` summary stays available on a roomy card
    // even when the run's own `result:` took the first row.
    let run_line = run_result_line(agent);
    if own.as_deref() != run_line.as_deref()
        && let Some(line) = run_line
    {
        rows.push(AgentRow {
            kind: AgentRowKind::Extra,
            text: line,
        });
    }
    if (!running || own.as_deref() != retry_line(agent).as_deref())
        && let Some(activity) = activity(agent)
        && own.as_deref() != Some(activity.as_str())
    {
        rows.push(AgentRow {
            kind: AgentRowKind::Extra,
            text: activity,
        });
    }
    if let Some(changed) = active_next_line(agent)
        && own.as_deref() != Some(changed.as_str())
    {
        rows.push(AgentRow {
            kind: AgentRowKind::Extra,
            text: changed,
        });
    }
    rows
}

/// The failure rows, fitted to the card width. The mark and the cause are the same
/// ones every other surface uses.
///
/// A provider refusal gets two rows on the Agent screen: the status, category and
/// repair whole, then the provider's own sentence. The repair is never shortened
/// by a 72-column card's row budget; only secondary detail is.
fn failure_rows(agent: &AgentView, width: usize) -> Vec<String> {
    let mark = failure_mark(agent);
    let mut lines: Vec<String> = Vec::new();
    if let Some(leftover) = agent.leftover.as_deref() {
        lines.push(format!("{mark} {}", leftover_words(leftover)));
    } else if let Some(failure) = agent.last_failure.as_deref() {
        lines.push(format!(
            "{mark} {}",
            fit_tool_failure(failure, width.saturating_sub(2))
        ));
    } else if let Some(error) = agent.last_error.as_deref() {
        match crate::model::provider_failure_in(error) {
            Some(provider) if matches!(provider.status, 401 | 403) => {
                lines.push(format!(
                    "{mark} {}",
                    crate::model::run_refusal_words(provider.status, "")
                ));
                if !provider.message.trim().is_empty() {
                    lines.push(provider.message);
                }
            }
            _ => lines.push(format!("✗ {}", failure_words(error))),
        }
    }
    lines
        .into_iter()
        .flat_map(|line| super::text::wrap(&line, width))
        .collect()
}

/// The live state of one pull request in one repository, when the engine has read
/// it. Numbering is per repository, so the number alone is never enough.
pub fn pull_state<'a>(agent: &'a AgentView, repository: &str, number: u64) -> Option<&'a str> {
    agent
        .pull_states
        .iter()
        .find(|pull| pull.repository == repository && pull.number == number)
        .map(|pull| pull.state.as_str())
}

/// The newest work word, typed for the card: `comment on #2`, `PR #3 open`, or
/// `branch fix-greeting`. A read (`issue #N`) is not work and is skipped; the
/// newest write in the block is the one the line carries. A pull request's word is
/// its live state when the engine has read it; only a request the engine has not
/// refreshed keeps the run's recorded `open`.
pub fn newest_work_phrase(agent: &AgentView) -> Option<String> {
    for line in agent.last_work.iter().rev() {
        if line.starts_with("issue #") {
            continue;
        }
        if let Some((repository, number)) = pull_work_reference(line) {
            let state = repository
                .and_then(|repository| pull_state(agent, repository, number))
                .unwrap_or("open");
            return Some(format!(
                "PR {} {state}",
                work_identity(repository, Some(number), None)
            ));
        }
        if let Some((repository, number)) = comment_work_reference(line) {
            return Some(format!(
                "comment on {}",
                work_identity(repository, Some(number), None)
            ));
        }
        if let Some((repository, branch)) = push_work_reference(line) {
            return Some(format!(
                "branch {}",
                work_identity(repository, None, Some(branch))
            ));
        }
        return Some(line.clone());
    }
    None
}

/// The work block ordered for the screen: remote work (pull requests, pushes and
/// comments) first, then local work, then reads. The person acts on the remote fact;
/// a read must never take its row.
pub fn ordered_work_lines(agent: &AgentView) -> Vec<String> {
    let mut remote = Vec::new();
    let mut local = Vec::new();
    let mut reads = Vec::new();
    for line in &agent.last_work {
        if pull_work_reference(line).is_some()
            || comment_work_reference(line).is_some()
            || push_work_reference(line).is_some()
        {
            remote.push(line.clone());
        } else if line.starts_with("local change")
            || line == "local commit"
            || line == "local git change"
        {
            local.push(line.clone());
        } else {
            reads.push(line.clone());
        }
    }
    remote.extend(local);
    remote.extend(reads);
    remote
}

/// A work row as the Agent screen shows it. A pull request carries its live state
/// beside the repository/number identity; other work is already complete.
fn display_work_line(agent: &AgentView, line: &str) -> String {
    let Some((repository, number)) = pull_work_reference(line) else {
        return line.to_owned();
    };
    let Some(state) = repository
        .and_then(|repository| pull_state(agent, repository, number))
        .filter(|state| *state != "open")
    else {
        return line.to_owned();
    };
    let reference = work_identity(repository, Some(number), None);
    let rest = line.strip_prefix("pull request ").unwrap_or(line);
    let suffix = rest.strip_prefix(&reference).unwrap_or("").trim();
    match suffix.is_empty() {
        true => format!("pull request {reference} {state}"),
        false => format!("pull request {reference} {state} {suffix}"),
    }
}

/// Whether a work row is only a read, so the Agent screen can put remote work and
/// a failure before it.
pub fn is_read_work_line(line: &str) -> bool {
    line.starts_with("issue #")
}

/// Fit a work identity to `max` cells while keeping its repository. A push identity
/// is `repository#branch`; when the branch is too long, only the branch is cut.
pub fn fit_work_identity(identity: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if super::text::width(identity) <= max {
        return identity.to_owned();
    }
    if let Some((repository, rest)) = identity.split_once('#') {
        let prefix = format!("{repository}#");
        let room = max.saturating_sub(super::text::width(&prefix));
        if room >= 2 {
            return format!("{prefix}{}", super::text::ellipsize(rest, room));
        }
    }
    super::text::ellipsize_words(identity, max)
}

/// The mark that belongs with the last completed work word.
///
/// The board card used to pair the newest run's mark (`■` after a stop) with work
/// an earlier run did. A work word now carries the mark of the run that produced
/// it: remote work is `✓`, a local-only change is `⚠`. `None` when the block names
/// only a read, so the caller can fall back to the newest run's mark.
pub fn work_mark(agent: &AgentView) -> Option<char> {
    for line in agent.last_work.iter().rev() {
        if line.starts_with("issue #") {
            continue;
        }
        if pull_work_reference(line).is_some()
            || comment_work_reference(line).is_some()
            || push_work_reference(line).is_some()
        {
            return Some('✓');
        }
        if line.starts_with("local change") || line == "local commit" || line == "local git change"
        {
            return Some('⚠');
        }
        return None;
    }
    None
}

/// The mark the newest work (or failure) word on a card carries.
pub fn card_word_mark(agent: &AgentView) -> Option<char> {
    if agent.leftover.is_some() {
        return Some('⚠');
    }
    match agent.recent.last() {
        Some(SessionEnd::Failed { .. }) => Some('✗'),
        Some(SessionEnd::TimedOut) => Some('◷'),
        _ => work_mark(agent).or_else(|| newest_run_mark(agent)),
    }
}

/// The one line that shows a running agent's exact settings and the saved settings
/// its next run will use, when they differ. The Program screen has the full facts;
/// this is the sentence the Agent screen adds so a save during a run is not silent.
pub fn active_next_line(agent: &AgentView) -> Option<String> {
    let active = agent.active_program.as_ref()?;
    let next = agent.next_program.as_ref()?;
    if active.program == next.program
        && active.protocol == next.protocol
        && active.base_url == next.base_url
        && active.model == next.model
        && active.vision == next.vision
        && active.codex_sandbox == next.codex_sandbox
    {
        return None;
    }
    // Every field that differs is carried; a field that is equal is not repeated.
    // The address is shown as its host, which fits at 72 columns and still names the
    // one thing that changed for an address-only save.
    let mut active_parts = vec![active.label.clone()];
    let mut next_parts = vec![next.label.clone()];
    if active.base_url != next.base_url {
        active_parts.push(format!("@{}", host_of(&active.base_url)));
        next_parts.push(format!("@{}", host_of(&next.base_url)));
    }
    if active.protocol != next.protocol {
        active_parts.push(active.protocol.clone());
        next_parts.push(next.protocol.clone());
    }
    if active.model != next.model {
        active_parts.push(active.model.clone());
        next_parts.push(next.model.clone());
    }
    if active.vision != next.vision {
        active_parts.push(if active.vision { "vision-on" } else { "vision-off" }.to_owned());
        next_parts.push(if next.vision { "vision-on" } else { "vision-off" }.to_owned());
    }
    if active.codex_sandbox != next.codex_sandbox {
        active_parts.push(sandbox_word(active.codex_sandbox.as_deref()).to_owned());
        next_parts.push(sandbox_word(next.codex_sandbox.as_deref()).to_owned());
    }
    Some(format!(
        "active {} · next {}",
        active_parts.join(" "),
        next_parts.join(" ")
    ))
}

/// The host part of a public base address, without scheme or path.
pub(crate) fn host_of(base_url: &str) -> &str {
    base_url
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split('/')
        .next()
        .unwrap_or(base_url)
}

/// The short sandbox state used by the active/next line.
fn sandbox_word(mode: Option<&str>) -> &'static str {
    match mode {
        Some("full-access") => "sandbox-off",
        Some("native") => "sandbox-default",
        _ => "sandbox-auto",
    }
}

/// The short program word a card shows: `built-in`, `Pi`, `Codex`, `DSH`,
/// `OpenCode`. The saved id is authoritative; the label is the fallback for a value
/// this build does not know.
pub fn program_word(agent: &AgentView) -> String {
    match agent.program.as_str() {
        "builtin" | "" => "built-in".to_owned(),
        "pi" => "Pi".to_owned(),
        "codex" => "Codex".to_owned(),
        "dsh" => "DSH".to_owned(),
        "opencode" => "OpenCode".to_owned(),
        other => other.to_owned(),
    }
}

/// The newest finished run's mark, at every card size. It names the evidence, not
/// just the state: a stopped agent that last warned stays distinguishable from one
/// that last succeeded.
pub fn newest_run_mark(agent: &AgentView) -> Option<char> {
    agent.recent.last().map(|end| session_symbol(end).0)
}

/// The colour of a run's own result or activity row.
pub fn result_colour(agent: &AgentView) -> Color {
    if run_result_is_refusal(agent) {
        theme::RED
    } else if run_result_is_warning(agent) {
        theme::AMBER
    } else {
        theme::MUTED
    }
}

/// Whether the result row belongs to the warned mark, so it is drawn as a caution
/// (amber) rather than ordinary detail beside a `✓`.
pub fn run_result_is_warning(agent: &AgentView) -> bool {
    matches!(agent.recent.last(), Some(SessionEnd::Warned { .. }))
}

/// Whether the result row is a refusal/no-work, so it is drawn as a caution and not
/// as ordinary detail beside a `✓`.
pub fn run_result_is_refusal(agent: &AgentView) -> bool {
    matches!(
        agent.recent.last(),
        Some(SessionEnd::Refused { .. } | SessionEnd::NoWork { .. })
    )
}

/// The one word a compact board card shows for the newest run's failure.
///
/// An outage must be visible without opening the agent: the newest failed run
/// replaces the last-work word with `✗ HTTP 500` (or `✗ model unreachable`).
/// Refused and warned runs keep their last-work word; the strip and the panel
/// still carry their mark (W67-3).
pub fn last_work_word(agent: &AgentView) -> Option<String> {
    if let Some(word) = newest_failure_word(agent) {
        return Some(word);
    }
    let mut best: Option<String> = None;
    for line in agent.last_work.iter().rev() {
        if let Some((repository, number)) = pull_work_reference(line) {
            // The reference is the fact a person needs; the label is what gives way
            // when a compact line is tight. `PR #100` stays `#100`, never `PR#10`.
            // A live state that is no longer `open` is kept beside it, so a merged
            // request does not look outstanding on the board.
            let state = repository
                .and_then(|repository| pull_state(agent, repository, number))
                .filter(|state| *state != "open");
            let reference = work_identity(repository, Some(number), None);
            best = Some(match state {
                Some(state) => format!("{reference} {state}"),
                None => reference,
            });
            break;
        }
        if let Some(rest) = line.strip_prefix("issue #") {
            best = Some(format!("#{}", leading_number(rest)));
        } else if let Some((repository, number)) = comment_work_reference(line) {
            best.get_or_insert_with(|| work_identity(repository, Some(number), None));
        } else if let Some((repository, branch)) = push_work_reference(line) {
            // The card's bottom border has room for the identity when it fits; when
            // it does not, the border's whole-word fit appends `…`. Take the whole
            // value here: a fixed seven-character cut made `fix/readme-typo` read
            // `fix/rea` with no sign that anything was missing.
            best.get_or_insert_with(|| work_identity(repository, None, Some(branch)));
        } else if let Some(rest) = line.strip_prefix("local change ") {
            best.get_or_insert_with(|| rest.split(',').next().unwrap_or(rest).trim().to_owned());
        } else if line == "local commit" || line == "local git change" {
            best.get_or_insert_with(|| "local".to_owned());
        }
    }
    best
}

fn leading_number(text: &str) -> String {
    text.chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect::<String>()
}

/// Whether the compact card's word is a newest-run failure, so it is drawn red.
pub fn last_work_is_failure(agent: &AgentView) -> bool {
    newest_failure_word(agent).is_some()
}

/// The last-work identity (`repository#4`, a branch in its repository, or the older
/// `#4`/bare branch) without letting a later failure replace it. The compact floor
/// uses this beside a cleanup code.
pub fn last_work_identity(agent: &AgentView) -> Option<String> {
    let mut best: Option<String> = None;
    for line in agent.last_work.iter().rev() {
        if let Some((repository, number)) = pull_work_reference(line) {
            return Some(work_identity(repository, Some(number), None));
        }
        if let Some(rest) = line.strip_prefix("issue #") {
            best = Some(format!("#{}", leading_number(rest)));
        } else if let Some((repository, number)) = comment_work_reference(line) {
            best.get_or_insert_with(|| work_identity(repository, Some(number), None));
        } else if let Some((repository, branch)) = push_work_reference(line) {
            // The dense floor row keeps the repository with the branch; the row's
            // own fit decides how much of the identity is visible.
            best.get_or_insert_with(|| work_identity(repository, None, Some(branch)));
        } else if let Some(rest) = line.strip_prefix("local change ") {
            best.get_or_insert_with(|| rest.split(',').next().unwrap_or(rest).trim().to_owned());
        } else if line == "local commit" || line == "local git change" {
            best.get_or_insert_with(|| "local".to_owned());
        }
    }
    best
}

/// `✗ HTTP 500` / `✗ model unreachable` for the newest failed run. `None` when the
/// newest run did not fail.
pub fn newest_failure_word(agent: &AgentView) -> Option<String> {
    if let Some(leftover) = agent.leftover.as_deref() {
        return Some(leftover_words(leftover).to_owned());
    }
    match agent.recent.last() {
        Some(SessionEnd::Failed { reason }) => Some(format!("✗ {}", short_failure(reason))),
        Some(SessionEnd::TimedOut) => Some("◷ timeout".to_owned()),
        _ => None,
    }
}

/// The shortest failure word that still carries an HTTP status and, for a
/// provider refusal, the one repair the reader has to take.
///
/// `✗ HTTP 401 check key` / `✗ HTTP 403 check access`. Unknown failures keep the
/// old tight words (`✗ net`, `◷ timeout`, `⚠ leftover`).
pub fn tight_failure_word(agent: &AgentView) -> Option<String> {
    if let Some(leftover) = agent.leftover.as_deref() {
        return Some(leftover_short(leftover).to_owned());
    }
    if let Some(SessionEnd::Failed { reason }) = agent.recent.last() {
        if let Some(failure) = crate::model::provider_failure_in(reason) {
            match failure.status {
                401 => return Some("✗ HTTP 401 check key".to_owned()),
                403 => return Some("✗ HTTP 403 check access".to_owned()),
                _ => {}
            }
        }
        if let Some(code) = http_status_in(reason) {
            return Some(format!("✗ HTTP {code}"));
        }
    }
    newest_failure_word(agent)
}

/// The one word a two-column list line can hold.
///
/// It is the compact cleanup state, the short failure word, or the last-work word.
/// The name, count and this word stay on a line whose login may have to give way;
/// the Agent screen and footer keep the longer form.
pub fn list_word(agent: &AgentView) -> Option<String> {
    if let Some(leftover) = agent.leftover.as_deref() {
        // The compact line keeps the distinction (`live` versus `unverified`); the
        // Agent screen and footer carry the full state sentence.
        return Some(leftover_short(leftover).to_owned());
    }
    if let Some(SessionEnd::Failed { reason }) = agent.recent.last() {
        return Some(format!("✗ {}", short_failure(reason)));
    }
    last_work_word(agent)
}

/// The full failure word for a board card: `✗ HTTP 500 from the model` or
/// `✗ model unreachable`. The list form uses [`newest_failure_word`]'s shorter
/// spelling because a line has room for one work word, not a sentence (W67-3).
pub fn card_word(agent: &AgentView) -> Option<String> {
    if let Some(leftover) = agent.leftover.as_deref() {
        return Some(leftover_words(leftover).to_owned());
    }
    if let Some(SessionEnd::Failed { reason }) = agent.recent.last() {
        return Some(format!("✗ {}", failure_words(reason)));
    }
    last_work_word(agent)
}

fn short_failure(reason: &str) -> String {
    if let Some(failure) = crate::model::provider_failure_in(reason) {
        match failure.status {
            401 => return "401 check key".to_owned(),
            403 => return "403 check access".to_owned(),
            _ => {}
        }
    }
    if let Some(code) = http_status_in(reason) {
        return code.to_string();
    }
    if reason
        .to_ascii_lowercase()
        .contains("cannot reach the model")
    {
        return "net".to_owned();
    }
    "failed".to_owned()
}

/// One whole-word failure line for a card: keep the HTTP status first (the fact a
/// person needs to tell a provider problem from a bad model name), then the
/// shortest honest phrase for the transport cases.
///
/// A provider envelope is parsed once, so `AUTH: 401: {json}` from DSH, `401: …`
/// from Pi, `unexpected status 401 …` from Codex and `… HTTP 403 …` from the
/// product's own model call all reach the same category, provider sentence and
/// repair as the model form. A number or a sentence without an envelope is not a
/// provider failure and keeps its own words.
pub fn failure_words(reason: &str) -> String {
    if let Some(failure) = crate::model::provider_failure_in(reason) {
        return match failure.status {
            401 | 403 => crate::model::run_refusal_words(failure.status, &failure.message),
            code @ 502..=504 => {
                let detail = if failure.message.trim().is_empty() {
                    String::new()
                } else {
                    format!(": {}", failure.message)
                };
                format!("the model is temporarily unavailable (HTTP {code}){detail}")
            }
            code => {
                if failure.message.trim().is_empty() {
                    format!("HTTP {code} from the model")
                } else {
                    format!("HTTP {code}: {}", failure.message)
                }
            }
        };
    }
    let lower = reason.to_ascii_lowercase();
    if lower.contains("cannot reach the model") {
        if let Some(errno) = errno_in(reason) {
            return format!("model unreachable (errno {errno})");
        }
        return "model unreachable".to_owned();
    }
    if lower.contains("no answer within") {
        return "model timed out".to_owned();
    }
    if lower.contains("bad_key") || lower.contains("refused the api key") {
        return "the API key was refused".to_owned();
    }
    if lower.contains("model_not_found") {
        return "the model name was not found".to_owned();
    }
    // This branch is engine prose (a provider/transport sentence), not the agent's
    // own final summary, so the engine-word map still applies.
    plain(&first_clause(reason))
}

fn http_status_in(text: &str) -> Option<u16> {
    for marker in ["HTTP ", "HTTP/1.1 ", "HTTP/1.0 ", "status "] {
        if let Some(rest) = text.split(marker).nth(1) {
            let digits: String = rest
                .chars()
                .skip_while(|ch| !ch.is_ascii_digit())
                .take_while(|ch| ch.is_ascii_digit())
                .collect();
            if let Ok(code) = digits.parse::<u16>()
                && (400..=599).contains(&code)
            {
                return Some(code);
            }
        }
    }
    None
}

fn errno_in(text: &str) -> Option<String> {
    let at = text.find("errno ")? + "errno ".len();
    let digits: String = text[at..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

/// Whether a word is one the product must not show. Used by the render tests.
pub const BANNED: [&str; 9] = [
    "session",
    "provisioning",
    "token",
    "endpoint",
    "missing",
    "blocked",
    "process group",
    "loopback",
    "2xx",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_api::EndpointTest;
    use std::time::Duration;

    fn agent(session: SessionState, desired: Desired) -> AgentView {
        AgentView {
            name: "agent-1".to_owned(),
            login: "gewu-agent-1".to_owned(),
            provisioning: Provisioning::Ready,
            desired,
            session,
            sessions_since_start: 4,
            runs_total: 4,
            recent: vec![
                SessionEnd::Succeeded,
                SessionEnd::Failed {
                    reason: "model error".to_owned(),
                },
            ],
            instruction_chars: 4,
            instruction_first_line: Some("work".to_owned()),
            instruction: Some("work".to_owned()),
            instruction_lines: 1,
            activity: Some("commented #12".to_owned()),
            activity_at: Some(SystemTime::now() - Duration::from_secs(120)),
            last_error: None,
            last_result: None,
            last_failure: None,
            leftover: None,
            current_tool: None,
            current_tool_seconds: 0,
            retrying: None,
            last_work: Vec::new(),
            pull_states: Vec::new(),
            no_assigned_work: false,
            last_work_result: None,
            last_result_is_work: false,
            program: "builtin".to_owned(),
            program_label: "built-in engine".to_owned(),
            unknown_program: None,
            program_installed: true,
            program_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            protocol: "chat-completions".to_owned(),
            base_url: "http://127.0.0.1:9/v1".to_owned(),
            model: "lab-chat-1".to_owned(),
            vision: false,
            key_present: true,
            model_test: EndpointTest::NotRun,
            program_error: None,
            active_program: None,
            next_program: None,
            codex_sandbox: None,
            workspace_access: "read-write".to_owned(),
            tool_profile: "default".to_owned(),
            pending_steers: 0,
            last_steer_summary: None,
            last_steer_at: None,
            mid_turn_steer_supported: false,
        }
    }

    #[test]
    fn c5_a_retried_503_is_named_without_a_failed_mark() {
        let mut agent = agent(
            SessionState::Running {
                number: 1,
                since: SystemTime::now(),
            },
            Desired::Started,
        );
        agent.retrying = Some("the provider answered HTTP 503: temporarily unavailable".to_owned());
        let line = retry_line(&agent).expect("a retrying line");
        assert!(line.starts_with('◐'), "{line}");
        assert!(line.contains("HTTP 503"), "{line}");
        assert!(line.contains("retrying"), "{line}");
        assert!(!line.contains('✗'), "{line}");
        agent.retrying = None;
        assert!(retry_line(&agent).is_none());
    }

    #[test]
    fn every_forgejo_state_has_a_symbol_a_word_and_no_engine_word() {
        for state in [
            ForgejoState::Missing,
            ForgejoState::Fetching { percent: Some(42) },
            ForgejoState::Preparing,
            ForgejoState::Starting,
            ForgejoState::Running,
            ForgejoState::Stopped,
            ForgejoState::Failed {
                reason: "endpoint refused the token".to_owned(),
            },
        ] {
            let face = forgejo_face(&state);
            assert!(matches!(face.symbol, '●' | '◐' | '○'));
            assert!(!face.word.is_empty());
            let written = format!("{} {}", face.word, face.status).to_ascii_lowercase();
            for word in BANNED {
                assert!(!written.contains(word), "{written} contains {word}");
            }
        }
    }

    #[test]
    fn every_agent_state_has_a_symbol_a_word_and_no_engine_word() {
        let states = [
            (
                SessionState::Running {
                    number: 1,
                    since: SystemTime::now(),
                },
                Desired::Started,
            ),
            (
                SessionState::Restarting {
                    next_at: SystemTime::now() + Duration::from_secs(8),
                    last: SessionEnd::Succeeded,
                },
                Desired::Started,
            ),
            (
                SessionState::Blocked {
                    reason: "needs an instruction".to_owned(),
                },
                Desired::Started,
            ),
            (
                SessionState::Blocked {
                    reason: "needs a model".to_owned(),
                },
                Desired::Started,
            ),
            (
                SessionState::Blocked {
                    reason: "waiting for Forgejo".to_owned(),
                },
                Desired::Started,
            ),
            (SessionState::Idle, Desired::Stopped),
            (SessionState::Idle, Desired::Started),
        ];
        for (session, desired) in states {
            let face = agent_face(&agent(session, desired));
            assert!(matches!(face.symbol, '●' | '◐' | '○'));
            let written = format!("{} {}", face.word, face.status).to_ascii_lowercase();
            for word in BANNED {
                assert!(!written.contains(word), "{written} contains {word}");
            }
        }
    }

    #[test]
    fn a_blocked_agent_wears_an_unfilled_ring_not_the_working_circle() {
        let face = agent_face(&agent(
            SessionState::Blocked {
                reason: "needs an instruction".to_owned(),
            },
            Desired::Started,
        ));
        assert_eq!(face.symbol, '○');
        assert_eq!(face.word, "needs an instruction");
        let working = agent_face(&agent(
            SessionState::Running {
                number: 1,
                since: SystemTime::now(),
            },
            Desired::Started,
        ));
        assert_eq!(working.symbol, '●');
    }

    #[test]
    fn c5_a_silent_native_wait_shows_elapsed_working_time() {
        for program in ["dsh", "opencode"] {
            let mut waiting = agent(
                SessionState::Running {
                    number: 1,
                    since: SystemTime::now() - Duration::from_secs(130),
                },
                Desired::Started,
            );
            waiting.program = program.to_owned();
            let face = agent_face(&waiting);
            assert_eq!(face.symbol, '●');
            assert!(face.word.starts_with("working "), "{program}: {face:?}");
            assert!(face.word.contains("2m 1"), "{program}: {face:?}");
            waiting.program = "pi".to_owned();
            assert_eq!(agent_face(&waiting).word, "working");
        }
    }

    #[test]
    fn the_blocked_reasons_become_the_cards_words() {
        assert_eq!(
            blocked_words("needs an instruction"),
            "needs an instruction"
        );
        assert_eq!(blocked_words("needs a model"), "needs a model");
        assert_eq!(blocked_words("needs a model key"), "needs a model key");
        assert_eq!(
            blocked_words("choose this agent's connection and model"),
            "choose connection and model"
        );
        assert_eq!(
            blocked_words("Codex is not installed"),
            "program not installed"
        );
        assert_eq!(
            blocked_words("unknown saved program `potato`"),
            "unknown saved program"
        );
        assert_eq!(blocked_words("waiting for Forgejo"), "waiting for Forgejo");
        assert_eq!(blocked_words("account not ready"), "account not ready");
        assert_eq!(blocked_words("something else"), "needs help");
    }

    #[test]
    fn activities_are_written_out_and_engine_prose_is_cleaned() {
        assert_eq!(activity_words("commented #12"), "commented on #12");
        assert_eq!(activity_words("opened PR #4"), "opened pull request #4");
        assert_eq!(activity_words("commented on #12"), "commented on #12");
        assert_eq!(activity_words("opened #4"), "opened pull request #4");
        assert_eq!(activity_words("updated #4"), "updated pull request #4");
        assert!(!plain("this session token endpoint is blocked").contains("session"));
        assert_eq!(
            plain("`agent-4` is connected as `gewu-agent-4`"),
            "agent-4 is connected as gewu-agent-4"
        );
    }

    #[test]
    fn activity_in_keeps_the_age_after_cutting_the_action() {
        let mut agent = agent(SessionState::Idle, Desired::Stopped);
        agent.activity = Some("opened pull request #20".to_owned());
        agent.activity_at = Some(SystemTime::now() - Duration::from_secs(7200));
        agent.last_result = None;
        agent.last_work_result = None;
        for width in [18, 24, 28, 36, 60] {
            let line = activity_in(&agent, width).expect("an activity line");
            assert!(
                super::super::text::width(&line) <= width,
                "width {width}: the line overflows: {line:?}"
            );
            assert!(
                line.contains("2h"),
                "width {width}: the age was cut from the activity: {line:?}"
            );
            if width >= 24 {
                assert!(
                    line.contains("#20"),
                    "width {width}: the action identity was lost: {line:?}"
                );
            }
        }
    }

    #[test]
    fn cleanup_categories_use_their_own_prefix_not_a_shared_phrase() {
        // Every one of these contains "cannot be verified"; only the exact prefix
        // may decide the state.
        let cleanup = "cleanup unverified: the run's ending cannot be verified: permission denied";
        let unowned = "unverified leftover: a live process group cannot be verified as this run's";
        let live = "live leftover: a run process (pid 4) could not be stopped";
        assert_eq!(leftover_words(cleanup), "⚠ cleanup unverified");
        assert_eq!(leftover_short(cleanup), "⚠ unverified");
        assert_eq!(blocked_words(cleanup), "cleanup unverified");
        assert_eq!(leftover_words(unowned), "⚠ unverified leftover");
        assert_eq!(leftover_short(unowned), "⚠ unowned");
        assert_eq!(blocked_words(unowned), "unverified leftover");
        assert_eq!(leftover_words(live), "⚠ live leftover");
        assert_eq!(leftover_short(live), "⚠ live");
        assert_eq!(blocked_words(live), "live leftover");
    }

    #[test]
    fn a_run_summary_keeps_its_words_and_status_labels_are_exact() {
        // F3: the engine-word/status map is not applied to the model's own sentence.
        assert_eq!(
            first_clause("I could not read the missing file."),
            "I could not read the missing file"
        );
        assert_eq!(
            first_clause("The endpoint session token is missing."),
            "The endpoint session token is missing"
        );
        assert_eq!(blocked_words("cleanup unverified: x"), "cleanup unverified");
        assert_eq!(blocked_words("live leftover: x"), "live leftover");
        assert_eq!(
            blocked_words("unverified leftover: x"),
            "unverified leftover"
        );
        assert_eq!(blocked_words("blocked"), "needs help");
        assert_eq!(
            blocked_words("needs an instruction"),
            "needs an instruction"
        );
    }

    #[test]
    fn a_tool_failure_keeps_the_tool_words() {
        // Correction 8, NB1: the failure row is the tool's own diagnostic. The
        // engine-word translation turned `cat: missing.txt` into a different file
        // name on the card; a tool's file name is not engine prose.
        assert_eq!(
            tool_failure("shell: cat: missing.txt: No such file or directory"),
            "shell: cat: missing.txt: No such file or directory"
        );
        assert_eq!(
            tool_failure("shell: token.txt: Permission denied"),
            "shell: token.txt: Permission denied"
        );
    }

    #[test]
    fn the_card_reads_the_total_run_count_not_the_session_counter() {
        let mut agent = agent(SessionState::Idle, Desired::Stopped);
        agent.sessions_since_start = 1;
        agent.runs_total = 7;
        assert_eq!(run_count(&agent), "run 7");
        let refused = SessionEnd::Refused {
            reason: "I could not do it".to_owned(),
        };
        assert_eq!(session_symbol(&refused).0, '⊘');
        assert_eq!(
            session_symbol(&SessionEnd::NoWork {
                reason: "nothing assigned".to_owned(),
            })
            .0,
            '∅'
        );
    }

    #[test]
    fn a_native_auth_envelope_keeps_its_status_message_and_repair() {
        let raw = "AUTH: 401: {\"message\":\"Incorrect API key provided: sk-synthetic-dsh-0001\",\"type\":\"invalid_request_error\",\"code\":\"invalid_api_key\"}";
        let words = failure_words(raw);
        assert!(words.contains("HTTP 401"), "{words}");
        assert!(words.contains("provider refused the API key"), "{words}");
        assert!(words.contains("Incorrect API key provided"), "{words}");
        assert!(words.contains("check the key"), "{words}");
        assert!(!words.contains('{'), "{words}");
        assert!(!words.contains("sk-synthetic"), "{words}");

        let forbidden =
            "AUTH: 403: {\"message\":\"You do not have permission to use this model.\"}";
        let words = failure_words(forbidden);
        assert!(words.contains("HTTP 403"), "{words}");
        assert!(words.contains("access denied"), "{words}");
        assert!(words.contains("check the model and its access"), "{words}");
        assert!(words.contains("You do not have permission"), "{words}");
        assert!(!words.contains("check the key"), "{words}");
    }

    #[test]
    fn tight_words_keep_the_provider_repair_for_a_refusal() {
        let mut refused = agent(SessionState::Idle, Desired::Stopped);
        refused.recent = vec![SessionEnd::Failed {
            reason: "AUTH: 401: {\"message\":\"Incorrect API key provided: <redacted>\"}"
                .to_owned(),
        }];
        assert_eq!(
            tight_failure_word(&refused).as_deref(),
            Some("✗ HTTP 401 check key")
        );
        assert_eq!(list_word(&refused).as_deref(), Some("✗ 401 check key"));

        refused.recent = vec![SessionEnd::Failed {
            reason: "AUTH: 403: {\"message\":\"You do not have permission to use this model.\"}"
                .to_owned(),
        }];
        assert_eq!(
            tight_failure_word(&refused).as_deref(),
            Some("✗ HTTP 403 check access")
        );
        assert_eq!(list_word(&refused).as_deref(), Some("✗ 403 check access"));
    }

    #[test]
    fn an_ordinary_sentence_or_number_is_not_a_provider_failure() {
        for reason in [
            "I counted 401 lines and the model answered normally",
            "the native program exited with code 1",
            "write refused: HTTP 403",
        ] {
            let words = failure_words(reason);
            assert!(!words.contains("check the key"), "{reason} -> {words}");
            assert!(
                !words.contains("check the model and its access"),
                "{reason} -> {words}"
            );
        }
        assert_eq!(
            failure_words("the native program exited with code 1"),
            "the native program exited with code 1"
        );
    }
}
