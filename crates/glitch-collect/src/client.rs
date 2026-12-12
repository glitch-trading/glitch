use crate::pacing::Pacer;
use crate::wire::decode;
use crate::{BudgetScope, Error, InfoRequest};
use reqwest::blocking::{Client, ClientBuilder, RequestBuilder, Response};
use reqwest::header::{CONTENT_TYPE, RETRY_AFTER};
use serde_json::Value;
use std::io::Read;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "solana/safety.rs"]
pub(crate) mod solana_safety;

const MAX_BYTES: usize = 16 * 1024 * 1024;
const LEADERBOARD: &str = "https://stats-data.hyperliquid.xyz/Mainnet/leaderboard";

pub struct RawResponse {
    pub status: u16,
    pub bytes: Vec<u8>,
    pub received_ms: u64,
    pub round_trip_ms: u64,
}

impl RawResponse {
    fn timed(status: u16, bytes: Vec<u8>, started: Instant) -> Result<Self, Error> {
        let round_trip_ms =
            u64::try_from(started.elapsed().as_millis()).map_err(|_| Error::InvalidPacing)?;
        Ok(Self {
            status,
            bytes,
            received_ms: epoch_ms()?,
            round_trip_ms,
        })
    }
}

pub(crate) fn epoch_ms() -> Result<u64, Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .ok_or(Error::InvalidPacing)
}

#[derive(Clone, Copy)]
pub enum Network {
    Mainnet,
    Testnet,
}

impl Network {
    fn info(self) -> &'static str {
        match self {
            Self::Mainnet => "https://api.hyperliquid.xyz/info",
            Self::Testnet => "https://api.hyperliquid-testnet.xyz/info",
        }
    }
}

#[derive(Clone, Copy)]
enum Halt {
    RateLimited,
    GeoBlocked,
}

pub struct PublicClient {
    http: Client,
    endpoint: String,
    pacer: Pacer,
    halt: Option<Halt>,
}

impl PublicClient {
    pub fn new(network: Network) -> Result<Self, Error> {
        Self::with_endpoint(network.info().to_owned(), Pacer::shared()?)
    }

    fn with_endpoint(endpoint: String, pacer: Pacer) -> Result<Self, Error> {
        Self::with_builder(endpoint, pacer, Client::builder())
    }

    fn with_builder(endpoint: String, pacer: Pacer, builder: ClientBuilder) -> Result<Self, Error> {
        let http = builder
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .build()?;
        Ok(Self {
            http,
            endpoint,
            pacer,
            halt: None,
        })
    }

    pub fn post(
        &mut self,
        request: &InfoRequest<'_>,
        scope: &mut BudgetScope<'_>,
    ) -> Result<Value, Error> {
        let builder = self.http.post(&self.endpoint).body(request.body()?);
        self.send(builder, request.weight(), scope)
    }

    pub fn post_history(
        &mut self,
        request: &InfoRequest<'_>,
        scope: &mut BudgetScope<'_>,
    ) -> Result<RawResponse, Error> {
        let builder = self.http.post(&self.endpoint).body(request.body()?);
        let (response, started) = match self.successful_response(builder, request.weight(), scope) {
            Err(Error::HttpStatus(403)) => {
                self.halt_geographic();
                return Err(Error::GeoBlocked);
            }
            result => result?,
        };
        let status = response.status().as_u16();
        RawResponse::timed(status, read_body(response, MAX_BYTES)?, started)
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn leaderboard(&mut self, scope: &mut BudgetScope<'_>) -> Result<Value, Error> {
        self.send(self.http.get(LEADERBOARD), 20, scope)
    }

    pub(crate) fn binance() -> Result<Self, Error> {
        Self::with_endpoint(
            String::new(),
            Pacer::shared_file("binance-rate-limit.json")?,
        )
    }

    pub(crate) fn binance_get(
        &mut self,
        url: &str,
        weight: u64,
        scope: &mut BudgetScope<'_>,
    ) -> Result<RawResponse, Error> {
        let (response, started) = self.request(self.http.get(url), weight, scope, None)?;
        let status = response.status().as_u16();
        if matches!(status, 401 | 403 | 418) {
            self.halt = Some(Halt::GeoBlocked);
        }
        let bytes = if status == 200 {
            read_body(response, MAX_BYTES)?
        } else {
            Vec::new()
        };
        Ok(RawResponse {
            status,
            bytes,
            received_ms: epoch_ms()?,
            round_trip_ms: u64::try_from(started.elapsed().as_millis())
                .map_err(|_| Error::InvalidPacing)?,
        })
    }

    pub(crate) fn dex_screener() -> Result<Self, Error> {
        Self::with_endpoint(String::new(), Pacer::dex_screener()?)
    }

    pub(crate) fn coinbase() -> Result<Self, Error> {
        Self::coinbase_at(
            "https://api.exchange.coinbase.com".into(),
            Pacer::coinbase()?,
        )
    }

    pub(crate) fn coinbase_at(endpoint: String, pacer: Pacer) -> Result<Self, Error> {
        Self::with_builder(
            endpoint,
            pacer,
            Client::builder().user_agent("glitch-collect"),
        )
    }

    pub(crate) fn halt_geographic(&mut self) {
        self.halt = Some(Halt::GeoBlocked);
    }

    pub(crate) fn get_raw(
        &mut self,
        url: &str,
        weight: u64,
        scope: &mut BudgetScope<'_>,
        deadline: Instant,
    ) -> Result<RawResponse, Error> {
        let (response, started) =
            self.request(self.http.get(url), weight, scope, Some(deadline))?;
        let status = response.status().as_u16();
        let body = read_body(response, 1024 * 1024);
        let bytes = match (body, status) {
            (Err(_), 429) => return Err(Error::RateLimited),
            (Err(_), 451) => return Err(Error::GeoBlocked),
            (result, _) => result?,
        };
        RawResponse::timed(status, bytes, started)
    }

    fn send(
        &mut self,
        builder: RequestBuilder,
        weight: u64,
        scope: &mut BudgetScope<'_>,
    ) -> Result<Value, Error> {
        Ok(decode(&self.send_bytes(builder, weight, scope)?)?)
    }

    fn send_bytes(
        &mut self,
        builder: RequestBuilder,
        weight: u64,
        scope: &mut BudgetScope<'_>,
    ) -> Result<Vec<u8>, Error> {
        let (response, _) = self.successful_response(builder, weight, scope)?;
        read_body(response, MAX_BYTES)
    }

    fn successful_response(
        &mut self,
        builder: RequestBuilder,
        weight: u64,
        scope: &mut BudgetScope<'_>,
    ) -> Result<(Response, Instant), Error> {
        let (response, started) = self.request(builder, weight, scope, None)?;
        match response.status().as_u16() {
            200..=299 => Ok((response, started)),
            429 => Err(Error::RateLimited),
            451 => Err(Error::GeoBlocked),
            status => Err(Error::HttpStatus(status)),
        }
    }

    fn request(
        &mut self,
        builder: RequestBuilder,
        weight: u64,
        scope: &mut BudgetScope<'_>,
        deadline: Option<Instant>,
    ) -> Result<(Response, Instant), Error> {
        match self.halt {
            Some(Halt::RateLimited) => return Err(Error::RateLimited),
            Some(Halt::GeoBlocked) => return Err(Error::GeoBlocked),
            None => {}
        }
        if let Some(deadline) = deadline {
            self.pacer.admit_before(weight, scope, Some(deadline))?;
        } else {
            self.pacer.admit(weight, scope)?;
        }
        let started = Instant::now();
        let response = builder.header(CONTENT_TYPE, "application/json").send()?;
        let status = response.status().as_u16();
        match status {
            429 => {
                self.halt = Some(Halt::RateLimited);
                let header = response
                    .headers()
                    .get(RETRY_AFTER)
                    .map(|value| value.to_str().unwrap_or(""));
                self.pacer.cooldown(header)?;
            }
            451 => {
                self.halt = Some(Halt::GeoBlocked);
            }
            _ => {}
        }
        Ok((response, started))
    }
}

fn read_body(response: Response, max_bytes: usize) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    response
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(Error::ResponseRead)?;
    if bytes.len() > max_bytes {
        return Err(Error::ResponseTooLarge);
    }
    Ok(bytes)
}

#[cfg(test)]
#[path = "client_test.rs"]
mod tests;
