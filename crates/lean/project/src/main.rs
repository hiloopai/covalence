//! Compatibility commands for explicitly selected Silmaril projects.
use covalence_lean_project::{audit, gate, spec};
use covalence_lib_cli::clap::{self, Parser, Subcommand};
#[derive(Parser)]
#[command(about = "Experimental Silmaril Lean workflow compatibility commands")]
struct Cli {
    /// The Silmaril checkout to inspect or build.
    #[arg(long)]
    project: std::path::PathBuf,
    #[command(subcommand)]
    command: Task,
}
#[derive(Subcommand)]
enum Task {
    /// Report repository health using Silmaril's existing conventions.
    Audit(audit::Args),
    /// Report proof-policy source findings.
    Gate(gate::Args),
    /// Compare or deliberately update locked statements.
    Spec(spec::Args),
}
fn main() -> covalence_lib_error::miette::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Task::Audit(a) => audit::run(&cli.project, a),
        Task::Gate(a) => gate::run(&cli.project, a),
        Task::Spec(a) => spec::run_spec(&cli.project, a),
    }
}
