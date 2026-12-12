use glitch_num::{Dec, NumError, RoundingMode};
pub use glitch_risk::paper::{ImpactModel, VolatilityTarget};

const HOUR: u64 = 3_600_000;
const SCALE: i32 = -24;
const ROUND: RoundingMode = RoundingMode::HalfEven;
mod adapter;
pub use adapter::{CandleEngine, CandleFeed, CandlePipeline};

pub const ENGINE_ID: &str = "hourly-paper-v1";
pub const MODELED_ENGINE_ID: &str = "hourly-paper-v2";
const HOURS_PER_YEAR: u32 = 365 * 24;

#[derive(Debug)]
pub struct VolatilitySizing {
    pub target: VolatilityTarget,
    pub seed_variance: Dec,
    pub annual_excess_return: Dec,
}

#[derive(Debug, Default)]
pub struct PaperModels {
    pub volatility_target: Option<VolatilitySizing>,
    pub impact: Option<ImpactModel>,
}

#[derive(Clone, Copy, Debug)]
pub struct Bar {
    pub start_ms: u64,
    pub open: Dec,
    pub high: Dec,
    pub low: Dec,
    pub close: Dec,
}

#[derive(Clone, Copy, Debug)]
pub struct Funding {
    pub time_ms: u64,
    pub rate: Dec,
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub initial_cash: Dec,
    pub exposure: Dec,
    pub min_notional: Dec,
    pub size_decimals: u8,
    pub fee_bps: Dec,
    pub slippage_bps: Dec,
    pub credit_funding: bool,
}

#[derive(Debug)]
pub struct Fill {
    pub time_ms: u64,
    pub direction: i8,
    pub quantity: Dec,
    pub price: Dec,
    pub fee: Dec,
    pub impact_cost: Dec,
    pub reduce_only: bool,
}

#[derive(Debug)]
pub struct Replay {
    pub engine_id: &'static str,
    pub equity: Vec<Dec>,
    pub fills: Vec<Fill>,
    pub funding_paid: Dec,
    pub skipped_entries: usize,
    pub closed_pnl: Vec<Dec>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid hourly replay inputs")]
    InvalidInput,
    #[error("insolvent paper account")]
    Insolvent,
    #[error(transparent)]
    Numeric(#[from] NumError),
}

enum Execution<'a> {
    Fill(&'a Fill, Dec),
    Funding(u64, Dec),
}

struct Position {
    direction: i8,
    quantity: Dec,
    entry: Dec,
    cash_before_entry: Dec,
}

struct Account {
    cash: Dec,
    position: Option<Position>,
    zero: Dec,
    one: Dec,
    fee: Dec,
    slip: Dec,
    impact: Option<ImpactModel>,
}

fn product(left: Dec, right: Dec) -> Result<Dec, NumError> {
    left.mul_round(&right, SCALE, ROUND)
}

impl Account {
    fn price(&self, mark: Dec, direction: i8) -> Result<Dec, NumError> {
        let factor = if direction > 0 {
            self.one.checked_add(&self.slip)?
        } else {
            self.one.checked_sub(&self.slip)?
        };
        product(mark, factor)
    }

    fn impact_cost(&self, notional: Dec) -> Result<Dec, NumError> {
        self.impact
            .as_ref()
            .map_or(Ok(self.zero), |model| model.cost(notional))
    }

    fn pnl(&self, position: &Position, mark: Dec) -> Result<Dec, NumError> {
        let delta = if position.direction > 0 {
            mark.checked_sub(&position.entry)?
        } else {
            position.entry.checked_sub(&mark)?
        };
        product(position.quantity, delta)
    }

    fn equity(&self, mark: Dec) -> Result<Dec, Error> {
        let mut equity = self.cash;
        if let Some(position) = &self.position {
            equity = equity.checked_add(&self.pnl(position, mark)?)?;
        }
        if equity.compare(&self.zero).is_le() {
            return Err(Error::Insolvent);
        }
        Ok(equity)
    }

    fn check_extreme(&self, bar: &Bar) -> Result<(), Error> {
        if let Some(position) = &self.position {
            self.equity(if position.direction > 0 {
                bar.low
            } else {
                bar.high
            })?;
        }
        Ok(())
    }

    fn settle(&mut self, mark: Dec, event: &Funding, credit: bool) -> Result<Dec, Error> {
        let Some(position) = &self.position else {
            return Ok(self.zero);
        };
        let signed_rate = if position.direction > 0 {
            event.rate
        } else {
            self.zero.checked_sub(&event.rate)?
        };
        let payment = product(product(position.quantity, mark)?, signed_rate)?;
        if !credit && payment.compare(&self.zero).is_lt() {
            return Ok(self.zero);
        }
        self.cash = self.cash.checked_sub(&payment)?;
        self.equity(mark)?;
        Ok(payment)
    }

    fn transition(
        &mut self,
        bar: &Bar,
        desired: i8,
        config: Config,
        result: &mut Replay,
        record: &mut impl FnMut(Execution<'_>),
    ) -> Result<(), Error> {
        if let Some(position) = self.position.take() {
            let direction = -position.direction;
            let price = self.price(bar.open, direction)?;
            let notional = product(position.quantity, price)?;
            let fee = product(notional, self.fee)?;
            let impact_cost = self.impact_cost(notional)?;
            let pnl = self.pnl(&position, price)?;
            self.cash = self
                .cash
                .checked_add(&pnl)?
                .checked_sub(&fee)?
                .checked_sub(&impact_cost)?;
            self.equity(bar.open)?;
            result
                .closed_pnl
                .push(self.cash.checked_sub(&position.cash_before_entry)?);
            let fill = Fill {
                time_ms: bar.start_ms,
                direction,
                quantity: position.quantity,
                price,
                fee,
                impact_cost,
                reduce_only: true,
            };
            record(Execution::Fill(&fill, pnl));
            result.fills.push(fill);
        }
        if desired == 0 {
            return Ok(());
        }
        let price = self.price(bar.open, desired)?;
        let budget = self
            .cash
            .mul_round(&config.exposure, SCALE, RoundingMode::Floor)?;
        let unit_cost = price.mul_round(
            &self.one.checked_add(&self.fee)?,
            SCALE,
            RoundingMode::Ceiling,
        )?;
        let quantity = budget.div_round(
            &unit_cost,
            -i32::from(config.size_decimals),
            RoundingMode::Down,
        )?;
        let notional = product(quantity, price)?;
        if quantity.compare(&self.zero).is_eq() || notional.compare(&config.min_notional).is_lt() {
            result.skipped_entries += 1;
            return Ok(());
        }
        let fee = product(notional, self.fee)?;
        let impact_cost = self.impact_cost(notional)?;
        let cash_before_entry = self.cash;
        self.cash = self.cash.checked_sub(&fee)?.checked_sub(&impact_cost)?;
        self.position = Some(Position {
            direction: desired,
            quantity,
            entry: price,
            cash_before_entry,
        });
        self.equity(bar.open)?;
        let fill = Fill {
            time_ms: bar.start_ms,
            direction: desired,
            quantity,
            price,
            fee,
            impact_cost,
            reduce_only: false,
        };
        record(Execution::Fill(&fill, self.zero));
        result.fills.push(fill);
        Ok(())
    }
}

fn validate(
    bars: &[Bar],
    funding: &[Funding],
    signals: &[i8],
    config: Config,
    account: &Account,
    bps: Dec,
) -> Result<(), Error> {
    let (Some(first), Some(last)) = (bars.first(), bars.last()) else {
        return Err(Error::InvalidInput);
    };
    let end = last.start_ms.checked_add(HOUR).ok_or(Error::InvalidInput)?;
    let zero = account.zero;
    if bars.len() < 2
        || bars.len() != signals.len()
        || signals.iter().any(|signal| !(-1..=1).contains(signal))
        || config.size_decimals > 6
        || [config.initial_cash, config.exposure, config.min_notional]
            .iter()
            .any(|v| v.compare(&zero).is_le())
        || config.exposure.compare(&account.one).is_gt()
        || config.fee_bps.compare(&zero).is_lt()
        || config.slippage_bps.compare(&zero).is_lt()
        || config
            .fee_bps
            .checked_add(&config.slippage_bps)?
            .compare(&bps)
            .is_ge()
    {
        return Err(Error::InvalidInput);
    }

    let mut expected = first.start_ms;
    for bar in bars {
        if bar.start_ms != expected
            || bar.low.compare(&zero).is_le()
            || [bar.open, bar.close]
                .iter()
                .any(|v| v.compare(&bar.low).is_lt() || v.compare(&bar.high).is_gt())
        {
            return Err(Error::InvalidInput);
        }
        expected = expected.checked_add(HOUR).ok_or(Error::InvalidInput)?;
    }
    let mut next = first.start_ms;
    for event in funding {
        if event.time_ms < next || event.time_ms >= end {
            return Err(Error::InvalidInput);
        }
        next = event.time_ms + 1;
    }
    Ok(())
}

pub fn simulate(
    bars: &[Bar],
    funding: &[Funding],
    signals: &[i8],
    config: Config,
) -> Result<Replay, Error> {
    simulate_with_models(bars, funding, signals, config, PaperModels::default())
}

pub fn simulate_with_models(
    bars: &[Bar],
    funding: &[Funding],
    signals: &[i8],
    config: Config,
    models: PaperModels,
) -> Result<Replay, Error> {
    simulate_recorded(bars, funding, signals, config, models, |_| {})
}

fn simulate_recorded(
    bars: &[Bar],
    funding: &[Funding],
    signals: &[i8],
    config: Config,
    models: PaperModels,
    mut record: impl FnMut(Execution<'_>),
) -> Result<Replay, Error> {
    let zero = Dec::parse("0")?;
    let one = Dec::parse("1")?;
    let bps = Dec::parse("10000")?;
    let engine_id = if models.volatility_target.is_some() || models.impact.is_some() {
        MODELED_ENGINE_ID
    } else {
        ENGINE_ID
    };
    let mut account = Account {
        cash: config.initial_cash,
        position: None,
        zero,
        one,
        fee: config.fee_bps.div_round(&bps, SCALE, ROUND)?,
        slip: config.slippage_bps.div_round(&bps, SCALE, ROUND)?,
        impact: models.impact,
    };
    validate(bars, funding, signals, config, &account, bps)?;
    let sizing = models.volatility_target;
    let mut variance = sizing.as_ref().map_or(zero, |model| model.seed_variance);
    if sizing.is_some() && variance.compare(&zero).is_le() {
        return Err(Error::InvalidInput);
    }
    let mut prior_close: Option<Dec> = None;
    let mut result = Replay {
        engine_id,
        equity: vec![config.initial_cash],
        fills: Vec::new(),
        funding_paid: zero,
        skipped_entries: 0,
        closed_pnl: Vec::new(),
    };
    let mut previous = 0;
    let mut prior_signal = 0;
    let mut funding = funding.iter().peekable();
    let mut bars = bars.iter().zip(signals).peekable();
    while let Some((bar, signal)) = bars.next() {
        account.equity(bar.open)?;
        if let Some(event) = funding.next_if(|event| event.time_ms == bar.start_ms) {
            let paid = account.settle(bar.open, event, config.credit_funding)?;
            result.funding_paid = result.funding_paid.checked_add(&paid)?;
            if paid.compare(&zero).is_ne() {
                record(Execution::Funding(event.time_ms, paid));
            }
        }
        let desired = if bars.peek().is_some() {
            prior_signal
        } else {
            0
        };
        if desired != previous {
            let mut entry_config = config;
            if let Some(model) = &sizing
                && desired != 0
            {
                let weight = model.target.weight(
                    variance,
                    &[],
                    HOURS_PER_YEAR,
                    model.annual_excess_return,
                )?;
                if weight.compare(&entry_config.exposure).is_lt() {
                    entry_config.exposure = weight;
                }
            }
            account.transition(bar, desired, entry_config, &mut result, &mut record)?;
        }
        previous = desired;
        prior_signal = *signal;

        account.check_extreme(bar)?;
        while let Some(event) = funding.next_if(|event| event.time_ms < bar.start_ms + HOUR) {
            let paid = account.settle(bar.open, event, config.credit_funding)?;
            result.funding_paid = result.funding_paid.checked_add(&paid)?;
            if paid.compare(&zero).is_ne() {
                record(Execution::Funding(event.time_ms, paid));
            }
        }
        account.check_extreme(bar)?;
        result.equity.push(account.equity(bar.close)?);
        if let Some(model) = &sizing
            && bars.peek().is_some()
        {
            if let Some(close) = prior_close {
                let sample = bar
                    .close
                    .checked_sub(&close)?
                    .div_round(&close, SCALE, ROUND)?;
                variance = model.target.period_variance(variance, &[sample])?;
            }
            prior_close = Some(bar.close);
        }
    }
    Ok(result)
}
