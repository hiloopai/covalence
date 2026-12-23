//! Launch coding agents and restore their sessions over any ACP connection.
//!
//! Implement [`Harness`] to add an agent, or describe one with [`Installed`].
//! Neither needs a change to this crate.

use std::collections::BTreeMap;

use crate::protocol;
use covalence_lib_process::{AbsolutePath, Argv, Command};
use covalence_lib_serde::{Deserialize, Serialize};
use protocol::{
    Agent, Error,
    schema::ProtocolVersion,
    v1::{
        ActiveSession, ConnectionTo,
        schema::{
            InitializeResponse, LoadSessionRequest, NewSessionRequest, NewSessionResponse,
            ResumeSessionRequest, SessionId,
        },
    },
};

/// A coding agent that speaks ACP on its standard streams.
///
/// The trait is dyn-compatible, so a host can keep the agents it offers in a
/// map and look one up by the name in [`Saved`].
pub trait Harness: Send + Sync {
    /// A stable name, saved with each session.
    ///
    /// Use the agent's ID in the
    /// [ACP registry](https://agentclientprotocol.com/get-started/registry)
    /// if it has one.
    fn id(&self) -> &str;

    /// Build the command that starts the agent in a working directory.
    ///
    /// Set only variables that are safe to publish. The caller adds
    /// credentials and other grants for the session.
    fn command(&self, cwd: AbsolutePath) -> Result<Command, covalence_lib_process::Error>;
}

/// An agent described by its launch command.
///
/// Beside `id`, the fields have the shape of the SDK's
/// [`AcpAgentConfig`](https://docs.rs/agent-client-protocol/latest/agent_client_protocol/struct.AcpAgentConfig.html),
/// so an entry can come from a settings file. Install and pin the program in
/// the guest before launch.
///
/// ```
/// use covalence_app_acp::harness::{Harness, Installed};
///
/// let goose = Installed::new("goose", "goose", ["acp"]);
/// assert_eq!(goose.command("/work".parse()?)?.argv.args(), ["acp"]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub struct Installed {
    /// The name saved with each session.
    pub id: String,
    /// The program.
    pub command: String,
    /// Its arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Variables that are safe to publish, such as one that turns off updates.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl Installed {
    /// Describe an agent that needs no variables.
    pub fn new<A: Into<String>>(
        id: impl Into<String>,
        command: impl Into<String>,
        args: impl IntoIterator<Item = A>,
    ) -> Self {
        Self {
            id: id.into(),
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
            env: BTreeMap::new(),
        }
    }

    /// Codex through codex-acp.
    pub fn codex() -> Self {
        Self::new("codex-acp", "codex-acp", [""; 0])
    }

    /// Claude Code through claude-agent-acp.
    pub fn claude() -> Self {
        Self::new("claude-acp", "claude-agent-acp", [""; 0])
    }

    /// Pi through pi-acp.
    pub fn pi() -> Self {
        Self::new("pi-acp", "pi-acp", [""; 0])
    }

    /// OpenCode's built-in ACP server.
    pub fn opencode() -> Self {
        Self::new("opencode", "opencode", ["acp"])
    }
}

impl Harness for Installed {
    fn id(&self) -> &str {
        &self.id
    }

    fn command(&self, cwd: AbsolutePath) -> Result<Command, covalence_lib_process::Error> {
        let argv = std::iter::once(&self.command).chain(&self.args);
        let mut command = Command::new(Argv::new(argv)?);
        command.cwd = Some(cwd);
        command.env = self.env.clone();
        Ok(command)
    }
}

/// Identity to persist when replacing a sandbox or agent process.
///
/// Keep this in storage scoped to the authorized task. Session identifiers
/// alone do not grant access to the agent's conversation files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub struct Saved {
    /// The [`Harness::id`] of the agent that owns the session.
    pub harness: String,
    /// Working directory used when opening the session.
    pub cwd: AbsolutePath,
    /// Exact upstream session identifier.
    pub id: SessionId,
}

/// A session that is ready for prompts.
#[non_exhaustive]
pub struct Opened {
    /// The identity to persist before sending a prompt.
    pub saved: Saved,
    /// The SDK's session, with its updates.
    pub session: ActiveSession<'static, Agent>,
    /// The modes and options the agent reported. A restored session reports
    /// them in the same form as a new one.
    pub response: NewSessionResponse,
}

/// Open or restore exactly one session on an initialized connection.
///
/// `agent` is the reply to the caller's `initialize` request. If the agent
/// asks for authentication, authenticate through the SDK and call this again.
/// `request` holds the working directory, the MCP servers and other settings
/// for the session. They also apply when it is restored. Set optional fields
/// only if `agent` advertises them.
///
/// A saved session is loaded with its history if the agent can do so, and
/// otherwise resumed without it. A mismatch, a missing capability or a failed
/// restore is an error, and never starts a new conversation.
pub async fn open(
    harness: &(impl Harness + ?Sized),
    cx: &ConnectionTo<Agent>,
    agent: &InitializeResponse,
    request: NewSessionRequest,
    saved: Option<&Saved>,
) -> protocol::Result<Opened> {
    let invalid = |reason| Error::invalid_params().data(reason);
    if agent.protocol_version != ProtocolVersion::V1 {
        return Err(invalid("expected ACP v1"));
    }
    let cwd: AbsolutePath = request
        .cwd
        .to_str()
        .and_then(|path| path.parse().ok())
        .ok_or_else(|| invalid("invalid working directory"))?;
    let (session, response) = match saved {
        None => {
            let setup = cx.build_session_from(request).block_task();
            let setup = setup.start_session().await?;
            (setup.session, setup.response)
        }
        Some(saved) => {
            if saved.harness != harness.id() || saved.cwd != cwd || saved.id.0.is_empty() {
                return Err(invalid("incompatible saved session"));
            }
            let mut response = NewSessionResponse::new(saved.id.clone());
            // The three requests share these fields, but not a type.
            macro_rules! restore {
                ($request:ident, $method:ident) => {{
                    let mut restore = $request::new(saved.id.clone(), request.cwd);
                    restore.additional_directories = request.additional_directories;
                    restore.mcp_servers = request.mcp_servers;
                    restore.system_prompt = request.system_prompt;
                    restore.config_options = request.config_options;
                    restore.meta = request.meta;
                    let setup = cx.$method(restore).block_task().start_session().await?;
                    response.modes = setup.response.modes;
                    response.config_options = setup.response.config_options;
                    response.meta = setup.response.meta;
                    setup.session
                }};
            }
            let can = &agent.agent_capabilities;
            let session = if can.load_session {
                restore!(LoadSessionRequest, load_session_from)
            } else if can.session_capabilities.resume.is_some() {
                restore!(ResumeSessionRequest, resume_session_from)
            } else {
                return Err(invalid("agent cannot restore the saved session"));
            };
            (session, response)
        }
    };
    let id = session.session_id().clone();
    if id.0.is_empty() {
        return Err(invalid("invalid session identity"));
    }
    let harness = harness.id().to_owned();
    Ok(Opened {
        saved: Saved { harness, cwd, id },
        session,
        response,
    })
}
