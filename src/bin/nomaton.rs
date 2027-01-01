//! Standalone `nomaton` command-line binary.

omnicoach_arch::architecture_component!(nomaton::Bin);

use std::process::ExitCode;

fn main() -> ExitCode {
    ExitCode::from(nomaton::cli::run_from_args(std::env::args_os()))
}
