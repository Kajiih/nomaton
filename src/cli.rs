//! Thin `clap` CLI for `nomaton`.
//!
//! `stdout` emits canonical JSON only; all diagnostics and `tracing` logs are
//! written exclusively to `stderr`.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::process::ExitCode;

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

/// Parses CLI arguments, executes the selected command, and maps errors to exit codes.
pub fn run() -> ExitCode {
    let cli = Cli::parse();
    let app_command = match cli.command {
        Command::Hook {
            hook: HookCommand::WriteBoundary,
        } => {
            let config = HookConfig::from_env();
            let decision = run_write_boundary_stdio(config.as_ref().map_err(String::as_str));
            if let Err(error) = write_json_stdout(&decision) {
                let _ = writeln!(io::stderr(), "nomaton hook write failed: {error}");
                return ExitCode::FAILURE;
            }
            return ExitCode::SUCCESS;
        }
        Command::App(command) => command,
    };

    init_stderr_tracing();
    match dispatch(app_command) {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(io::stderr(), "nomaton error: {error}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "nomaton",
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

fn dispatch(command: AppCommand) -> Result<ExitCode, NomatonError> {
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
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
        }
        AppCommand::Advance { run_dir } => {
            let effect = kernel::advance(&run_dir)?;
            write_json_stdout(&effect)?;
            Ok(ExitCode::SUCCESS)
        }
        AppCommand::Apply { run_dir } => {
            let result: EffectResult = serde_json::from_str(&read_stdin()?)?;
            kernel::apply(&run_dir, result)?;
            write_json_stdout(&json!({ "status": "ok" }))?;
            Ok(ExitCode::SUCCESS)
        }
        AppCommand::Resume { run_dir } => {
            let input: ResumeInput = serde_json::from_str(&read_stdin()?)?;
            kernel::resume(&run_dir, input)?;
            write_json_stdout(&json!({ "status": "ok" }))?;
            Ok(ExitCode::SUCCESS)
        }
        AppCommand::Oracle { workspace, timeout } => {
            let commands: Vec<OracleCommand> = serde_json::from_str(&read_stdin()?)?;
            let per_command = NonZeroSeconds::new(timeout).as_duration();
            let mut results = Vec::with_capacity(commands.len());
            for command in &commands {
                results.push(run_oracle_command(command, &workspace, per_command)?);
            }
            write_json_stdout(&results)?;
            Ok(ExitCode::SUCCESS)
        }
        AppCommand::Validate {
            plugin_dir,
            expected_hook_binary,
        } => {
            let report = validate_plugin_dir(&plugin_dir, expected_hook_binary.as_deref())?;
            let code = if report.valid {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
            write_json_stdout(&report)?;
            Ok(code)
        }
    }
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
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
