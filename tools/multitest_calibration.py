from __future__ import annotations

import argparse
import csv
import hashlib
import io
import json
import subprocess
import tempfile
from datetime import UTC, datetime
from decimal import Decimal
from pathlib import Path
from zipfile import ZipFile

SYMBOLS = ("BTCUSDT", "ETHUSDT", "SOLUSDT", "XRPUSDT")
MONTHS = ("2025-01", "2025-02")
START = datetime(2025, 1, 1, tzinfo=UTC)
END = datetime(2025, 3, 1, tzinfo=UTC)
BAR_MS = 300_000
PERIODS = 128
METHODS = ("bh", "stepdown")
PLAN = {
    "trial_ids": SYMBOLS,
    "score_unit": "signed close-to-close return rounded to nearest ppm",
    "benchmark": "even_probability",
    "cscv_blocks": 4,
    "expected_block_length": 8,
    "draws": 199,
    "seed": 70,
    "alpha_ppm": 50_000,
    "fdr_ppm": 50_000,
}


def returns(archive: Path, symbol: str, hashes: dict[str, str]) -> list[int]:
    next_open = int(START.timestamp()) * 1_000
    previous_close: Decimal | None = None
    scores: list[int] = []
    for month in MONTHS:
        stem = f"{symbol}-5m-{month}"
        path = archive / f"{stem}.zip"
        payload = path.read_bytes()
        hashes[path.name] = hashlib.sha256(payload).hexdigest()
        with (
            ZipFile(io.BytesIO(payload)) as bundle,
            bundle.open(f"{stem}.csv") as member,
            io.TextIOWrapper(member, encoding="utf-8", newline="") as stream,
        ):
            reader = csv.reader(stream)
            header = next(reader, [])
            if len(header) < 7 or (header[0], header[4], header[6]) != ("open_time", "close", "close_time"):
                raise ValueError(f"{path.name}: expected candle CSV header")
            for row in reader:
                if int(row[0]) != next_open or int(row[6]) != next_open + BAR_MS - 1:
                    raise ValueError(f"{path.name}: expected complete five-minute candle at {next_open}")
                close = Decimal(row[4])
                if not close.is_finite() or close <= 0:
                    raise ValueError(f"{path.name}: expected positive finite close at {next_open}")
                if previous_close is not None:
                    scores.append(round((close / previous_close - 1) * 1_000_000))
                previous_close = close
                next_open += BAR_MS
    if next_open != int(END.timestamp()) * 1_000:
        raise ValueError(f"{symbol}: expected complete archive through {END.isoformat()}")
    return scores


def calibrate(lab: Path, archive: Path) -> dict[str, object]:
    hashes: dict[str, str] = {}
    paths = {symbol: returns(archive, symbol, hashes) for symbol in SYMBOLS}
    windows, discarded = divmod(len(paths[SYMBOLS[0]]), PERIODS)
    rejections: dict[str, list[int]] = {method: [] for method in METHODS}
    with tempfile.TemporaryDirectory() as work:
        plan_file = Path(work) / "plan.json"
        plan_file.write_text(json.dumps(PLAN), encoding="utf-8")
        panel_file = Path(work) / "panel.json"
        for window in range(windows):
            start = window * PERIODS
            for sign in (1, -1):
                panel = {
                    "benchmark_scores": [0] * PERIODS,
                    "trial_scores": {
                        symbol: [sign * score for score in scores[start : start + PERIODS]]
                        for symbol, scores in paths.items()
                    },
                }
                panel_file.write_text(json.dumps(panel), encoding="utf-8")
                result = subprocess.run(
                    [lab, "multitest-report", plan_file, panel_file],
                    stdout=subprocess.PIPE,
                    check=True,
                )
                trials = json.loads(result.stdout)["trials"]
                for method in METHODS:
                    if any(trials[symbol][f"{method}_reject"] for symbol in SYMBOLS):
                        rejections[method].append(2 * window + (sign == -1))

    panels = windows * 2
    return {
        "issue": 813,
        "archive": {
            "collection": "data/futures/um/monthly/klines",
            "interval": "5m",
            "start_utc_inclusive": START.isoformat(),
            "end_utc_exclusive": END.isoformat(),
            "zip_sha256": hashes,
        },
        "method": {
            "window": "Nonoverlapping chronological windows of aligned close-to-close returns",
            "null": "Evaluate both joint orientations (+1, -1) of each window against zero scores",
            "benchmark": "The CLI requires a benchmark label. The numeric benchmark here is zero return.",
            "rejection": "At least one rejected trial per panel under the global sign-symmetric null",
            "panel_indices": "Zero-based chronological window index times two, plus one for the negative orientation",
            "limits": "Orientation pairs share a path and neighboring windows may be dependent. Rates describe this "
            "archive and null construction. They do not measure forecast skill or trading performance.",
        },
        "plan": PLAN,
        "periods_per_window": PERIODS,
        "discarded_tail_periods": discarded,
        "windows": windows,
        "panels": panels,
        "results": {
            method: {
                "rejections": len(indices),
                "rejection_rate_percent": round(100 * len(indices) / panels, 2),
                "rejected_panel_indices": indices,
            }
            for method, indices in rejections.items()
        },
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="Replay archived-path multitest calibration for issue 813")
    parser.add_argument("lab", type=Path, help="path to the built glitch-lab binary")
    parser.add_argument("archive", type=Path, help="directory holding the eight original monthly candle ZIPs")
    args = parser.parse_args()
    print(json.dumps(calibrate(args.lab.resolve(), args.archive), indent=2))


if __name__ == "__main__":
    main()
