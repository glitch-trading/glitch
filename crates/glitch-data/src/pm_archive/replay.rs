use glitch_polymarket::{
    Book, Decimal, Side,
    binary_book::{Event, EventData},
    shared_binary::FixtureFeed,
};

use super::{
    Archive, BookRecord, BookResolution, Error, KnownGaps, OutcomeSide, RegimeTag, Result, levels,
    market, require,
};

impl Archive {
    pub fn binary_replay_feed(
        &self,
        condition: &str,
        end_ms: u64,
        cash: Decimal,
    ) -> Result<FixtureFeed> {
        let contract = self
            .records()
            .contracts
            .iter()
            .find(|row| row.condition_id == condition)
            .ok_or(Error::Invalid("unknown replay condition"))?;
        let source = self.provenance();
        let regime = source
            .regimes
            .iter()
            .find(|item| item.id == contract.regime)
            .ok_or(Error::Invalid("missing replay regime"))?;
        require(
            matches!(&regime.tag, RegimeTag::Documented(tag) if tag.taker_delay_ms == 50),
            "binary replay requires a documented 50 ms taker delay",
        )?;
        require(
            source.coverage.contains(end_ms) && end_ms >= contract.start_ms,
            "replay end must be inside archive coverage and at or after contract start",
        )?;
        require(
            source.book_resolution == BookResolution::Event,
            "binary replay requires event-resolution books",
        )?;
        let KnownGaps::Documented { windows } = &source.known_gaps else {
            return Err(Error::Unavailable("archive gap coverage"));
        };
        require(
            !windows.iter().any(|gap| {
                gap.start_ms <= end_ms
                    && gap.start_ms < contract.end_ms
                    && gap.end_ms > contract.start_ms
            }),
            "a documented archive gap overlaps the trading window",
        )?;

        let market = market(contract, regime)?;
        let mut events = Vec::new();
        let mut has_book = false;
        for book in &self.records().books {
            let (token, source_ms, received_ms) = match book {
                BookRecord::Snapshot {
                    token,
                    source_ms,
                    received_ms,
                    ..
                }
                | BookRecord::Gap {
                    token,
                    source_ms,
                    received_ms,
                } => (token, *source_ms, received_ms.0),
            };
            let side = if token == &contract.up_token {
                Side::Up
            } else if token == &contract.down_token {
                Side::Down
            } else {
                continue;
            };
            if source_ms > end_ms {
                continue;
            }
            let received_ms = received_ms.ok_or(Error::Unavailable("book receipt time"))?;
            if received_ms > end_ms {
                continue;
            }
            let data = match book {
                BookRecord::Snapshot { bids, asks, .. } => {
                    has_book = true;
                    EventData::Book(
                        Book::new(
                            condition.into(),
                            token.clone(),
                            source_ms,
                            received_ms,
                            levels(bids)?,
                            levels(asks)?,
                        )
                        .map_err(Error::Market)?,
                    )
                }
                BookRecord::Gap { .. } => EventData::Gap(side),
            };
            events.push((regime.id.clone(), Event { received_ms, data }));
        }
        require(has_book, "no received book snapshots for replay condition")?;
        if let Some(outcome) = self
            .records()
            .outcomes
            .iter()
            .find(|row| row.condition_id == condition)
            && let Some(received_ms) = outcome.redemption_ms.0.filter(|time| *time <= end_ms)
        {
            events.push((
                regime.id.clone(),
                Event {
                    received_ms,
                    data: EventData::Redemption {
                        rule_hash: contract.rule_hash.clone(),
                        winner: match outcome.side {
                            OutcomeSide::Up => Side::Up,
                            OutcomeSide::Down => Side::Down,
                        },
                        resolution_ms: outcome.resolution_ms,
                    },
                },
            ));
        }
        events.sort_by_key(|(_, event)| event.received_ms);
        FixtureFeed::new(market, regime.id.clone(), events, end_ms, 0, cash).map_err(Error::Replay)
    }
}
