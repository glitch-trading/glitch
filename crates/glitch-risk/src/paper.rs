use std::cmp::Ordering;

use glitch_num::{Dec, NumError, RoundingMode};

const QUANTUM: i32 = -24;
const UP: RoundingMode = RoundingMode::Ceiling;
const DOWN: RoundingMode = RoundingMode::Floor;

#[derive(Debug, Clone)]
pub struct VolatilityTarget {
    target: Dec,
    cap: Dec,
    lambda: Dec,
}

impl VolatilityTarget {
    pub fn new(target: Dec, cap: Dec, lambda: Option<Dec>) -> Result<Self, NumError> {
        let lambda = lambda.unwrap_or(Dec::parse("0.94")?);
        positive(target)?;
        positive(cap)?;
        if cap.compare(&Dec::parse("1")?).is_gt()
            || lambda.compare(&Dec::parse("0")?).is_lt()
            || lambda.compare(&Dec::parse("1")?).is_ge()
        {
            return Err(NumError::InvalidFinancialValue);
        }
        Ok(Self {
            target,
            cap,
            lambda,
        })
    }

    pub fn period_variance(&self, seed_variance: Dec, returns: &[Dec]) -> Result<Dec, NumError> {
        if seed_variance.compare(&Dec::parse("0")?).is_lt() {
            return Err(NumError::InvalidFinancialValue);
        }
        let innovation_weight = Dec::parse("1")?.checked_sub(&self.lambda)?;
        returns.iter().try_fold(seed_variance, |variance, sample| {
            let square = sample.mul_round(sample, QUANTUM, UP)?;
            let carry = variance.mul_round(&self.lambda, QUANTUM, UP)?;
            carry.checked_add(&square.mul_round(&innovation_weight, QUANTUM, UP)?)
        })
    }

    pub fn weight(
        &self,
        seed_variance: Dec,
        returns: &[Dec],
        periods_per_year: u32,
        annual_excess_return: Dec,
    ) -> Result<Dec, NumError> {
        let periods = Dec::parse(&periods_per_year.to_string())?;
        positive(periods)?;
        let variance = self
            .period_variance(seed_variance, returns)?
            .mul_round(&periods, QUANTUM, UP)?;
        positive(variance)?;
        let zero = Dec::parse("0")?;
        if annual_excess_return.compare(&zero).is_le() {
            return Ok(zero);
        }

        let volatility = variance.sqrt_ceil(QUANTUM)?;
        let target_weight = self.target.div_round(&volatility, QUANTUM, DOWN)?;
        let kelly_denominator = variance.mul_round(&Dec::parse("4")?, QUANTUM, UP)?;
        let quarter_kelly = annual_excess_return.div_round(&kelly_denominator, QUANTUM, DOWN)?;
        let cap = self.cap.quantize(QUANTUM, DOWN)?;
        Ok(minimum(minimum(target_weight, quarter_kelly), cap))
    }
}

#[derive(Debug, Clone)]
pub struct ImpactModel {
    coefficient: Dec,
    daily_volume: Dec,
}

#[derive(Debug, Clone)]
pub struct ImpactEstimate {
    pub impact_rate: Dec,
    pub impact_cost: Dec,
    pub capacity: Dec,
}

impl ImpactModel {
    pub fn new(y: Dec, daily_volatility: Dec, daily_volume: Dec) -> Result<Self, NumError> {
        positive(y)?;
        positive(daily_volatility)?;
        positive(daily_volume)?;
        Ok(Self {
            coefficient: y.mul_round(&daily_volatility, QUANTUM, UP)?,
            daily_volume,
        })
    }

    pub fn estimate(
        &self,
        planned_notional: Dec,
        max_impact: Dec,
    ) -> Result<ImpactEstimate, NumError> {
        positive(max_impact)?;
        let impact_rate = self.rate(planned_notional)?;
        let impact_cost = planned_notional.mul_round(&impact_rate, QUANTUM, UP)?;

        let root_limit =
            max_impact
                .quantize(QUANTUM, DOWN)?
                .div_round(&self.coefficient, QUANTUM, DOWN)?;
        let capacity = root_limit
            .mul_round(&root_limit, QUANTUM, DOWN)?
            .mul_round(&self.daily_volume, QUANTUM, DOWN)?;
        Ok(ImpactEstimate {
            impact_rate,
            impact_cost,
            capacity,
        })
    }

    pub fn cost(&self, notional: Dec) -> Result<Dec, NumError> {
        notional.mul_round(&self.rate(notional)?, QUANTUM, UP)
    }

    fn rate(&self, planned_notional: Dec) -> Result<Dec, NumError> {
        if planned_notional.compare(&Dec::parse("0")?).is_lt() {
            return Err(NumError::InvalidFinancialValue);
        }
        let ratio = planned_notional.div_round(&self.daily_volume, QUANTUM, UP)?;
        self.coefficient
            .mul_round(&ratio.sqrt_ceil(QUANTUM)?, QUANTUM, UP)
    }
}

fn positive(value: Dec) -> Result<(), NumError> {
    if value.compare(&Dec::parse("0")?) != Ordering::Greater {
        return Err(NumError::InvalidFinancialValue);
    }
    Ok(())
}

fn minimum(left: Dec, right: Dec) -> Dec {
    if left.compare(&right).is_gt() {
        right
    } else {
        left
    }
}
