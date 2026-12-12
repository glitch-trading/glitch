use glitch_num::Dec;

use super::{Bar, Config, Error, Execution, Funding, HOUR, PaperModels, simulate_recorded};
use crate::contract::{
    CANDLE_PERP_V1, Depth, Engine, EngineError, EngineSpec, EquityPoint, Event, EventTime, Fill,
    FillSource, FundingEvent, FundingPolicy, Liquidity, PitFeed, RunLedger, Side, TerminalPolicy,
};

pub struct CandleEngine;

pub struct CandleFeed {
    instrument: String,
    bars: Vec<Bar>,
    funding: Vec<Funding>,
}

impl CandleFeed {
    pub fn new(instrument: String, bars: Vec<Bar>, funding: Vec<Funding>) -> Self {
        Self {
            instrument,
            bars,
            funding,
        }
    }
}

impl PitFeed for CandleFeed {
    fn depth(&self, _: &str) -> Option<Depth> {
        None
    }

    fn next_open_ms(&self, instrument: &str, decision_ms: u64) -> Option<u64> {
        if self.instrument != instrument {
            return None;
        }
        let next = self.bars.partition_point(|bar| bar.start_ms <= decision_ms);
        self.bars.get(next).map(|bar| bar.start_ms)
    }
}

pub struct CandlePipeline {
    pub signals: Vec<i8>,
    pub initial_cash: Dec,
    pub exposure: Dec,
    pub min_notional: Dec,
    pub size_decimals: u8,
}

impl Engine for CandleEngine {
    type Feed = CandleFeed;
    type Pipeline = CandlePipeline;

    fn engine_id(&self) -> &'static str {
        CANDLE_PERP_V1
    }

    fn evaluate(
        &self,
        spec: &EngineSpec,
        feed: &CandleFeed,
        pipeline: &CandlePipeline,
    ) -> Result<RunLedger, EngineError> {
        if feed.instrument.trim().is_empty() {
            return Err(EngineError::Invalid("missing candle instrument"));
        }
        let Some(fee_bps) = spec.costs.fee_bps_taker else {
            return Err(EngineError::Invalid("missing candle taker fee"));
        };
        if spec.costs.taker_delay_ms != 0
            || !matches!(
                spec.terminal_policy,
                TerminalPolicy::LastCoveredOpenAfterBoundaryFundingNoNewEntry
            )
        {
            return Err(EngineError::Invalid(
                "unsupported candle delay or terminal policy",
            ));
        }
        let config = Config {
            initial_cash: pipeline.initial_cash,
            exposure: pipeline.exposure,
            min_notional: pipeline.min_notional,
            size_decimals: pipeline.size_decimals,
            fee_bps,
            slippage_bps: spec.costs.slippage_bps,
            credit_funding: matches!(spec.costs.funding_policy, FundingPolicy::CreditAndDebit),
        };
        let mut events = Vec::new();
        let replay = simulate_recorded(
            &feed.bars,
            &feed.funding,
            &pipeline.signals,
            config,
            PaperModels::default(),
            |execution| {
                let instrument = feed.instrument.clone();
                let regime_tag = spec.costs.regime_tag.clone();
                events.push(match execution {
                    Execution::Fill(fill, pnl) => Event::Fill(Fill {
                        time: event_time(fill.time_ms - 1, fill.time_ms),
                        instrument,
                        side: if fill.direction > 0 {
                            Side::Buy
                        } else {
                            Side::Sell
                        },
                        price: fill.price,
                        quantity: fill.quantity,
                        fee: fill.fee,
                        pnl,
                        liquidity: Liquidity::Taker,
                        source: FillSource::CandleOpen,
                        depth_id: None,
                        regime_tag,
                    }),
                    Execution::Funding(time, paid) => Event::Funding(FundingEvent {
                        time: event_time(time, time),
                        instrument,
                        paid,
                        regime_tag,
                    }),
                });
            },
        )
        .map_err(|error| match error {
            Error::InvalidInput => EngineError::Invalid("invalid hourly replay inputs"),
            Error::Insolvent => EngineError::Rejected(error.to_string()),
            Error::Numeric(error) => EngineError::Decimal(error),
        })?;
        let first = feed
            .bars
            .first()
            .ok_or(EngineError::Invalid("missing candle bars"))?;
        let timestamps = std::iter::once(first.start_ms)
            .chain(feed.bars.iter().map(|bar| bar.start_ms + HOUR - 1));
        let equity = timestamps
            .zip(replay.equity)
            .map(|(effective_ms, equity)| EquityPoint {
                effective_ms,
                equity,
            })
            .collect();
        Ok(RunLedger {
            equity,
            events,
            censored_positions: Vec::new(),
        })
    }
}

fn event_time(decision_ms: u64, effective_ms: u64) -> EventTime {
    EventTime {
        source_ms: decision_ms,
        received_ms: decision_ms,
        decision_ms,
        effective_ms,
    }
}
