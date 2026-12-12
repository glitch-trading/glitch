use super::{
    Book, Decimal, Error, Level, MAX_AGE_MS, MAX_TIME, Market, QuoteTime, Result, Side, aligned,
    context, fee_for, literal, round_up, validate_book, validate_decimal,
};

pub const ENGINE_ID: &str = "binary_book_v1";

#[derive(Debug, Clone)]
pub struct Config {
    pub taker_delay_ms: u64,
    pub max_book_age_ms: u64,
    pub through_bps: Vec<u16>,
    pub maker_fee_rate: Decimal,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub received_ms: u64,
    pub data: EventData,
}

#[derive(Debug, Clone)]
pub enum EventData {
    Book(Book),
    Gap(Side),
    SellTrade {
        side: Side,
        source_ms: u64,
        price: Decimal,
        shares: Decimal,
    },
    Redemption {
        rule_hash: String,
        winner: Side,
        resolution_ms: u64,
    },
    Settlement {
        rule_hash: String,
        value: Decimal,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Order {
    Taker {
        side: Side,
        limit: Decimal,
        shares: Decimal,
    },
    Maker {
        side: Side,
        limit: Decimal,
        shares: Decimal,
        expires_ms: u64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fill {
    pub book_event_index: Option<usize>,
    pub received_ms: u64,
    pub price: Decimal,
    pub shares: Decimal,
    pub notional: Decimal,
    pub fee: Decimal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub decision_ms: u64,
    pub order: Order,
    pub unavailable: bool,
    pub fills: Vec<Fill>,
    pub right_censored: bool,
    pub entitlement: Option<Decimal>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Trial {
    pub through_bps: u16,
    pub attempted: usize,
    pub skipped: usize,
    pub unavailable: usize,
    pub unresolved: usize,
    pub rows: Vec<Row>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub gaps: usize,
    pub trials: Vec<Trial>,
}

fn index(side: Side) -> usize {
    usize::from(side == Side::Down)
}

fn check_inputs(
    market: &Market,
    config: &Config,
    events: &[Event],
    decisions: &[u64],
    end_ms: u64,
) -> Result<Option<Side>> {
    let spec = market.spec();
    if !config.maker_fee_rate.is_zero()
        || config.taker_delay_ms != 50
        || !(50..=MAX_AGE_MS).contains(&config.max_book_age_ms)
        || config.through_bps.first() != Some(&0)
        || config.through_bps.last().is_some_and(|bps| *bps > 10_000)
        || !config.through_bps.is_sorted_by(|left, right| left < right)
    {
        return Err(Error::Rules);
    }
    if !(spec.start_ms..=MAX_TIME).contains(&end_ms)
        || !events.is_sorted_by_key(|event| event.received_ms)
        || !decisions.is_sorted_by(|left, right| left < right)
        || decisions
            .iter()
            .any(|time| !(spec.start_ms..spec.end_ms).contains(time) || *time > end_ms)
    {
        return Err(Error::Timing);
    }
    let mut winner = None;
    for event in events {
        let time = event.received_ms;
        if !(spec.start_ms..=end_ms).contains(&time) {
            return Err(Error::Timing);
        }
        match &event.data {
            EventData::Book(book) => {
                if book.received_ms != time || book.condition != spec.condition_id {
                    return Err(Error::Identity);
                }
                market.validate_historical_book(
                    &book.token,
                    book.source_ms,
                    &book.bids,
                    &book.asks,
                )?;
            }
            EventData::Gap(_) => {}
            EventData::SellTrade {
                side,
                source_ms,
                price,
                shares,
            } => {
                if *source_ms > time {
                    return Err(Error::Timing);
                }
                market.validate_observation(
                    market.token_for(*side),
                    *source_ms,
                    Level::new(*price, *shares)?,
                )?;
            }
            EventData::Redemption {
                rule_hash,
                winner: side,
                resolution_ms,
            } => {
                if !(spec.end_ms..=time).contains(resolution_ms)
                    || *rule_hash != spec.rule_hash
                    || winner.is_some()
                {
                    return Err(Error::Settlement);
                }
                winner = Some(*side);
            }
            EventData::Settlement { rule_hash, value } => {
                if time < spec.end_ms || *rule_hash != spec.rule_hash || winner.is_some() {
                    return Err(Error::Settlement);
                }
                validate_decimal(*value, true)?;
                let up = *value > spec.strike || (*value == spec.strike && spec.up_inclusive);
                winner = Some(if up { Side::Up } else { Side::Down });
            }
        }
    }
    Ok(winner)
}

struct Resting {
    row: usize,
    submitted_ms: u64,
    expires_ms: u64,
    limit: Decimal,
    remaining: Decimal,
}

struct Scenario<'a> {
    market: &'a Market,
    books: [Option<(usize, Book)>; 2],
    resting: [Option<Resting>; 2],
    trial: Trial,
}

impl Scenario<'_> {
    fn observe(&mut self, event_index: usize, event: &Event) -> Result<()> {
        let time = event.received_ms;
        match &event.data {
            EventData::Book(book) => {
                let slot = index(if book.token == self.market.spec().up_token {
                    Side::Up
                } else {
                    Side::Down
                });
                *self.books.get_mut(slot).ok_or(Error::Identity)? =
                    Some((event_index, book.clone()));
            }
            EventData::Gap(side) => {
                let slot = index(*side);
                *self.books.get_mut(slot).ok_or(Error::Identity)? = None;
                if let Some(order) = self.resting.get_mut(slot).ok_or(Error::Identity)?.take()
                    && time < order.expires_ms
                {
                    self.trial
                        .rows
                        .get_mut(order.row)
                        .ok_or(Error::Portfolio)?
                        .right_censored = true;
                }
            }
            EventData::SellTrade {
                side,
                source_ms,
                price,
                shares,
            } => {
                let resting = self.resting.get_mut(index(*side)).ok_or(Error::Identity)?;
                if let Some(order) = resting
                    && order.submitted_ms < *source_ms
                    && time < order.expires_ms
                    && *price < order.limit
                    && self.trial.through_bps > 0
                {
                    let mut arithmetic = context(60);
                    let mut eligible = *shares;
                    arithmetic.mul(&mut eligible, &Decimal::from(self.trial.through_bps));
                    arithmetic.div(&mut eligible, &Decimal::from(10_000u16));
                    let quantity = if eligible < order.remaining {
                        eligible
                    } else {
                        order.remaining
                    };
                    arithmetic.sub(&mut order.remaining, &quantity);
                    self.trial
                        .rows
                        .get_mut(order.row)
                        .ok_or(Error::Portfolio)?
                        .fills
                        .push(fill(time, order.limit, quantity, Decimal::from(0u8), None));
                    if order.remaining.is_zero() {
                        *resting = None;
                    }
                }
            }
            EventData::Settlement { .. } | EventData::Redemption { .. } => {}
        }
        Ok(())
    }

    fn submit(&mut self, now: u64, order: Order, max_age_ms: u64) -> Result<()> {
        let (side, limit, shares, expires) = match order {
            Order::Taker {
                side,
                limit,
                shares,
            } => (side, limit, shares, None),
            Order::Maker {
                side,
                limit,
                shares,
                expires_ms,
            } => (side, limit, shares, Some(expires_ms)),
        };
        let market = self.market;
        market.validate_observation(market.token_for(side), now, Level::new(limit, shares)?)?;
        if shares < market.spec().min_shares || !aligned(shares, literal("0.01")) {
            return Err(Error::OrderSize);
        }
        if expires.is_some_and(|until| until <= now || until > market.spec().end_ms) {
            return Err(Error::Timing);
        }
        let row = self.trial.rows.len();
        self.trial.rows.push(Row {
            decision_ms: now,
            order,
            unavailable: false,
            fills: Vec::new(),
            right_censored: false,
            entitlement: None,
        });
        self.trial.attempted += 1;
        let slot = index(side);
        let row_report = self.trial.rows.last_mut().ok_or(Error::Portfolio)?;
        let Some((book_event_index, book)) = self.books.get_mut(slot).ok_or(Error::Identity)?
        else {
            row_report.unavailable = true;
            self.trial.unavailable += 1;
            return Ok(());
        };
        let freshness = validate_book(
            market,
            book,
            QuoteTime {
                now_ms: now,
                max_age_ms,
            },
        );
        let Some(best_ask) = book.asks.first() else {
            row_report.unavailable = true;
            self.trial.unavailable += 1;
            return Ok(());
        };
        match freshness {
            Ok(()) if !book.bids.is_empty() => {}
            Ok(()) | Err(Error::Timing) => {
                row_report.unavailable = true;
                self.trial.unavailable += 1;
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        if let Some(expires_ms) = expires {
            let resting = self.resting.get_mut(slot).ok_or(Error::Identity)?;
            if limit >= best_ask.price
                || resting.as_ref().is_some_and(|order| now < order.expires_ms)
            {
                row_report.unavailable = true;
                self.trial.unavailable += 1;
            } else {
                *resting = Some(Resting {
                    row,
                    submitted_ms: now,
                    expires_ms,
                    limit,
                    remaining: shares,
                });
            }
            return Ok(());
        }
        let mut remaining = shares;
        let mut arithmetic = context(60);
        for level in &mut book.asks {
            if level.price > limit || remaining.is_zero() {
                break;
            }
            if level.size.is_zero() {
                continue;
            }
            let quantity = if remaining < level.size {
                remaining
            } else {
                level.size
            };
            let fee = fee_for(market, quantity, level.price)?;
            row_report.fills.push(fill(
                now,
                level.price,
                quantity,
                fee,
                Some(*book_event_index),
            ));
            arithmetic.sub(&mut level.size, &quantity);
            arithmetic.sub(&mut remaining, &quantity);
        }
        Ok(())
    }
}

fn fill(
    received_ms: u64,
    price: Decimal,
    shares: Decimal,
    fee: Decimal,
    book_event_index: Option<usize>,
) -> Fill {
    let mut notional = shares;
    context(60).mul(&mut notional, &price);
    Fill {
        book_event_index,
        received_ms,
        price,
        shares,
        notional: round_up(notional, literal("0.000001")),
        fee,
    }
}

pub fn replay(
    market: &Market,
    config: &Config,
    events: &[Event],
    decisions: &[u64],
    end_ms: u64,
    mut decide: impl FnMut(u64, &[Event]) -> Option<Order>,
) -> Result<Report> {
    let winner = check_inputs(market, config, events, decisions, end_ms)?;
    let mut orders = Vec::new();
    for &time in decisions {
        let visible = time.checked_sub(config.taker_delay_ms).map_or(0, |cutoff| {
            events.partition_point(|event| event.received_ms <= cutoff)
        });
        if let Some(order) = decide(time, events.get(..visible).ok_or(Error::Timing)?) {
            orders.push((time, order));
        }
    }
    let mut trials = Vec::new();
    for &through_bps in &config.through_bps {
        let mut scenario = Scenario {
            market,
            books: [None, None],
            resting: [None, None],
            trial: Trial {
                through_bps,
                attempted: 0,
                skipped: decisions.len() - orders.len(),
                unavailable: 0,
                unresolved: 0,
                rows: Vec::new(),
            },
        };
        let mut remaining = events.iter().enumerate().peekable();
        for &(time, order) in &orders {
            while let Some((index, event)) =
                remaining.next_if(|(_, event)| event.received_ms <= time)
            {
                scenario.observe(index, event)?;
            }
            scenario.submit(time, order, config.max_book_age_ms)?;
        }
        for (index, event) in remaining {
            scenario.observe(index, event)?;
        }
        for order in scenario.resting.into_iter().flatten() {
            if end_ms < order.expires_ms {
                scenario
                    .trial
                    .rows
                    .get_mut(order.row)
                    .ok_or(Error::Portfolio)?
                    .right_censored = true;
            }
        }
        for row in &mut scenario.trial.rows {
            if row.fills.is_empty() {
                continue;
            }
            let side = match row.order {
                Order::Maker { side, .. } | Order::Taker { side, .. } => side,
            };
            row.entitlement = winner.map(|winner| {
                let mut total = Decimal::from(0u8);
                if winner == side {
                    let mut arithmetic = context(60);
                    for fill in &row.fills {
                        arithmetic.add(&mut total, &fill.shares);
                    }
                }
                total
            });
            scenario.trial.unresolved += usize::from(row.entitlement.is_none());
        }
        trials.push(scenario.trial);
    }
    Ok(Report {
        gaps: events
            .iter()
            .filter(|event| matches!(event.data, EventData::Gap(_)))
            .count(),
        trials,
    })
}
