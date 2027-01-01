//! Thin `clap` CLI and EPIPE-safe dispatch for `nomaton`.
//!
//! `stdout` emits canonical JSON only; all diagnostics and `tracing` logs are
//! written exclusively to `stderr`.

omnicoach_arch::architecture_component!(Cli);

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::num::NonZeroU64;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::json;
use tracing_subscriber::EnvFilter;

use crate::engine::kernel::{self, default_budget};
use crate::hooks::{HookConfig, run_write_boundary_stdio};
use crate::ipc::{EffectResult, ResumeInput};
use crate::model::{
    AtomicFinding, CodeStepOutcome, EscalationRequest, NomatonError, NonCodeStepOutcome,
    NonEmptyVec, NonZeroSeconds, OracleCommand, ReviewVerdict, StateGraphSpec,
};
use crate::policy::validate_plugin_dir;
use crate::presets::{PresetKind, resolve_preset};
use crate::schema::emit_finish_schema;
use crate::verify::parsers::{default_oracles_for_ecosystem, detect_workspace_ecosystem};
use crate::verify::runner::run_oracle_command;

const EXIT_SIGINT: u8 = 130;

/// Runs the `nomaton` CLI from `args` and returns a process exit code.
#[must_use]
pub fn run_from_args<I, T>(args: I) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    run_from_args_with_interrupt(args, || false)
}

/// Runs the `nomaton` CLI from `args`, polling `should_interrupt` on cancellation
/// boundaries so host bindings (such as Python `SIGINT`) can cancel cleanly.
#[must_use]
pub fn run_from_args_with_interrupt<I, T, F>(args: I, mut should_interrupt: F) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
    F: FnMut() -> bool,
{
    if should_interrupt() {
        return EXIT_SIGINT;
    }

    let cli = match Cli::try_parse_from(args) {
        Ok(parsed) => parsed,
        Err(error) => return emit_clap_error(&error),
    };
    let app_command = match cli.command {
        Command::Hook {
            hook: HookCommand::WriteBoundary,
        } => {
            let config = HookConfig::from_env();
            let decision = run_write_boundary_stdio(config.as_ref().map_err(String::as_str));
            if let Err(error) = write_json_stdout(&decision) {
                let _ = writeln!(io::stderr(), "nomaton hook write failed: {error}");
                return 1;
            }
            return 0;
        }
        Command::App(command) => command,
    };

    init_stderr_tracing();
    match dispatch(app_command, &mut should_interrupt) {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(io::stderr(), "nomaton error: {error}");
            1
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = env!("CARGO_PKG_NAME"),
    bin_name = env!("CARGO_PKG_NAME"),
    version,
    about = "Deterministic bounded automaton harness"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Execute a compiled lifecycle hook (handled prior to tracing initialization).
    Hook {
        #[command(subcommand)]
        hook: HookCommand,
    },
    /// Standard harness subcommands.
    #[command(flatten)]
    App(AppCommand),
}

#[derive(Debug, Subcommand)]
enum AppCommand {
    /// Emit a ref-free strict draft 2020-12 JSON Schema for a wire contract.
    Schema {
        /// Wire type to export.
        kind: SchemaKind,
    },
    /// Initialize a run directory (idempotent if already present).
    Init {
        /// Directory storing checkpoint, artifacts, and audit logs.
        #[arg(long)]
        run_dir: PathBuf,
        /// State-graph preset identifier (defaults to `engineering`; conflicts with `--graph-file`).
        #[arg(long, conflicts_with = "graph_file")]
        graph: Option<PresetKind>,
        /// Optional path to a serialized `StateGraphSpec` JSON file.
        #[arg(long)]
        graph_file: Option<PathBuf>,
        /// Optional path to a non-empty JSON array of `OracleCommand` overrides (with `--graph`).
        #[arg(long, conflicts_with = "graph_file")]
        oracle_file: Option<PathBuf>,
        /// Goal statement for the run (may start with `-`).
        #[arg(long, allow_hyphen_values = true)]
        goal: String,
        /// Workspace path associated with the run.
        #[arg(long)]
        workspace: PathBuf,
    },
    /// Advance the state machine and emit the next JSON `Effect`.
    Advance {
        /// Directory storing checkpoint state.
        #[arg(long)]
        run_dir: PathBuf,
    },
    /// Apply a typed `EffectResult` JSON payload read from stdin.
    Apply {
        /// Directory storing checkpoint state.
        #[arg(long)]
        run_dir: PathBuf,
    },
    /// Resume an `InfraPaused` run or resolve a `PausedForHuman` escalation from stdin JSON.
    Resume {
        /// Directory storing checkpoint state.
        #[arg(long)]
        run_dir: PathBuf,
    },
    /// Execute a JSON array of `OracleCommand` objects read from stdin.
    Oracle {
        /// Target workspace directory.
        #[arg(long)]
        workspace: PathBuf,
        /// Per-command non-zero timeout in seconds.
        #[arg(long = "timeout-secs", default_value = "300")]
        timeout: NonZeroU64,
    },
    /// Validate plugin agent manifests, YAML configs, and hook matchers against Rust envelopes.
    Validate {
        /// Root directory containing `agents/*/{agent.json,config.yaml}`.
        #[arg(long)]
        plugin_dir: PathBuf,
        /// Optional trusted `nomaton` binary path that absolute `hooks.json` commands must resolve to.
        #[arg(long)]
        expected_hook_binary: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SchemaKind {
    NonCodeOutcome,
    CodeOutcome,
    Escalation,
    AtomicFinding,
    ReviewVerdict,
}

#[derive(Debug, Subcommand)]
enum HookCommand {
    /// Fail-closed `PreToolUse` hook confining file writes to active workspaces.
    WriteBoundary,
}

fn dispatch<F>(command: AppCommand, should_interrupt: &mut F) -> Result<u8, NomatonError>
where
    F: FnMut() -> bool,
{
    if should_interrupt() {
        return Ok(EXIT_SIGINT);
    }
    match command {
        AppCommand::Schema { kind } => {
            let schema = match kind {
                SchemaKind::NonCodeOutcome => emit_finish_schema::<NonCodeStepOutcome>()?,
                SchemaKind::CodeOutcome => emit_finish_schema::<CodeStepOutcome>()?,
                SchemaKind::Escalation => emit_finish_schema::<EscalationRequest>()?,
                SchemaKind::AtomicFinding => emit_finish_schema::<AtomicFinding>()?,
                SchemaKind::ReviewVerdict => emit_finish_schema::<ReviewVerdict>()?,
            };
            write_json_stdout(&schema)?;
            Ok(0)
        }
        AppCommand::Init {
            run_dir,
            graph,
            graph_file,
            oracle_file,
            goal,
            workspace,
        } => {
            let spec: StateGraphSpec = if let Some(path) = graph_file {
                serde_json::from_str(&fs::read_to_string(path)?)?
            } else {
                let kind = graph.unwrap_or_default();
                let oracles = if let Some(path) = oracle_file {
                    if !kind.requires_code_oracles() {
                        return Err(NomatonError::Protocol(format!(
                            "doc-only preset `{kind}` does not accept --oracle-file"
                        )));
                    }
                    Some(serde_json::from_str::<NonEmptyVec<OracleCommand>>(
                        &fs::read_to_string(path)?,
                    )?)
                } else {
                    kind.requires_code_oracles().then(|| {
                        default_oracles_for_ecosystem(detect_workspace_ecosystem(&workspace))
                    })
                };
                resolve_preset(kind, oracles)?
            };
            let created = kernel::init(&run_dir, spec, goal, workspace, default_budget())?;
            write_json_stdout(&json!({ "status": "ok", "created": created }))?;
            Ok(0)
        }
        AppCommand::Advance { run_dir } => {
            let effect = kernel::advance(&run_dir)?;
            write_json_stdout(&effect)?;
            Ok(0)
        }
        AppCommand::Apply { run_dir } => {
            let result: EffectResult = serde_json::from_str(&read_stdin()?)?;
            kernel::apply(&run_dir, result)?;
            write_json_stdout(&json!({ "status": "ok" }))?;
            Ok(0)
        }
        AppCommand::Resume { run_dir } => {
            let input: ResumeInput = serde_json::from_str(&read_stdin()?)?;
            kernel::resume(&run_dir, input)?;
            write_json_stdout(&json!({ "status": "ok" }))?;
            Ok(0)
        }
        AppCommand::Oracle { workspace, timeout } => {
            let commands: Vec<OracleCommand> = serde_json::from_str(&read_stdin()?)?;
            let per_command = NonZeroSeconds::new(timeout).as_duration();
            let mut results = Vec::with_capacity(commands.len());
            for command in &commands {
                if should_interrupt() {
                    return Ok(EXIT_SIGINT);
                }
                results.push(run_oracle_command(command, &workspace, per_command)?);
            }
            write_json_stdout(&results)?;
            Ok(0)
        }
        AppCommand::Validate {
            plugin_dir,
            expected_hook_binary,
        } => {
            let report = validate_plugin_dir(&plugin_dir, expected_hook_binary.as_deref())?;
            let code = u8::from(!report.valid);
            write_json_stdout(&report)?;
            Ok(code)
        }
    }
}

fn emit_clap_error(error: &clap::Error) -> u8 {
    let rendered = error.to_string();
    let write_result = if error.use_stderr() {
        io::stderr().write_all(rendered.as_bytes())
    } else {
        io::stdout().write_all(rendered.as_bytes())
    };
    if let Err(io_error) = write_result {
        if io_error.kind() == io::ErrorKind::BrokenPipe {
            return 0;
        }
        return 1;
    }
    u8::try_from(error.exit_code()).unwrap_or(2)
}

fn init_stderr_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

fn read_stdin() -> Result<String, NomatonError> {
    let mut raw = String::new();
    io::stdin().read_to_string(&mut raw)?;
    Ok(raw)
}

fn write_json_stdout<T: Serialize>(value: &T) -> Result<(), NomatonError> {
    let mut buf = serde_json::to_vec(value)?;
    buf.push(b'\n');
    let mut out = io::stdout();
    match out.write_all(&buf).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(NomatonError::Io(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_standard_flags_and_rejects_unknown_subcommand() {
        assert_eq!(run_from_args(["nomaton", "--version"]), 0);
        assert_eq!(run_from_args(["nomaton", "--help"]), 0);
        assert_eq!(run_from_args(["nomaton", "unknown-subcommand"]), 2);
    }

    #[test]
    fn cli_returns_sigint_code_when_interrupted() {
        let code = run_from_args_with_interrupt(["nomaton", "--version"], || true);
        assert_eq!(code, EXIT_SIGINT);
    }
}
