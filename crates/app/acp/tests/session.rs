#![cfg(unix)]

use covalence_app_acp::{
    Process,
    harness::{Harness, Installed, Saved, open},
    protocol::{
        Client, Error as AcpError,
        schema::ProtocolVersion,
        v1::{
            SessionMessage,
            schema::{
                AuthenticateRequest, Implementation, InitializeRequest, McpServer, McpServerStdio,
                NewSessionRequest,
            },
        },
    },
};
use covalence_lib_process::{AbsolutePath, Argv, Command, Error, local};
use std::{collections::BTreeMap, os::unix::fs::PermissionsExt, path::Path, time::Duration};

// A small fixture for the installed programs. New, loaded and resumed
// sessions take different paths so a silent fallback cannot pass the test.
const AGENT: &str = r#"#!/usr/bin/python3
import json, os, sys
sys.stderr.write("d" * 131072)
mode = os.environ.get("MODE", "load")
signed_in = mode != "auth"
for line in sys.stdin:
    req = json.loads(line)
    method, params = req["method"], req["params"]
    error = None
    if method == "initialize":
        assert params["clientInfo"]["name"] == "test"
        can = {"load": {"loadSession": True}, "resume": {"sessionCapabilities": {"resume": {}}}}
        result = {"protocolVersion": 1, "agentCapabilities": can.get(mode, {}),
                  "authMethods": [{"id": "key", "name": "Key"}]}
    elif method == "authenticate":
        signed_in = params["methodId"] == "key"
        result = {}
    elif not signed_in:
        error = {"code": -32000, "message": "Authentication required"}
    elif method == "session/new":
        result = {"sessionId": "new"}
    elif method == "session/" + mode:
        assert params["sessionId"] == "existing"
        assert params["mcpServers"][0]["name"] == "tools"
        result = {"configOptions": []}
    elif method == "session/prompt":
        result = {"stopReason": "end_turn"}
    else:
        raise ValueError(method)
    reply = {"error": error} if error else {"result": result}
    print(json.dumps({"jsonrpc": "2.0", "id": req["id"], **reply}), flush=True)
"#;

/// An agent that this library has never heard of.
struct Homemade;

impl Harness for Homemade {
    fn id(&self) -> &str {
        "example.com/homemade"
    }

    fn command(&self, cwd: AbsolutePath) -> Result<Command, Error> {
        let mut command = Command::new(Argv::new(["homemade", "--in", cwd.as_str()])?);
        command.cwd = Some(cwd);
        command.env.insert("MODE".into(), "resume".into());
        Ok(command)
    }
}

fn install(directory: &Path, program: &str) -> AbsolutePath {
    let path = directory.join(program);
    std::fs::write(&path, AGENT).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    directory.to_str().unwrap().parse().unwrap()
}

fn hello() -> InitializeRequest {
    InitializeRequest::new(ProtocolVersion::V1).client_info(Implementation::new("test", "1"))
}

fn setup(cwd: &AbsolutePath) -> NewSessionRequest {
    let tools = McpServer::Stdio(McpServerStdio::new("tools", "/bin/tools"));
    NewSessionRequest::new(cwd.as_str()).mcp_servers(vec![tools])
}

async fn soon<T>(future: impl Future<Output = T>) -> T {
    let limit = Duration::from_secs(10);
    tokio::time::timeout(limit, future)
        .await
        .expect("timed out")
}

#[tokio::test]
async fn any_harness_starts_or_restores_without_switching_sessions() {
    let configured = r#"{"id": "configured", "command": "custom", "args": ["serve"]}"#;
    let configured: Installed = serde_json::from_str(configured).unwrap();
    let harnesses: [(Box<dyn Harness>, &str, &[&str]); 6] = [
        (Box::new(Installed::codex()), "codex-acp", &[]),
        (Box::new(Installed::claude()), "claude-agent-acp", &[]),
        (Box::new(Installed::pi()), "pi-acp", &[]),
        (Box::new(Installed::opencode()), "opencode", &["acp"]),
        (Box::new(configured), "custom", &["serve"]),
        (Box::new(Homemade), "homemade", &["--in", "/"]),
    ];
    for (harness, program, args) in &harnesses {
        let command = harness.command("/".parse().unwrap()).unwrap();
        assert_eq!(command.argv.program(), *program);
        assert_eq!(command.argv.args(), *args);
    }
    let registry: BTreeMap<_, _> = harnesses
        .into_iter()
        .map(|(harness, program, _)| (harness.id().to_owned(), (harness, program)))
        .collect();
    assert_eq!(registry.len(), 6);

    for (id, (harness, program)) in &registry {
        let dir = tempfile::tempdir().unwrap();
        let cwd = install(dir.path(), program);
        for resume in [false, true] {
            let mut command = harness.command(cwd.clone()).unwrap();
            command.env.insert("PATH".into(), cwd.to_string());
            let agent = Process(local::spawn(&command).unwrap());
            let run = Client.v1().connect_with(agent, async |cx| {
                let agent = cx.send_request(hello()).block_task().await?;
                let saved = Saved {
                    harness: id.clone(),
                    cwd: cwd.clone(),
                    id: "existing".into(),
                };
                for wrong in [
                    Saved {
                        cwd: "/other".parse().unwrap(),
                        ..saved.clone()
                    },
                    Saved {
                        harness: "other".into(),
                        ..saved.clone()
                    },
                ] {
                    let opened = open(&**harness, &cx, &agent, setup(&cwd), Some(&wrong)).await;
                    assert!(opened.is_err());
                }
                let saved = resume.then_some(&saved);
                let mut opened = open(&**harness, &cx, &agent, setup(&cwd), saved).await?;
                let expected = if resume { "existing" } else { "new" };
                assert_eq!(opened.saved.id.to_string(), expected);
                assert_eq!(opened.saved.harness, *id);
                assert_eq!(opened.response.config_options.is_some(), resume);
                opened.session.send_prompt("hi")?;
                let update = opened.session.read_update().await?;
                let SessionMessage::PromptResponse(response) = update else {
                    panic!("expected response")
                };
                response?;
                Ok(())
            });
            soon(run).await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_client_can_sign_in_and_open_again() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = install(dir.path(), "agent");
    let mut harness = Installed::new("agent", "agent", [""; 0]);
    harness.env.insert("MODE".into(), "auth".into());
    let mut command = harness.command(cwd.clone()).unwrap();
    command.env.insert("PATH".into(), cwd.to_string());
    let agent = Process(local::spawn(&command).unwrap());
    let run = Client.v1().connect_with(agent, async |cx| {
        let agent = cx.send_request(hello()).block_task().await?;
        let refused = open(&harness, &cx, &agent, setup(&cwd), None).await;
        assert_eq!(refused.err().unwrap().code, AcpError::auth_required().code);
        let method = agent.auth_methods[0].id().clone();
        let sign_in = AuthenticateRequest::new(method);
        cx.send_request(sign_in).block_task().await?;
        let opened = open(&harness, &cx, &agent, setup(&cwd), None).await?;
        let saved = open(&harness, &cx, &agent, setup(&cwd), Some(&opened.saved)).await;
        assert!(saved.is_err(), "the agent can neither load nor resume");
        Ok(())
    });
    soon(run).await.unwrap();
}
