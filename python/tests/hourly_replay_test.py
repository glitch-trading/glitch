import json
from dataclasses import dataclass
from decimal import Decimal
from functools import partial

import pytest
from glitch.engine import replay_hourly
from glitch.techniques import TECHNIQUES, Batch

HOUR = 3_600_000


@dataclass(frozen=True)
class Candle:
    end_ms: int
    high: Decimal
    low: Decimal
    close: Decimal


@dataclass(frozen=True)
class Funding:
    time_ms: int
    rate: Decimal


@pytest.mark.parametrize(
    ("technique", "close", "rate", "direction"),
    [
        ("breakout_24_12", "102", "0.01", 1),
        ("funding_carry_24", "100", "-0.01", 1),
    ],
)
def test_registered_technique_replays_at_next_open(technique: str, close: str, rate: str, direction: int) -> None:
    candles = [
        Candle(
            (i + 1) * HOUR, Decimal("102" if i == 24 else "101"), Decimal("99"), Decimal(close if i == 24 else "100")
        )
        for i in range(28)
    ]
    funding = [Funding(i * HOUR, Decimal(rate)) for i in range(28)]
    signals = list(TECHNIQUES[technique].signal(Batch(candles, funding), None))
    bars = [(c.end_ms - HOUR, "100", str(c.high), str(c.low), str(c.close)) for c in candles]
    events = [(event.time_ms, str(event.rate)) for event in funding]
    replay = partial(
        replay_hourly,
        bars,
        events,
        signals,
        initial_cash="100",
        exposure="0.25",
        min_notional="10",
        size_decimals=2,
        fee_bps="10",
        slippage_bps="0",
    )
    result = json.loads(replay(credit_funding=True))
    assert result["engine_id"] == "hourly-paper-v1"
    assert result["live_eligible"] is False
    entry_hour = 25 if technique == "breakout_24_12" else 24
    assert [(f["time_ms"], f["direction"], f["reduce_only"]) for f in result["fills"]] == [
        (entry_hour * HOUR, direction, False),
        (27 * HOUR, -direction, True),
    ]
    assert [Decimal(f["quantity"]) for f in result["fills"]] == [Decimal("0.24")] * 2
    assert [Decimal(f["fee"]) for f in result["fills"]] == [Decimal("0.024")] * 2
    funding_paid = Decimal(rate) * Decimal(24) * (27 - entry_hour)
    assert Decimal(result["funding_paid"]) == funding_paid
    assert Decimal(result["equity"][-1]) == Decimal("99.952") - funding_paid

    stress = json.loads(replay(credit_funding=False))
    assert Decimal(stress["funding_paid"]) == max(Decimal(0), funding_paid)


def test_native_replay_rejects_bad_inputs() -> None:
    bars = [(0, "100", "101", "99", "100"), (HOUR, "100", "101", "99", "100")]

    def replay(signals: list[int], initial_cash: str) -> str:
        return replay_hourly(
            bars,
            [],
            signals,
            initial_cash=initial_cash,
            exposure="0.25",
            min_notional="10",
            size_decimals=2,
            fee_bps="10",
            slippage_bps="0",
            credit_funding=True,
        )

    with pytest.raises(ValueError, match="invalid hourly replay inputs"):
        replay([0, 2], "100")
    with pytest.raises(ValueError, match="invalid decimal"):
        replay([0, 0], "NaN")


@pytest.mark.parametrize(
    ("section", "field", "value"),
    [
        ("volatility_target", "seed_variance", "0"),
        ("volatility_target", "lambda", "1"),
        ("impact", "daily_volume", "0"),
        ("impact", "extra", "1"),
    ],
)
def test_hourly_models_reject_invalid_declarations(section: str, field: str, value: str) -> None:
    models = paper_models()
    models[section][field] = value
    with pytest.raises(ValueError):
        modeled_replay(models)


def paper_models() -> dict[str, dict[str, str]]:
    return {
        "volatility_target": {"target": "0.01", "seed_variance": "0.000001", "annual_excess_return": "0.1"},
        "impact": {"coefficient": "1", "daily_volatility": "0.1", "daily_volume": "10"},
    }


def modeled_replay(models: dict[str, dict[str, str]], entry_bar_close: str = "100") -> str:
    bars = [(i * HOUR, "100", "110", "99", entry_bar_close if i == 1 else "100") for i in range(5)]
    return replay_hourly(
        bars,
        [],
        [1, -1, -1, -1, 0],
        initial_cash="100",
        exposure="0.25",
        min_notional="1",
        size_decimals=2,
        fee_bps="0",
        slippage_bps="0",
        credit_funding=True,
        statistics=True,
        paper_models_json=json.dumps(models),
    )


def test_hourly_models_charge_entry_reversal_and_terminal_fills() -> None:
    result = json.loads(modeled_replay(paper_models()))
    assert result["engine_id"] == "hourly-paper-v2"
    assert [(fill["direction"], fill["reduce_only"]) for fill in result["fills"]] == [
        (1, False),
        (-1, True),
        (-1, False),
        (1, True),
    ]
    assert [Decimal(fill["quantity"]) for fill in result["fills"]] == [Decimal("0.1")] * 4
    assert [Decimal(fill["impact_cost"]) for fill in result["fills"]] == [Decimal(1)] * 4
    assert Decimal(result["equity"][-1]) == Decimal(96)
    assert list(map(Decimal, result["statistics"]["closed_pnl"])) == [Decimal(-2)] * 2


def test_hourly_sizing_uses_only_completed_closes() -> None:
    baseline = json.loads(modeled_replay(paper_models()))
    volatile = json.loads(modeled_replay(paper_models(), "110"))
    assert volatile["fills"][0] == baseline["fills"][0]
    assert len(volatile["fills"]) == 2
    assert volatile["skipped_entries"] == 1
