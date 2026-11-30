use covalence_lib_cli::clap::Parser;
use covalence_lib_error::miette::Result;

fn main() -> Result<()> {
    covalence_app_cli::Cov::parse().run()
}
