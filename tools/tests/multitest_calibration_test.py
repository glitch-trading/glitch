from __future__ import annotations

import subprocess
import sys
from pathlib import Path
from zipfile import ZipFile

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "multitest_calibration.py"
HEADER = "open_time,open,high,low,close,volume,close_time\n"
FIRST_BAR = "1735689600000,1,1,1,1,1,1735689899999\n"


@pytest.mark.parametrize(
    "first_month",
    [
        "",
        HEADER + "1735689900000,1,1,1,1,1,1735690199999\n",
        HEADER + FIRST_BAR.replace(",1,1,1735689899999", ",0,1,1735689899999"),
        HEADER + FIRST_BAR,
    ],
    ids=["empty-csv", "missing-first-bar", "nonpositive-close", "truncated-archive"],
)
def test_incomplete_or_invalid_archives_produce_no_report(tmp_path: Path, first_month: str) -> None:
    for month, rows in (("2025-01", first_month), ("2025-02", HEADER)):
        stem = f"BTCUSDT-5m-{month}"
        with ZipFile(tmp_path / f"{stem}.zip", "w") as archive:
            archive.writestr(f"{stem}.csv", rows)

    result = subprocess.run(
        [sys.executable, SCRIPT, tmp_path / "unused-lab", tmp_path],
        capture_output=True,
        check=False,
    )

    assert result.returncode == 1
    assert result.stdout == b""
    assert b"ValueError:" in result.stderr
