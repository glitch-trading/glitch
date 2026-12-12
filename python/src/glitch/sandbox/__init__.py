from __future__ import annotations

import json
import os
import select
import socket
import stat
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from fcntl import LOCK_EX, LOCK_NB, flock
from pathlib import Path
from threading import Event
from time import monotonic
from typing import NotRequired, TypedDict, Unpack

from glitch.engine import replay_hourly

from ._protocol import (
    HOUR_MS as HOUR_MS,
)
from ._protocol import MAX_BARS, MAX_INPUT, SOCKET_PATH, START_SECONDS, WALL_SECONDS, read_frame, write_frame

type Bar = tuple[int, str, str, str, str]
type Funding = tuple[int, str]
type Json = None | bool | int | float | str | list[Json] | dict[str, Json]

_LISTENER_LOCK = Path("/var/lib/glitch/strategy-runner.lock")


class SandboxError(RuntimeError): ...


class SandboxCancelled(SandboxError): ...


@dataclass
class LookaheadViolation(SandboxError):
    prefix_bars: int
    mismatch_bar: int

    def __str__(self) -> str:
        return f"Lookahead check failed at bar {self.mismatch_bar} on replay of {self.prefix_bars} bars"


class ReplayConfig(TypedDict):
    initial_cash: str
    exposure: str
    min_notional: str
    size_decimals: int
    fee_bps: str
    slippage_bps: str
    credit_funding: bool
    paper_models_json: NotRequired[str]


def _check_deadline(cancel: Event, deadline: float) -> None:
    if cancel.is_set():
        raise SandboxCancelled("Strategy run cancelled")
    if monotonic() >= deadline:
        raise SandboxError("Strategy exceeded its wall-clock budget")


def _decode(output: bytes, count: int) -> list[int]:
    if len(output) != count + 1 or output[:1] != b"S" or any(value not in (0, 1, 255) for value in output[1:]):
        raise SandboxError("Strategy returned malformed signals")
    return [-1 if value == 255 else value for value in output[1:]]


@contextmanager
def _listener_lease(socket_path: Path, lock_path: Path = _LISTENER_LOCK) -> Iterator[None]:
    # Keep a stable inode in the feeds-only volume. Read-only mounts still
    # permit flock, so the shared socket volume cannot hold this lease.
    lock = os.open(lock_path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    try:
        if not stat.S_ISREG(os.fstat(lock).st_mode):
            raise SandboxError("Strategy runner unavailable: unexpected listener lock")
        try:
            flock(lock, LOCK_EX | LOCK_NB)
        except BlockingIOError as error:
            raise SandboxError("Strategy runner unavailable: another evaluation owns the listener") from error
        try:
            mode = socket_path.lstat().st_mode
        except FileNotFoundError:
            pass
        else:
            if not stat.S_ISSOCK(mode):
                raise SandboxError("Strategy runner unavailable: unexpected listener path")
            socket_path.unlink()
        yield
    finally:
        os.close(lock)


def _run(
    source: str,
    bars: list[Bar],
    funding: list[Funding],
    params: Json,
    cancel: Event,
    socket_path: Path,
    *,
    lock_path: Path = _LISTENER_LOCK,
) -> list[int]:
    if cancel.is_set():
        raise SandboxCancelled("Strategy run cancelled")
    try:
        payload = json.dumps([source, bars, funding, params], allow_nan=False).encode("ascii")
    except (ValueError, TypeError, RecursionError) as error:
        raise SandboxError("Strategy input must be JSON serializable") from error
    if len(payload) > MAX_INPUT:
        raise SandboxError("Strategy exceeded its input budget")

    try:
        with _listener_lease(socket_path, lock_path), socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(socket_path))
            bound = True
            try:
                listener.listen(1)
                start_deadline = monotonic() + START_SECONDS
                while not select.select([listener], [], [], 0.05)[0]:
                    if cancel.is_set():
                        raise SandboxCancelled("Strategy run cancelled")
                    if monotonic() >= start_deadline:
                        raise SandboxError("Strategy runner unavailable: no container connected")
                with listener.accept()[0] as conn:
                    conn.setblocking(False)
                    socket_path.unlink()
                    bound = False
                    deadline = monotonic() + WALL_SECONDS

                    def check() -> None:
                        _check_deadline(cancel, deadline)

                    write_frame(conn, payload, check)
                    output = read_frame(conn, len(bars) + 1, check)
            finally:
                if bound:
                    socket_path.unlink()
    except (OSError, EOFError, ValueError) as error:
        raise SandboxError("Strategy runner unavailable or returned an invalid response") from error
    if output == b"T":
        raise SandboxError("Strategy exceeded its wall-clock budget")
    if output == b"E":
        raise SandboxError("Strategy failed before returning valid signals")
    return _decode(output, len(bars))


def backtest(
    source: str,
    bars: list[Bar],
    funding: list[Funding],
    params: Json,
    *,
    cancel: Event,
    socket_path: Path = Path(SOCKET_PATH),
    **config: Unpack[ReplayConfig],
) -> str:
    if not 2 <= len(bars) <= MAX_BARS or len(funding) > MAX_BARS or len(source) > 65536:
        raise SandboxError("Strategy input falls outside the supported size limits")
    signals = _run(source, bars, funding, params, cancel, socket_path)
    count = len(bars)
    for prefix in sorted({max(1, count // 4), count // 2, count * 3 // 4, count - 1}):
        end = bars[prefix - 1][0] + HOUR_MS
        truncated = _run(source, bars[:prefix], [row for row in funding if row[0] < end], params, cancel, socket_path)
        for index, (actual, expected) in enumerate(zip(truncated, signals[:prefix], strict=True)):
            if actual != expected:
                raise LookaheadViolation(prefix, index)
    if cancel.is_set():
        raise SandboxCancelled("Strategy run cancelled")
    return replay_hourly(bars, funding, signals, statistics=True, **config)
