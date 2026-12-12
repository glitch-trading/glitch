from collections.abc import Callable
from pathlib import Path

def ping() -> str: ...
def causal_difference(
    decisions: list[int], probes: list[int], evaluate: Callable[..., tuple[object, ...]]
) -> tuple[int, int] | None: ...
def lab_main(argv: list[str]) -> str: ...
def freeze_study(toml: str) -> tuple[str, str]: ...
def plan_validation(declaration_json: bytes, intervals_ms: list[tuple[int, int]]) -> tuple[str, str]: ...
def run_offline_study(
    registry_path: str,
    cells_json: str,
    files: dict[str, tuple[str, str]],
    evaluator_sha256: str,
    declared_at_ms: int,
    evaluate: Callable[[str, bytes, str], str],
) -> list[str]: ...
def run_guard_study(
    registry_path: str,
    declared_at_ms: int,
    declaration_json: bytes,
    inputs: dict[str, bytes],
    score_gain: Callable[[str, bytes, list[int]], int | None],
) -> str: ...
def start_proxy_archive(run: Path, declaration: bytes) -> None: ...
def finish_proxy_archive(run: Path, result: bytes) -> None: ...
def replay_hourly(
    bars: list[tuple[int, str, str, str, str]],
    funding: list[tuple[int, str]],
    signals: list[int],
    *,
    initial_cash: str,
    exposure: str,
    min_notional: str,
    size_decimals: int,
    fee_bps: str,
    slippage_bps: str,
    credit_funding: bool,
    statistics: bool = False,
    paper_models_json: str | None = None,
) -> str: ...
def pit_indices(times: list[tuple[int, int | None, int]], decision_ms: int, stream: str, cutoff: int) -> list[int]: ...
