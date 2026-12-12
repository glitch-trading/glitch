import json
import os
import sys
from datetime import UTC, datetime
from decimal import Decimal
from hashlib import sha256
from pathlib import Path
from statistics import mean, stdev
from threading import Event, Thread
from typing import Any

from . import HOUR_MS, Bar, Funding, SandboxError, backtest

MAX_ARCHIVE_BYTES = 16 * 1024 * 1024
MAX_RESULT_BYTES = 512 * 1024


DAY_MS = 24 * HOUR_MS


def _read_archive(root: Path, path: Path) -> bytes:
    path = (root / path).resolve(strict=True)
    if not path.is_relative_to(root) or not path.is_file():
        raise SandboxError("Hourly archive must be a regular file inside the archive root")
    with path.open("rb") as stream:
        raw = stream.read(MAX_ARCHIVE_BYTES + 1)
    if len(raw) > MAX_ARCHIVE_BYTES:
        raise SandboxError("Hourly archive exceeds the input size limit")
    return raw


def _spot_bars(root: Path, directory: Path, instrument: str, start: int, end: int) -> list[Bar]:
    bars: list[Bar] = []
    for day in range(start - start % DAY_MS, end, DAY_MS):
        date = datetime.fromtimestamp(day // 1000, UTC).date()
        stem = f"{instrument}-1h-{date}"
        metadata = json.loads(_read_archive(root, directory / f"{stem}.provenance.json"))
        if (
            metadata["schema_version"] != 1
            or metadata["symbol"] != instrument
            or metadata["interval"] != "1h"
            or metadata["start_utc_ms"] != day
            or metadata["end_utc_ms"] != day + DAY_MS
            or metadata.get("market") is not None
            or metadata["source_kind"] not in ("archive", "rest")
        ):
            raise SandboxError("Synced spot archive identity mismatch")
        if sha256(_read_archive(root, directory / f"{stem}.json")).hexdigest() != metadata["archive_sha256"]:
            raise SandboxError("Synced spot archive checksum mismatch")
        rows = metadata["candles"]
        if len(rows) != 24:
            raise SandboxError("Synced spot archive must contain 24 hourly candles")
        bars.extend(_bars(rows, max(start, day), min(end, day + DAY_MS), "open_utc_ms", "available_utc_ms"))
    return bars


def _load(root: Path, archive: dict[str, Any], start: int, end: int) -> tuple[list[Bar], list[Funding]]:
    if end - start < 2 * HOUR_MS:
        raise SandboxError("Hourly archive requires at least two hours")
    root = root.resolve(strict=True)
    path = Path(archive["path"])
    if archive.get("spot", False):
        return _spot_bars(root, path, archive["instrument"], start, end), []
    raw = _read_archive(root, path)
    dataset = json.loads(raw)
    if (
        dataset["schema_version"] != 1
        or dataset["network"] != "mainnet"
        or dataset["source"] != "https://api.hyperliquid.xyz/info"
        or dataset["interval"] != "1h"
        or dataset["coin"] != archive["instrument"]
    ):
        raise SandboxError("Hourly archive identity mismatch")
    bars = _bars(dataset["candles"], start, end, "start_ms", "end_ms")
    funding: list[Funding] = []
    for row in dataset["funding"]:
        t = row["time_ms"]
        if start <= t < end:
            rate = row["rate"]
            if type(t) is not int or not isinstance(rate, str) or len(rate) > 80:
                raise SandboxError("Hourly archive has invalid funding")
            funding.append((t, rate))
    if [t // HOUR_MS for t, _ in funding] != list(range(start // HOUR_MS, end // HOUR_MS)):
        raise SandboxError("Hourly archive requires one funding observation per requested hour")
    return bars, funding


def _bars(rows: list[dict[str, Any]], start: int, end: int, start_key: str, end_key: str) -> list[Bar]:
    bars: list[Bar] = []
    expected = start
    for row in rows:
        t = row[start_key]
        if start <= t < end:
            if type(t) is not int or t != expected or row[end_key] != t + HOUR_MS:
                raise SandboxError("Hourly archive has a gap, duplicate or invalid candle bounds")
            prices = (row["open"], row["high"], row["low"], row["close"])
            if any(not isinstance(price, str) or len(price) > 80 for price in prices):
                raise SandboxError("Hourly archive has invalid decimal prices")
            bars.append((t, *prices))
            expected += HOUR_MS
    if expected != end:
        raise SandboxError("Hourly archive does not cover the requested range")
    return bars


def _metrics(bars: list[Bar], replay: dict[str, Any]) -> dict[str, Any]:
    times = [bars[0][0], *(bar[0] + HOUR_MS for bar in bars)]
    balances = [Decimal(value) for value in replay["equity"]]
    peak = balances[0]
    drawdown = []
    for t, balance in zip(times, balances, strict=True):
        peak = max(peak, balance)
        drawdown.append({"t": t, "v": float(balance / peak - 1)})
    returns = [float(b / a - 1) for a, b in zip(balances, balances[1:], strict=False)]
    deviation = stdev(returns)
    stats = replay["statistics"]
    return {
        "summary": {
            "net_return": float(Decimal(stats["return_pct"]) / 100),
            "max_drawdown": float(Decimal(stats["drawdown_pct"]) / 100),
            "trades": stats["trades"],
            "sharpe": mean(returns) / deviation if deviation else None,
        },
        "equity": [{"t": t, "v": float(balance)} for t, balance in zip(times, balances, strict=True)],
        "drawdown": drawdown,
        "fills": replay["fills"],
        "closed_pnl": [float(Decimal(value)) for value in stats["closed_pnl"]],
    }


def _watch_lease(cancel: Event) -> None:
    os.read(0, 1)
    cancel.set()


def _main(path: Path) -> None:
    cancel = Event()
    Thread(target=_watch_lease, args=(cancel,), daemon=True).start()
    digest = None
    report: dict[str, Any]
    try:
        job = json.loads(path.read_bytes())
        request = job["request"]
        bars, funding = _load(Path(job["root"]), job["archive"], request["start"], request["end"])
        digest = sha256(json.dumps([bars, funding], separators=(",", ":")).encode("ascii")).hexdigest()
        payload = backtest(
            job["source"],
            bars,
            funding,
            request["params"],
            cancel=cancel,
            initial_cash="10000",
            exposure="0.25",
            min_notional="10",
            size_decimals=5,
            fee_bps=format(Decimal(job["fee_bps"]), "f"),
            slippage_bps="0",
            credit_funding=True,
        )
        result = _metrics(bars, json.loads(payload))
        if len(json.dumps(result, separators=(",", ":"), allow_nan=False)) > MAX_RESULT_BYTES:
            raise SandboxError("Native replay result exceeds the trial storage limit")
        report = {"data_sha256": digest, "result": result}
    except SandboxError as error:
        report = {"data_sha256": digest, "error": str(error)}
    except Exception:
        message = "Native hourly replay or result processing failed" if digest else "Hourly archive missing or invalid"
        report = {"data_sha256": digest, "error": message}
    print(json.dumps(report, separators=(",", ":"), allow_nan=False), flush=True)


if __name__ == "__main__":
    _main(Path(sys.argv[1]))
