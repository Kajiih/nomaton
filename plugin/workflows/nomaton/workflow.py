"""Thin async `run_workflow` effect runner for the compiled `nomaton` binary."""

import asyncio
import contextlib
import json
import math
import os
import shutil
from collections.abc import Awaitable, Mapping, Sequence
from typing import Any, NamedTuple

from advanced import parallel as bounded_parallel

DEFAULT_BINARY: str | None = None
DEFAULT_PATH_PREFIX = (
    f"{os.path.expanduser('~/.nix-profile/bin')}:{os.path.expanduser('~/.local/bin')}"
    ":/opt/homebrew/bin:/usr/local/bin"
)
TERMINAL_EFFECTS = frozenset({"Completed", "Aborted", "PausedForHuman", "InfraPaused"})


def _resolve_binary(explicit: str | None, system_path: str) -> str:
    pinned = explicit or DEFAULT_BINARY
    if pinned:
        return pinned
    search_path = f"{system_path}:{DEFAULT_PATH_PREFIX}" if system_path else DEFAULT_PATH_PREFIX
    resolved = shutil.which("nomaton", path=search_path)
    if not resolved:
        raise RuntimeError("nomaton binary not found on PATH or standard install directories")
    return resolved


async def _run_workflow(binary: str, workflow_args: Mapping[str, Any]) -> None:
    """Initialize `run_dir` and drive `advance`/`apply` until a terminal or pause effect."""
    phase("Init")
    init_result = await _call_cli(binary, _build_init_argv(workflow_args))
    log(f"init: created={init_result['created']}")
    run_dir = workflow_args["run_dir"]
    while True:
        effect = await _call_cli(binary, ["advance", f"--run-dir={run_dir}"])
        kind = effect["effect"]
        if kind == "RunProducer":
            await _handle_producer(binary=binary, run_dir=run_dir, effect=effect)
        elif kind == "RunOracle":
            await _handle_oracle(binary=binary, run_dir=run_dir, effect=effect)
        elif kind == "RunCriticsParallel":
            await _handle_critics(binary=binary, run_dir=run_dir, effect=effect)
        elif kind in TERMINAL_EFFECTS:
            phase(kind)
            print(json.dumps(effect))
            return
        else:
            raise RuntimeError(f"unsupported effect kind: {kind}")


def _build_init_argv(workflow_args: Mapping[str, Any]) -> Sequence[str]:
    argv = [
        "init",
        f"--run-dir={workflow_args['run_dir']}",
        f"--goal={workflow_args['goal']}",
        f"--workspace={workflow_args['workspace']}",
    ]
    graph = workflow_args.get("graph")
    if graph is not None:
        argv.append(f"--graph={graph}")
    graph_file = workflow_args.get("graph_file")
    if graph_file is not None:
        argv.append(f"--graph-file={graph_file}")
    oracle_file = workflow_args.get("oracle_file")
    if oracle_file is not None:
        argv.append(f"--oracle-file={oracle_file}")
    return argv


async def _handle_producer(*, binary: str, run_dir: str, effect: Mapping[str, Any]) -> None:
    turn_id = effect["turn_id"]
    phase(f"Producer ({turn_id})")
    limit = _parse_limit_seconds(effect["budget"].get("max_seconds"))
    call_result = await _invoke_agent(
        effect, role=f"{effect['agent_type']} ({turn_id})", limit=limit
    )
    if call_result.error is not None:
        payload: dict[str, Any] = {
            "result_kind": "turn_failed",
            "turn_id": turn_id,
            "timed_out": isinstance(call_result.error, (BudgetExceeded, TimeoutError)),
            "error_type": type(call_result.error).__name__,
            "detail": str(call_result.error),
        }
    else:
        payload = {"result_kind": "producer", "turn_id": turn_id, "outcome": call_result.value}
    await _apply(binary=binary, run_dir=run_dir, payload=payload)


async def _handle_oracle(*, binary: str, run_dir: str, effect: Mapping[str, Any]) -> None:
    turn_id = effect["turn_id"]
    phase(f"Oracle ({turn_id})")
    results = await _call_cli(
        binary,
        [
            "oracle",
            f"--workspace={effect['workspace_dir']}",
            f"--timeout-secs={effect['timeout_secs']}",
        ],
        payload=effect["commands"],
    )
    await _apply(
        binary=binary,
        run_dir=run_dir,
        payload={"result_kind": "oracle", "turn_id": turn_id, "results": results},
    )


async def _handle_critics(*, binary: str, run_dir: str, effect: Mapping[str, Any]) -> None:
    """Dispatch each critic lens with bounded concurrency and per-critic timeout isolation."""
    turn_id = effect["turn_id"]
    phase(f"Critics ({turn_id})")
    limit = _parse_limit_seconds(effect["budget"].get("max_seconds"))
    critics = effect["critics"]
    raw_results = await bounded_parallel(
        critics,
        lambda spec: _invoke_agent(
            spec, role=f"{spec['agent_type']} ({spec['lens']})", limit=limit
        ),
        max_concurrency=effect["budget"]["max_concurrency"],
        return_exceptions=True,
    )
    outcomes: list[Mapping[str, Any]] = []
    for spec, item in zip(critics, raw_results, strict=True):
        if isinstance(item, BaseException):
            if not isinstance(item, (Exception, BudgetExceeded)):
                raise item
            outcomes.append(_error_outcome(spec["lens"], item))
            continue
        if item.error is not None:
            outcomes.append(_error_outcome(spec["lens"], item.error))
        else:
            outcomes.append({"outcome_kind": "ok", "lens": spec["lens"], "verdict": item.value})
    await _apply(
        binary=binary,
        run_dir=run_dir,
        payload={"result_kind": "critics", "turn_id": turn_id, "outcomes": outcomes},
    )


def _parse_limit_seconds(raw: Any) -> float | None:
    if raw is None:
        return None
    if isinstance(raw, bool) or not isinstance(raw, (int, float)):
        raise TypeError(f"max_seconds must be a finite positive number, got {raw!r}")
    limit = float(raw)
    if not math.isfinite(limit) or limit <= 0.0:
        raise ValueError(f"max_seconds must be a finite positive number, got {raw!r}")
    return limit


class _AgentCallResult(NamedTuple):
    value: Any
    error: BaseException | None


async def _invoke_agent(
    spec: Mapping[str, Any], *, role: str, limit: float | None
) -> _AgentCallResult:
    try:
        call = agent(
            prompt=spec["prompt"],
            schema=spec["finish_schema"],
            role=role,
            type_name=spec["agent_type"],
            model=spec["model_tier"],
        )
        return _AgentCallResult(value=await _await_budget(call, limit), error=None)
    except (Exception, BudgetExceeded) as exc:  # noqa: BLE001 -- forwarded to Rust for classification
        return _AgentCallResult(value=None, error=exc)


def _error_outcome(lens: str, exc: BaseException) -> Mapping[str, Any]:
    return {
        "outcome_kind": "err",
        "lens": lens,
        "timed_out": isinstance(exc, (BudgetExceeded, TimeoutError)),
        "error_type": type(exc).__name__,
        "detail": str(exc),
    }


async def _await_budget(awaitable: Awaitable[Any], limit: float | None) -> Any:
    if limit is None:
        return await awaitable
    return await with_budget(awaitable, max_seconds=limit)


async def _apply(*, binary: str, run_dir: str, payload: Mapping[str, Any]) -> None:
    await _call_cli(binary, ["apply", f"--run-dir={run_dir}"], payload=payload)


async def _call_cli(
    binary: str,
    argv: Sequence[str],
    payload: Mapping[str, Any] | Sequence[Any] | None = None,
) -> Any:
    """Invoke `binary` directly with optional JSON stdin and terminate it on cancellation.

    Args:
        binary: Resolved path to the `nomaton` executable.
        argv: CLI subcommand and arguments passed without a shell.
        payload: Optional JSON-serializable object or sequence piped to stdin.
            When omitted, stdin is attached to `DEVNULL`.

    Returns:
        The parsed JSON value emitted on stdout by `binary`.
    """
    stdin_bytes = json.dumps(payload).encode("utf-8") if payload is not None else None
    proc = await asyncio.create_subprocess_exec(
        binary,
        *argv,
        stdin=asyncio.subprocess.PIPE if stdin_bytes is not None else asyncio.subprocess.DEVNULL,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    try:
        stdout, stderr = await proc.communicate(stdin_bytes)
    except BaseException:
        if proc.stdin is not None and not proc.stdin.is_closing():
            proc.stdin.close()
        if proc.returncode is None:
            with contextlib.suppress(
                ProcessLookupError
            ):  # child may exit concurrently before signal
                proc.terminate()
            try:
                await asyncio.wait_for(proc.wait(), timeout=2.0)
            except TimeoutError:
                if proc.returncode is None:
                    with contextlib.suppress(ProcessLookupError):  # child may exit before SIGKILL
                        proc.kill()
                await proc.wait()
            except BaseException:
                if proc.returncode is None:
                    with contextlib.suppress(ProcessLookupError):  # child may exit before SIGKILL
                        proc.kill()
                raise
        raise
    if stderr:
        log(stderr.decode("utf-8", errors="replace").rstrip())
    if proc.returncode != 0:
        raise RuntimeError(
            f"nomaton {' '.join(argv)} exited {proc.returncode}: "
            f"{stderr.decode('utf-8', errors='replace').strip()}"
        )
    return json.loads(stdout.decode("utf-8"))


overall_limit = _parse_limit_seconds(args.get("max_seconds"))
binary = _resolve_binary(os.environ.get("NOMATON_BIN"), os.environ.get("PATH", ""))
try:
    await _await_budget(_run_workflow(binary, args), overall_limit)
except BudgetExceeded as exc:
    phase("RunnerTimeout")
    print(json.dumps({"effect": "RunnerTimeout", "detail": str(exc)}))
