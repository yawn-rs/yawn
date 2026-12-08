//! `yawn hot`: the hot swap of `huss`, started from the `yawn` binary

use crate::error::CliError;
use clap::Args;
use std::process::ExitCode;

#[derive(Args, Debug)]
pub struct HotArgs {
    /// What `cargo build` gets (`-p bot`, `--bin bot`, `--features x`); what follows `--` goes to
    /// the program
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

pub fn run(args: &HotArgs) -> Result<ExitCode, CliError> {
    huss_core::replay::set_extra_manifest(".yawn/Cargo.toml");
    huss_core::hot::run(&args.args).map_err(|e| CliError::new(e.0))
}
