from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

from hypothesis import example, given, settings
from hypothesis import strategies as st

_GUARD = """
import sys

def guard(event, args):
    if event.startswith("socket."):
        raise AssertionError(f"Network operation attempted: {event}")
    forbidden = {"quant.wallet", "quant.execution", "quant.config", "quant.account", "quant.polymarket_execution"}
    if event == "import" and args[0] in forbidden:
        raise AssertionError(f"Forbidden module imported: {args[0]}")

sys.addaudithook(guard)
"""


@settings(derandomize=True, database=None, max_examples=20, deadline=None)
@given(
    directories=st.lists(st.from_regex(r"[a-z][a-z0-9_-]{0,8}", fullmatch=True), max_size=3),
    name=st.text(alphabet="abcdefghijklmnopqrstuvwxyz0123456789 é_-", min_size=1, max_size=20),
)
@example(directories=[], name="0")
def test_installed_synthetic_report_runs_outside_checkout(directories: list[str], name: str) -> None:
    code = (
        _GUARD
        + """
from importlib.util import find_spec
assert find_spec("quant") is None
from glitch.lab.cli import main
raise SystemExit(main(sys.argv[1:]))
"""
    )
    with TemporaryDirectory() as working_dir:
        parent = Path(working_dir).joinpath(*directories)
        parent.mkdir(parents=True, exist_ok=True)
        output = parent / f"report-{name}.json"
        result = subprocess.run(
            [sys.executable, "-I", "-c", code, "research-polymarket", "--output", str(output)],
            cwd=working_dir,
            env={},
            capture_output=True,
            text=True,
            check=False,
        )
        assert result.returncode == 0, result.stderr
        report = json.loads(output.read_bytes())
        assert report["evidence"] == "synthetic_accounting_only"
        assert report["checks_passed"] is True
        assert report["live_eligible"] is False
        assert len(report["cases"]) == 36


def test_lab_entrypoint_offline(tmp_path: Path) -> None:
    def invoke(*args: str) -> subprocess.CompletedProcess[str]:
        code = _GUARD + "\nfrom glitch.lab.cli import main\nraise SystemExit(main(sys.argv[1:]))"
        return subprocess.run([sys.executable, "-c", code, *args], env={}, capture_output=True, text=True, check=False)

    root_help = invoke("--help")
    assert root_help.returncode == 0, root_help.stderr
    commands = {
        line.split("glitch-lab ", 1)[1].split()[0] for line in root_help.stdout.splitlines() if "glitch-lab " in line
    }
    assert commands == {
        "compare",
        "declare",
        "init",
        "leaderboard",
        "ledger",
        "link-strategy",
        "plan",
        "replay-binary-book",
        "report",
        "research-polymarket",
        "serve",
        "verify",
    }
    for command in sorted(commands):
        help_args = (command, "--help")
        result = invoke(*help_args)
        assert result.returncode == 0, result.stderr
        assert "usage: glitch-lab" in result.stdout.lower()

    reject_top = invoke("leaderboard", "study.toml", "registry.sqlite3", "scores.json", "--top", "1")
    assert reject_top.returncode == 2
    assert "--top requires --sort metric" in reject_top.stderr

    output = tmp_path / "synthetic.json"
    args = ("research-polymarket", "--output", str(output))
    reject = invoke(*args, "--unknown")
    assert reject.returncode == 2
    assert reject.stdout == ""
    assert not output.exists()

    result = invoke(*args)
    assert result.returncode == 0, result.stderr
    artifact = output.read_bytes()
    report = json.loads(artifact)
    assert report["checks_passed"] is True
    assert report["live_eligible"] is False
    assert report["evidence"] == "synthetic_accounting_only"
    assert report["realized_pnl"] is None
    assert report["observed_market_opportunities"] is None
    assert len(report["cases"]) == 36
    btc_5m = [case for case in report["cases"] if (case["asset"], case["interval_seconds"]) == ("BTC", 300)]
    assert [(case["fee_per_leg"], case["plan_accepted"]) for case in btc_5m] == [
        ("0.08747", False),
        ("0.06248", False),
        ("0.01250", True),
    ]
    assert all(case["atomic"] is False and case["live_eligible"] is False for case in report["cases"])
    assert all(case["insufficient_depth_rejected"] is True for case in report["cases"])

    existing = invoke(*args)
    assert existing.returncode == 2
    assert existing.stdout == ""
    assert output.read_bytes() == artifact


def test_lab_registry_workflow(tmp_path: Path) -> None:
    import sqlite3

    home = tmp_path / "lab"
    source = Path(__file__).resolve().parents[2] / "crates/glitch-lab/tests/fixtures/lab/study.toml"
    declaration = tmp_path / "study.toml"
    script = Path(sys.executable).with_name("glitch-lab")

    def invoke(*args: str, expected: int = 0) -> subprocess.CompletedProcess[str]:
        result = subprocess.run(
            [str(script), *args, "--home", str(home), "--json"],
            cwd=tmp_path,
            env={},
            capture_output=True,
            text=True,
            check=False,
        )
        assert result.returncode == expected, (result.stdout, result.stderr)
        return result

    registry = home / "registry.sqlite3"
    assert invoke("verify", expected=2).stdout == ""
    assert not home.exists()
    assert json.loads(invoke("init").stdout)["status"] == "initialized"
    assert json.loads(invoke("init").stdout)["status"] == "initialized"
    with sqlite3.connect(registry) as db:
        assert db.execute("PRAGMA application_id").fetchone() == (0x474C4142,)
        assert db.execute("PRAGMA user_version").fetchone() == (1,)

    original = source.read_text()
    declaration.write_text("unknown = true\n" + original)
    assert "unknown" in invoke("declare", str(declaration), expected=2).stderr
    assert invoke("plan", "mock-depth-filter", expected=2).stdout == ""

    declaration.write_text(original)
    declared = json.loads(invoke("declare", str(declaration)).stdout)
    assert declared["n_declared"] == 2
    assert declared["live_eligible"] is False
    assert len(declared["cells"]) == 2
    assert json.loads(invoke("declare", str(declaration)).stdout) == declared
    declaration.write_text(original.replace('"missing_depth"', '"another_candidate"'))
    assert "different declaration" in invoke("declare", str(declaration), expected=2).stderr
    declaration.unlink()

    before = registry.read_bytes()
    assert json.loads(invoke("plan", "mock-depth-filter").stdout) == declared
    export = tmp_path / "ledger.json"
    ledger = invoke("ledger", "mock-depth-filter", "--export", str(export)).stdout
    assert export.read_text() == ledger
    report = json.loads(ledger)
    assert report["n_declared"] == 2
    assert report["live_eligible"] is False
    assert report["complete"] is False
    assert len(report["rows"]) == 2
    assert all(row["outcome"] is None for row in report["rows"])
    assert invoke("ledger", "mock-depth-filter", "--export", str(export), expected=2).stdout == ""
    assert export.read_text() == ledger
    assert json.loads(invoke("verify").stdout)["status"] == "verified"
    assert registry.read_bytes() == before

    with sqlite3.connect(registry) as db:
        trigger = db.execute("SELECT sql FROM sqlite_schema WHERE name = 'artifacts_no_update'").fetchone()[0]
        db.execute("DROP TRIGGER artifacts_no_update")
        db.execute("UPDATE artifacts SET payload_json = json_set(payload_json, '$.declaration_sha256', 'tampered')")
        db.execute(trigger)
    assert "SHA-256 digest" in invoke("verify", expected=2).stderr
    registry.write_bytes(before)

    digest = declared["declaration_sha256"]
    artifact = home / "artifacts" / "sha256" / digest[:2] / digest[2:]
    artifact.unlink()
    assert invoke("verify", expected=2).stdout == ""
    assert invoke("plan", "mock-depth-filter", expected=2).stdout == ""
