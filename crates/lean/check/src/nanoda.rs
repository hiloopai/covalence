use crate::{BackendIdentity, Checker, Outcome, Request};
use std::{
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
/// Process-isolated adapter for nanoda_lib 0.4.30's `nanoda_bin` protocol.
pub struct Nanoda {
    /// Path to the pinned nanoda executable.
    pub executable: PathBuf,
    /// Executable identity supplied by the caller.
    pub identity: BackendIdentity,
    /// Number of checker threads; zero is rejected.
    pub threads: usize,
}
impl Checker for Nanoda {
    fn identity(&self) -> &BackendIdentity {
        &self.identity
    }
    fn check(&self, request: Request<'_>) -> Outcome {
        match self.run(request) {
            Ok(o) => o,
            Err(e) => Outcome::Failed(e.to_string()),
        }
    }
}
impl Nanoda {
    fn run(&self, r: Request<'_>) -> Result<Outcome, Box<dyn std::error::Error>> {
        if self.threads == 0 || self.identity.digest.is_empty() {
            return Ok(Outcome::Declined(
                "threads and executable identity must be explicit".into(),
            ));
        }
        let verified = match crate::axioms::verify(r.export, &r.policy.allowed_axioms) {
            Ok(names) => names,
            Err(error) => return Ok(Outcome::Rejected(error.to_string())),
        };
        if !verified.is_empty() && (r.policy.nat_extension || r.policy.string_extension) {
            return Ok(Outcome::Declined(
                "axiom policies with literal extensions are unsupported".into(),
            ));
        }
        let executable = self.executable.canonicalize()?;
        let dir = tempfile::tempdir()?;
        let working_dir = dir.path().canonicalize()?;
        let export = working_dir.join("export.ndjson");
        let config = working_dir.join("config.json");
        std::fs::write(&export, r.export.to_ndjson())?;
        let value = serde_json::json!({"export_file_path":export,"use_stdin":false,
            "permitted_axioms":verified,"unsafe_permit_all_axioms":false,
            "unpermitted_axiom_hard_error":true,"nat_extension":r.policy.nat_extension,
            "string_extension":r.policy.string_extension,"num_threads":self.threads});
        std::fs::write(&config, serde_json::to_vec(&value)?)?;
        // Avoid pipe deadlocks and unbounded output collection. Diagnostics are
        // intentionally discarded until nanoda exposes a structured result protocol.
        let mut child = Command::new(executable)
            .arg(config)
            .current_dir(working_dir)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(if status.success() {
                    Outcome::Accepted
                } else {
                    Outcome::Failed(format!(
                        "nanoda exited {status}; no structured rejection was provided"
                    ))
                });
            }
            if start.elapsed() >= r.timeout {
                child.kill()?;
                child.wait()?;
                return Ok(Outcome::TimedOut);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
