//! The model client: one direct request to the endpoint an agent names.
//!
//! There is no relay and no proxy: a run reads its agent's endpoint, model id and
//! key, and posts one chat request to that endpoint. The shape is the widely used
//! OpenAI-compatible chat-completions shape — a `model`, a list of `messages`, and a
//! list of `tools` — because that is what a self-hosted or vendor endpoint that a
//! person can name is most likely to speak.
//!
//! **The exchange is not streamed, deliberately.** A streaming reply would arrive as
//! many partial chunks, and the transcript has to hold *the reply as received* as one
//! append-only record. One non-streaming exchange is one request and one reply, which
//! makes the record exact, the error taxonomy small, and the loop a plain sequence of
//! turns. A streamed exchange can be added later without changing the loop or the
//! record: it would fill the same reply before the turn ends.
//!
//! Every failure has a class ([`ModelError::class`]), so a screen can say *what kind*
//! of failure it was without repeating the message. No error, and no request body,
//! ever carries the key: the key travels only in the `Authorization` header, which is
//! recorded as `Bearer <redacted>`.

use std::fmt;
use std::io::ErrorKind;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::credentials::Secret;
use crate::words;

/// How long one model exchange may take, unless the run has less time left.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// How long the "test this endpoint" action waits. Short, because a person is
/// waiting for it and a wrong endpoint should say so quickly.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// The most tokens one reply may hold.
pub const DEFAULT_MAX_TOKENS: u32 = 2048;

/// The most reply body that is kept in a transcript line.
pub const MAX_BODY_BYTES: usize = 128 * 1024;

/// The most of a tool's output that is sent back to the model, and recorded.
pub const MAX_TOOL_OUTPUT: usize = 16 * 1024;

/// The name of the one tool an agent declares.
pub const SHELL_TOOL: &str = "shell";

/// One model conversation, ready to be written as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    /// `system`, `user`, `assistant` or `tool`.
    pub role: String,
    /// The text, when there is text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// The tool calls an assistant message asks for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// Which tool call a tool message is answering.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    /// The system message that sets the agent up.
    pub fn system(text: impl Into<String>) -> Self {
        Self::text("system", text)
    }

    /// A message from the person (or, here, the agent's instruction).
    pub fn user(text: impl Into<String>) -> Self {
        Self::text("user", text)
    }

    /// A message from the model.
    pub fn assistant(content: Option<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".to_owned(),
            content,
            tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
            tool_call_id: None,
        }
    }

    /// The result of one tool call, answering its id.
    pub fn tool(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_owned(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: Some(call_id.into()),
        }
    }

    fn text(role: &str, text: impl Into<String>) -> Self {
        Self {
            role: role.to_owned(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
        }
    }
}

/// One function the model may ask to have called.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// The model's own id for this call, echoed back with the result.
    pub id: String,
    /// Always `function`; kept so the wire shape round-trips.
    #[serde(rename = "type", default = "function_kind")]
    pub kind: String,
    /// The function and its arguments, as JSON text.
    pub function: FunctionCall,
}

/// The name and arguments of one tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionCall {
    /// The declared tool's name.
    pub name: String,
    /// The arguments, as the model wrote them: a JSON object, in text.
    pub arguments: String,
}

fn function_kind() -> String {
    "function".to_owned()
}

/// One tool an agent declares to the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolSpec {
    /// Always `function`.
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// What the tool is and how to call it.
    pub function: FunctionSpec,
}

/// The description of one declared tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FunctionSpec {
    /// The tool's name.
    pub name: &'static str,
    /// What the tool does, in the model's words.
    pub description: &'static str,
    /// The JSON schema of the arguments.
    pub parameters: serde_json::Value,
}

/// The declared tools of every agent: exactly one, `shell`.
///
/// The old signature declares an unconfined run; a real run uses
/// [`tools_with`] and passes the method its plan actually has, so the
/// description never says "not confinement" about a confined run (W31-9).
pub fn tools() -> Vec<ToolSpec> {
    tools_with(false, crate::confinement::Method::None)
}

/// The `shell` description for the mechanism the run actually has.
fn shell_description(method: crate::confinement::Method) -> &'static str {
    use crate::confinement::Method;
    match method {
        Method::Landlock => {
            "Run one shell command with the agent's workspace as its working directory. \
             The run is confined with Landlock: it can read its workspace, this run's \
             private temporary directory, the system tools, /etc, /proc and /sys, \
             but not the product's saved keys, your home, /run/user, /dev/shm or another run's files. It is \
             not a container."
        }
        Method::Bwrap => {
            "Run one shell command with the agent's workspace as its working directory. \
             The run is confined with bubblewrap (user and mount namespaces): it can \
             read its workspace, this run's private temporary directory and the system \
             tools, but not the product's saved keys, your home or another run's files. \
             It is not a container."
        }
        Method::Unshare => {
            "Run one shell command with the agent's workspace as its working directory. \
             The run is confined with user and mount namespaces (unshare): it can read \
             its workspace, this run's private temporary directory and the system tools, \
             but not the product's saved keys, your home or another run's files. It is \
             not a container."
        }
        Method::None => {
            "Run one shell command with the agent's workspace as its working directory. \
             This run is not confined on this computer: the command runs with your own \
             rights and can read what you can read. The workspace is a directory, not a \
             sandbox."
        }
    }
}

/// The declared tools of a run: `shell`, plus the Forgejo tools when the run's
/// context says the agent can use them.
pub fn tools_with(forgejo: bool, method: crate::confinement::Method) -> Vec<ToolSpec> {
    tools_with_permissions(
        forgejo,
        &crate::engine::settings::RolePermissions::default(),
        method,
    )
}

/// The declared tools of a run with explicit role Forgejo permissions.
pub fn tools_with_permissions(
    forgejo: bool,
    permissions: &crate::engine::settings::RolePermissions,
    method: crate::confinement::Method,
) -> Vec<ToolSpec> {
    let mut declared = vec![ToolSpec {
        kind: "function",
        function: FunctionSpec {
            name: SHELL_TOOL,
            description: shell_description(method),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The shell command to run, as one line handed to bash -c (or /bin/sh -c on a host without bash)."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        },
    }];
    if forgejo {
        declared.extend(forgejo_tools_for_permissions(permissions));
    }
    declared
}

/// The declared tools with no confinement named, kept for callers that do not have a
/// run method (tests and the model's own tool-schema checks).
pub fn tools_with_forgejo(forgejo: bool) -> Vec<ToolSpec> {
    tools_with(forgejo, crate::confinement::Method::None)
}

/// The six Forgejo tools, with the limits their descriptions state.
///
/// The schemas are the model's whole contract: a repository is `owner/name`, a number
/// is the issue or pull-request number, and no call takes a token. The descriptions
/// say what the tool can touch and which bound applies, so the model is told the same
/// limits the tool enforces.
pub(crate) fn forgejo_tools() -> Vec<ToolSpec> {
    let repository = || {
        serde_json::json!({
            "type": "string",
            "description": "The repository as `owner/name`, cloned into your workspace. Any other repository is refused."
        })
    };
    let number = || {
        serde_json::json!({
            "type": "integer",
            "minimum": 1,
            "description": "The issue or pull-request number in that repository."
        })
    };
    vec![
        ToolSpec {
            kind: "function",
            function: FunctionSpec {
                name: crate::forgejo_tools::LIST_ASSIGNED_ISSUES,
                description: "List the open issues assigned to your own Forgejo account in the \
                    repositories cloned into your workspace: repository, number, title, labels \
                    and when each was updated. Read only; at most 50, and a cut is declared.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": false
                }),
            },
        },
        ToolSpec {
            kind: "function",
            function: FunctionSpec {
                name: crate::forgejo_tools::READ_ISSUE_OR_PULL,
                description: "Read one issue or pull request, with bounded UTF-8-safe pagination \
                    for long bodies and comments, from a repository cloned into your workspace. \
                    Defaults return up to 8 KiB of body and up to 20 comments (each cut at 2 KiB); \
                    pass `body_offset` (and optional `body_limit` up to 16384) to read remaining \
                    body chunks losslessly, or `comment_offset` / `comment_limit` to page through \
                    comments.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "repository": repository(),
                        "number": number(),
                        "body_offset": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "Optional UTF-8 byte offset to resume reading a truncated body (default 0). When > 0, comments are omitted by default unless `include_comments` is true."
                        },
                        "body_limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 16384,
                            "description": "Optional max body bytes for this call (default 8192, max 16384)."
                        },
                        "include_comments": {
                            "type": "boolean",
                            "description": "Whether to include comments in this reply (default true when body_offset == 0, false when body_offset > 0)."
                        },
                        "comment_offset": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "Optional 0-based comment index to start reading from (default 0). When > 0 and body_offset is omitted, the body is omitted so full space goes to comments."
                        },
                        "comment_limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 20,
                            "description": "Optional max comments to fetch for this call (default 20, max 20)."
                        }
                    },
                    "required": ["repository", "number"],
                    "additionalProperties": false
                }),
            },
        },
        ToolSpec {
            kind: "function",
            function: FunctionSpec {
                name: crate::forgejo_tools::COMMENT,
                description: "Write one comment on an issue or pull request in a repository \
                    cloned into your workspace, as your own Forgejo account. This is a \
                    write: it counts against this run's bound of 8 writes. At most 8 KiB.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "repository": repository(),
                        "number": number(),
                        "body": {
                            "type": "string",
                            "description": "The comment text, non-empty and at most 8192 bytes."
                        }
                    },
                    "required": ["repository", "number", "body"],
                    "additionalProperties": false
                }),
            },
        },
        ToolSpec {
            kind: "function",
            function: FunctionSpec {
                name: crate::forgejo_tools::LIST_MY_PULL_REQUESTS,
                description: "List your own open pull requests in the repositories cloned into \
                    your workspace: repository, number, title, head -> base and web URL. Read only.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": false
                }),
            },
        },
        ToolSpec {
            kind: "function",
            function: FunctionSpec {
                name: crate::forgejo_tools::OPEN_PULL_REQUEST,
                description: "Open a pull request from the checked-out branch of a repository \
                    cloned into your workspace into that repository's default branch. The branch \
                    must not be the base, must have commits the base lacks, must already be on \
                    the remote, and must have no open pull request for the pair; otherwise \
                    nothing is written and the result names the existing request. This is a \
                    write: it counts against this run's bound of 8 writes.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "repository": repository(),
                        "title": {
                            "type": "string",
                            "description": "The pull request's title, non-empty."
                        },
                        "body": {
                            "type": "string",
                            "description": "The pull request's body, when there is one."
                        }
                    },
                    "required": ["repository", "title"],
                    "additionalProperties": false
                }),
            },
        },
        ToolSpec {
            kind: "function",
            function: FunctionSpec {
                name: crate::forgejo_tools::UPDATE_PULL_REQUEST,
                description: "Change the title and/or body of your own open pull request for the \
                    checked-out branch of a repository cloned into your workspace. Only the \
                    agent's own open request whose head is that branch, whose base is the default \
                    branch and whose repository is the same may be updated; another account's \
                    request is never changed. This is a write: it counts against this run's \
                    bound of 8 writes.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "repository": repository(),
                        "number": number(),
                        "title": {
                            "type": "string",
                            "description": "The new title, when it should change; non-empty."
                        },
                        "body": {
                            "type": "string",
                            "description": "The new body, when it should change."
                        }
                    },
                    "required": ["repository", "number"],
                    "additionalProperties": false
                }),
            },
        },
    ]
}

/// Tiered Forgejo tools enabled for one role's [`RolePermissions`].
pub(crate) fn forgejo_tools_for_permissions(
    permissions: &crate::engine::settings::RolePermissions,
) -> Vec<ToolSpec> {
    let mut tools = forgejo_tools();
    let repository = || {
        serde_json::json!({
            "type": "string",
            "description": "The repository as `owner/name`, cloned into your workspace."
        })
    };
    let number = || {
        serde_json::json!({
            "type": "integer",
            "minimum": 1,
            "description": "The issue or pull-request number in that repository."
        })
    };
    let string_array = |desc: &str| {
        serde_json::json!({
            "type": "array",
            "items": { "type": "string" },
            "description": desc
        })
    };
    if permissions.triage {
        tools.extend([
            ToolSpec {
                kind: "function",
                function: FunctionSpec {
                    name: crate::forgejo_tools::LIST_ISSUES,
                    description: "List issues in a repository cloned into your workspace, optionally filtered by state (`open`, `closed`, `all`) and label names. Read only.",
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "repository": repository(),
                            "state": {
                                "type": "string",
                                "enum": ["open", "closed", "all"],
                                "description": "Issue state filter (default `open`)."
                            },
                            "labels": string_array("Optional label names to filter by.")
                        },
                        "required": ["repository"],
                        "additionalProperties": false
                    }),
                },
            },
            ToolSpec {
                kind: "function",
                function: FunctionSpec {
                    name: crate::forgejo_tools::CREATE_ISSUE,
                    description: "Create a new issue in a cloned repository, optionally setting assignees and labels. Counts against the per-run write bound.",
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "repository": repository(),
                            "title": { "type": "string", "description": "Non-empty issue title." },
                            "body": { "type": "string", "description": "Issue description (at most 8192 bytes)." },
                            "assignees": string_array("Optional Forgejo login names to assign (e.g. `gewu-coder`)."),
                            "labels": string_array("Optional label names to attach (missing labels are created automatically).")
                        },
                        "required": ["repository", "title"],
                        "additionalProperties": false
                    }),
                },
            },
            ToolSpec {
                kind: "function",
                function: FunctionSpec {
                    name: crate::forgejo_tools::UPDATE_ISSUE,
                    description: "Update an existing issue's title, body, state (`open`/`closed`), assignees, and/or labels. Counts against the per-run write bound.",
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "repository": repository(),
                            "number": number(),
                            "title": { "type": "string", "description": "Updated title." },
                            "body": { "type": "string", "description": "Updated body." },
                            "state": { "type": "string", "enum": ["open", "closed"], "description": "Updated state." },
                            "assignees": string_array("Replace assignees with these Forgejo logins."),
                            "labels": string_array("Replace labels with these label names.")
                        },
                        "required": ["repository", "number"],
                        "additionalProperties": false
                    }),
                },
            },
        ]);
    }
    if permissions.review {
        tools.extend([
            ToolSpec {
                kind: "function",
                function: FunctionSpec {
                    name: crate::forgejo_tools::LIST_PULL_REQUESTS,
                    description: "List all open pull requests in a cloned repository (author, title, head -> base, URL). Read only.",
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "repository": repository()
                        },
                        "required": ["repository"],
                        "additionalProperties": false
                    }),
                },
            },
            ToolSpec {
                kind: "function",
                function: FunctionSpec {
                    name: crate::forgejo_tools::READ_PULL_DIFF,
                    description: "Read the unified diff of a pull request in a cloned repository with bounded UTF-8-safe byte pagination (up to 16 KiB per call across up to 128 KiB fetched from Forgejo). Read only.",
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "repository": repository(),
                            "number": number(),
                            "diff_offset": {
                                "type": "integer",
                                "minimum": 0,
                                "description": "Optional byte offset into the pull request diff to continue reading (default 0)."
                            },
                            "diff_limit": {
                                "type": "integer",
                                "minimum": 1,
                                "maximum": 16384,
                                "description": "Optional max diff bytes to return for this call (default 16384, max 16384)."
                            }
                        },
                        "required": ["repository", "number"],
                        "additionalProperties": false
                    }),
                },
            },
            ToolSpec {
                kind: "function",
                function: FunctionSpec {
                    name: crate::forgejo_tools::REVIEW_PULL_REQUEST,
                    description: "Submit a formal review (`COMMENT`, `APPROVE`, or `REQUEST_CHANGES`) on another role's open pull request. Self-review of your own pull request is refused. Counts against the per-run write bound.",
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "repository": repository(),
                            "number": number(),
                            "event": {
                                "type": "string",
                                "enum": ["COMMENT", "APPROVE", "REQUEST_CHANGES"],
                                "description": "Review verdict."
                            },
                            "body": {
                                "type": "string",
                                "description": "Review summary (required for COMMENT and REQUEST_CHANGES)."
                            }
                        },
                        "required": ["repository", "number", "event"],
                        "additionalProperties": false
                    }),
                },
            },
        ]);
    }
    if permissions.maintain {
        tools.extend([
            ToolSpec {
                kind: "function",
                function: FunctionSpec {
                    name: crate::forgejo_tools::MERGE_PULL_REQUEST,
                    description: "Merge another role's open pull request that has at least one active non-author APPROVE review and no unresolved REQUEST_CHANGES. Self-merge is refused. Counts against the per-run write bound.",
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "repository": repository(),
                            "number": number(),
                            "method": {
                                "type": "string",
                                "enum": ["merge", "squash", "rebase"],
                                "description": "Merge strategy (default `merge`)."
                            },
                            "title": {
                                "type": "string",
                                "description": "Optional merge commit title."
                            }
                        },
                        "required": ["repository", "number"],
                        "additionalProperties": false
                    }),
                },
            },
            ToolSpec {
                kind: "function",
                function: FunctionSpec {
                    name: crate::forgejo_tools::CREATE_REPOSITORY,
                    description: "Create a new repository under the `team` organisation (initialised with `main`). Never deletes repositories. Counts against the per-run write bound.",
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "name": {
                                "type": "string",
                                "description": "Repository name (1-64 ASCII letters, digits, `-`, `_`, `.`)."
                            },
                            "description": {
                                "type": "string",
                                "description": "Short repository description."
                            },
                            "private": {
                                "type": "boolean",
                                "description": "Whether the repository is private (default true)."
                            }
                        },
                        "required": ["name"],
                        "additionalProperties": false
                    }),
                },
            },
        ]);
    }
    tools
}

/// What one exchange needs: where, which model, which key, how long to wait.
#[derive(Clone)]
pub struct ModelConfig {
    /// The endpoint the agent's configuration names.
    pub endpoint: String,
    /// The model id the agent's configuration names.
    pub model: String,
    /// The key, from the credentials file and nowhere else.
    pub api_key: Secret,
    /// How long the whole exchange may take.
    pub timeout: Duration,
}

/// The tokens a reply used, when the endpoint reports them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Tokens in the request.
    #[serde(default)]
    pub prompt_tokens: u64,
    /// Tokens in the reply.
    #[serde(default)]
    pub completion_tokens: u64,
    /// Tokens in both.
    #[serde(default)]
    pub total_tokens: u64,
}

/// One model reply, as it came back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// The text, when the model wrote any.
    pub content: Option<String>,
    /// The tool calls the model asked for.
    pub tool_calls: Vec<ToolCall>,
    /// The tokens the endpoint reported.
    pub usage: Option<Usage>,
    /// Why the model stopped, when the endpoint says.
    pub finish_reason: Option<String>,
    /// The model id the endpoint answered with.
    pub model: Option<String>,
    /// The reply body exactly as it arrived.
    pub body: String,
}

impl Reply {
    /// The words a screen uses to describe this reply, briefly.
    pub fn summary(&self) -> String {
        let text = match &self.content {
            Some(text) if !text.trim().is_empty() => {
                format!("replied {:?}", excerpt(text, 80))
            }
            _ if !self.tool_calls.is_empty() => {
                format!(
                    "asked for {}",
                    words::counted(self.tool_calls.len(), "tool call", "tool calls")
                )
            }
            _ => "answered with an empty message".to_owned(),
        };
        match self.usage {
            Some(usage) => format!(
                "{text}; {} used",
                words::counted(usage.total_tokens as usize, "token", "tokens")
            ),
            None => text,
        }
    }
}

/// One exchange: the request as sent, and the reply as received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exchange {
    /// The JSON body that was sent, exactly.
    pub request_body: String,
    /// The `Authorization` header as recorded, always with the key redacted.
    pub authorization: String,
    /// What came back.
    pub reply: Reply,
}

/// Why a model exchange did not produce a reply.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    /// The endpoint is not a usable URL.
    #[error("the endpoint {endpoint:?} is not a usable URL: {problem}")]
    BadUrl {
        /// The endpoint as configured.
        endpoint: String,
        /// What is wrong with it.
        problem: String,
    },
    /// The address does not name the completions route. This is checked before a
    /// request is sent, so the screen can say "nothing was sent" truthfully.
    #[error("the endpoint {endpoint:?} does not end in /chat/completions")]
    BadAddress {
        /// The endpoint as configured.
        endpoint: String,
    },
    /// The credentials file records no key for this agent.
    #[error("the credentials file records no model key for this agent")]
    MissingKey,
    /// The endpoint refused the request with 401 (the key) or 403 (access to the
    /// model). The provider's own message is kept, because it is the one sentence
    /// that tells a mistyped key from a missing permission.
    #[error("the endpoint refused the request (HTTP {status}){detail}", detail = if .message.is_empty() { String::new() } else { format!(": {}", .message) })]
    BadKey {
        /// The status the endpoint answered with.
        status: u16,
        /// The provider's own message, bounded to one line, or empty.
        message: String,
    },
    /// The endpoint's models list answered and does not carry the model. The model id
    /// is the field to correct; the completions path already answered. This sentence
    /// states the fact only: the screen's recovery clause is the one correction.
    #[error("the endpoint's models list does not include the model {model:?} (HTTP {status})")]
    ModelNotFound {
        /// The model the agent asked for.
        model: String,
        /// The status the endpoint answered with.
        status: u16,
    },
    /// The endpoint answered 404 at the configured path and its models list did not
    /// answer at all, so the model was never disproved. Only the path is named — the
    /// product must not claim a model fact it never learned. The correction is added
    /// once by the screen, not restated here.
    #[error("the endpoint has no completions route at {endpoint} (HTTP {status}{detail})", detail = if .message.is_empty() { String::new() } else { format!(": {}", .message) })]
    RouteNotFound {
        /// The endpoint as configured.
        endpoint: String,
        /// The status the endpoint answered with.
        status: u16,
        /// The provider's own message, bounded to one line, or empty.
        message: String,
    },
    /// The endpoint answered 404 at the configured path while its models list did
    /// answer and did carry the model. The path is the only thing wrong. The fact
    /// that the model was listed is kept; the correction is added once by the screen.
    #[error(
        "the endpoint has no completions route at {endpoint} (HTTP {status}{detail}); the endpoint's models list does contain the model {model:?}",
        detail = if .message.is_empty() { String::new() } else { format!(": {}", .message) }
    )]
    RouteNotFoundListed {
        /// The endpoint as configured.
        endpoint: String,
        /// The model the agent asked for.
        model: String,
        /// The status the endpoint answered with.
        status: u16,
        /// The provider's own message, bounded to one line, or empty.
        message: String,
    },
    /// The endpoint is rate-limiting the requests.
    #[error("the endpoint rate-limited the request (HTTP {status}{retry})", retry = match .retry_after_secs {
        Some(secs) => format!(", retry after {secs} s"),
        None => String::new(),
    })]
    RateLimited {
        /// The status the endpoint answered with.
        status: u16,
        /// The `Retry-After` the endpoint named, when it named one.
        retry_after_secs: Option<u64>,
    },
    /// The endpoint answered with some other error status.
    ///
    /// The message is the provider's own, reduced to one bounded line; a reply that
    /// carries no message leaves the HTTP status as the whole fact, never the raw
    /// JSON envelope.
    #[error("the endpoint answered HTTP {status}{detail}", detail = if .message.is_empty() { String::new() } else { format!(": {}", .message) })]
    Server {
        /// The status the endpoint answered with.
        status: u16,
        /// The provider's message, bounded to one line, or empty.
        message: String,
    },
    /// The endpoint answered, but not with a usable chat completion.
    #[error("the reply is not a usable chat completion: {problem}")]
    MalformedReply {
        /// What was wrong with it.
        problem: String,
    },
    /// The endpoint answered, but the model did not call the tool the agent's
    /// program needs. A text-only reply proves the connection cannot run that
    /// program's tools, even though the endpoint answered.
    #[error("the model did not call {tool}: {detail}")]
    ToolCallMissing {
        /// The tool the program would use.
        tool: String,
        /// What the reply carried instead, in product words.
        detail: String,
    },
    /// The exchange ran out of time.
    #[error("the request timed out after {secs} s")]
    Timeout {
        /// How long the exchange was allowed.
        secs: u64,
    },
    /// The request could not be sent at all.
    #[error("the endpoint at {endpoint} could not be reached: {message}")]
    Transport {
        /// The endpoint the request was sent to.
        endpoint: String,
        /// What the transport said.
        message: String,
    },
}

impl ModelError {
    /// The class of failure, as one word a screen or a transcript can hold.
    pub fn class(&self) -> &'static str {
        match self {
            ModelError::BadUrl { .. } => "bad_url",
            ModelError::BadAddress { .. } => "bad_address",
            ModelError::MissingKey => "missing_key",
            ModelError::BadKey { .. } => "bad_key",
            ModelError::ModelNotFound { .. } => "model_not_found",
            ModelError::RouteNotFound { .. } | ModelError::RouteNotFoundListed { .. } => {
                "route_not_found"
            }
            ModelError::RateLimited { .. } => "rate_limited",
            ModelError::Server { .. } => "server_error",
            ModelError::MalformedReply { .. } => "malformed_reply",
            ModelError::ToolCallMissing { .. } => "tool_call_missing",
            ModelError::Timeout { .. } => "timeout",
            ModelError::Transport { .. } => "transport",
        }
    }
}

/// Make one non-streamed chat exchange.
pub fn chat(
    config: &ModelConfig,
    messages: &[Message],
    tools: &[ToolSpec],
    max_tokens: Option<u32>,
) -> Result<Exchange, ModelError> {
    let endpoint = config.endpoint.trim();
    if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
        return Err(ModelError::BadUrl {
            endpoint: endpoint.to_owned(),
            problem: "it must start with http:// or https://".to_owned(),
        });
    }
    // The suffix is the product's own check: it can refuse before a request is
    // sent. A provider's 404 is a different fact and is reported with the
    // provider's status and message in the 404 arm below.
    if !names_completions(endpoint) {
        return Err(ModelError::BadAddress {
            endpoint: endpoint.to_owned(),
        });
    }
    if config.api_key.is_empty() {
        return Err(ModelError::MissingKey);
    }

    let mut body = serde_json::json!({
        "model": config.model,
        "messages": messages,
        "stream": false,
    });
    if let Some(object) = body.as_object_mut() {
        if !tools.is_empty() {
            object.insert("tools".to_owned(), serde_json::json!(tools));
        }
        if let Some(max_tokens) = max_tokens {
            object.insert("max_tokens".to_owned(), serde_json::json!(max_tokens));
        }
    }
    let request_body = serde_json::to_string(&body).map_err(|error| ModelError::Transport {
        endpoint: config.endpoint.clone(),
        message: format!("the request cannot be written as JSON: {error}"),
    })?;

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(config.timeout))
        .http_status_as_error(false)
        .build()
        .new_agent();

    // A signal delivered while a blocking connect or read is in progress may show up
    // as EINTR. That is not the endpoint failing; try the same request again while the
    // exchange still has time. Any other transport error keeps its class.
    let mut interrupted = 0u8;
    let response = loop {
        let attempt = agent
            .post(endpoint)
            .header("Content-Type", "application/json")
            .header(
                "Authorization",
                format!("Bearer {}", config.api_key.expose()),
            )
            .send(request_body.clone());
        match attempt {
            Ok(response) => break response,
            Err(error) if is_interrupted(&error) => {
                if interrupted < 2 {
                    interrupted = interrupted.saturating_add(1);
                    continue;
                }
                return Err(ModelError::Timeout {
                    secs: config.timeout.as_secs(),
                });
            }
            Err(error) => return Err(transport_error(config, error)),
        }
    };

    let status = response.status().as_u16();
    let retry_after_secs = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    let text = match response.into_body().read_to_string() {
        Ok(text) => text,
        Err(error) if is_interrupted(&error) => {
            // The body arrived but its read was cut short by a signal. The exchange
            // cannot be resumed, and calling it a transport failure would name a
            // cause the endpoint did not produce.
            return Err(ModelError::Timeout {
                secs: config.timeout.as_secs(),
            });
        }
        Err(error) => {
            return Err(ModelError::Transport {
                endpoint: config.endpoint.clone(),
                message: config
                    .api_key
                    .redact(&format!("the reply body cannot be read: {error}")),
            });
        }
    };
    let redacted_body = config.api_key.redact(&text);

    match status {
        401 | 403 => {
            return Err(ModelError::BadKey {
                status,
                message: provider_message(&redacted_body).unwrap_or_default(),
            });
        }
        404 => {
            // A 404 is not proof that the model is unknown: it is equally what a base
            // URL or a missing `/v1` produces. Only say `model_not_found` when the
            // endpoint's models list answers and does not contain the id. A list that
            // cannot answer leaves the model unproved, so the route is the correction.
            let message = provider_message(&redacted_body).unwrap_or_default();
            return Err(match model_list_answer(config) {
                Some(false) => ModelError::ModelNotFound {
                    model: config.model.clone(),
                    status,
                },
                Some(true) => ModelError::RouteNotFoundListed {
                    endpoint: config.endpoint.clone(),
                    model: config.model.clone(),
                    status,
                    message,
                },
                None => ModelError::RouteNotFound {
                    endpoint: config.endpoint.clone(),
                    status,
                    message,
                },
            });
        }
        429 => {
            return Err(ModelError::RateLimited {
                status,
                retry_after_secs,
            });
        }
        status if !(200..=299).contains(&status) => {
            return Err(ModelError::Server {
                status,
                message: provider_message(&redacted_body).unwrap_or_default(),
            });
        }
        _ => {}
    }

    let wire: WireReply =
        serde_json::from_str(&text).map_err(|error| ModelError::MalformedReply {
            problem: format!("the body is not JSON of the expected shape: {error}"),
        })?;
    let Some(choice) = wire.choices.into_iter().next() else {
        return Err(ModelError::MalformedReply {
            problem: "the reply holds no choices".to_owned(),
        });
    };
    let content = config
        .api_key
        .redact(choice.message.content.as_deref().unwrap_or(""));
    let content = if choice.message.content.is_some() {
        Some(content)
    } else {
        None
    };
    let tool_calls = choice
        .message
        .tool_calls
        .unwrap_or_default()
        .into_iter()
        .map(|mut call| {
            call.function.arguments = config.api_key.redact(&call.function.arguments);
            call
        })
        .collect();

    Ok(Exchange {
        request_body: config.api_key.redact(&request_body),
        authorization: format!("Bearer {}", crate::credentials::REDACTED),
        reply: Reply {
            content,
            tool_calls,
            usage: wire.usage,
            finish_reason: choice.finish_reason,
            model: wire.model,
            body: redacted_body,
        },
    })
}

/// Minimal valid 32×32 solid RGB PNG (99 bytes) used to probe multimodal
/// endpoints when opt-in `vision` is enabled.
pub const VISION_PROBE_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAIAAAD8GO2jAAAAKklEQVR42mNwaDhAU8QwasGoBaMWjFowasGoBaMWjFowasGoBaMWDBULAC3AAFvHRxC+AAAAAElFTkSuQmCC";

/// Make the one minimal call the "test this endpoint" action asks for.
///
/// It is a real call to the configured endpoint, with the smallest possible request:
/// one short user message, no tools, and a handful of reply tokens. The failure class
/// is what makes a wrong endpoint or a wrong key plain.
pub fn probe(config: &ModelConfig) -> Result<Reply, ModelError> {
    let messages = vec![Message::user("Reply with the single word: ok")];
    let exchange = chat(config, &messages, &[], Some(4))?;
    Ok(exchange.reply)
}

/// Test the shared Chat Completions endpoint, optionally attaching a tiny
/// valid 32×32 PNG when opt-in `vision` is enabled so text-only endpoints fail
/// immediately at test time instead of mid-run.
pub fn probe_with_vision(config: &ModelConfig, vision: bool) -> Result<Reply, ModelError> {
    if !vision {
        return probe(config);
    }
    if !config.endpoint.starts_with("http://") && !config.endpoint.starts_with("https://") {
        return Err(ModelError::BadUrl {
            endpoint: config.endpoint.clone(),
            problem: "it must start with http:// or https://".to_owned(),
        });
    }
    if config.api_key.is_empty() {
        return Err(ModelError::MissingKey);
    }
    let data_url = format!("data:image/png;base64,{VISION_PROBE_PNG_BASE64}");
    let body = serde_json::json!({
        "model": config.model,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "Reply with the single word: ok"},
                {"type": "image_url", "image_url": {"url": data_url}}
            ]
        }],
        "max_tokens": 16,
        "stream": false,
    });
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(config.timeout))
        .timeout_connect(Some(config.timeout))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let response = agent
        .post(&config.endpoint)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", config.api_key.expose()))
        .send(body.to_string())
        .map_err(|error| ModelError::Transport {
            endpoint: config.endpoint.clone(),
            message: config.api_key.redact(&error.to_string()),
        })?;
    let status = response.status().as_u16();
    let text = response
        .into_body()
        .read_to_string()
        .map_err(|error| ModelError::Transport {
            endpoint: config.endpoint.clone(),
            message: config
                .api_key
                .redact(&format!("the reply body cannot be read: {error}")),
        })?;
    let redacted = config.api_key.redact(&text);
    if !(200..=299).contains(&status) {
        return Err(probe_status(config.endpoint.clone(), status, &redacted));
    }
    let wire: WireReply =
        serde_json::from_str(&redacted).map_err(|error| ModelError::MalformedReply {
            problem: format!("the body is not JSON of the expected shape: {error}"),
        })?;
    let Some(choice) = wire.choices.into_iter().next() else {
        return Err(ModelError::MalformedReply {
            problem: "the reply holds no choices".to_owned(),
        });
    };
    Ok(Reply {
        content: choice.message.content,
        tool_calls: choice.message.tool_calls.unwrap_or_default(),
        usage: wire.usage,
        finish_reason: choice.finish_reason,
        model: wire.model,
        body: redacted,
    })
}

/// The full route a base address uses for one wire protocol.
pub fn protocol_endpoint(base: &str, protocol: crate::harness::Protocol) -> String {
    let base = base.trim().trim_end_matches('/');
    match protocol {
        crate::harness::Protocol::ChatCompletions => format!("{base}/chat/completions"),
        crate::harness::Protocol::Responses => format!("{base}/responses"),
        crate::harness::Protocol::AnthropicMessages => format!("{base}/messages"),
    }
}

/// The tool one program's model test asks the model to call.
struct ProbeTool {
    name: String,
    description: String,
    parameters: serde_json::Value,
    prompt: String,
}

/// The tool a program's own run would call: the Forgejo list tool in the name
/// shape that program uses.
///
/// Codex sees the canonical flat name because the run's Responses bridge sends
/// every MCP namespace as plain functions. The other programs see the same flat
/// MCP name over their own protocols. The built-in engine declares the six tools
/// without the MCP prefix.
fn probe_tool(program: crate::harness::Program) -> ProbeTool {
    if program == crate::harness::Program::Opencode {
        // OpenCode exposes MCP tools through its code-mode `execute` tool, not as
        // direct functions. The probe must use the shape its runs use.
        return ProbeTool {
            name: "execute".to_owned(),
            description: "Run JavaScript code to orchestrate tool calls.".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "JavaScript source to run."
                    }
                },
                "required": ["code"],
                "additionalProperties": false
            }),
            prompt: "Call the tool execute with JavaScript that calls                 `tools.gewu_forgejo.forgejo_list_assigned_issues({})` and returns its result.                 Do not answer in text."
                .to_owned(),
        };
    }
    let function = forgejo_tools()
        .into_iter()
        .next()
        .expect("the Forgejo list tool is always declared")
        .function;
    let name = if program == crate::harness::Program::Builtin {
        function.name.to_owned()
    } else {
        crate::model_proxy::flat_name("mcp__gewu_forgejo", function.name)
    };
    ProbeTool {
        prompt: format!(
            "Call the tool {name} with an empty JSON object as its arguments. Do not answer in text."
        ),
        name,
        description: function.description.to_owned(),
        parameters: function.parameters,
    }
}

/// The sentence the tool probe asks the model to act on.
fn probe_prompt(tool: &ProbeTool) -> String {
    tool.prompt.clone()
}

/// Which wire shape one probe request uses.
#[derive(Clone, Copy)]
enum ProbeShape {
    Chat,
    Responses,
    Anthropic,
}

/// Test one per-agent connection with a real tool call in the shape that agent's
/// program will use.
///
/// The test is not a text reply: it declares the Forgejo list tool, asks the model
/// to call it, and requires a function call back. A provider that can answer text
/// but cannot call a plain function cannot run the agent, so its test fails here
/// instead of failing later in the run.
pub fn probe_agent(
    program: crate::harness::Program,
    protocol: crate::harness::Protocol,
    base_url: &str,
    model: &str,
    api_key: &Secret,
    timeout: Duration,
) -> Result<Reply, ModelError> {
    probe_agent_with_vision(program, protocol, base_url, model, api_key, false, timeout)
}

/// Test one per-agent connection with a real tool call in the shape that agent's
/// program will use, optionally attaching a tiny valid 32×32 PNG when `vision`
/// is enabled so text-only endpoints fail immediately during setup testing.
pub fn probe_agent_with_vision(
    program: crate::harness::Program,
    protocol: crate::harness::Protocol,
    base_url: &str,
    model: &str,
    api_key: &Secret,
    vision: bool,
    timeout: Duration,
) -> Result<Reply, ModelError> {
    let tool = probe_tool(program);
    let endpoint = protocol_endpoint(base_url, protocol);
    if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
        return Err(ModelError::BadUrl {
            endpoint,
            problem: "it must start with http:// or https://".to_owned(),
        });
    }
    if api_key.is_empty() {
        return Err(ModelError::MissingKey);
    }
    let prompt = probe_prompt(&tool);
    let data_url = format!("data:image/png;base64,{VISION_PROBE_PNG_BASE64}");
    let (body, shape) = match protocol {
        crate::harness::Protocol::ChatCompletions => {
            let user_content = if vision {
                serde_json::json!([
                    {"type": "text", "text": prompt},
                    {"type": "image_url", "image_url": {"url": data_url}}
                ])
            } else {
                serde_json::Value::String(prompt)
            };
            (
                serde_json::json!({
                    "model": model,
                    "messages": [{"role": "user", "content": user_content}],
                    "tools": [{
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters
                        }
                    }],
                    "tool_choice": "auto",
                    "max_tokens": 1024,
                    "stream": false,
                }),
                ProbeShape::Chat,
            )
        }
        crate::harness::Protocol::Responses => {
            let mut input_content = vec![serde_json::json!({"type": "input_text", "text": prompt})];
            if vision {
                input_content.push(serde_json::json!({
                    "type": "input_image",
                    "image_url": data_url
                }));
            }
            (
                serde_json::json!({
                    "model": model,
                    "input": [{
                        "role": "user",
                        "content": input_content
                    }],
                    "tools": [{
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                        "strict": false
                    }],
                    "tool_choice": "auto",
                    "max_output_tokens": 2048,
                    "stream": true,
                }),
                ProbeShape::Responses,
            )
        }
        crate::harness::Protocol::AnthropicMessages => {
            let user_content = if vision {
                serde_json::json!([
                    {"type": "text", "text": prompt},
                    {
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": VISION_PROBE_PNG_BASE64
                        }
                    }
                ])
            } else {
                serde_json::Value::String(prompt)
            };
            (
                serde_json::json!({
                    "model": model,
                    "max_tokens": 1024,
                    "messages": [{"role": "user", "content": user_content}],
                    "tools": [{
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.parameters
                    }],
                }),
                ProbeShape::Anthropic,
            )
        }
    };
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .timeout_connect(Some(timeout))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut request = agent
        .post(&endpoint)
        .header("Content-Type", "application/json");
    request = match protocol {
        crate::harness::Protocol::AnthropicMessages => request
            .header("x-api-key", api_key.expose())
            .header("anthropic-version", "2023-06-01"),
        _ => request.header("Authorization", format!("Bearer {}", api_key.expose())),
    };
    let response = request.send(body.to_string()).map_err(|error| {
        let message = api_key.redact(&error.to_string());
        ModelError::Transport {
            endpoint: endpoint.clone(),
            message,
        }
    })?;
    let status = response.status().as_u16();
    let text = response
        .into_body()
        .read_to_string()
        .map_err(|error| ModelError::Transport {
            endpoint: endpoint.clone(),
            message: api_key.redact(&format!("the reply body cannot be read: {error}")),
        })?;
    let redacted = api_key.redact(&text);
    if !(200..=299).contains(&status) {
        return Err(probe_status(endpoint, status, &redacted));
    }
    match shape {
        ProbeShape::Chat => chat_probe_reply(&redacted, &tool.name, program),
        ProbeShape::Responses => responses_probe_reply(&redacted, &tool.name, program),
        ProbeShape::Anthropic => anthropic_probe_reply(&redacted, &tool.name, program),
    }
}

/// Map one non-success probe status to the same classes every model screen uses.
fn probe_status(endpoint: String, status: u16, body: &str) -> ModelError {
    match status {
        401 | 403 => ModelError::BadKey {
            status,
            message: provider_message(body).unwrap_or_default(),
        },
        429 => ModelError::RateLimited {
            status,
            retry_after_secs: None,
        },
        404 => ModelError::RouteNotFound {
            endpoint,
            status,
            message: provider_message(body).unwrap_or_default(),
        },
        status => ModelError::Server {
            status,
            message: provider_message(body).unwrap_or_default(),
        },
    }
}

/// The failure a model test shows when the reply has no call to the required tool.
fn missing_tool(tool: &str, detail: String, program: crate::harness::Program) -> ModelError {
    ModelError::ToolCallMissing {
        tool: tool.to_owned(),
        detail: format!(
            "{detail}, so this connection cannot run {}'s tools",
            program.label()
        ),
    }
}

fn probe_reply(
    content: Option<String>,
    tool_calls: Vec<ToolCall>,
    body: String,
    model: &str,
) -> Reply {
    Reply {
        content,
        tool_calls,
        usage: None,
        finish_reason: None,
        model: Some(model.to_owned()),
        body,
    }
}

fn chat_probe_reply(
    text: &str,
    expected: &str,
    program: crate::harness::Program,
) -> Result<Reply, ModelError> {
    let wire: WireReply =
        serde_json::from_str(text).map_err(|error| ModelError::MalformedReply {
            problem: format!("the body is not JSON of the expected shape: {error}"),
        })?;
    let Some(choice) = wire.choices.into_iter().next() else {
        return Err(missing_tool(
            expected,
            "the reply held no choices".to_owned(),
            program,
        ));
    };
    let content = choice.message.content.clone();
    if let Some(calls) = choice.message.tool_calls {
        if let Some(call) = calls.iter().find(|call| call.function.name == *expected) {
            return Ok(probe_reply(
                content,
                vec![call.clone()],
                text.to_owned(),
                expected,
            ));
        }
        if let Some(call) = calls.first() {
            return Err(missing_tool(
                expected,
                format!("it called `{}` instead", call.function.name),
                program,
            ));
        }
    }
    if let Some(call) = choice.message.function_call {
        if call.name == *expected {
            return Ok(probe_reply(
                content,
                vec![ToolCall {
                    id: "call_probe".to_owned(),
                    kind: "function".to_owned(),
                    function: call,
                }],
                text.to_owned(),
                expected,
            ));
        }
        return Err(missing_tool(
            expected,
            format!("it called `{}` instead", call.name),
            program,
        ));
    }
    Err(missing_tool(
        expected,
        if content.is_some_and(|content| !content.trim().is_empty()) {
            "it answered with text only".to_owned()
        } else {
            "the reply held no function call".to_owned()
        },
        program,
    ))
}

/// The `data:` payloads of a standard SSE body, joined per event.
///
/// The parser follows the framing rules rather than the first bytes of the body:
/// `event:`, `id:`, `retry:` and comment lines are ignored, and blank lines
/// dispatch the data lines collected so far. This is what OpenAI's own
/// `/v1/responses` stream sends.
fn sse_data_events(text: &str) -> Vec<String> {
    let mut events = Vec::new();
    let mut data = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            if !data.is_empty() {
                events.push(data.join("\n"));
                data.clear();
            }
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value).to_owned());
        }
    }
    if !data.is_empty() {
        events.push(data.join("\n"));
    }
    events
}

fn responses_probe_reply(
    text: &str,
    expected: &str,
    program: crate::harness::Program,
) -> Result<Reply, ModelError> {
    let mut calls = Vec::new();
    let json = serde_json::from_str::<serde_json::Value>(text);
    if let Ok(value) = &json {
        collect_response_calls(value, &mut calls);
    }
    let events = sse_data_events(text);
    if calls.is_empty() {
        if json.is_err() && events.is_empty() {
            let error = json.expect_err("the body is neither JSON nor SSE");
            return Err(ModelError::MalformedReply {
                problem: format!("the body is not JSON or SSE of the expected shape: {error}"),
            });
        }
        for event in events {
            if event == "[DONE]" {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&event) {
                collect_response_calls(&value, &mut calls);
            }
        }
    }
    finish_tool_probe(text, expected, program, calls)
}

fn collect_response_calls(value: &serde_json::Value, calls: &mut Vec<ToolCall>) {
    if let Some(output) = value.get("output").and_then(serde_json::Value::as_array) {
        for item in output {
            collect_response_call(item, calls);
        }
    }
    if let Some(item) = value.get("item") {
        collect_response_call(item, calls);
    }
    if let Some(response) = value.get("response") {
        collect_response_calls(response, calls);
    }
}

fn collect_response_call(item: &serde_json::Value, calls: &mut Vec<ToolCall>) {
    if item.get("type").and_then(serde_json::Value::as_str) != Some("function_call") {
        return;
    }
    let Some(name) = item.get("name").and_then(serde_json::Value::as_str) else {
        return;
    };
    let arguments = item
        .get("arguments")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("call_probe")
        .to_owned();
    calls.push(ToolCall {
        id,
        kind: "function".to_owned(),
        function: FunctionCall {
            name: name.to_owned(),
            arguments,
        },
    });
}

fn anthropic_probe_reply(
    text: &str,
    expected: &str,
    program: crate::harness::Program,
) -> Result<Reply, ModelError> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|error| ModelError::MalformedReply {
            problem: format!("the body is not JSON of the expected shape: {error}"),
        })?;
    let mut calls = Vec::new();
    let mut content = String::new();
    if let Some(blocks) = value.get("content").and_then(serde_json::Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(serde_json::Value::as_str) {
                Some("tool_use") => {
                    let name = block
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let arguments = block
                        .get("input")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({}))
                        .to_string();
                    let id = block
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("call_probe");
                    calls.push(ToolCall {
                        id: id.to_owned(),
                        kind: "function".to_owned(),
                        function: FunctionCall {
                            name: name.to_owned(),
                            arguments,
                        },
                    });
                }
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                        content.push_str(text);
                    }
                }
                _ => {}
            }
        }
    }
    finish_tool_probe(text, expected, program, calls).map(|mut reply| {
        if reply.content.is_none() && !content.trim().is_empty() {
            reply.content = Some(content);
        }
        reply
    })
}

fn finish_tool_probe(
    text: &str,
    expected: &str,
    program: crate::harness::Program,
    calls: Vec<ToolCall>,
) -> Result<Reply, ModelError> {
    if let Some(call) = calls.iter().find(|call| call.function.name == expected) {
        return Ok(probe_reply(
            None,
            vec![call.clone()],
            text.to_owned(),
            expected,
        ));
    }
    if let Some(call) = calls.first() {
        return Err(missing_tool(
            expected,
            format!("it called `{}` instead", call.function.name),
            program,
        ));
    }
    Err(missing_tool(
        expected,
        if text.contains("output_text") || text.contains("\"type\":\"text\"") {
            "it answered with text only".to_owned()
        } else {
            "the reply held no function call".to_owned()
        },
        program,
    ))
}

/// The provider's first clause, bounded and ending at a word boundary.
///
/// A screen shows the provider's own words, but only the first clause: the status is
/// the fact the product adds, and a Provider's full paragraph does not fit one line.
pub fn first_clause(text: &str, limit: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut end = one_line.len();
    for needle in [". ", "; ", " — ", " - "] {
        if let Some(at) = one_line.find(needle) {
            end = end.min(at);
        }
    }
    let clause = one_line[..end].trim();
    if clause.chars().count() <= limit {
        return clause.to_owned();
    }
    let cut = clause
        .char_indices()
        .nth(limit)
        .map(|(at, _)| at)
        .unwrap_or(clause.len());
    let cut = clause[..cut].rfind(' ').unwrap_or(cut);
    format!("{}…", clause[..cut].trim_end())
}

/// The provider's whole message, collapsed to one line and bounded only at its end.
///
/// The model screen wraps this to the rows the form has. Unlike [`first_clause`], it
/// does not stop at the provider's first sentence, so a refusal that explains the
/// repair in its second sentence is shown whole at 80 columns (F-07).
pub fn whole_message(text: &str, limit: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= limit {
        return one_line;
    }
    let cut = one_line
        .char_indices()
        .nth(limit)
        .map(|(at, _)| at)
        .unwrap_or(one_line.len());
    let cut = one_line[..cut].rfind(' ').unwrap_or(cut);
    format!("{}…", one_line[..cut].trim_end())
}

/// The transport's own errno in words a person can read.
///
/// `io:` is the transport library's prefix and `(os error 111)` its errno. The card
/// has one line; naming the errno without the library's parenthesis is shorter and
/// ends on a word: `Connection refused (errno 111)` (U9).
pub fn transport_detail(text: &str) -> String {
    let text = text.strip_prefix("io: ").unwrap_or(text);
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("(os error ") {
        out.push_str(&rest[..at]);
        let after = &rest[at + "(os error ".len()..];
        let Some(end) = after.find(')') else {
            out.push_str(&rest[at..]);
            return out;
        };
        let number = &after[..end];
        if number.chars().all(|c| c.is_ascii_digit()) {
            out.push_str(&format!("(errno {number})"));
        } else {
            out.push_str(&rest[at..at + "(os error ".len() + end + 1]);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The one line the model screen shows for a failed test.
///
/// The suffix check and the empty-key check happen before a request is sent; every
/// other arm is the provider's refusal and names the provider's status and its own
/// message. A 404 on a `/chat/completions` path names the `/v1` correction, because
/// that is the mistake a full completions address without `/v1` produces. The
/// provider's message is kept whole (bounded at 400 characters) and the form wraps
/// it to the rows it has (F-07).
pub fn failure_words(error: &ModelError, model: &str) -> String {
    match error {
        ModelError::BadUrl { .. } | ModelError::BadAddress { .. } => {
            "wrong address — it should end in /chat/completions".to_owned()
        }
        ModelError::MissingKey => "the API key is empty".to_owned(),
        ModelError::BadKey { status, message } => {
            // 403 is the provider saying the request is not allowed: the key
            // authenticated, but the model or its access is not permitted. Calling
            // that a refused key sent the reader to the wrong repair. The shared
            // function is the one the run surfaces also use, so the two screens
            // cannot drift again.
            refusal_words(*status, message)
        }
        ModelError::ModelNotFound { status, .. } => {
            format!("no model called {model} at this address (HTTP {status})")
        }
        ModelError::RouteNotFound {
            endpoint,
            status,
            message,
        }
        | ModelError::RouteNotFoundListed {
            endpoint,
            status,
            message,
            ..
        } => {
            // Put the repair first. The form draws this line in a narrow field; if
            // `add /v1` trails the provider's paragraph it is the first thing an
            // 80-column screen loses, which is exactly the person who needs it
            // (review B1).
            let repair = names_completions(endpoint) && !endpoint.contains("/v1/");
            let mut line = if repair {
                "add /v1 — ".to_owned()
            } else {
                String::new()
            };
            line.push_str(&format!("the provider answered HTTP {status}"));
            if !message.is_empty() {
                line.push_str(": ");
                line.push_str(&whole_message(message, 400));
            }
            line
        }
        ModelError::RateLimited { status, .. } => {
            format!("the model is busy — try again (HTTP {status})")
        }
        ModelError::Server { status, message } => {
            let detail = if message.is_empty() {
                String::new()
            } else {
                format!(": {}", whole_message(message, 400))
            };
            if matches!(status, 502..=504) {
                format!("the model is temporarily unavailable (HTTP {status}{detail})")
            } else {
                format!("the provider answered HTTP {status}{detail}")
            }
        }
        ModelError::Timeout { secs } => format!("no answer within {secs} s"),
        ModelError::MalformedReply { .. } => "the model's answer could not be read".to_owned(),
        ModelError::ToolCallMissing { tool, detail } => {
            format!("the model did not call {tool} — {detail}")
        }
        ModelError::Transport { .. } => {
            "the model could not be reached — check the internet connection".to_owned()
        }
    }
}

/// The wire shape of a reply, as far as this client understands it.
#[derive(Debug, Deserialize)]
struct WireReply {
    #[serde(default)]
    choices: Vec<WireChoice>,
    #[serde(default)]
    usage: Option<Usage>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireChoice {
    message: WireMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCall>>,
    #[serde(default)]
    function_call: Option<FunctionCall>,
}

/// Whether the configured address names the completions route.
///
/// This is deliberately a path check, not a request: the product can say "nothing
/// was sent" only while it has not sent anything.
fn names_completions(endpoint: &str) -> bool {
    let without_fragment = endpoint.split(['?', '#']).next().unwrap_or(endpoint);
    without_fragment
        .trim_end_matches('/')
        .ends_with("/chat/completions")
}

/// The models URL that belongs to a completions URL.
///
/// A base URL gets `/models` appended; a full path has its last `/chat/completions`
/// replaced. Both are the same address family the configured endpoint names, so a
/// 404 can be classified without inventing a second host.
fn models_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    match trimmed.rfind("/chat/completions") {
        Some(at) => format!("{}/models", &trimmed[..at]),
        None => format!("{trimmed}/models"),
    }
}

/// Ask the endpoint's models list whether it carries this model.
///
/// `Some(true)` / `Some(false)` mean the list answered and the id was present / absent;
/// `None` means the list did not answer in a usable way, so `model_not_found` would be
/// a claim the product cannot support. The request carries the key only in its header,
/// and its body is never recorded.
fn model_list_answer(config: &ModelConfig) -> Option<bool> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(config.timeout.min(Duration::from_secs(10))))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let response = agent
        .get(&models_url(&config.endpoint))
        .header(
            "Authorization",
            format!("Bearer {}", config.api_key.expose()),
        )
        .call()
        .ok()?;
    if !(200..=299).contains(&response.status().as_u16()) {
        return None;
    }
    let text = response.into_body().read_to_string().ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let list = value
        .get("data")
        .and_then(serde_json::Value::as_array)
        .or_else(|| value.as_array())?;
    Some(list.iter().any(|entry| {
        entry
            .get("id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| id == config.model)
            || entry.as_str().is_some_and(|id| id == config.model)
    }))
}

/// Whether a transport failure is the operating system's `EINTR`, not the endpoint's.
fn is_interrupted(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::Io(error) => error.kind() == ErrorKind::Interrupted,
        other => other.to_string().contains("Interrupted system call"),
    }
}

/// Turn a transport failure into a class, without ever naming the key.
fn transport_error(config: &ModelConfig, error: ureq::Error) -> ModelError {
    match error {
        ureq::Error::Timeout(_) => ModelError::Timeout {
            secs: config.timeout.as_secs(),
        },
        ureq::Error::BadUri(problem) => ModelError::BadUrl {
            endpoint: config.endpoint.clone(),
            problem,
        },
        ureq::Error::RequireHttpsOnly(_) => ModelError::BadUrl {
            endpoint: config.endpoint.clone(),
            problem: "only https:// is accepted".to_owned(),
        },
        ureq::Error::StatusCode(status) => ModelError::Server {
            status,
            message: "the endpoint answered with an error status".to_owned(),
        },
        other => ModelError::Transport {
            endpoint: config.endpoint.clone(),
            message: config.api_key.redact(&other.to_string()),
        },
    }
}

/// The transport's own words, in the product's words where the meaning is known.
///
/// `io:` is the transport library's prefix and `(os error 111)` its errno; neither is
/// a word the product taught a zero-knowledge user (O-4). A screen reads a reason
/// through this; the run log and the transcript keep the transport's exact sentence,
/// which is what a person auditing the failure afterwards reads.
pub fn in_product_words(text: &str) -> String {
    // A run that reaches a missing model key records the credentials file and the
    // `[model_keys]` section in its audit trail; a screen a person acts from must not
    // (A-2, E-6, P-4). The product has its own key for exactly this, so the screen
    // sentence names the screen and the key, and the agent whose key is gone. The
    // run's own log and transcript keep the file's sentence: they are the audit trail.
    if let Some(name) = missing_model_key_agent(text) {
        return format!(
            "the model key for `{name}` is gone — press 5 and then k on the Credentials screen to add one"
        );
    }
    if text.contains("Connection refused") {
        "the endpoint refused the connection".to_owned()
    } else if text.contains("Connection reset") || text.contains("Connection aborted") {
        "the connection dropped".to_owned()
    } else if text.contains("lookup address information")
        || text.contains("Name or service not known")
    {
        "the address could not be resolved".to_owned()
    } else if text.contains("Peer disconnected") || text.contains("Broken pipe") {
        // S-4: the peer closed after the request was read. `the request could not be
        // sent` was false and `io:` is the transport library's prefix, so the whole
        // sentence is replaced with the product's own account of what happened.
        "the request was sent, but the endpoint closed the connection".to_owned()
    } else if text.contains("io: ") {
        // Any other `io:` cause keeps the transport's words but loses the library's
        // prefix, so no raw `io:` reaches a screen (S-4's class).
        text.replace("io: ", "")
    } else {
        text.to_owned()
    }
}

/// The agent a run's missing-model-key reason names, when it names one.
///
/// The credentials error reads `… records no model key for the agent `NAME`; add one
/// under [model_keys]`; the name is the part the screen's own sentence needs.
fn missing_model_key_agent(text: &str) -> Option<&str> {
    let marker = "no model key for the agent `";
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let end = rest.find('`')?;
    Some(&rest[..end])
}

/// A provider failure recognized in a native program's reason or stderr line.
///
/// The envelope is parsed once here, so the model form, the run reason and the
/// Agent screen all keep the same status and the same provider sentence. A plain
/// number or a normal program sentence is not a provider failure: the caller only
/// reaches [`provider_failure_in`] with a failed run's reason, and the shape still
/// has to name a provider envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderFailure {
    pub status: u16,
    pub message: String,
}

/// The one sentence the model form shows for a refused key or denied access.
pub fn refusal_words(status: u16, message: &str) -> String {
    let message = scrub_credentials(message);
    let detail = if message.trim().is_empty() {
        String::new()
    } else {
        format!(": {}", whole_message(&message, 400))
    };
    if status == 403 {
        format!(
            "the provider denied access to this model (HTTP {status}){detail} — check the model and its access"
        )
    } else {
        format!("the provider refused the API key (HTTP {status}){detail} — check the key")
    }
}

/// The run surfaces' sentence for the same failure.
///
/// The model form wraps with its action reserved, so it keeps the model form's
/// order. A run row can be the last row on a 72-column card; this order puts the
/// status, the category and the action inside the first 58 cells so shortening
/// secondary detail never drops the repair.
pub(crate) fn run_refusal_words(status: u16, message: &str) -> String {
    let detail = if message.trim().is_empty() {
        String::new()
    } else {
        format!(": {}", whole_message(message, 400))
    };
    if status == 403 {
        format!("HTTP 403: access denied — check the model and its access{detail}")
    } else {
        format!("HTTP 401: provider refused the API key — check the key{detail}")
    }
}

/// Find a provider failure in one failed run's reason or a program's stderr line.
///
/// Real program envelopes differ: DSH writes `AUTH: 401: {json}`, Pi writes
/// `401: {json}`, Codex writes `unexpected status 401 Unauthorized: …`, and the
/// product's own model errors write `the model call failed (bad_key): HTTP 403: …`.
/// A JSON body is replaced by its provider message; the framing never reaches a
/// screen. A credential-shaped token in the useful sentence is redacted even when
/// an older record predates the run's own redaction.
pub(crate) fn provider_failure_in(text: &str) -> Option<ProviderFailure> {
    let text = strip_program_prefix(text.trim());
    let (status, rest) = provider_status_and_rest(text)?;
    Some(ProviderFailure {
        status,
        message: provider_message_after(rest),
    })
}

/// Whether a stderr line starts with a provider envelope, so the first-cause
/// reader may keep it instead of a stack frame or a later generic exit sentence.
pub(crate) fn provider_failure_line(line: &str) -> bool {
    let line = strip_program_prefix(line.trim());
    if let Some((code, rest)) = leading_code(line)
        && code.chars().any(|ch| ch.is_ascii_alphabetic())
        && status_after_code(rest).is_some()
    {
        return true;
    }
    strict_leading_status(line).is_some()
}

fn strip_program_prefix(mut text: &str) -> &str {
    for _ in 0..2 {
        let Some((prefix, rest)) = text.split_once(": ") else {
            break;
        };
        if matches!(prefix, "dsh" | "pi" | "codex" | "opencode") {
            text = rest;
        } else {
            break;
        }
    }
    text
}

fn provider_status_and_rest(text: &str) -> Option<(u16, &str)> {
    if let Some((code, rest)) = leading_code(text)
        && code.chars().any(|ch| ch.is_ascii_alphabetic())
        && let Some(found) = status_after_code(rest)
    {
        return Some(found);
    }
    if let Some(found) = leading_status(text) {
        return Some(found);
    }
    for needle in [
        "unexpected status ",
        "last status: ",
        "status: ",
        "status_code=",
        "status=",
    ] {
        if let Some(at) = text.find(needle)
            && let Some(found) = leading_status(&text[at + needle.len()..])
        {
            return Some(found);
        }
    }
    for marker in ["HTTP/1.1 ", "HTTP/1.0 ", "HTTP "] {
        if let Some(at) = text.find(marker)
            && provider_context(&text[..at])
            && let Some(found) = leading_status(&text[at + marker.len()..])
        {
            return Some(found);
        }
    }
    None
}

fn provider_context(before: &str) -> bool {
    if before.trim().is_empty() {
        return true;
    }
    let lower = before.to_ascii_lowercase();
    [
        "provider",
        "model",
        "bad_key",
        "auth",
        "api key",
        "unexpected",
        "request",
        "endpoint",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn leading_code(text: &str) -> Option<(&str, &str)> {
    let mut end = 0;
    for (at, ch) in text.char_indices() {
        if ch == ':' {
            end = at;
            break;
        }
        if !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
            return None;
        }
        end = at + ch.len_utf8();
    }
    if end == 0 || !text[end..].starts_with(':') {
        return None;
    }
    Some((&text[..end], &text[end + 1..]))
}

fn status_after_code(rest: &str) -> Option<(u16, &str)> {
    let rest = rest.trim_start();
    if let Some(after) = rest.strip_prefix("gewu API error (") {
        if let Some((status, rest)) = leading_status(after) {
            let rest = rest.trim_start().strip_prefix(')').unwrap_or(rest);
            return Some((status, rest));
        }
    }
    if let Some(after) = rest.strip_prefix('(')
        && let Some((status, rest)) = leading_status(after)
    {
        let rest = rest.trim_start().strip_prefix(')').unwrap_or(rest);
        return Some((status, rest));
    }
    for marker in ["HTTP/1.1 ", "HTTP/1.0 ", "HTTP "] {
        if let Some(after) = rest.strip_prefix(marker)
            && let Some(found) = leading_status(after)
        {
            return Some(found);
        }
    }
    leading_status(rest)
}

fn leading_status(text: &str) -> Option<(u16, &str)> {
    let digits: String = text.chars().take(3).collect();
    if digits.len() != 3 || !digits.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let status = digits.parse::<u16>().ok()?;
    if !(400..=599).contains(&status) {
        return None;
    }
    let rest = &text[3..];
    let rest = rest.strip_prefix(':').unwrap_or(rest);
    Some((status, rest))
}

fn strict_leading_status(text: &str) -> Option<(u16, &str)> {
    let (status, rest) = leading_status(text)?;
    let after = rest.trim_start();
    if rest.starts_with(':')
        || after.starts_with('{')
        || after.starts_with('(')
        || after.starts_with('"')
        || is_http_reason_phrase(after.split_whitespace().next().unwrap_or(""))
    {
        Some((status, rest))
    } else {
        None
    }
}

fn is_http_reason_phrase(word: &str) -> bool {
    let word = word.trim_end_matches(':');
    matches!(
        word,
        "Unauthorized"
            | "Forbidden"
            | "Not"
            | "Bad"
            | "Too"
            | "Internal"
            | "Service"
            | "Gateway"
            | "Payment"
            | "Conflict"
            | "Unprocessable"
    )
}

fn provider_message_after(rest: &str) -> String {
    let mut rest = rest.trim_start_matches([':', '—', '-']).trim();
    if let Some((word, after)) = rest.split_once(':') {
        if is_http_reason_phrase(word.trim()) {
            rest = after.trim();
        }
    } else if let Some((word, after)) = rest.split_once(' ') {
        if is_http_reason_phrase(word) {
            rest = after.trim();
        }
    }
    for needle in [", url: ", " url: ", ", url=", " url="] {
        if let Some(at) = rest.find(needle) {
            rest = &rest[..at];
        }
    }
    if let Some(start) = rest.find('{') {
        let json = &rest[start..];
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(json)
            && let Some(message) = provider_message_value(&value)
        {
            return scrub_credentials(&message);
        }
        if let Some(message) = json_string_field(json, "message") {
            return scrub_credentials(&message);
        }
        if let Some(message) = json_string_field(json, "error") {
            return scrub_credentials(&message);
        }
        let before = rest[..start].trim();
        if !before.is_empty() {
            return scrub_credentials(before);
        }
        return String::new();
    }
    let rest = rest.trim_matches(|ch| ch == '{' || ch == '}' || ch == '"' || ch == '\'');
    let rest = rest.trim();
    let rest = rest
        .strip_suffix("from the model")
        .or_else(|| rest.strip_suffix("from the provider"))
        .unwrap_or(rest)
        .trim();
    scrub_credentials(&rest.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn provider_message_value(value: &serde_json::Value) -> Option<String> {
    value
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
        .or_else(|| value.get("error").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .filter(|message| !message.trim().is_empty())
}

/// Read a quoted JSON field without requiring the object to be whole, so a
/// truncated provider body still yields its own sentence rather than its braces.
fn json_string_field(text: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\"");
    let at = text.find(&needle)?;
    let rest = text[at + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in rest.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            break;
        } else {
            out.push(ch);
        }
    }
    (!out.trim().is_empty()).then_some(out)
}

/// Remove credential-shaped text that an older record or a third-party envelope
/// might still carry. The run's own writer already replaces the exact key; this is
/// the last belt for a screen that only has the saved sentence.
pub(crate) fn scrub_credentials(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = find_credential_start(rest) {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let lower = tail.to_ascii_lowercase();
        if lower.starts_with("bearer ") {
            out.push_str("Bearer <redacted>");
            rest = skip_token(&tail["bearer ".len()..]);
        } else if lower.starts_with("sk-") {
            out.push_str("<redacted>");
            rest = skip_token(tail);
        } else {
            // api_key / api-key / apikey followed by a separator.
            let Some((before, after_key)) = tail.split_once(['=', ':']) else {
                out.push_str(tail);
                rest = "";
                break;
            };
            out.push_str(before);
            out.push_str("<redacted>");
            rest = skip_token(after_key.trim_start().trim_start_matches('"'));
        }
    }
    out.push_str(rest);
    out
}

fn find_credential_start(text: &str) -> Option<usize> {
    for (at, _) in text.char_indices() {
        let tail = &text[at..];
        let lower = tail.to_ascii_lowercase();
        let boundary = at == 0
            || text[..at]
                .chars()
                .next_back()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric());
        if !boundary {
            continue;
        }
        if lower.starts_with("sk-") && tail.len() > 3 {
            return Some(at);
        }
        if lower.starts_with("bearer ") {
            return Some(at);
        }
        if lower.starts_with("api_key")
            || lower.starts_with("api-key")
            || lower.starts_with("apikey")
        {
            return Some(at);
        }
    }
    None
}

fn skip_token(text: &str) -> &str {
    let at = text
        .char_indices()
        .find(|(_, ch)| ch.is_whitespace() || matches!(ch, '"' | '\'' | ',' | ';' | '}' | ']'))
        .map(|(at, _)| at)
        .unwrap_or(text.len());
    &text[at..]
}

/// The provider's own message from an error reply, as one bounded line.
///
/// A JSON error envelope is read for `error.message`, `message` or a string
/// `error`; the envelope itself is never shown. A plain-text body is its own
/// message. A JSON body with no message is no message at all, so the screen keeps
/// the HTTP status as the whole fact.
fn provider_message(body: &str) -> Option<String> {
    let message = match serde_json::from_str::<serde_json::Value>(body) {
        Ok(value) => value
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
            .or_else(|| value.get("error").and_then(serde_json::Value::as_str))
            .map(str::to_owned)?,
        Err(_) => body.to_owned(),
    };
    let one_line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.is_empty() {
        None
    } else {
        Some(excerpt(&scrub_credentials(&one_line), 400))
    }
}

/// A bounded excerpt of some text, with a marker when it was cut.
pub fn excerpt(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… ({} of {} bytes shown)", &text[..end], end, text.len())
}

impl fmt::Debug for ModelConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("api_key", &self.api_key)
            .field("timeout", &self.timeout)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_stub::{Stub, StubReply};

    fn config(endpoint: &str) -> ModelConfig {
        ModelConfig {
            endpoint: endpoint.to_owned(),
            model: "example-model".to_owned(),
            api_key: Secret::new("sk-test-key-1234567890"),
            timeout: Duration::from_secs(5),
        }
    }

    /// One streamed Responses reply, the shape a real run uses.
    fn sse_reply(events: Vec<serde_json::Value>) -> StubReply {
        let mut body = String::new();
        for event in events {
            if let Some(kind) = event.get("type").and_then(serde_json::Value::as_str) {
                body.push_str(&format!("event: {kind}\n"));
            }
            body.push_str(&format!("data: {event}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        StubReply::sse(body)
    }

    const COMPLETION: &str = r#"{"id":"c1","model":"example-model",
        "choices":[{"index":0,"finish_reason":"stop",
        "message":{"role":"assistant","content":"done"}}],
        "usage":{"prompt_tokens":11,"completion_tokens":2,"total_tokens":13}}"#;

    #[test]
    fn a_normal_exchange_returns_the_reply_and_records_the_redacted_request() {
        let stub = Stub::start(vec![StubReply::json(COMPLETION)]);
        let messages = vec![Message::system("you are an agent"), Message::user("do it")];
        let exchange =
            chat(&config(&stub.url()), &messages, &tools(), Some(8)).expect("the stub answers");
        assert_eq!(exchange.reply.content.as_deref(), Some("done"));
        assert!(exchange.reply.tool_calls.is_empty());
        assert_eq!(exchange.reply.usage.map(|u| u.total_tokens), Some(13));
        assert_eq!(exchange.authorization, "Bearer <redacted>");
        assert!(
            exchange
                .request_body
                .contains("\"model\":\"example-model\"")
        );
        assert!(exchange.request_body.contains("you are an agent"));
        assert!(!exchange.request_body.contains("sk-test-key"));

        // The stub saw the real header, and the body exactly as recorded.
        let requests = stub.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].header("authorization").as_deref(),
            Some("Bearer sk-test-key-1234567890")
        );
        assert_eq!(requests[0].body, exchange.request_body);
        assert!(requests[0].body.contains("\"stream\":false"));
        assert!(requests[0].body.contains("\"max_tokens\":8"));
    }

    #[test]
    fn a_tool_call_round_trips_with_its_id_and_arguments() {
        let body = r#"{"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant",
            "content":null,"tool_calls":[{"id":"call_7","type":"function",
            "function":{"name":"shell","arguments":"{\"command\":\"ls\"}"}}]}}]}"#;
        let stub = Stub::start(vec![StubReply::json(body)]);
        let exchange = chat(
            &config(&stub.url()),
            &[Message::user("look around")],
            &tools(),
            None,
        )
        .expect("the stub answers");
        assert_eq!(exchange.reply.tool_calls.len(), 1);
        let call = &exchange.reply.tool_calls[0];
        assert_eq!(call.id, "call_7");
        assert_eq!(call.function.name, SHELL_TOOL);
        assert_eq!(call.function.arguments, "{\"command\":\"ls\"}");
        assert_eq!(exchange.reply.finish_reason.as_deref(), Some("tool_calls"));
    }

    #[test]
    fn a_reply_that_is_not_json_is_a_malformed_reply() {
        let stub = Stub::start(vec![StubReply::json("this is not JSON at all")]);
        let error = chat(&config(&stub.url()), &[Message::user("hi")], &[], None)
            .expect_err("the reply is refused");
        assert_eq!(error.class(), "malformed_reply");
    }

    #[test]
    fn a_reply_with_no_choices_is_a_malformed_reply() {
        let stub = Stub::start(vec![StubReply::json(r#"{"choices":[]}"#)]);
        let error = chat(&config(&stub.url()), &[Message::user("hi")], &[], None)
            .expect_err("the reply is refused");
        assert_eq!(error.class(), "malformed_reply");
    }

    #[test]
    fn a_refused_key_is_a_bad_key() {
        let stub = Stub::start(vec![StubReply::status(401, r#"{"error":"invalid key"}"#)]);
        let error = chat(&config(&stub.url()), &[Message::user("hi")], &[], None)
            .expect_err("the key is refused");
        assert_eq!(error.class(), "bad_key");
        assert!(error.to_string().contains("401"));
    }

    #[test]
    fn an_unknown_model_is_a_model_not_found_only_when_the_models_list_answers_without_it() {
        let stub = Stub::start(vec![
            StubReply::status(404, r#"{"error":"no such model"}"#),
            StubReply::json(r#"{"data":[{"id":"another-model"}]}"#),
        ]);
        let error = chat(&config(&stub.url()), &[Message::user("hi")], &[], None)
            .expect_err("the model is refused");
        assert_eq!(error.class(), "model_not_found");
        assert!(error.to_string().contains("example-model"));
        assert!(
            error.to_string().contains("does not include the model"),
            "the model failure does not state the model fact: {error}"
        );
        // The correction belongs to the screen once, not to the stored failure fact.
        assert!(
            !error.to_string().contains("the correction is"),
            "the model failure states its correction twice: {error}"
        );
        assert!(
            !error.to_string().contains("full completions path"),
            "the model failure still tells the person to change the endpoint path: {error}"
        );
        let requests = stub.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, "GET");
        assert!(requests[1].path.ends_with("/models"));
    }

    #[test]
    fn a_404_at_the_path_is_a_route_not_found_when_the_models_list_has_the_model() {
        let stub = Stub::start(vec![
            StubReply::status(404, r#"{"error":"no route"}"#),
            StubReply::json(r#"{"data":[{"id":"example-model"}]}"#),
        ]);
        let error = chat(&config(&stub.url()), &[Message::user("hi")], &[], None)
            .expect_err("the path is wrong");
        assert_eq!(error.class(), "route_not_found");
        assert!(
            error.to_string().contains("/v1/chat/completions"),
            "{error}"
        );
        assert!(
            !error.to_string().contains("full completions path"),
            "the route failure states the screen's correction itself: {error}"
        );
    }

    #[test]
    fn a_rate_limited_endpoint_is_reported_with_its_retry_after() {
        let stub = Stub::start(vec![StubReply {
            status: 429,
            body: r#"{"error":"slow down"}"#.to_owned(),
            content_type: None,
            retry_after_secs: Some(7),
            delay: Duration::ZERO,
        }]);
        let error = chat(&config(&stub.url()), &[Message::user("hi")], &[], None)
            .expect_err("the request is refused");
        assert_eq!(error.class(), "rate_limited");
        assert!(error.to_string().contains("7 s"), "{error}");
    }

    #[test]
    fn a_server_error_carries_its_status_and_a_bounded_message() {
        let stub = Stub::start(vec![StubReply::status(500, "the server fell over")]);
        let error = chat(&config(&stub.url()), &[Message::user("hi")], &[], None)
            .expect_err("the request fails");
        assert_eq!(error.class(), "server_error");
        assert!(error.to_string().contains("500"));
        assert!(error.to_string().contains("the server fell over"));
    }

    #[test]
    fn a_slow_endpoint_times_out_and_says_how_long_it_waited() {
        let stub = Stub::start(vec![StubReply {
            status: 200,
            body: COMPLETION.to_owned(),
            content_type: None,
            retry_after_secs: None,
            delay: Duration::from_secs(30),
        }]);
        let mut config = config(&stub.url());
        config.timeout = Duration::from_millis(750);
        let error =
            chat(&config, &[Message::user("hi")], &[], None).expect_err("the request times out");
        assert_eq!(error.class(), "timeout");
    }

    #[test]
    fn an_endpoint_that_is_not_a_url_is_a_bad_url() {
        let error = chat(
            &config("model.example.org/v1"),
            &[Message::user("hi")],
            &[],
            None,
        )
        .expect_err("the endpoint is refused");
        assert_eq!(error.class(), "bad_url");
        assert!(!error.to_string().contains("sk-test"));
    }

    #[test]
    fn an_empty_key_is_refused_before_any_request_is_sent() {
        let stub = Stub::start(vec![StubReply::json(COMPLETION)]);
        let mut config = config(&stub.url());
        config.api_key = Secret::empty();
        let error =
            chat(&config, &[Message::user("hi")], &[], None).expect_err("the empty key is refused");
        assert_eq!(error.class(), "missing_key");
        assert_eq!(stub.requests().len(), 0, "nothing was sent");
    }

    #[test]
    fn the_shell_description_names_the_runs_actual_mechanism() {
        use crate::confinement::Method;
        let cases = [
            (Method::Landlock, "confined with Landlock"),
            (Method::Bwrap, "confined with bubblewrap"),
            (Method::Unshare, "confined with user and mount namespaces"),
            (Method::None, "not confined on this computer"),
        ];
        for (method, wanted) in cases {
            let declared = tools_with(false, method);
            let shell = &declared[0].function;
            assert_eq!(shell.name, SHELL_TOOL);
            assert!(
                shell.description.contains(wanted),
                "{method:?} says {:?}",
                shell.description
            );
        }
        for method in [Method::Landlock, Method::Bwrap, Method::Unshare] {
            let declared = tools_with(false, method);
            assert!(
                !declared[0].function.description.contains("not confinement"),
                "a confined run still says it is not confinement"
            );
        }
    }

    #[test]
    fn the_transport_gutter_is_translated_for_the_screens_only() {
        // O-4: `io:` and `(os error N)` are the transport library's words, not the
        // product's. A screen reads the sentence through `in_product_words`; the
        // stored record keeps the transport's own words for an audit afterwards.
        assert_eq!(
            in_product_words("io: Connection refused (os error 111)"),
            "the endpoint refused the connection"
        );
        assert_eq!(
            in_product_words("io: Connection reset by peer (os error 104)"),
            "the connection dropped"
        );
        assert_eq!(
            in_product_words("io: failed to lookup address information: Name or service not known"),
            "the address could not be resolved"
        );
        // Anything the product does not know keeps the transport's sentence.
        assert_eq!(
            in_product_words("a frobnicator failed"),
            "a frobnicator failed"
        );
        // S-4: a dropped connection is the product's sentence, not the transport's.
        assert_eq!(
            in_product_words("the request could not be sent: io: Peer disconnected"),
            "the request was sent, but the endpoint closed the connection"
        );
        assert!(!in_product_words("an io: Peer disconnected").contains("io:"));
        assert_eq!(
            in_product_words("io: some other transport cause"),
            "some other transport cause"
        );
    }

    #[test]
    fn a_runs_missing_model_key_reads_as_the_products_own_key() {
        // E-6, P-4: the run's reason carries the file and the TOML section; every
        // screen that shows it must render the product's own key instead, and name
        // the agent whose key is gone.
        let reason = "the model key cannot be read: the credentials file /tmp/example/credentials.toml records no model key for the agent `beta`; add one under [model_keys]";
        let shown = in_product_words(reason);
        assert_eq!(
            shown,
            "the model key for `beta` is gone — press 5 and then k on the Credentials screen to add one"
        );
        assert!(!shown.contains("[model_keys]"), "{shown}");
        assert!(!shown.contains("credentials.toml"), "{shown}");
    }

    #[test]
    fn a_reply_summary_counts_with_the_right_noun() {
        // C-2: the record drew `asked for 1 tool call(s)` and `5 token(s) used`.
        let one = Reply {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_owned(),
                kind: "function".to_owned(),
                function: FunctionCall {
                    name: "shell".to_owned(),
                    arguments: "{}".to_owned(),
                },
            }],
            usage: Some(Usage {
                prompt_tokens: 3,
                completion_tokens: 2,
                total_tokens: 5,
            }),
            finish_reason: Some("tool_calls".to_owned()),
            model: None,
            body: String::new(),
        };
        assert_eq!(one.summary(), "asked for 1 tool call; 5 tokens used");
        let two = Reply {
            tool_calls: vec![one.tool_calls[0].clone(), one.tool_calls[0].clone()],
            usage: Some(Usage {
                prompt_tokens: 1,
                completion_tokens: 0,
                total_tokens: 1,
            }),
            ..one.clone()
        };
        assert_eq!(two.summary(), "asked for 2 tool calls; 1 token used");
    }

    #[test]
    fn f3_a_one_shot_503_does_not_claim_a_live_retry() {
        let words = failure_words(
            &ModelError::Server {
                status: 503,
                message: "The model is temporarily unavailable. Retry later.".to_owned(),
            },
            "example-model",
        );
        assert!(words.contains("temporarily unavailable"), "{words}");
        assert!(words.contains("HTTP 503"), "{words}");
        assert!(!words.contains("retrying"), "{words}");
    }

    #[test]
    fn c2_each_protocol_tests_its_own_route_with_a_tool_call() {
        for (protocol, path, reply) in [
            (
                crate::harness::Protocol::ChatCompletions,
                "/v1/chat/completions",
                StubReply::json(
                    serde_json::json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "mcp__gewu_forgejo__forgejo_list_assigned_issues",
                                        "arguments": "{}"
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }]
                    })
                    .to_string(),
                ),
            ),
            (
                crate::harness::Protocol::Responses,
                "/v1/responses",
                sse_reply(vec![
                    serde_json::json!({"type": "response.created", "response": {"id": "resp_1"}}),
                    serde_json::json!({
                        "type": "response.output_item.done",
                        "item": {
                            "type": "function_call",
                            "name": "mcp__gewu_forgejo__forgejo_list_assigned_issues",
                            "arguments": "{}",
                            "call_id": "call_1"
                        }
                    }),
                ]),
            ),
            (
                crate::harness::Protocol::AnthropicMessages,
                "/v1/messages",
                StubReply::json(
                    serde_json::json!({
                        "content": [{
                            "type": "tool_use",
                            "id": "toolu_1",
                            "name": "mcp__gewu_forgejo__forgejo_list_assigned_issues",
                            "input": {}
                        }]
                    })
                    .to_string(),
                ),
            ),
        ] {
            let stub = Stub::start(vec![reply]);
            let base = stub.url().trim_end_matches("/chat/completions").to_owned();
            let key = Secret::new("sk-test-key-1234567890");
            probe_agent(
                crate::harness::Program::Pi,
                protocol,
                &base,
                "example-model",
                &key,
                Duration::from_secs(5),
            )
            .unwrap_or_else(|error| panic!("{protocol:?} probe failed: {error}"));
            let requests = stub.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].path, path);
            assert!(
                requests[0]
                    .body
                    .contains("mcp__gewu_forgejo__forgejo_list_assigned_issues"),
                "{}",
                requests[0].body
            );
            assert!(
                !requests[0].body.contains("sk-test-key"),
                "{}",
                requests[0].body
            );
        }
    }

    #[test]
    fn a_standard_sse_frame_is_read_without_a_leading_data_line() {
        let text = concat!(
            ": keep-alive\n",
            "\n",
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n",
            "\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"name\":\"mcp__gewu_forgejo__forgejo_list_assigned_issues\",\"arguments\":\"{}\",\"call_id\":\"call_1\"}}\n",
            "\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\"}}\n",
            "\n",
            "data: [DONE]\n",
            "\n",
        );
        let reply = responses_probe_reply(
            text,
            "mcp__gewu_forgejo__forgejo_list_assigned_issues",
            crate::harness::Program::Codex,
        )
        .expect("the standard SSE frame");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(
            reply.tool_calls[0].function.name,
            "mcp__gewu_forgejo__forgejo_list_assigned_issues"
        );
    }

    #[test]
    fn a_text_only_model_test_names_the_missing_tool_call() {
        let stub = Stub::start(vec![sse_reply(vec![
            serde_json::json!({"type": "response.created", "response": {"id": "resp_1"}}),
            serde_json::json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "ok"}]
                }
            }),
        ])]);
        let base = stub.url().trim_end_matches("/chat/completions").to_owned();
        let key = Secret::new("sk-test-key-1234567890");
        let error = probe_agent(
            crate::harness::Program::Codex,
            crate::harness::Protocol::Responses,
            &base,
            "example-model",
            &key,
            Duration::from_secs(5),
        )
        .expect_err("a text reply is not a tool call");
        let words = failure_words(&error, "example-model");
        assert!(words.contains("the model did not call"), "{words}");
        assert!(
            words.contains("mcp__gewu_forgejo__forgejo_list_assigned_issues"),
            "{words}"
        );
        assert!(words.contains("cannot run Codex's tools"), "{words}");
        assert!(words.contains("text only"), "{words}");
    }

    #[test]
    fn the_opencode_model_test_uses_its_code_mode_tool() {
        let stub = Stub::start(vec![StubReply::json(
            serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "execute",
                                "arguments": "{\"code\":\"return 1\"}"
                            }
                        }]
                    }
                }]
            })
            .to_string(),
        )]);
        let key = Secret::new("sk-test-key-1234567890");
        probe_agent(
            crate::harness::Program::Opencode,
            crate::harness::Protocol::ChatCompletions,
            stub.url().trim_end_matches("/chat/completions"),
            "example-model",
            &key,
            Duration::from_secs(5),
        )
        .expect("the OpenCode code-mode tool call");
        let requests = stub.requests();
        assert!(
            requests[0].body.contains("\"name\":\"execute\""),
            "{}",
            requests[0].body
        );
        assert!(
            requests[0].body.contains("\"code\""),
            "{}",
            requests[0].body
        );
        assert!(
            !requests[0].body.contains("mcp__gewu_forgejo"),
            "{}",
            requests[0].body
        );
    }

    #[test]
    fn the_builtin_model_test_uses_its_unprefixed_tool_name() {
        let stub = Stub::start(vec![StubReply::json(
            serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "forgejo_list_assigned_issues",
                                "arguments": "{}"
                            }
                        }]
                    }
                }]
            })
            .to_string(),
        )]);
        let key = Secret::new("sk-test-key-1234567890");
        probe_agent(
            crate::harness::Program::Builtin,
            crate::harness::Protocol::ChatCompletions,
            stub.url().trim_end_matches("/chat/completions"),
            "example-model",
            &key,
            Duration::from_secs(5),
        )
        .expect("the built-in tool call");
        let requests = stub.requests();
        assert!(
            requests[0]
                .body
                .contains("\"name\":\"forgejo_list_assigned_issues\""),
            "{}",
            requests[0].body
        );
        assert!(
            !requests[0].body.contains("mcp__gewu_forgejo"),
            "{}",
            requests[0].body
        );
    }

    #[test]
    fn the_key_is_never_in_an_error_message() {
        for reply in [
            StubReply::status(401, "no"),
            StubReply::status(500, "no"),
            StubReply::json("not json"),
        ] {
            let stub = Stub::start(vec![reply]);
            let error = chat(
                &config(&stub.url()),
                &[Message::user("sk-test-key-1234567890")],
                &[],
                None,
            )
            .expect_err("the request fails");
            let message = format!("{error} {error:?}");
            assert!(!message.contains("sk-test-key"), "{message}");
        }
    }

    #[test]
    fn a_provider_envelope_is_parsed_once_for_every_surface() {
        let dsh = "AUTH: 401: {\"message\":\"Incorrect API key provided: sk-synthetic-dsh-0001\",\"type\":\"invalid_request_error\",\"code\":\"invalid_api_key\"}";
        let failure = provider_failure_in(dsh).expect("the dsh envelope");
        assert_eq!(failure.status, 401);
        assert_eq!(failure.message, "Incorrect API key provided: <redacted>");
        assert!(provider_failure_line(
            "dsh: AUTH: 401: {\"message\":\"Incorrect\"}"
        ));

        let nested =
            "403: {\"error\":{\"message\":\"You do not have permission to use this model.\"}}";
        let failure = provider_failure_in(nested).expect("the nested envelope");
        assert_eq!(failure.status, 403);
        assert_eq!(
            failure.message,
            "You do not have permission to use this model."
        );

        let rate = "dsh: RATE_LIMIT: 429: {\"message\":\"slow down\"}";
        let failure = provider_failure_in(rate).expect("the rate envelope");
        assert_eq!(failure.status, 429);
        assert_eq!(failure.message, "slow down");

        let codex =
            "unexpected status 401 Unauthorized: synthetic status 401, url: http://127.0.0.1:1/v1";
        let failure = provider_failure_in(codex).expect("the codex envelope");
        assert_eq!(failure.status, 401);
        assert_eq!(failure.message, "synthetic status 401");

        let model = "the model call failed (bad_key): HTTP 403: You do not have permission to use this model";
        let failure = provider_failure_in(model).expect("the model-call envelope");
        assert_eq!(failure.status, 403);
        assert!(failure.message.contains("permission"));

        let busy = "the provider answered HTTP 503: temporarily unavailable";
        let failure = provider_failure_in(busy).expect("the temporary envelope");
        assert_eq!(failure.status, 503);
        assert_eq!(failure.message, "temporarily unavailable");

        let bare = provider_failure_in("HTTP 500 from the model").expect("the bare status");
        assert_eq!(bare.status, 500);
        assert!(bare.message.is_empty());
    }

    #[test]
    fn a_plain_number_or_sentence_is_not_a_provider_failure() {
        for text in [
            "I counted 401 lines and the model answered normally",
            "write refused: HTTP 403",
            "the native program exited with code 1",
            "the model answered after 503 tokens",
        ] {
            assert!(
                provider_failure_in(text).is_none(),
                "misread as a provider failure: {text}"
            );
        }
        assert!(!provider_failure_line("401 files changed"));
        assert!(!provider_failure_line("a log line mentions HTTP 401"));
    }

    #[test]
    fn a_credential_echo_is_redacted_without_losing_the_sentence() {
        let message = scrub_credentials(
            "Incorrect API key provided: sk-synthetic-dsh-0001 and Bearer sk-other-12345678",
        );
        assert!(!message.contains("sk-"), "{message}");
        assert!(message.contains("Incorrect API key provided"), "{message}");
        assert_eq!(
            scrub_credentials("the api_key is missing from this message"),
            "the api_key is missing from this message"
        );
        assert!(!scrub_credentials("api_key=sk-another-12345678").contains("sk-another"));
        let echoed = refusal_words(401, "Incorrect API key provided: sk-synthetic-0001");
        assert!(!echoed.contains("sk-synthetic"), "{echoed}");
        assert!(echoed.contains("Incorrect API key provided"), "{echoed}");
        assert_eq!(
            refusal_words(401, "Incorrect API key provided"),
            "the provider refused the API key (HTTP 401): Incorrect API key provided — check the key"
        );
        assert_eq!(
            refusal_words(403, "not allowed"),
            "the provider denied access to this model (HTTP 403): not allowed — check the model and its access"
        );
        assert!(
            run_refusal_words(401, "Incorrect API key provided")
                .starts_with("HTTP 401: provider refused the API key — check the key:"),
            "{}",
            run_refusal_words(401, "Incorrect API key provided")
        );
    }
}
