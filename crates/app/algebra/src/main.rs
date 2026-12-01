//! A sequential loopback adapter around the disposable Rust algebra driver.

use std::{
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::ExitCode,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use covalence_app_algebra::{
    Algebra, logic::LogicShell, parse_path, propositional::PropositionalGame, repl::ReplShell, ring,
};
use covalence_lib_cli::clap::{self, Parser};
use covalence_lib_error::{BoxError, miette, snafu};
use percent_encoding::percent_decode_str;
use serde_json::{Value as Json, json};
use snafu::ResultExt;
use tiny_http::{Header, Method, Request, Response, Server};

// Browser export includes component bytes and its optional debugging IR.
const MAX_BODY: u64 = 8 * 1024 * 1024;

#[derive(Parser)]
#[command(about = "Run the throwaway Covalence algebra playground on loopback")]
struct Cli {
    #[arg(long, default_value_t = 8752)]
    port: u16,
    /// Built frontend directory; defaults to prototypes/methane/ui/dist.
    #[arg(long)]
    dist: Option<PathBuf>,
}

#[derive(Debug, snafu::Snafu, miette::Diagnostic)]
#[snafu(crate_root(covalence_lib_error::snafu))]
enum Error {
    #[snafu(display("could not start Covalence HTTP server: {source}"))]
    Listen { source: BoxError },
    #[snafu(display("could not receive HTTP request: {source}"))]
    Receive { source: io::Error },
    #[snafu(display("could not start algebra session: {source}"))]
    Algebra {
        source: covalence_app_algebra::Error,
    },
}

struct Reply {
    status: u16,
    bytes: Vec<u8>,
    mime: String,
}

impl Reply {
    fn bytes(bytes: Vec<u8>, mime: impl Into<String>) -> Self {
        Self {
            status: 200,
            bytes,
            mime: mime.into(),
        }
    }

    fn json(value: Json) -> Self {
        Self::bytes(
            serde_json::to_vec(&value).expect("JSON value serializes"),
            "application/json",
        )
    }

    fn error(status: u16, error: impl ToString) -> Self {
        Self {
            status,
            ..Self::json(json!({"error": error.to_string()}))
        }
    }
}

fn optional_string<'a>(value: &'a Json, key: &str) -> Result<Option<&'a str>, String> {
    match value.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => Ok((!text.is_empty()).then_some(text.as_str())),
        _ => Err(format!("{key} must be text")),
    }
}

fn required_string<'a>(value: &'a Json, key: &str) -> Result<&'a str, String> {
    optional_string(value, key)?.ok_or_else(|| format!("missing field {key}"))
}

fn revision(value: &Json) -> Result<u64, String> {
    value["revision"]
        .as_u64()
        .ok_or_else(|| "revision must be a nonnegative integer".into())
}

fn assumptions(value: &Json) -> Result<Vec<String>, String> {
    match value.get("assumptions") {
        None => Ok(Vec::new()),
        Some(Json::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "each assumption must be text".into())
            })
            .collect(),
        _ => Err("assumptions must be an array of formula strings".into()),
    }
}

fn body(request: &mut Request) -> Result<Json, String> {
    if request
        .body_length()
        .is_some_and(|length| length as u64 > MAX_BODY)
    {
        return Err("request body is too large".into());
    }
    let mut bytes = Vec::new();
    request
        .as_reader()
        .take(MAX_BODY + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_BODY {
        return Err("request body is too large".into());
    }
    let value: Json = serde_json::from_slice(if bytes.is_empty() { b"{}" } else { &bytes })
        .map_err(|error| error.to_string())?;
    if !value.is_object() {
        return Err("request must be an object".into());
    }
    Ok(value)
}

fn post(
    app: &mut Algebra,
    logic: &mut LogicShell,
    propositional: &mut PropositionalGame,
    repl: &mut ReplShell,
    path: &str,
    request: &Json,
) -> Result<Json, (u16, String)> {
    let bad = |error: String| (400, error);
    let proof = || optional_string(request, "proof").map_err(bad);
    let result = match path {
        "/api/input/preview" => app.preview_input(required_string(request, "text").map_err(bad)?),
        "/api/input/start" => app.start_input(required_string(request, "text").map_err(bad)?),
        "/api/input/next" => app.next_input(
            required_string(request, "proof").map_err(bad)?,
            required_string(request, "text").map_err(bad)?,
        ),
        "/api/propositional/session" => {
            if let Some(formula) = optional_string(request, "formula").map_err(bad)? {
                propositional.start(formula, &assumptions(request).map_err(bad)?)
            } else {
                propositional.snapshot()
            }
        }
        "/api/propositional/rewrite" => propositional.rewrite(request),
        "/api/propositional/inspect" => propositional.inspect(request),
        "/api/propositional/propose" => propositional.propose(
            required_string(request, "formula").map_err(bad)?,
            revision(request).map_err(bad)?,
        ),
        "/api/propositional/undo" => propositional.undo(revision(request).map_err(bad)?),
        "/api/propositional/redo" => propositional.redo(revision(request).map_err(bad)?),
        "/api/propositional/replay" => {
            propositional.replay(required_string(request, "proof").map_err(bad)?)
        }
        "/api/propositional/export" => {
            propositional.export(required_string(request, "proof").map_err(bad)?)
        }
        "/api/repl/session" => repl.snapshot(),
        "/api/repl/reset" => repl.reset(),
        "/api/repl/eval" => repl.submit(
            required_string(request, "source").map_err(bad)?,
            revision(request).map_err(bad)?,
        ),
        "/api/repl/replay" => repl.replay(required_string(request, "proof").map_err(bad)?),
        "/api/repl/export" => repl.export(required_string(request, "proof").map_err(bad)?),
        "/api/logic/session" => logic.start(required_string(request, "mode").map_err(bad)?),
        "/api/logic/command" => logic.command(required_string(request, "command").map_err(bad)?),
        "/api/logic/replay" => logic.replay(required_string(request, "proof").map_err(bad)?),
        "/api/logic/wasm" => logic.run_wasm(),
        "/api/session" => {
            let example = optional_string(request, "example")
                .map_err(bad)?
                .unwrap_or("basic");
            let next = Algebra::new(example).map_err(|error| bad(error.to_string()))?;
            let snapshot = next
                .snapshot(None)
                .map_err(|error| bad(error.to_string()))?;
            *app = next;
            return Ok(snapshot);
        }
        "/api/rewrite" => app.rewrite(request),
        "/api/simplify" | "/api/reduce" => {
            let indices = parse_path(request.get("path").unwrap_or(&json!([])))
                .map_err(|error| bad(error.to_string()))?;
            if path == "/api/simplify" {
                ring::simplify(app, proof()?, &indices)
            } else {
                let selected = proof()?.unwrap_or(&app.current).to_owned();
                app.reduce_at(&selected, &indices)
            }
        }
        "/api/bundle" => app.bundle(proof()?),
        "/api/inspect" => {
            let indices = parse_path(request.get("path").unwrap_or(&json!([])))
                .map_err(|error| bad(error.to_string()))?;
            app.inspect_target(
                proof()?,
                required_string(request, "target").map_err(bad)?,
                &indices,
            )
        }
        "/api/export" => {
            if request.get("component").is_some() {
                let encoded = required_string(request, "component").map_err(bad)?;
                let bytes = STANDARD
                    .decode(encoded)
                    .map_err(|error| bad(error.to_string()))?;
                let expected = required_string(request, "proof").map_err(bad)?;
                let program = request.get("ir").filter(|value| !value.is_null()).cloned();
                app.register_component(expected, &bytes, program)
            } else {
                app.export(proof()?)
            }
        }
        "/api/export-rust" => app.export_rust(proof()?),
        "/api/replay" => app
            .replay_fresh(proof()?)
            .map(|receipt| json!({"receipt": receipt})),
        "/api/run-component" => {
            app.run_component(required_string(request, "component").map_err(bad)?)
        }
        _ => return Err((404, "unknown endpoint".into())),
    };
    result.map_err(|error| bad(error.to_string()))
}

fn static_file(dist: &Path, path: &str) -> Reply {
    let missing = || {
        Reply::error(
            404,
            "Build the frontend with glu build, or use the Vite dev server.",
        )
    };
    let Ok(root) = dist.canonicalize() else {
        return missing();
    };
    let relative = Path::new(path.trim_start_matches('/'));
    if relative.components().any(|part| {
        matches!(
            part,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Reply::error(404, "unknown path");
    }
    let target = match root.join(relative).canonicalize() {
        Ok(target) if !target.starts_with(&root) => return Reply::error(404, "unknown path"),
        Ok(target) if target.is_file() => target,
        _ => match root.join("index.html").canonicalize() {
            Ok(index) if index.starts_with(&root) && index.is_file() => index,
            _ => return missing(),
        },
    };
    match fs::read(&target) {
        Ok(bytes) => Reply::bytes(
            bytes,
            mime_guess::from_path(&target)
                .first_or_octet_stream()
                .to_string(),
        ),
        Err(error) => Reply::error(404, error),
    }
}

fn get(app: &Algebra, dist: &Path, path: &str) -> Reply {
    let result = if path == "/api/objects" {
        app.objects()
            .map(|objects| Reply::json(json!({"objects": objects})))
    } else if let Some(address) = path.strip_prefix("/api/objects/") {
        app.inspect(address).map(Reply::json)
    } else if let Some(export) = path.strip_prefix("/api/exports/") {
        let Some((address, name)) = export.split_once('/') else {
            return Reply::error(404, "unknown export");
        };
        app.download(address, name)
            .map(|(bytes, mime)| Reply::bytes(bytes.to_vec(), mime))
    } else if path.starts_with("/api/") {
        return Reply::error(404, "unknown endpoint");
    } else {
        return static_file(dist, path);
    };
    result.unwrap_or_else(|error| Reply::error(404, error))
}

fn serve(cli: Cli) -> Result<(), Error> {
    let dist = cli.dist.unwrap_or_else(|| {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../prototypes/methane/ui/dist")
    });
    let mut app = Algebra::new("basic").context(AlgebraSnafu)?;
    let mut logic = LogicShell::default();
    let mut propositional = PropositionalGame::default();
    let mut repl = ReplShell::new().context(AlgebraSnafu)?;
    let server = Server::http(("127.0.0.1", cli.port)).context(ListenSnafu)?;
    println!("Covalence: http://{}", server.server_addr());
    loop {
        let mut request = server.recv().context(ReceiveSnafu)?;
        let path = request.url().split(['?', '#']).next().unwrap_or("/");
        let path = percent_decode_str(path)
            .decode_utf8()
            .map(|path| path.into_owned());
        let reply = match path {
            Err(error) => Reply::error(400, error),
            Ok(path) if request.method() == &Method::Post => {
                match body(&mut request)
                    .map_err(|error| (400, error))
                    .and_then(|body| {
                        post(
                            &mut app,
                            &mut logic,
                            &mut propositional,
                            &mut repl,
                            &path,
                            &body,
                        )
                    }) {
                    Ok(value) => Reply::json(value),
                    Err((status, error)) => Reply::error(status, error),
                }
            }
            Ok(path) if request.method() == &Method::Get => get(&app, &dist, &path),
            Ok(_) => Reply::error(405, "use GET or POST"),
        };
        let response = Response::from_data(reply.bytes)
            .with_status_code(reply.status)
            .with_header(
                Header::from_bytes("Content-Type", reply.mime).expect("known MIME header"),
            );
        if let Err(error) = request.respond(response) {
            eprintln!("could not send HTTP response: {error}");
        }
    }
}

fn main() -> ExitCode {
    match serve(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{:?}", miette::Report::new(error));
            ExitCode::FAILURE
        }
    }
}
