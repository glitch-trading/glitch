pub mod cost_ledger;
pub mod fill_ledger;
pub mod pit;
mod records;
mod replay;

use glitch_canon::{DecimalString, Strict, sha256_hex};
use glitch_polymarket::{Decimal, Level, Market, MarketSpec};
pub use records::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

const MAX_TIME: u64 = 1 << 53;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_PAYLOAD_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Json(serde_json::Error),
    Market(glitch_polymarket::Error),
    Replay(glitch_engine::contract::EngineError),
    Invalid(&'static str),
    Unavailable(&'static str),
    Integrity(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "archive I/O: {error}"),
            Self::Json(error) => write!(formatter, "archive JSON: {error}"),
            Self::Replay(error) => write!(formatter, "archive replay: {error}"),
            Self::Market(error) => write!(formatter, "archive market: {error}"),
            Self::Unavailable(reason) => write!(formatter, "unavailable: {reason}"),
            Self::Invalid(reason) => write!(formatter, "invalid archive: {reason}"),
            Self::Integrity(file) => write!(formatter, "{file} byte count or SHA-256 mismatch"),
        }
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub struct Archive {
    manifest_sha256: String,
    provenance: Provenance,
    records: Records,
}

impl Archive {
    pub fn manifest_sha256(&self) -> &str {
        &self.manifest_sha256
    }

    pub fn provenance(&self) -> &Provenance {
        &self.provenance
    }

    pub fn records(&self) -> &Records {
        &self.records
    }

    pub fn mixed_regimes(&self) -> bool {
        self.provenance.regimes.len() > 1
    }

    pub fn require_pooling(&self, declaration: Option<&PoolingDeclaration>) -> Result<()> {
        let Some(declaration) = declaration else {
            return require(!self.mixed_regimes(), "mixed regimes need a declaration");
        };
        let declared: BTreeSet<_> = declaration.regimes.iter().map(String::as_str).collect();
        let coverage: BTreeSet<_> = self
            .provenance
            .regimes
            .iter()
            .map(|regime| regime.id.as_str())
            .collect();
        require(
            declared.len() == declaration.regimes.len()
                && declared == coverage
                && declaration.covariates.len() <= 1
                && (!self.mixed_regimes() || declaration.covariates.len() == 1),
            "pooling requires each coverage regime and a regime covariate for mixed regimes",
        )
    }
}

fn require(condition: bool, reason: &'static str) -> Result<()> {
    condition.then_some(()).ok_or(Error::Invalid(reason))
}

fn read_local(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = File::open(path).map_err(Error::Io)?;
    require(
        file.metadata().map_err(Error::Io)?.is_file(),
        "expected a regular file",
    )?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(Error::Io)?;
    require(
        bytes.len() as u64 <= limit,
        "file exceeds archive size limit",
    )?;
    Ok(bytes)
}

pub fn load(payload_path: &Path, manifest_path: &Path, manifest_sha256: &str) -> Result<Archive> {
    let bytes = read_local(manifest_path, MAX_MANIFEST_BYTES)?;
    if sha256_hex(&bytes) != manifest_sha256 {
        return Err(Error::Integrity("manifest"));
    }
    let provenance: Provenance = Strict::decode(&bytes).map_err(Error::Json)?;
    let regimes = validate_provenance(&provenance)?;
    let bytes = read_local(payload_path, MAX_PAYLOAD_BYTES)?;
    if bytes.len() as u64 != provenance.byte_count || sha256_hex(&bytes) != provenance.sha256 {
        return Err(Error::Integrity("payload"));
    }
    let records = Strict::decode(&bytes).map_err(Error::Json)?;
    validate_records(&records, &provenance, &regimes)?;
    Ok(Archive {
        manifest_sha256: manifest_sha256.to_owned(),
        provenance,
        records,
    })
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn prefixed_hex(value: &str, len: usize) -> bool {
    value
        .strip_prefix("0x")
        .is_some_and(|value| hex(value, len))
}

fn source_url(value: &str) -> bool {
    value.strip_prefix("https://").is_some_and(|value| {
        let host = value.split(['/', '?', '#']).next().unwrap_or_default();
        !host.is_empty() && !host.contains('@') && !value.chars().any(char::is_whitespace)
    })
}

fn date(value: &str) -> bool {
    let mut parts = value.split('-');
    let (Some(year), Some(month), Some(day), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if year.len() != 4
        || month.len() != 2
        || day.len() != 2
        || ![year, month, day]
            .iter()
            .all(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return false;
    }
    let (Ok(year), Ok(month), Ok(day)) =
        (year.parse::<u16>(), month.parse::<u8>(), day.parse::<u8>())
    else {
        return false;
    };
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(400) || (year.is_multiple_of(4) && !year.is_multiple_of(100)) => {
            29
        }
        2 => 28,
        _ => 0,
    };
    year > 0 && (1..=days).contains(&day)
}

fn decimal(value: &DecimalString) -> Result<Decimal> {
    let text = value.as_str();
    require(
        text.len() <= 64
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
            && text
                .bytes()
                .filter(u8::is_ascii_digit)
                .skip_while(|byte| *byte == b'0')
                .count()
                <= 24,
        "expected an unsigned fixed-point decimal with at most 24 significant digits",
    )?;
    text.parse()
        .map_err(|_| Error::Invalid("invalid exact decimal"))
}

fn validate_provenance(provenance: &Provenance) -> Result<BTreeMap<&str, &RegimeCoverage>> {
    let coverage = provenance.coverage;
    require(
        provenance.schema_version == 1
            && source_url(&provenance.source_url)
            && !provenance.licence.trim().is_empty()
            && date(&provenance.retrieved_on)
            && (1..=MAX_PAYLOAD_BYTES).contains(&provenance.byte_count)
            && hex(&provenance.sha256, 64)
            && coverage.start_ms < coverage.end_ms
            && coverage.end_ms <= MAX_TIME,
        "manifest version, provenance or coverage",
    )?;
    if let KnownGaps::Documented { windows } = &provenance.known_gaps {
        let mut previous_end = coverage.start_ms;
        for window in windows {
            require(
                coverage.covers(*window) && previous_end <= window.start_ms,
                "gap window order or bounds",
            )?;
            previous_end = window.end_ms;
        }
    }
    let mut regimes = BTreeMap::new();
    let mut covered_until = coverage.start_ms;
    for regime in &provenance.regimes {
        require(
            coverage.covers(regime.window)
                && regime.window.start_ms <= covered_until
                && !regime.id.trim().is_empty()
                && regimes.insert(regime.id.as_str(), regime).is_none(),
            "invalid regime window or duplicate ID",
        )?;
        covered_until = covered_until.max(regime.window.end_ms);
        if let RegimeTag::Documented(tag) = &regime.tag {
            let DocumentedRegime {
                maker_fee_rate,
                fee_rate,
                fee_exponent,
                rebate_schedule_id,
                settlement_rule,
                taker_delay_ms,
                exchange_generation,
                effective_from_ms,
                source_urls,
                retrieved_on,
                evidence,
                ..
            } = tag.as_ref();
            require(
                decimal(maker_fee_rate)? <= Decimal::from(1u8)
                    && decimal(fee_rate)? <= Decimal::from(1u8)
                    && *fee_exponent <= 4
                    && matches!(
                        settlement_rule.as_str(),
                        "chainlink_twap60" | "binance_candle"
                    )
                    && *effective_from_ms <= regime.window.start_ms
                    && *taker_delay_ms <= MAX_TIME
                    && !source_urls.is_empty()
                    && source_urls.iter().all(|url| source_url(url))
                    && date(retrieved_on)
                    && retrieved_on <= &provenance.retrieved_on
                    && [rebate_schedule_id, exchange_generation, evidence]
                        .iter()
                        .all(|text| !text.trim().is_empty()),
                "invalid documented regime",
            )?;
        }
    }
    require(
        covered_until == coverage.end_ms,
        "regime windows must cover the manifest window",
    )?;
    Ok(regimes)
}

fn market(record: &ContractRecord, regime: &RegimeCoverage) -> Result<Market> {
    let fee_rate = decimal(&record.fee_rate)?;
    let RegimeTag::Documented(tag) = &regime.tag else {
        return Err(Error::Invalid(
            "contracts require documented regime evidence",
        ));
    };
    require(
        record.strike_source == StrikeSource::Authoritative
            && record.interval_seconds.checked_mul(1000)
                == record.end_ms.checked_sub(record.start_ms)
            && regime.window.covers(Window {
                start_ms: record.start_ms,
                end_ms: record.end_ms,
            })
            && fee_rate == decimal(&tag.fee_rate)?
            && record.fee_exponent == tag.fee_exponent
            && record.oracle == tag.settlement_rule
            && record.up_inclusive == tag.up_inclusive
            && !(record.oracle == "chainlink_twap60"
                && matches!(regime.twap, TwapCoverage::PreTwap)),
        "contract strike, interval or regime disagrees with its evidence",
    )?;
    Market::new(MarketSpec {
        asset: record.asset.symbol().to_owned(),
        condition_id: record.condition_id.clone(),
        up_token: record.up_token.clone(),
        down_token: record.down_token.clone(),
        start_ms: record.start_ms,
        end_ms: record.end_ms,
        strike: decimal(&record.strike)?,
        oracle: record.oracle.clone(),
        twap_seconds: record.twap_seconds,
        rule_hash: record.rule_hash.clone(),
        tick_size: decimal(&record.tick_size)?,
        min_shares: decimal(&record.min_shares)?,
        fee_rate,
        fee_exponent: record.fee_exponent,
        up_inclusive: record.up_inclusive,
    })
    .map_err(Error::Market)
}

fn level(price: &DecimalString, size: &DecimalString) -> Result<Level> {
    Level::new(decimal(price)?, decimal(size)?).map_err(Error::Market)
}

fn levels(rows: &[LevelRecord]) -> Result<Vec<Level>> {
    rows.iter()
        .map(|row| level(&row.price, &row.size))
        .collect()
}

fn ordered<T: Ord>(previous: &mut Option<T>, key: T, stream: &'static str) -> Result<()> {
    require(
        previous.as_ref().is_none_or(|previous| previous < &key),
        stream,
    )?;
    *previous = Some(key);
    Ok(())
}

fn validate_records(
    records: &Records,
    provenance: &Provenance,
    regimes: &BTreeMap<&str, &RegimeCoverage>,
) -> Result<()> {
    let mut contracts = BTreeMap::new();
    let mut tokens = BTreeMap::new();
    let mut previous = None;
    for record in &records.contracts {
        let condition = record.condition_id.as_str();
        ordered(
            &mut previous,
            (record.start_ms, condition),
            "contract order",
        )?;
        let regime = regimes
            .get(record.regime.as_str())
            .ok_or(Error::Invalid("unknown contract regime"))?;
        let market = market(record, regime)?;
        require(
            contracts.insert(condition, market).is_none(),
            "duplicate condition",
        )?;
        for token in [&record.up_token, &record.down_token] {
            require(
                tokens.insert(token.as_str(), condition).is_none(),
                "duplicate token",
            )?;
        }
    }
    let market_for_token = |token: &str| {
        tokens
            .get(token)
            .and_then(|condition| contracts.get(condition))
            .ok_or(Error::Invalid("unknown token"))
    };

    require(
        records.books.is_empty()
            || !matches!(provenance.book_resolution, BookResolution::Unavailable),
        "unavailable book resolution",
    )?;
    let mut previous = None;
    let mut sequences = BTreeMap::new();
    for row in &records.books {
        let (token, source, receipt) = match row {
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
        let sequence = match row {
            BookRecord::Snapshot {
                sequence: Sequence::Sequence { value },
                ..
            } => Some(*value),
            _ => None,
        };
        ordered(
            &mut previous,
            (source, token, sequence),
            "book order or duplicate",
        )?;
        let market = market_for_token(token)?;
        require(
            (market.spec().start_ms..market.spec().end_ms).contains(&source)
                && receipt.is_none_or(|receipt| source <= receipt && receipt <= MAX_TIME),
            "book source or receipt time",
        )?;
        match row {
            BookRecord::Snapshot { bids, asks, .. } => {
                if let Some(sequence) = sequence {
                    ordered(
                        sequences.entry(token).or_default(),
                        sequence,
                        "book sequence must increase between gaps",
                    )?;
                }
                market
                    .validate_historical_book(token, source, &levels(bids)?, &levels(asks)?)
                    .map_err(Error::Market)?;
            }
            BookRecord::Gap { .. } => {
                sequences.remove(token);
            }
        }
    }

    let mut previous = None;
    let mut ids = BTreeSet::new();
    for row in &records.fills {
        ordered(
            &mut previous,
            (row.block_ms, row.tx_hash.as_str(), row.log_index),
            "fill order or duplicate",
        )?;
        require(
            prefixed_hex(&row.tx_hash, 64)
                && ids.insert((row.tx_hash.as_str(), row.log_index))
                && prefixed_hex(&row.maker, 40)
                && prefixed_hex(&row.taker, 40),
            "fill ID or address",
        )?;
        market_for_token(&row.token)?
            .validate_observation(&row.token, row.block_ms, level(&row.price, &row.size)?)
            .map_err(Error::Market)?;
    }

    let mut previous = None;
    let mut resolved = BTreeSet::new();
    for row in &records.outcomes {
        ordered(
            &mut previous,
            (row.resolution_ms, row.condition_id.as_str()),
            "outcome order or duplicate",
        )?;
        let market = contracts
            .get(row.condition_id.as_str())
            .ok_or(Error::Invalid("unknown resolved condition"))?;
        require(
            resolved.insert(row.condition_id.as_str())
                && row.resolution_ms >= market.spec().end_ms
                && provenance.coverage.contains(row.resolution_ms)
                && row.redemption_ms.0.is_none_or(|time| {
                    row.resolution_ms <= time && provenance.coverage.contains(time)
                }),
            "outcome chronology or duplicate condition",
        )?;
    }

    let mut previous = None;
    for row in &records.twap {
        ordered(
            &mut previous,
            (row.source_ms, row.asset),
            "TWAP order or duplicate",
        )?;
        require(
            row.value_e18.bytes().all(|byte| byte.is_ascii_digit())
                && !row.value_e18.starts_with('0')
                && row.value_e18.parse::<u128>().is_ok()
                && regimes.values().any(|regime| {
                    regime.window.contains(row.source_ms)
                        && matches!(regime.twap, TwapCoverage::Prospective)
                }),
            "TWAP coefficient or prospective coverage",
        )?;
    }
    Ok(())
}
