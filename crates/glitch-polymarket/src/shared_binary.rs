use std::collections::BTreeMap;

use glitch_engine::contract::{
    BINARY_BOOK_V1, CensoredPosition, Decision, Depth, Engine, EngineError, EngineSpec,
    EquityPoint, Event, EventTime, Fill, FillSource, Liquidity, OrderIntent, PitFeed, Rejection,
    RunLedger, Settlement, Side as LedgerSide, TerminalPolicy,
};
use glitch_num::Dec;

use crate::binary_book::{self, Config, EventData, Order, Trial};
use crate::{Decimal, Error, Market, PaperPortfolio, ProbabilityBounds, Side, incremental_entry};

const DELAY_MS: u64 = 50;

pub struct FixtureFeed {
    market: Market,
    regime: String,
    events: Vec<binary_book::Event>,
    depth: BTreeMap<String, Depth>,
    end_ms: u64,
    redemption_lag_ms: u64,
    cash: Decimal,
}

impl FixtureFeed {
    pub fn new(
        market: Market,
        regime: String,
        tagged_events: Vec<(String, binary_book::Event)>,
        end_ms: u64,
        redemption_lag_ms: u64,
        cash: Decimal,
    ) -> Result<Self, EngineError> {
        if regime.trim().is_empty() || tagged_events.iter().any(|(tag, _)| tag != &regime) {
            return Err(EngineError::Invalid("mixed or missing binary fee regime"));
        }
        let events: Vec<_> = tagged_events.into_iter().map(|(_, event)| event).collect();
        let mut depth = BTreeMap::new();
        for (index, event) in events.iter().enumerate() {
            if let EventData::Book(book) = &event.data {
                for level in &book.asks {
                    depth.insert(
                        depth_id(index, level.price),
                        Depth {
                            regime_tag: Some(regime.clone()),
                            source_ms: book.source_ms,
                            received_ms: book.received_ms,
                            available_ms: book.received_ms,
                            valid_through_ms: book.source_ms.saturating_add(crate::MAX_AGE_MS),
                            instrument: book.token_id().into(),
                            side: LedgerSide::Buy,
                            price: amount(level.price)?,
                            quantity: amount(level.size)?,
                        },
                    );
                }
            }
        }
        PaperPortfolio::new(cash, Vec::new(), false).map_err(rejected)?;
        Ok(Self {
            market,
            regime,
            events,
            depth,
            end_ms,
            redemption_lag_ms,
            cash,
        })
    }

    pub fn regime(&self) -> &str {
        &self.regime
    }

    pub fn market(&self) -> &Market {
        &self.market
    }
}

impl PitFeed for FixtureFeed {
    fn depth(&self, id: &str) -> Option<Depth> {
        self.depth.get(id).cloned()
    }

    fn next_open_ms(&self, _: &str, _: u64) -> Option<u64> {
        None
    }
}

pub struct Signal {
    pub as_of_ms: u64,
    pub side: Side,
    pub prob_up: Decimal,
    pub prob_lower: Option<Decimal>,
}

pub struct BinaryBook;

impl Engine for BinaryBook {
    type Feed = FixtureFeed;
    type Pipeline = Vec<Signal>;

    fn engine_id(&self) -> &'static str {
        BINARY_BOOK_V1
    }

    fn evaluate(
        &self,
        spec: &EngineSpec,
        feed: &FixtureFeed,
        signals: &Vec<Signal>,
    ) -> Result<RunLedger, EngineError> {
        if spec.costs.regime_tag.as_deref() != Some(&feed.regime)
            || spec.costs.taker_delay_ms != DELAY_MS
            || spec.costs.fee_bps_taker.is_some()
            || spec.costs.slippage_bps.compare(&Dec::parse("0")?).is_ne()
            || !matches!(spec.terminal_policy, TerminalPolicy::LeaveOpenCensored)
        {
            return Err(EngineError::Invalid(
                "incompatible binary costs, regime or terminal policy",
            ));
        }
        let market = feed.market.spec();
        let signals = signals
            .iter()
            .map(|signal| {
                let time = signal
                    .as_of_ms
                    .checked_add(DELAY_MS)
                    .filter(|_| signal.as_of_ms >= market.start_ms)
                    .ok_or(EngineError::Invalid("invalid binary decision time"))?;
                let bounds = ProbabilityBounds::new(
                    market.condition_id.clone(),
                    market.rule_hash.clone(),
                    signal.as_of_ms,
                    signal.prob_lower.unwrap_or(signal.prob_up),
                    signal.prob_up,
                )
                .map_err(rejected)?;
                Ok((time, signal, bounds))
            })
            .collect::<Result<Vec<_>, EngineError>>()?;
        let times = signals.iter().map(|(time, _, _)| *time).collect::<Vec<_>>();
        let mut inputs = signals.iter();
        let mut portfolio = PaperPortfolio::new(feed.cash, Vec::new(), false).map_err(rejected)?;
        let mut decision_events = Vec::new();
        let mut error = None;
        let config = Config {
            taker_delay_ms: DELAY_MS,
            max_book_age_ms: crate::MAX_AGE_MS,
            through_bps: vec![0],
            maker_fee_rate: Decimal::from(0u8),
        };
        let report = binary_book::replay(
            &feed.market,
            &config,
            &feed.events,
            &times,
            feed.end_ms,
            |_, visible| {
                let (_, signal, bounds) = inputs.next()?;
                if error.is_some() {
                    return None;
                }
                let instrument = feed.market.token_for(signal.side);
                decision_events.push(Event::Decision(Decision {
                    time: at(signal.as_of_ms),
                    instrument: instrument.into(),
                }));
                match propose(feed, &mut portfolio, signal, bounds, visible) {
                    Ok(Some(order)) => Some(order),
                    Ok(None) => {
                        decision_events.push(rejection(
                            signal.as_of_ms,
                            instrument,
                            "no eligible tranche",
                        ));
                        None
                    }
                    Err(cause) => {
                        error = Some(cause);
                        None
                    }
                }
            },
        )
        .map_err(rejected)?;
        if let Some(error) = error {
            return Err(rejected(error));
        }
        let trial = report
            .trials
            .into_iter()
            .next()
            .ok_or(EngineError::Invalid("missing binary taker trial"))?;
        ledger(feed, trial, decision_events)
    }
}

fn propose(
    feed: &FixtureFeed,
    portfolio: &mut PaperPortfolio,
    signal: &Signal,
    bounds: &ProbabilityBounds,
    visible: &[binary_book::Event],
) -> Result<Option<Order>, Error> {
    let instrument = feed.market.token_for(signal.side);
    let book = visible
        .iter()
        .rev()
        .find_map(|event| match &event.data {
            EventData::Book(book) if book.token_id() == instrument => Some(Some(book)),
            EventData::Gap(side) if *side == signal.side => Some(None),
            _ => None,
        })
        .flatten();
    let Some(book) = book else { return Ok(None) };
    if book.bids.is_empty() || book.asks.is_empty() {
        return Ok(None);
    }
    match incremental_entry(
        &feed.market,
        book,
        bounds,
        portfolio,
        signal.side,
        signal.as_of_ms,
    ) {
        Ok((reserved, Some(estimate))) => {
            *portfolio = reserved;
            Ok(Some(Order::Taker {
                side: signal.side,
                limit: estimate.limit_price,
                shares: estimate.shares,
            }))
        }
        Ok((_, None)) | Err(Error::Depth | Error::Timing) => Ok(None),
        Err(error) => Err(error),
    }
}

fn ledger(
    feed: &FixtureFeed,
    trial: Trial,
    mut events: Vec<Event>,
) -> Result<RunLedger, EngineError> {
    let opening = amount(feed.cash)?;
    let zero = Dec::parse("0")?;
    let mut cash = opening;
    let mut marked = opening;
    let mut equity = vec![EquityPoint {
        effective_ms: feed.market.spec().start_ms,
        equity: opening,
    }];
    let mut censored_positions = Vec::new();
    let mut settlements = Vec::new();
    let earliest_release = feed
        .market
        .spec()
        .end_ms
        .checked_add(feed.redemption_lag_ms)
        .ok_or(EngineError::Invalid("invalid fixture redemption lag"))?;
    let redemption = feed
        .events
        .iter()
        .find_map(|event| match event.data {
            EventData::Settlement { .. } => Some(EventTime {
                effective_ms: event.received_ms.max(earliest_release),
                ..at(event.received_ms)
            }),
            EventData::Redemption { resolution_ms, .. } => Some(EventTime {
                source_ms: resolution_ms,
                ..at(event.received_ms)
            }),
            _ => None,
        })
        .filter(|time| time.effective_ms <= feed.end_ms);

    for row in trial.rows {
        let Order::Taker { side, shares, .. } = row.order else {
            return Err(EngineError::Invalid("fixture expects taker orders"));
        };
        let instrument = feed.market.token_for(side);
        let decision_ms = row.decision_ms - DELAY_MS;
        events.push(Event::OrderIntent(OrderIntent {
            time: at(decision_ms),
            instrument: instrument.into(),
            side: LedgerSide::Buy,
            quantity: amount(shares)?,
        }));
        if row.fills.is_empty() {
            events.push(rejection(
                row.decision_ms,
                instrument,
                "no executable depth at limit",
            ));
            continue;
        }
        let mut basis = zero;
        let mut quantity = zero;
        for fill in row.fills {
            let fee = amount(fill.fee)?;
            let notional = amount(fill.notional)?;
            let shares = amount(fill.shares)?;
            basis = basis.checked_add(&notional)?;
            quantity = quantity.checked_add(&shares)?;
            cash = cash.checked_sub(&notional)?.checked_sub(&fee)?;
            if cash.compare(&zero).is_lt() {
                return Err(EngineError::Rejected(
                    "binary fills exceed fixture collateral".into(),
                ));
            }
            marked = marked.checked_sub(&fee)?;
            let index = fill
                .book_event_index
                .ok_or(EngineError::Invalid("missing book evidence"))?;
            events.push(Event::Fill(Fill {
                time: EventTime {
                    effective_ms: fill.received_ms,
                    ..at(decision_ms)
                },
                instrument: instrument.into(),
                side: LedgerSide::Buy,
                price: amount(fill.price)?,
                quantity: shares,
                fee,
                pnl: zero,
                liquidity: Liquidity::Taker,
                source: FillSource::BookWalk,
                depth_id: Some(depth_id(index, fill.price)),
                regime_tag: Some(feed.regime.clone()),
            }));
        }
        equity.push(EquityPoint {
            effective_ms: row.decision_ms,
            equity: marked,
        });
        if let (Some(time), Some(entitlement)) = (redemption, row.entitlement) {
            settlements.push(Settlement {
                time,
                instrument: instrument.into(),
                quantity,
                pnl: amount(entitlement)?.checked_sub(&basis)?,
                regime_tag: Some(feed.regime.clone()),
            });
        } else {
            censored_positions.push(CensoredPosition {
                instrument: instrument.into(),
                quantity,
                unrealized_pnl: zero,
            });
        }
    }
    for settlement in settlements {
        marked = marked.checked_add(&settlement.pnl)?;
        equity.push(EquityPoint {
            effective_ms: settlement.time.effective_ms,
            equity: marked,
        });
        events.push(Event::Settlement(settlement));
    }
    events.sort_by_key(|event| (event.time().effective_ms, event_rank(event)));
    equity.push(EquityPoint {
        effective_ms: feed.end_ms,
        equity: marked,
    });
    Ok(RunLedger {
        equity,
        events,
        censored_positions,
    })
}

fn event_rank(event: &Event) -> u8 {
    match event {
        Event::Decision(_) => 0,
        Event::OrderIntent(_) => 1,
        _ => 2,
    }
}

fn at(ms: u64) -> EventTime {
    EventTime {
        source_ms: ms,
        received_ms: ms,
        decision_ms: ms,
        effective_ms: ms,
    }
}

fn rejection(ms: u64, instrument: &str, reason: &str) -> Event {
    Event::Rejection(Rejection {
        time: at(ms),
        instrument: instrument.into(),
        reason: reason.into(),
    })
}

fn depth_id(index: usize, price: Decimal) -> String {
    format!("{index}:{price}")
}

fn amount(value: Decimal) -> Result<Dec, EngineError> {
    Ok(Dec::parse(&value.to_string())?)
}

fn rejected(error: Error) -> EngineError {
    EngineError::Rejected(error.to_string())
}
