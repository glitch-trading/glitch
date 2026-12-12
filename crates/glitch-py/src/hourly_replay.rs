use glitch_engine::hourly_paper::{
    Bar, Config, Funding, ImpactModel, MODELED_ENGINE_ID, PaperModels, Replay, VolatilitySizing,
    VolatilityTarget, simulate_with_models,
};
use glitch_num::{Dec, NumError, RoundingMode};
use pyo3::{exceptions::PyValueError, prelude::*};
use serde::Deserialize;
use serde_json::json;

type BarRow = (u64, String, String, String, String);

#[pyfunction]
#[pyo3(signature = (bars, funding, signals, *, initial_cash, exposure, min_notional, size_decimals, fee_bps, slippage_bps, credit_funding, statistics=false, paper_models_json=None))]
#[expect(
    clippy::too_many_arguments,
    reason = "each replay assumption is an explicit keyword"
)]
pub(crate) fn replay_hourly(
    py: Python<'_>,
    bars: Vec<BarRow>,
    funding: Vec<(u64, String)>,
    signals: Vec<i8>,
    initial_cash: &str,
    exposure: &str,
    min_notional: &str,
    size_decimals: u8,
    fee_bps: &str,
    slippage_bps: &str,
    credit_funding: bool,
    statistics: bool,
    paper_models_json: Option<&str>,
) -> PyResult<String> {
    let bars = bars
        .into_iter()
        .map(|(start_ms, open, high, low, close)| {
            Ok(Bar {
                start_ms,
                open: decimal(&open)?,
                high: decimal(&high)?,
                low: decimal(&low)?,
                close: decimal(&close)?,
            })
        })
        .collect::<PyResult<Vec<_>>>()?;
    let funding = funding
        .into_iter()
        .map(|(time_ms, rate)| {
            Ok(Funding {
                time_ms,
                rate: decimal(&rate)?,
            })
        })
        .collect::<PyResult<Vec<_>>>()?;
    let config = Config {
        initial_cash: decimal(initial_cash)?,
        exposure: decimal(exposure)?,
        min_notional: decimal(min_notional)?,
        size_decimals,
        fee_bps: decimal(fee_bps)?,
        slippage_bps: decimal(slippage_bps)?,
        credit_funding,
    };
    let models = paper_models_json.map_or_else(
        || Ok(PaperModels::default()),
        |text| parse_models(text, config.exposure),
    )?;
    let replay = py
        .detach(move || simulate_with_models(&bars, &funding, &signals, config, models))
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let fills: Vec<_> = replay
        .fills
        .iter()
        .map(|fill| {
            let mut row = json!({
                "time_ms": fill.time_ms,
                "direction": fill.direction,
                "quantity": fill.quantity.to_canonical_string(),
                "price": fill.price.to_canonical_string(),
                "fee": fill.fee.to_canonical_string(),
                "reduce_only": fill.reduce_only,
            });
            if replay.engine_id == MODELED_ENGINE_ID {
                row["impact_cost"] = json!(fill.impact_cost.to_canonical_string());
            }
            row
        })
        .collect();
    let mut result = json!({
        "engine_id": replay.engine_id,
        "live_eligible": false,
        "equity": replay.equity.iter().map(Dec::to_canonical_string).collect::<Vec<_>>(),
        "fills": fills,
        "funding_paid": replay.funding_paid.to_canonical_string(),
        "skipped_entries": replay.skipped_entries,
    });
    if statistics {
        result["statistics"] =
            summarize(&replay).map_err(|error| PyValueError::new_err(error.to_string()))?;
    }
    Ok(result.to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelDeclaration {
    volatility_target: Option<VolatilityDeclaration>,
    impact: Option<ImpactDeclaration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VolatilityDeclaration {
    target: String,
    seed_variance: String,
    annual_excess_return: String,
    lambda: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImpactDeclaration {
    coefficient: String,
    daily_volatility: String,
    daily_volume: String,
}

fn parse_models(text: &str, exposure: Dec) -> PyResult<PaperModels> {
    let declaration: ModelDeclaration = serde_json::from_str(text)
        .map_err(|error| PyValueError::new_err(format!("invalid paper models: {error}")))?;
    if declaration.volatility_target.is_none() && declaration.impact.is_none() {
        return Err(PyValueError::new_err("declare volatility_target or impact"));
    }
    let invalid = |error: NumError| PyValueError::new_err(error.to_string());
    let volatility_target = declaration
        .volatility_target
        .map(|model| {
            let lambda = model.lambda.as_deref().map(decimal).transpose()?;
            Ok::<_, PyErr>(VolatilitySizing {
                target: VolatilityTarget::new(decimal(&model.target)?, exposure, lambda)
                    .map_err(invalid)?,
                seed_variance: decimal(&model.seed_variance)?,
                annual_excess_return: decimal(&model.annual_excess_return)?,
            })
        })
        .transpose()?;
    let impact = declaration
        .impact
        .map(|model| {
            ImpactModel::new(
                decimal(&model.coefficient)?,
                decimal(&model.daily_volatility)?,
                decimal(&model.daily_volume)?,
            )
            .map_err(invalid)
        })
        .transpose()?;
    Ok(PaperModels {
        volatility_target,
        impact,
    })
}

fn decimal(text: &str) -> PyResult<Dec> {
    Dec::parse(text).map_err(|error| PyValueError::new_err(format!("invalid decimal: {error}")))
}

fn summarize(replay: &Replay) -> Result<serde_json::Value, NumError> {
    let zero = Dec::parse("0")?;
    let hundred = Dec::parse("100")?;
    let percent = |delta: Dec, basis: Dec| {
        delta
            .mul_round(&hundred, -24, RoundingMode::HalfEven)?
            .div_round(&basis, -24, RoundingMode::HalfEven)
    };
    let initial = replay.equity[0];
    let mut peak = initial;
    let mut drawdown = zero;
    let mut latest = initial;
    for &equity in &replay.equity {
        if equity.compare(&peak).is_gt() {
            peak = equity;
        }
        let current = percent(equity.checked_sub(&peak)?, peak)?;
        if current.compare(&drawdown).is_lt() {
            drawdown = current;
        }
        latest = equity;
    }
    let mut gains = zero;
    let mut losses = zero;
    for pnl in &replay.closed_pnl {
        if pnl.compare(&zero).is_gt() {
            gains = gains.checked_add(pnl)?;
        } else {
            losses = losses.checked_sub(pnl)?;
        }
    }
    let profit_factor = if losses.compare(&zero).is_gt() {
        Some(
            gains
                .div_round(&losses, -24, RoundingMode::HalfEven)?
                .to_canonical_string(),
        )
    } else {
        None
    };
    let fees = replay
        .fills
        .iter()
        .try_fold(zero, |total, fill| total.checked_add(&fill.fee))?;
    Ok(json!({
        "trades": replay.closed_pnl.len(),
        "closed_pnl": replay.closed_pnl.iter().map(Dec::to_canonical_string).collect::<Vec<_>>(),
        "return_pct": percent(latest.checked_sub(&initial)?, initial)?.to_canonical_string(),
        "drawdown_pct": drawdown.to_canonical_string(),
        "profit_factor": profit_factor,
        "fees_usdc": fees.to_canonical_string(),
        "funding_paid_usdc": replay.funding_paid.to_canonical_string(),
        "skipped_entries": replay.skipped_entries,
    }))
}
