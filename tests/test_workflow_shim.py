"""End-to-end tests for `plugin/workflows/nomaton/workflow.py` against a fake CLI executable."""

import inspect
import json
import os
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

SHIM_PATH = (
    Path(__file__).resolve().parent.parent / "plugin" / "workflows" / "nomaton" / "workflow.py"
)

_FAKE_CLI_SOURCE = inspect.cleandoc(
    """
    import json
    import os
    from pathlib import Path
    import sys
    import time

    state_dir = Path(os.environ["FAKE_STATE_DIR"])
    calls_path = state_dir / "calls.jsonl"
    effects_path = state_dir / "effects.json"
    cursor_path = state_dir / "cursor.txt"
    argv = sys.argv[1:]
    raw_stdin = sys.stdin.read()
    payload = json.loads(raw_stdin) if raw_stdin.strip() else None

    with calls_path.open("a", encoding="utf-8") as handle:
        handle.write(json.dumps({"argv": argv, "payload": payload}) + "\\n")

    if argv and argv[0] == "init":
        print(json.dumps({"status": "ok", "created": True}))
    elif argv and argv[0] == "advance":
        effects = json.loads(effects_path.read_text(encoding="utf-8"))
        index = int(cursor_path.read_text(encoding="utf-8")) if cursor_path.exists() else 0
        cursor_path.write_text(str(index + 1), encoding="utf-8")
        entry = effects[index]
        if entry.get("sleep_seconds"):
            (state_dir / "child.pid").write_text(str(os.getpid()), encoding="utf-8")
            time.sleep(entry["sleep_seconds"])
        print(json.dumps(entry["effect"]))
    else:
        print(json.dumps({"status": "ok"}))
    """
)

_ADVANCED_STUB_SOURCE = inspect.cleandoc(
    """
    async def parallel(items, fn, *, max_concurrency=None, return_exceptions=False):
        del max_concurrency
        results = []
        for item in items:
            try:
                results.append(await fn(item))
            except BaseException as exc:
                if return_exceptions:
                    results.append(exc)
                else:
                    raise
        return results
    """
)

_DRIVER_SOURCE = inspect.cleandoc(
    """
    import ast
    import asyncio
    import json
    import os
    from pathlib import Path
    import sys

    shim_path = Path(sys.argv[1])
    config = json.loads(Path(sys.argv[2]).read_text(encoding="utf-8"))
    state_dir = Path(os.environ["FAKE_STATE_DIR"])
    budgets_path = state_dir / "budgets.json"
    recorded_budgets = []


    class BudgetExceeded(Exception):
        pass


    async def fake_agent(**kwargs):
        if config.get("cancel_critic") and kwargs["type_name"] == "nomaton-code-critic":
            raise asyncio.CancelledError
        if kwargs["type_name"] == "nomaton-implementer":
            return {"kind": "WorkspaceFilesProduced", "modified_paths": ["a.rs"], "summary": "s"}
        if "first-citizen" in kwargs["role"]:
            raise TimeoutError("lens hung")
        return {"status": "completed", "critic_lens": "holistic"}


    async def fake_with_budget(awaitable, *, max_seconds):
        recorded_budgets.append(max_seconds)
        budgets_path.write_text(json.dumps(recorded_budgets), encoding="utf-8")
        cancel_after = config.get("cancel_overall_after")
        if cancel_after is not None and max_seconds == config["args"].get("max_seconds"):
            try:
                return await asyncio.wait_for(awaitable, timeout=cancel_after)
            except TimeoutError as exc:
                raise BudgetExceeded("overall budget exceeded") from exc
        return await awaitable


    namespace = {
        "args": config["args"],
        "agent": fake_agent,
        "with_budget": fake_with_budget,
        "BudgetExceeded": BudgetExceeded,
        "phase": lambda name: None,
        "log": lambda message: None,
    }
    code = compile(shim_path.read_text(encoding="utf-8"), str(shim_path), "exec", ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
    asyncio.run(eval(code, namespace))
    """
)


@dataclass(frozen=True, slots=True)
class _ShimRun:
    returncode: int
    stdout: str
    stderr: str
    calls: tuple[Mapping[str, Any], ...]
    applied_payloads: tuple[Mapping[str, Any], ...]
    budgets: tuple[float, ...]
    child_pid: int | None


def _run_shim(
    *,
    workflow_args: Mapping[str, Any],
    effects: Sequence[Mapping[str, Any]],
    cancel_critic: bool = False,
    cancel_overall_after: float | None = None,
) -> _ShimRun:
    with tempfile.TemporaryDirectory() as raw_dir:
        temp_dir = Path(raw_dir)
        fake_cli = temp_dir / "nomaton"
        fake_cli.write_text(f"#!{sys.executable}\n{_FAKE_CLI_SOURCE}", encoding="utf-8")
        fake_cli.chmod(0o755)
        (temp_dir / "advanced.py").write_text(_ADVANCED_STUB_SOURCE, encoding="utf-8")
        driver = temp_dir / "driver.py"
        driver.write_text(_DRIVER_SOURCE, encoding="utf-8")
        (temp_dir / "effects.json").write_text(
            json.dumps([{"effect": item} if "effect" not in item else item for item in effects]),
            encoding="utf-8",
        )
        config_path = temp_dir / "config.json"
        config_path.write_text(
            json.dumps(
                {
                    "args": dict(workflow_args),
                    "cancel_critic": cancel_critic,
                    "cancel_overall_after": cancel_overall_after,
                }
            ),
            encoding="utf-8",
        )
        env = {
            "NOMATON_BIN": str(fake_cli),
            "FAKE_STATE_DIR": str(temp_dir),
            "PYTHONPATH": str(temp_dir),
            "PATH": "",
        }
        completed = subprocess.run(
            [sys.executable, str(driver), str(SHIM_PATH), str(config_path)],
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        calls_path = temp_dir / "calls.jsonl"
        calls = (
            tuple(json.loads(line) for line in calls_path.read_text(encoding="utf-8").splitlines())
            if calls_path.exists()
            else ()
        )
        budgets_path = temp_dir / "budgets.json"
        budgets = (
            tuple(json.loads(budgets_path.read_text(encoding="utf-8")))
            if budgets_path.exists()
            else ()
        )
        pid_path = temp_dir / "child.pid"
        child_pid = int(pid_path.read_text(encoding="utf-8")) if pid_path.exists() else None
        applied_payloads = tuple(
            call["payload"] for call in calls if call["argv"] and call["argv"][0] == "apply"
        )
        return _ShimRun(
            returncode=completed.returncode,
            stdout=completed.stdout,
            stderr=completed.stderr,
            calls=calls,
            applied_payloads=applied_payloads,
            budgets=budgets,
            child_pid=child_pid,
        )


def _process_exists(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def _sample_critic_effect() -> Mapping[str, Any]:
    return {
        "effect": {
            "effect": "RunCriticsParallel",
            "turn_id": "turn-002",
            "critics": [
                {
                    "lens": "holistic",
                    "agent_type": "nomaton-code-critic",
                    "model_tier": "inherit",
                    "prompt": "c1",
                    "finish_schema": {},
                },
                {
                    "lens": "first-citizen",
                    "agent_type": "nomaton-code-critic",
                    "model_tier": "inherit",
                    "prompt": "c2",
                    "finish_schema": {},
                },
            ],
            "budget": {
                "max_rounds": 3,
                "max_concurrency": 2,
                "max_seconds": 15,
                "reflection_window": 3,
            },
        }
    }


def _sample_round_effects() -> list[Mapping[str, Any]]:
    return [
        {
            "effect": {
                "effect": "RunProducer",
                "turn_id": "turn-001",
                "agent_type": "nomaton-implementer",
                "model_tier": "inherit",
                "prompt": "p",
                "finish_schema": {},
                "budget": {
                    "max_rounds": 3,
                    "max_concurrency": 2,
                    "max_seconds": 30,
                    "reflection_window": 3,
                },
            }
        },
        _sample_critic_effect(),
        {
            "effect": {
                "effect": "Completed",
                "final_artifacts": {},
                "silent_escalation_flags": [],
                "summary": "ok",
            }
        },
    ]


class WorkflowShimTests(unittest.TestCase):
    """Behavioral tests verifying protocol forwarding, fault isolation, and cancellation."""

    def test_forwards_hyphenated_goal_and_raw_outcomes(self) -> None:
        """Forward hyphenated goals, raw producer JSON, and timed-out critic errors."""
        result = _run_shim(
            workflow_args={"run_dir": "/r", "goal": "-leading-dash", "workspace": "/w"},
            effects=_sample_round_effects(),
        )
        emitted = json.loads(result.stdout)
        init_call, *_ = result.calls
        producer_apply, critic_apply = result.applied_payloads
        _, failed_outcome = critic_apply["outcomes"]
        self.assertEqual(emitted["effect"], "Completed")
        self.assertIn("--goal=-leading-dash", init_call["argv"])
        self.assertEqual(producer_apply["result_kind"], "producer")
        self.assertEqual(failed_outcome["outcome_kind"], "err")

    def test_marks_timed_out_critic_and_applies_per_critic_budgets(self) -> None:
        """Wrap producer and each individual critic call in its configured `max_seconds` budget."""
        result = _run_shim(
            workflow_args={"run_dir": "/r", "goal": "g", "workspace": "/w"},
            effects=_sample_round_effects(),
        )
        _, critic_apply = result.applied_payloads
        _, failed_outcome = critic_apply["outcomes"]
        self.assertTrue(failed_outcome["timed_out"])
        self.assertEqual(result.budgets, (30.0, 15.0, 15.0))

    def test_reraises_cancelled_error_from_critic(self) -> None:
        """Propagate `asyncio.CancelledError` rather than wrapping it as a critic error."""
        result = _run_shim(
            workflow_args={"run_dir": "/r", "goal": "g", "workspace": "/w"},
            effects=[_sample_critic_effect()],
            cancel_critic=True,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("CancelledError", result.stderr)

    def test_terminates_cli_subprocess_and_emits_timeout_on_overall_budget(self) -> None:
        """Terminate an in-flight CLI subprocess and print `RunnerTimeout` when budget expires."""
        result = _run_shim(
            workflow_args={"run_dir": "/r", "goal": "g", "workspace": "/w", "max_seconds": 5},
            effects=[{"sleep_seconds": 30, "effect": {"effect": "Completed"}}],
            cancel_overall_after=0.15,
        )
        emitted = json.loads(result.stdout)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(emitted["effect"], "RunnerTimeout")
        self.assertIn("budget", emitted["detail"])
        self.assertTrue(result.child_pid is None or not _process_exists(result.child_pid))

    def test_rejects_zero_max_seconds(self) -> None:
        """Reject `max_seconds: 0` with `ValueError`."""
        result = _run_shim(
            workflow_args={"run_dir": "/r", "goal": "g", "workspace": "/w", "max_seconds": 0},
            effects=[],
        )
        self.assertIn("ValueError", result.stderr)

    def test_rejects_boolean_max_seconds(self) -> None:
        """Reject boolean `max_seconds: True` with `TypeError`."""
        result = _run_shim(
            workflow_args={"run_dir": "/r", "goal": "g", "workspace": "/w", "max_seconds": True},
            effects=[],
        )
        self.assertIn("TypeError", result.stderr)

    def test_rejects_negative_max_seconds(self) -> None:
        """Reject negative `max_seconds: -1` with `ValueError`."""
        result = _run_shim(
            workflow_args={"run_dir": "/r", "goal": "g", "workspace": "/w", "max_seconds": -1},
            effects=[],
        )
        self.assertIn("ValueError", result.stderr)

    def test_rejects_nan_max_seconds(self) -> None:
        """Reject `NaN` `max_seconds` with `ValueError`."""
        result = _run_shim(
            workflow_args={
                "run_dir": "/r",
                "goal": "g",
                "workspace": "/w",
                "max_seconds": float("nan"),
            },
            effects=[],
        )
        self.assertIn("ValueError", result.stderr)

    def test_forwards_oracle_file_to_init(self) -> None:
        """Pass `oracle_file` through to `nomaton init --oracle-file=...`."""
        result = _run_shim(
            workflow_args={
                "run_dir": "/r",
                "goal": "g",
                "workspace": "/w",
                "oracle_file": "/tmp/oracles.json",
            },
            effects=[
                {
                    "effect": {
                        "effect": "Completed",
                        "final_artifacts": {},
                        "silent_escalation_flags": [],
                        "summary": "ok",
                    }
                }
            ],
        )
        init_call, *_ = result.calls
        self.assertEqual(result.returncode, 0)
        self.assertIn("--oracle-file=/tmp/oracles.json", init_call["argv"])

    def test_forwards_both_graph_file_and_oracle_file_to_cli_authority(self) -> None:
        """Forward explicit flags unchanged so `nomaton init` owns conflict validation."""
        result = _run_shim(
            workflow_args={
                "run_dir": "/r",
                "goal": "g",
                "workspace": "/w",
                "graph": "design",
                "graph_file": "/tmp/g.json",
                "oracle_file": "/tmp/o.json",
            },
            effects=[
                {
                    "effect": {
                        "effect": "Completed",
                        "final_artifacts": {},
                        "silent_escalation_flags": [],
                        "summary": "ok",
                    }
                }
            ],
        )
        init_call, *_ = result.calls
        self.assertIn("--graph=design", init_call["argv"])
        self.assertIn("--graph-file=/tmp/g.json", init_call["argv"])
        self.assertIn("--oracle-file=/tmp/o.json", init_call["argv"])

    def test_rejects_infinite_max_seconds(self) -> None:
        """Reject `inf` `max_seconds` with `ValueError`."""
        result = _run_shim(
            workflow_args={
                "run_dir": "/r",
                "goal": "g",
                "workspace": "/w",
                "max_seconds": float("inf"),
            },
            effects=[],
        )
        self.assertIn("ValueError", result.stderr)


if __name__ == "__main__":
    unittest.main()
