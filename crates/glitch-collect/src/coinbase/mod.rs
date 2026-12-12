mod ledger;
mod normalize;

use crate::client::epoch_ms;
use crate::{BudgetScope, Error, PublicClient};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use ledger::run;
pub use ledger::{Record, Summary};
pub use normalize::{Candle, normalize};

pub const LIVE_ELIGIBLE: bool = false;
pub const GRANULARITIES: [u64; 6] = [60, 300, 900, 3600, 21600, 86400];
pub const PAGE_SIZE: u64 = 300;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveCapability {
    Poll,
}

pub const LIVE: LiveCapability = LiveCapability::Poll;
pub const POLL_OFFSET_MS: u64 = 10_000;
const REQUEST_WEIGHT: u64 = 4;
const MAX_UTC_S: u64 = 253_402_300_799;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Product {
    #[serde(rename = "BTC-USD")]
    Btc,
    #[serde(rename = "ETH-USD")]
    Eth,
    #[serde(rename = "SOL-USD")]
    Sol,
}

impl Product {
    pub fn base(self) -> &'static str {
        match self {
            Self::Btc => "BTC",
            Self::Eth => "ETH",
            Self::Sol => "SOL",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Btc => "BTC-USD",
            Self::Eth => "ETH-USD",
            Self::Sol => "SOL-USD",
        }
    }
}

impl std::str::FromStr for Product {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Error> {
        match value {
            "BTC-USD" => Ok(Self::Btc),
            "ETH-USD" => Ok(Self::Eth),
            "SOL-USD" => Ok(Self::Sol),
            _ => Err(Error::InvalidCoinbaseRequest),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub start: u64,
    pub end: u64,
}

impl Window {
    fn valid(self, granularity: u64) -> bool {
        GRANULARITIES.contains(&granularity)
            && self.start < self.end
            && self.end <= MAX_UTC_S
            && self.start.is_multiple_of(granularity)
            && self.end.is_multiple_of(granularity)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Backfill {
    product: Product,
    granularity: u64,
    window: Window,
}

impl Backfill {
    pub fn new(product: Product, granularity: u64, start: u64, end: u64) -> Result<Self, Error> {
        let window = Window { start, end };
        if !window.valid(granularity) {
            return Err(Error::InvalidCoinbaseRequest);
        }
        Ok(Self {
            product,
            granularity,
            window,
        })
    }

    pub fn window(self) -> Window {
        self.window
    }

    fn check_page(self) -> Result<(), Error> {
        if self.window.end - self.window.start > PAGE_SIZE * self.granularity {
            return Err(Error::InvalidCoinbaseRequest);
        }
        Ok(())
    }

    pub fn collect_page(
        self,
        directory: &Path,
        remaining_bytes: u64,
        fetch: impl FnOnce() -> Result<PageResponse, Error>,
    ) -> Result<(Record, u64), Error> {
        ledger::one_page(directory, self, remaining_bytes, fetch)
    }

    fn windows(self) -> impl Iterator<Item = Window> {
        let mut end = self.window.end;
        std::iter::from_fn(move || {
            if end == self.window.start {
                return None;
            }
            let start = end
                .saturating_sub(PAGE_SIZE * self.granularity)
                .max(self.window.start);
            let window = Window { start, end };
            end = start;
            Some(window)
        })
    }
}

pub struct CoinbaseClient(PublicClient);

impl CoinbaseClient {
    pub fn new() -> Result<Self, Error> {
        Ok(Self(PublicClient::coinbase()?))
    }

    pub fn backfill(
        &mut self,
        directory: &Path,
        request: Backfill,
        budget: &mut BudgetScope<'_>,
    ) -> Result<Summary, Error> {
        if request.window.end > epoch_ms()? / 1000 {
            return Err(Error::InvalidCoinbaseRequest);
        }
        run(directory, request, |window| {
            self.fetch_page(Backfill { window, ..request }, budget)
        })
    }

    pub fn market_book(
        &mut self,
        product: Product,
        budget: &mut BudgetScope<'_>,
    ) -> Result<PageResponse, Error> {
        self.market_get(product, "book?level=2", budget)
    }

    pub const MARKET_TRADE_LIMIT: usize = 50;

    pub fn market_trades(
        &mut self,
        product: Product,
        budget: &mut BudgetScope<'_>,
    ) -> Result<PageResponse, Error> {
        self.market_get(
            product,
            &format!("trades?limit={}", Self::MARKET_TRADE_LIMIT),
            budget,
        )
    }

    pub fn market_stats(
        &mut self,
        product: Product,
        budget: &mut BudgetScope<'_>,
    ) -> Result<PageResponse, Error> {
        self.market_get(product, "stats", budget)
    }

    fn market_get(
        &mut self,
        product: Product,
        resource: &str,
        budget: &mut BudgetScope<'_>,
    ) -> Result<PageResponse, Error> {
        let url = format!("{}/products/{}/{resource}", self.0.endpoint(), product.id());
        self.fetch_public(&url, budget, Duration::from_secs(5))
    }

    pub fn fetch_page(
        &mut self,
        request: Backfill,
        budget: &mut BudgetScope<'_>,
    ) -> Result<PageResponse, Error> {
        self.fetch_page_with_timeout(request, budget, Duration::from_secs(120))
    }

    pub fn market_candles(
        &mut self,
        product: Product,
        window: Window,
        budget: &mut BudgetScope<'_>,
    ) -> Result<PageResponse, Error> {
        let request = Backfill::new(product, 300, window.start, window.end)?;
        self.fetch_page_with_timeout(request, budget, Duration::from_secs(5))
    }

    fn fetch_page_with_timeout(
        &mut self,
        request: Backfill,
        budget: &mut BudgetScope<'_>,
        timeout: Duration,
    ) -> Result<PageResponse, Error> {
        request.check_page()?;
        let window = request.window;
        if window.end > epoch_ms()? / 1000 {
            return Err(Error::InvalidCoinbaseRequest);
        }
        let url = format!(
            "{}/products/{}/candles?granularity={}&start={}&end={}",
            self.0.endpoint(),
            request.product.id(),
            request.granularity,
            iso8601(window.start),
            iso8601(window.end - 1),
        );
        self.fetch_public(&url, budget, timeout)
    }

    fn fetch_public(
        &mut self,
        url: &str,
        budget: &mut BudgetScope<'_>,
        timeout: Duration,
    ) -> Result<PageResponse, Error> {
        let response = self
            .0
            .get_raw(url, REQUEST_WEIGHT, budget, Instant::now() + timeout)?;
        let result = status(response.status, &response.bytes);
        if matches!(result, Err(Error::GeoBlocked)) {
            self.0.halt_geographic();
        }
        result?;
        Ok(PageResponse {
            received_ms: response.received_ms,
            round_trip_ms: response.round_trip_ms,
            bytes: response.bytes,
        })
    }
}

pub struct PageResponse {
    pub received_ms: u64,
    pub round_trip_ms: u64,
    pub bytes: Vec<u8>,
}

fn status(code: u16, bytes: &[u8]) -> Result<(), Error> {
    match code {
        200 => Ok(()),
        429 => Err(Error::RateLimited),
        451 => Err(Error::GeoBlocked),
        403 if {
            let body = String::from_utf8_lossy(bytes).to_ascii_lowercase();
            ["region", "country", "jurisdiction", "location", "geograph"]
                .iter()
                .any(|word| body.contains(word))
        } =>
        {
            Err(Error::GeoBlocked)
        }
        code => Err(Error::HttpStatus(code)),
    }
}

fn iso8601(seconds: u64) -> String {
    let date = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(seconds));
    let month = match &date[8..11] {
        "Jan" => "01",
        "Feb" => "02",
        "Mar" => "03",
        "Apr" => "04",
        "May" => "05",
        "Jun" => "06",
        "Jul" => "07",
        "Aug" => "08",
        "Sep" => "09",
        "Oct" => "10",
        "Nov" => "11",
        _ => "12",
    };
    format!(
        "{}-{month}-{}T{}Z",
        &date[12..16],
        &date[5..7],
        &date[17..25]
    )
}

#[cfg(test)]
mod tests;
