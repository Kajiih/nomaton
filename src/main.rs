//! Thin CLI binary entrypoint for `nomaton`.

use std::process::ExitCode;

fn main() -> ExitCode {
    nomaton::run()
}
