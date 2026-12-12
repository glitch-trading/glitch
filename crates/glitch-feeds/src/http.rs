use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use glitch_web::WebBundle;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Period, Queue, Registry, Result, coinbase,
    coverage::{ArchiveCoverage, AssetClass, Buckets, Feed, FetcherName, valid_id},
    custom_candles::{Connector, RestDefinition},
    freshness::{FetchedWindow, Freshness, calculate, history},
    queue::{Cancel, Job, Noop},
    user_feeds::{self, CreateRequest, Edit, Mutation},
};

const HEADER_LIMIT: usize = 8192;
const BODY_LIMIT: usize = 1024;
const FEED_DEFINITION_BODY_LIMIT: usize = 16 * BODY_LIMIT;
const REST_SCHEMA_PATH: &str = "/api/connectors/rest_candles/schema";
const CONNECTOR_TEST_PATH: &str = "/api/connectors/test";
const RESEARCH_BODY_LIMIT: usize = 64 * 1024;
const NEWS_SOURCE_BODY_LIMIT: usize = 4 * BODY_LIMIT;
pub(crate) const SERVICE_BODY_LIMIT: usize = 4 * BODY_LIMIT;
const MAX_PROBES: usize = 2;
const TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) struct Api {
    pub registry: Registry,
    pub root: PathBuf,
    pub queue: Queue,
    pub min_free_bytes: u64,
    pub news: Option<crate::news::LiveNews>,
    pub markets: Option<crate::markets::MarketData>,
    pub live_sources: Option<crate::markets::recordings::Sources>,
}

pub(crate) type Response = (u16, Value);

pub(crate) fn error(code: u16, message: &str) -> Response {
    (code, json!({"error": message}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncRequest {
    period: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FollowRequest {
    following: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BackfillRequest {
    dataset_id: String,
    period: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DatasetLabel {
    label: String,
}

struct Header<'a> {
    method: &'a str,
    target: &'a str,
    fields: BTreeMap<String, &'a str>,
    length: usize,
}

impl<'a> Header<'a> {
    fn parse(raw: &'a str) -> Option<Self> {
        let mut lines = raw.split("\r\n");
        let mut request = lines.next()?.split(' ');
        let (Some(method), Some(target), Some("HTTP/1.1"), None) = (
            request.next(),
            request.next(),
            request.next(),
            request.next(),
        ) else {
            return None;
        };
        let mut fields = BTreeMap::new();
        for line in lines {
            let (name, value) = line.split_once(':')?;
            if name.is_empty()
                || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                || !value
                    .bytes()
                    .all(|c| c == b'\t' || (b' '..=b'~').contains(&c))
                || fields
                    .insert(name.to_ascii_lowercase(), value.trim())
                    .is_some()
            {
                return None;
            }
        }
        if fields.contains_key("transfer-encoding") {
            return None;
        }
        let length = match fields.get("content-length") {
            Some(value) if !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit()) => {
                value.parse().ok()?
            }
            Some(_) => return None,
            None => 0,
        };
        let path = target.split_once('?').map_or(target, |(path, _)| path);
        let limit = if (method == "POST" && matches!(target, "/api/feeds" | CONNECTOR_TEST_PATH))
            || (method == "PATCH" && target.strip_prefix("/api/feeds/").is_some_and(valid_id))
        {
            FEED_DEFINITION_BODY_LIMIT
        } else if method == "POST" && target == "/api/news/sources" {
            NEWS_SOURCE_BODY_LIMIT
        } else if path.starts_with("/api/services/") {
            SERVICE_BODY_LIMIT
        } else if research_path(path) {
            RESEARCH_BODY_LIMIT
        } else {
            BODY_LIMIT
        };
        (length <= limit).then_some(Self {
            method,
            target,
            fields,
            length,
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.fields.get(name).copied()
    }
}

struct Access {
    direct_host: Option<String>,
    proxy_hosts: Vec<String>,
    proxy_token: Option<String>,
}

impl Access {
    fn new(
        addr: std::net::SocketAddr,
        proxy_hosts: &[String],
        proxy_token: Option<String>,
    ) -> Self {
        Self {
            proxy_token,
            direct_host: (!addr.ip().is_unspecified()).then(|| glitch_web::http_authority(addr)),
            proxy_hosts: proxy_hosts
                .iter()
                .map(|host| host.to_ascii_lowercase())
                .collect(),
        }
    }

    fn authorizes(&self, header: &Header<'_>) -> bool {
        if let Some(expected) = &self.proxy_token
            && !header
                .header("x-glitch-proxy-token")
                .is_some_and(|token| glitch_web::proxy_token_matches(expected, token))
        {
            return false;
        }
        let Some(host) = header.header("host") else {
            return false;
        };
        let scheme = if self.direct_host.as_deref() == Some(host) {
            "http"
        } else if self
            .proxy_hosts
            .iter()
            .any(|allowed| host.eq_ignore_ascii_case(allowed))
        {
            "https"
        } else {
            return false;
        };
        match header.header("origin") {
            Some(origin) => origin == format!("{scheme}://{}", host.to_ascii_lowercase()),
            None => matches!(header.method, "GET" | "HEAD"),
        }
    }
}

impl Api {
    #[cfg(test)]
    pub(crate) fn respond(&self, header: &str, body: &[u8], host: &str) -> Response {
        Header::parse(header).map_or_else(
            || error(400, "invalid request headers"),
            |header| {
                let access = Access {
                    direct_host: Some(host.into()),
                    proxy_hosts: Vec::new(),
                    proxy_token: None,
                };
                if access.authorizes(&header) {
                    self.route(&header, body)
                } else {
                    error(403, "request not authorized")
                }
            },
        )
    }

    fn route(&self, header: &Header<'_>, body: &[u8]) -> Response {
        self.route_inner(header, body)
    }

    fn company_news(&self, id: &str) -> Value {
        let target = format!("/api/news?company={id}");
        let (status, news) = self.route_inner(
            &Header {
                method: "GET",
                target: &target,
                fields: BTreeMap::new(),
                length: 0,
            },
            &[],
        );
        if status != 200 {
            return Value::Null;
        }
        let items: Vec<_> = news
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(5)
            .collect();
        json!(items)
    }

    fn route_inner(&self, header: &Header<'_>, body: &[u8]) -> Response {
        if body.len() != header.length {
            return error(400, "invalid body length");
        }
        let (path, query) = header.target.split_once('?').unwrap_or((header.target, ""));
        if path == "/api/companies" || path.starts_with("/api/companies/") {
            if header.method != "GET" || !body.is_empty() {
                return error(405, "company routes are read-only");
            }
            return crate::companies::route(path, query, |id| self.company_news(id));
        }
        if path == "/api/news" || path.starts_with("/api/news/") {
            if header.method != "GET" {
                return internal(crate::news::change(
                    self.news.as_ref(),
                    header.method,
                    path,
                    query,
                    header.header("content-type") == Some("application/json"),
                    body,
                ));
            }
            if !body.is_empty() {
                return error(405, "news routes are read-only");
            }
            return internal(
                now_ms().map(|now| crate::news::route(self.news.as_ref(), path, query, now)),
            );
        }
        if path == "/api/services" || path.starts_with("/api/services/") {
            return crate::services::route(
                self,
                header.method,
                path,
                query,
                header.header("content-type") == Some("application/json"),
                body,
            );
        }
        if path == "/api/live/venues" {
            if header.method != "GET" || !body.is_empty() {
                return error(405, "live venue routes are read-only");
            }
            if !query.is_empty() {
                return error(400, "unexpected live venue query");
            }
            return (200, json!({"venues": self.live_venues()}));
        }
        if path == "/api/markets" || path.starts_with("/api/markets/") {
            if header.method != "GET" || !body.is_empty() {
                return error(405, "market routes are read-only");
            }
            if let Some(stream) = path.strip_prefix("/api/markets/recordings/") {
                return match &self.live_sources {
                    Some(sources) => internal(now_ms().and_then(|now| {
                        crate::markets::recordings::replay(&self.root, sources, stream, query, now)
                    })),
                    None => error(404, "market replay is unavailable"),
                };
            }
            let response = match &self.markets {
                Some(markets) => internal(now_ms().and_then(|now| markets.route(path, query, now))),
                None if path == "/api/markets" && query.is_empty() => {
                    (200, json!({"markets": [], "status": "not_supported"}))
                }
                None => error(404, "market data source is not enabled"),
            };
            if path == "/api/markets" && query.is_empty() {
                return internal(crate::markets::with_rwa_archives(self, response));
            }
            return response;
        }
        if research_path(path) {
            if matches!(header.method, "POST" | "PUT")
                && !path.ends_with("/cancel")
                && header.header("content-type") != Some("application/json")
            {
                return error(415, "expected application/json");
            }
            return internal(crate::strategies::route(
                self,
                header.method,
                path,
                query,
                body,
            ));
        }
        let feed_path = path.strip_prefix("/api/feeds/");
        let dataset_path = path.strip_prefix("/api/datasets/");
        let result = match header.method {
            "POST" if header.target == CONNECTOR_TEST_PATH => {
                if header.header("content-type") != Some("application/json") {
                    return error(415, "expected application/json");
                }
                return crate::rest_endpoint::http_fixture(body)
                    .map_or_else(|message| error(400, message), |sample| (200, sample));
            }
            "POST" if header.target == "/api/feeds" => {
                if header.header("content-type") != Some("application/json") {
                    return error(415, "expected application/json");
                }
                let Ok(request) = serde_json::from_slice::<CreateRequest>(body) else {
                    return error(400, "invalid connector parameters");
                };
                let feeds = request.into_feeds();
                self.queue
                    .create_user_feeds(&feeds)
                    .map(|result| match result {
                        Some(Mutation::Applied) => (201, json!({"created": true})),
                        Some(_) => error(409, "feed ID already used or registry capacity reached"),
                        None => error(400, "expected 1 to 16 valid feed definitions"),
                    })
            }
            "PATCH"
                if !header.target.contains('?')
                    && let Some(id) = feed_path.and_then(|tail| tail.strip_suffix("/follow")) =>
            {
                let Some(feed) = self.registry.0.get(id) else {
                    return error(404, "unknown scheduled feed");
                };
                if feed.keep_fresh.is_none() {
                    return error(409, "feed has no follow schedule");
                }
                if header.header("content-type") != Some("application/json") {
                    return error(415, "expected application/json");
                }
                let Ok(input) = serde_json::from_slice::<FollowRequest>(body) else {
                    return error(400, "expected following as a boolean");
                };
                self.queue
                    .set_following(id, input.following)
                    .map(|()| (200, json!({"following": input.following})))
            }
            "PATCH" | "DELETE"
                if !header.target.contains('?')
                    && let Some(id) = dataset_path =>
            {
                self.change_dataset(header, id, body)
            }
            "PATCH" | "DELETE" if feed_path.is_some() && !header.target.contains('?') => {
                let Some(id) = feed_path.filter(|id| valid_id(id)) else {
                    return error(404, "unknown feed");
                };
                if self.registry.0.contains_key(id) {
                    return error(409, "built-in feeds are read-only");
                }
                let enabled = if header.method == "PATCH" {
                    if header.header("content-type") != Some("application/json") {
                        return error(415, "expected application/json");
                    }
                    match serde_json::from_slice::<Edit>(body) {
                        Ok(Edit::Enabled(edit)) => Some(edit.enabled),
                        Ok(Edit::Endpoint(edit)) => {
                            if !user_feeds::valid_subgraph_endpoint(&edit.endpoint) {
                                return error(
                                    400,
                                    "expected a public HTTPS endpoint without credentials, port, query or fragment",
                                );
                            }
                            return internal(self.queue.edit_endpoint(id, &edit.endpoint).map(
                                |result| match result {
                                    Mutation::Applied => (200, json!({"updated": true})),
                                    Mutation::Conflict => error(
                                        409,
                                        "only a Uniswap v3 feed that has never synced can change its endpoint; create a new feed ID",
                                    ),
                                    Mutation::Missing => error(404, "unknown feed"),
                                },
                            ));
                        }
                        Err(_) => return error(400, "invalid feed edit"),
                    }
                } else {
                    if !body.is_empty() {
                        return error(400, "unexpected body");
                    }
                    None
                };
                self.queue
                    .change_user_feed(id, enabled)
                    .map(|result| match result {
                        Mutation::Applied => (200, json!({"updated": true})),
                        Mutation::Conflict => error(409, "wait for the running sync to finish"),
                        Mutation::Missing => error(404, "unknown feed"),
                    })
            }
            "POST" if !header.target.contains('?') && path.starts_with("/api/jobs/") => {
                let Some(id) = path
                    .strip_prefix("/api/jobs/")
                    .and_then(|tail| tail.strip_suffix("/cancel"))
                    .filter(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
                    .and_then(|id| id.parse::<i64>().ok())
                    .filter(|id| *id > 0)
                else {
                    return error(404, "unknown route");
                };
                if !body.is_empty() {
                    return error(400, "unexpected body");
                }
                self.queue.cancel(id).map(|result| match result {
                    Cancel::Cancelled => (200, json!({"cancelled": true})),
                    Cancel::Requested => (202, json!({"cancel_requested": true})),
                    Cancel::Terminal => error(409, "job has already finished"),
                    Cancel::Missing => error(404, "unknown job"),
                })
            }
            "POST" if query.is_empty() && !header.target.contains('?') => {
                let (id, period) = if path == "/api/backfills" {
                    if header.header("content-type") != Some("application/json") {
                        return error(415, "expected application/json");
                    }
                    let Ok(request) = serde_json::from_slice::<BackfillRequest>(body) else {
                        return error(400, "expected dataset_id and period");
                    };
                    (request.dataset_id, request.period)
                } else {
                    let Some(id) = feed_path.and_then(|tail| tail.strip_suffix("/sync")) else {
                        return error(404, "unknown route");
                    };
                    if header.header("content-type") != Some("application/json") {
                        return error(415, "expected application/json");
                    }
                    let Ok(request) = serde_json::from_slice::<SyncRequest>(body) else {
                        return error(400, "expected period");
                    };
                    (id.to_owned(), request.period)
                };
                let Ok(period) = Period::selection(&period) else {
                    return error(400, "expected YYYY-MM or YYYY-MM-DD..YYYY-MM-DD");
                };
                if !period.sync_allowed() {
                    return error(400, "sync ranges are limited to 31 UTC days");
                }
                let id = id.as_str();
                let user = if id.starts_with(user_feeds::PREFIX) {
                    match self.queue.user_feeds() {
                        Ok(feeds) => feeds.into_iter().find(|user| user.feed.id == id),
                        Err(error) => return internal(Err(error)),
                    }
                } else {
                    None
                };
                let Some(feed) = self
                    .registry
                    .0
                    .get(id)
                    .or(user.as_ref().map(|user| &user.feed))
                else {
                    return error(404, "unknown feed");
                };
                if feed.fetcher.is_none() {
                    return error(409, "feed has no fetcher");
                }
                now_ms().and_then(|now| {
                    if !period.available_at(now) {
                        return Ok(error(400, "sync period extends beyond today (UTC)"));
                    }
                    if !feed.sync_allowed(period, now)? {
                        return Ok(error(
                            409,
                            "funding requires a complete UTC calendar month within feed history",
                        ));
                    }
                    let buckets = feed.expected_at(period, now)?;
                    if feed.uses_daily_sync() && buckets.is_empty() {
                        return Ok(error(
                            409,
                            "period has no completed UTC days within the feed history",
                        ));
                    }
                    if feed.closes_each_interval() {
                        if buckets.is_empty() {
                            return Ok(error(
                                409,
                                "period has no closed buckets within the feed history",
                            ));
                        }
                        if let Some(day) =
                            crate::hyperliquid::first_retained_day(feed, &buckets, now)?
                        {
                            return Ok(error(
                                409,
                                &format!(
                                    "Hyperliquid keeps only the most recent 5000 candles; choose a range starting on or after {day}"
                                ),
                            ));
                        }
                    }
                    Ok(
                        match self.queue.enqueue_enabled(id, period, buckets.len())? {
                            Some(job_id) => (202, json!({"job_id": job_id})),
                            None => error(
                                409,
                                "series is disabled, removed or busy following this period",
                            ),
                        },
                    )
                })
            }
            "GET" if body.is_empty() => {
                if header.target == REST_SCHEMA_PATH {
                    return (200, RestDefinition::schema());
                }
                if header.target == "/api/connectors" {
                    return (200, user_feeds::connectors());
                }
                if header.target == "/api/health" {
                    return internal(self.health().map(|health| (200, health)));
                }
                if header.target == "/api/backfills" {
                    return internal(self.queue.list().map(|mut jobs| {
                        jobs.retain(|job| job.scheduled_bucket_end_ms.is_none());
                        (200, json!({"jobs": jobs}))
                    }));
                }
                if header.target == "/api/jobs" {
                    let schedules: Vec<_> = self
                        .registry
                        .0
                        .values()
                        .filter_map(|feed| {
                            feed.keep_fresh.map(|schedule| {
                                json!({
                                    "feed": feed.id,
                                    "interval_minutes": schedule.interval_minutes,
                                    "poll_offset_ms": schedule.poll_offset_ms,
                                })
                            })
                        })
                        .collect();
                    return internal(self.queue.list().map(|jobs| {
                        (
                            200,
                            json!({"jobs": jobs, "schedules": schedules, "cancel_queued": true, "cancel_running": true}),
                        )
                    }));
                }
                if !header.target.contains('?') && (path == "/api/feeds" || feed_path.is_some()) {
                    return internal(self.live_feeds(feed_path));
                }
                let archive = path == "/api/datasets" || dataset_path.is_some();
                let id = dataset_path.or(feed_path);
                if !archive && path != "/api/feeds" && feed_path.is_none() {
                    return error(404, "unknown route");
                }
                let Some((period, venue)) = query_parameters(query, id.is_none()) else {
                    return error(
                        400,
                        "expected period=YYYY-MM or YYYY-MM-DD..YYYY-MM-DD and optional venue on the feeds list",
                    );
                };
                self.coverage_response(id, period, venue, archive)
            }
            "GET" => return error(400, "unexpected body"),
            _ => return error(405, "method not allowed"),
        };
        internal(result)
    }

    fn live_feeds(&self, id: Option<&str>) -> Result<Response> {
        let users = self.queue.user_feeds()?;
        let entries = self
            .registry
            .0
            .values()
            .filter(|feed| feed.keep_fresh.is_some() || feed.asset_class == AssetClass::Rwa)
            .map(|feed| (feed, None))
            .chain(users.iter().map(|user| (&user.feed, Some(user.enabled))));
        let now = now_ms()?;
        let jobs = self.queue.list()?;
        let mut feeds = Vec::new();
        for (feed, enabled) in entries.filter(|(feed, _)| id.is_none_or(|id| id == feed.id)) {
            let windows = self.queue.windows(&feed.id)?;
            let mut freshness = self.freshness(feed, now, None, &windows)?;
            if enabled == Some(true) && rate_limited(jobs.iter().filter(|job| job.feed == feed.id))
            {
                freshness.follow_state = "stalled";
            }
            let mut value = serde_json::Map::from_iter([
                ("feed".into(), json!(feed)),
                ("builtin".into(), json!(enabled.is_none())),
                ("enabled".into(), json!(enabled.unwrap_or(true))),
                ("live_eligible".into(), json!(false)),
            ]);
            if let Value::Object(metrics) = serde_json::to_value(freshness)? {
                value.extend(metrics);
            }
            if feed.keep_fresh.is_some() && enabled != Some(false) {
                value.insert("following".into(), json!(self.queue.following(&feed.id)?));
            }
            if id.is_some() {
                let catalog = self.queue.dataset_catalog()?;
                let archive_visible = !catalog.get(&feed.id).is_some_and(|entry| entry.hidden);
                value.insert("archive_visible".into(), json!(archive_visible));
                value.insert("history".into(), json!(history(now, &windows)));
                let jobs: Vec<_> = jobs.iter().filter(|job| job.feed == feed.id).collect();
                value.insert("jobs".into(), json!(jobs));
                return Ok((200, Value::Object(value)));
            }
            feeds.push(Value::Object(value));
        }
        Ok(if id.is_some() {
            error(404, "unknown live feed")
        } else {
            (200, json!({"feeds": feeds}))
        })
    }

    fn change_dataset(&self, header: &Header<'_>, id: &str, body: &[u8]) -> Result<Response> {
        if !valid_id(id)
            || (!self.registry.0.contains_key(id)
                && !self
                    .queue
                    .user_series(true)?
                    .iter()
                    .any(|user| user.feed.id == id))
        {
            return Ok(error(404, "unknown dataset"));
        }
        if header.method == "DELETE" {
            if !body.is_empty() {
                return Ok(error(400, "unexpected body"));
            }
            self.queue.hide_dataset(id)?;
            return Ok((200, json!({"removed": true})));
        }
        if header.header("content-type") != Some("application/json") {
            return Ok(error(415, "expected application/json"));
        }
        let Ok(input) = serde_json::from_slice::<DatasetLabel>(body) else {
            return Ok(error(400, "expected a dataset label"));
        };
        let label = input.label.trim();
        if label.is_empty() || label.chars().count() > 80 || label.chars().any(char::is_control) {
            return Ok(error(
                400,
                "expected a label of 1 to 80 characters without control characters",
            ));
        }
        Ok(if self.queue.label_dataset(id, label)? {
            (200, json!({"label": label}))
        } else {
            error(404, "unknown dataset")
        })
    }

    fn coverage_response(
        &self,
        id: Option<&str>,
        period: Period,
        venue: Option<&str>,
        archive: bool,
    ) -> Result<Response> {
        let users = self.queue.user_series(archive)?;
        let catalog = if archive {
            self.queue.dataset_catalog()?
        } else {
            BTreeMap::new()
        };
        let entries = self
            .registry
            .0
            .values()
            .map(|feed| (feed, None))
            .chain(users.iter().map(|user| (&user.feed, Some(user.enabled))))
            .filter(|(feed, _)| !catalog.get(&feed.id).is_some_and(|entry| entry.hidden));
        let range_start = entries.clone().map(|(feed, _)| feed.start.as_str()).min();
        let jobs = self.queue.list()?;
        let now = now_ms()?;
        if !period.available_at(now) {
            return Ok(error(400, "coverage period extends beyond today (UTC)"));
        }
        if let Some(id) = id {
            let Some((feed, enabled)) = entries.into_iter().find(|(feed, _)| feed.id == id) else {
                return Ok(error(
                    404,
                    if archive {
                        "unknown dataset"
                    } else {
                        "unknown feed"
                    },
                ));
            };
            return self
                .feed(feed, enabled, period, &jobs, true, now)
                .map(|row| {
                    (
                        200,
                        if archive {
                            dataset_row(
                                row,
                                &feed.id,
                                catalog
                                    .get(&feed.id)
                                    .and_then(|entry| entry.label.as_deref()),
                            )
                        } else {
                            row
                        },
                    )
                });
        }
        let feeds = entries
            .filter(|(feed, _)| venue.is_none_or(|venue| feed.venue == venue))
            .map(|(feed, enabled)| {
                let row = self.feed(feed, enabled, period, &jobs, false, now)?;
                Ok(if archive {
                    dataset_row(
                        row,
                        &feed.id,
                        catalog
                            .get(&feed.id)
                            .and_then(|entry| entry.label.as_deref()),
                    )
                } else {
                    row
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let today = now / crate::freshness::MINUTE_MS;
        let range_end = crate::coverage::date_label(today)?;
        let presets = if let Some(from) = range_start.filter(|from| *from <= range_end.as_str()) {
            let thirty_days =
                crate::coverage::date_label((today - 29 * crate::coverage::DAY).max(0))?;
            let year = format!("{}-01-01", &range_end[..4]);
            vec![
                json!({"label": "Last 30 days", "from": from.max(thirty_days.as_str())}),
                json!({"label": "Year to date", "from": from.max(year.as_str())}),
                json!({"label": "Since inception", "from": from}),
            ]
        } else {
            Vec::new()
        };
        let response = serde_json::Map::from_iter([
            (
                if archive { "datasets" } else { "feeds" }.into(),
                json!(feeds),
            ),
            ("range_start".into(), json!(range_start)),
            ("range_end".into(), json!(range_end)),
            ("presets".into(), json!(presets)),
        ]);
        Ok((200, Value::Object(response)))
    }

    fn live_venues(&self) -> Value {
        self.live_sources
            .as_ref()
            .map_or_else(|| json!([]), crate::markets::recordings::Sources::health)
    }

    fn health(&self) -> Result<Value> {
        let now = now_ms()?;
        let period = Period::parse("1970-01")?;
        let mut feeds = Vec::new();
        for feed in self
            .registry
            .0
            .values()
            .filter(|feed| feed.policy().follows)
        {
            if !self.queue.following(&feed.id)? {
                continue;
            }
            let archive = self
                .registry
                .coverage(&feed.id, period, now, |archive| archive.read(&self.root))
                .ok();
            let windows = self.queue.windows(&feed.id)?;
            let freshness = self.freshness(feed, now, archive.as_ref(), &windows)?;
            feeds.extend(health_entry(&feed.id, &freshness));
        }
        Ok(if self.live_sources.is_some() {
            json!({"feeds": feeds, "live_venues": self.live_venues()})
        } else {
            json!({"feeds": feeds})
        })
    }

    fn freshness(
        &self,
        feed: &Feed,
        now: i64,
        archive: Option<&ArchiveCoverage>,
        windows: &[FetchedWindow],
    ) -> Result<Freshness> {
        let mut policy = feed.policy();
        policy.follows &= self.queue.following(&feed.id)?;
        let last_success = if policy.follows {
            self.queue.last_scheduled_success(&feed.id, now)?
        } else {
            None
        };
        let mut freshness = calculate(
            policy,
            now,
            archive.and_then(|data| data.latest),
            last_success,
            windows,
        );
        freshness.clock_skew |= archive.is_some_and(|data| data.clock_skew);
        Ok(freshness)
    }

    fn feed(
        &self,
        feed: &Feed,
        enabled: Option<bool>,
        period: Period,
        job_history: &[Job],
        detail: bool,
        now: i64,
    ) -> Result<Value> {
        let id = feed.id.as_str();
        let jobs: Vec<_> = job_history.iter().filter(|job| job.feed == id).collect();
        let period_label = period.to_string();
        let latest = jobs
            .iter()
            .find(|job| job.period == period_label && job.scheduled_bucket_end_ms.is_none())
            .map(|job| job.state.as_str());
        let windows = self.queue.windows(id)?;
        let coverage = if feed.uses_ledger_coverage() {
            ledger_coverage(feed, period, now, &windows)
        } else {
            self.registry
                .coverage(id, period, now, |archive| archive.read(&self.root))
        };
        let freshness = self.freshness(feed, now, coverage.as_ref().ok(), &windows)?;
        let (start, end) = period.bounds();
        let stale = feed.uses_daily_sync()
            && (start..end).contains(&(now / crate::freshness::MINUTE_MS))
            && coinbase::stale(now, freshness.last_bucket_end);
        let state = match (latest, coverage.as_ref().map(|data| &data.buckets)) {
            (Some("queued" | "running"), _) => "syncing",
            (Some("failed"), _) | (_, Err(_)) => "failed",
            (_, Ok(buckets)) if !buckets.expected.is_empty() && buckets.gaps.is_empty() => {
                if stale { "stale" } else { "complete" }
            }
            (_, Ok(buckets)) if !buckets.covered.is_empty() => "partial",
            (_, Ok(_)) if feed.fetcher.is_none() => "no-fetcher",
            (_, Ok(_)) => "empty",
        };
        let mut value = serde_json::Map::from_iter([
            ("feed".into(), json!(feed)),
            ("builtin".into(), json!(enabled.is_none())),
            ("enabled".into(), json!(enabled.unwrap_or(true))),
            ("period".into(), json!(period_label)),
            ("status".into(), json!(state)),
            ("live_eligible".into(), json!(false)),
            (
                "sync_period_allowed".into(),
                json!(feed.sync_allowed(period, now)?),
            ),
        ]);
        if let Value::Object(metrics) = serde_json::to_value(freshness)? {
            value.extend(metrics);
        }
        let capabilities = feed.fetcher.map(|fetcher| match fetcher {
            FetcherName::Noop => Noop::capabilities(),
            FetcherName::CoinbaseCandles => coinbase::capabilities(feed),
            FetcherName::BinanceKlines
            | FetcherName::BinanceUsdMKlines
            | FetcherName::BinanceUsdMMarkPriceKlines
            | FetcherName::BinanceUsdMFunding => crate::binance::capabilities(feed),
            FetcherName::HyperliquidCandles | FetcherName::HyperliquidFunding => {
                crate::hyperliquid::capabilities(feed)
            }
            FetcherName::UniswapV3 => crate::uniswap::capabilities(feed),
        });
        if enabled == Some(true) && rate_limited(jobs.iter().copied()) {
            drop(value.insert("follow_state".into(), json!("stalled")));
        }
        drop(value.insert("fetcher_capabilities".into(), json!(capabilities)));
        match coverage {
            Ok(ArchiveCoverage { buckets, .. }) => {
                let covered = buckets.covered.len();
                let expected = buckets.expected.len();
                let fraction = if expected == 0 {
                    Value::Null
                } else {
                    json!({"numerator": covered, "denominator": expected})
                };
                value.extend([
                    ("covered_count".into(), json!(covered)),
                    ("expected_count".into(), json!(expected)),
                    ("covered_fraction".into(), fraction),
                ]);
                if detail {
                    let mut ranges: Vec<(i64, i64)> = Vec::new();
                    for gap in &buckets.gaps {
                        if let Some((_, end)) = ranges.last_mut()
                            && end == gap
                        {
                            *end += feed.interval_minutes;
                        } else {
                            ranges.push((*gap, gap + feed.interval_minutes));
                        }
                    }
                    value.insert(
                        "gapRanges".into(),
                        json!(
                            ranges
                                .into_iter()
                                .map(|(start, end)| json!({"start": start, "end": end}))
                                .collect::<Vec<_>>()
                        ),
                    );
                    if period.sync_allowed() {
                        value.insert("buckets".into(), json!(buckets));
                    }
                }
            }
            Err(error) => {
                eprintln!("archive coverage error for {id}: {error}");
                drop(value.insert("error".into(), json!("archive coverage unavailable")));
            }
        }
        if detail {
            let quarantine_reasons: std::collections::BTreeSet<_> = jobs
                .iter()
                .filter(|job| {
                    job.quarantined
                        && Period::selection(&job.period)
                            .is_ok_and(|period| period.bounds() == (start, end))
                })
                .filter_map(|job| job.error.as_deref())
                .collect();
            drop(value.insert("quarantine_reasons".into(), json!(quarantine_reasons)));
            drop(value.insert("jobs".into(), json!(jobs)));
            drop(value.insert("history".into(), json!(history(now, &windows))));
        }
        Ok(Value::Object(value))
    }
}

fn rate_limited<'a>(mut jobs: impl Iterator<Item = &'a Job>) -> bool {
    jobs.find(|job| matches!(job.state.as_str(), "done" | "failed"))
        .and_then(|job| job.error.as_deref())
        .is_some_and(|error| error == glitch_collect::Error::RateLimited.to_string())
}

fn dataset_row(mut row: Value, id: &str, label: Option<&str>) -> Value {
    if let Value::Object(fields) = &mut row {
        fields.insert("dataset_id".into(), json!(id));
        fields.insert("label".into(), json!(label));
    }
    row
}

fn ledger_coverage(
    feed: &Feed,
    period: Period,
    now: i64,
    windows: &[FetchedWindow],
) -> Result<ArchiveCoverage> {
    let expected = feed.expected_at(period, now)?;
    let mut spans: Vec<_> = windows
        .iter()
        .filter(|window| feed.monthly_sync() || window.last_candle_end_ms.is_some())
        .map(|window| (window.start, window.end))
        .collect();
    spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (start, end) in spans {
        if let Some((_, previous_end)) = merged.last_mut()
            && start <= *previous_end
        {
            *previous_end = (*previous_end).max(end);
        } else {
            merged.push((start, end));
        }
    }
    let mut spans = merged.into_iter().peekable();
    let (covered, gaps) = expected.iter().copied().partition(|minute| {
        while spans.peek().is_some_and(|(_, end)| end <= minute) {
            spans.next();
        }
        spans.peek().is_some_and(|(start, _)| start <= minute)
    });
    Ok(ArchiveCoverage {
        buckets: Buckets {
            expected,
            covered,
            gaps,
        },
        latest: None,
        clock_skew: false,
    })
}

pub(crate) fn now_ms() -> Result<i64> {
    Ok(i64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

fn health_entry(id: &str, freshness: &Freshness) -> Option<Value> {
    matches!(freshness.follow_state, "lagging" | "stalled").then(|| json!({
        "id": id, "follow_state": freshness.follow_state, "data_age_seconds": freshness.data_age_seconds,
    }))
}

fn query_parameters(query: &str, allow_venue: bool) -> Option<(Period, Option<&str>)> {
    let (mut period, mut venue) = (None, None);
    for pair in query.split('&') {
        match pair.split_once('=')? {
            ("period", value) if period.is_none() => period = Some(Period::selection(value).ok()?),
            ("venue", value) if allow_venue && venue.is_none() && valid_id(value) => {
                venue = Some(value)
            }
            _ => return None,
        }
    }
    Some((period?, venue))
}

fn research_path(path: &str) -> bool {
    matches!(path, "/api/strategies" | "/api/backtests")
        || path.starts_with("/api/strategies/")
        || path.starts_with("/api/backtests/")
}

fn internal(result: Result<Response>) -> Response {
    result.unwrap_or_else(|failure| {
        eprintln!("feed API error: {failure}");
        error(500, "internal error")
    })
}

pub(crate) fn serve(
    api: &Api,
    listener: TcpListener,
    proxy_hosts: &[String],
    proxy_token: Option<String>,
    bundle: Option<&WebBundle>,
) -> Result<()> {
    let addr = listener.local_addr()?;
    let access = Access::new(addr, proxy_hosts, proxy_token);
    eprintln!("glitch Feeds listening on {addr}");
    let probes = AtomicUsize::new(0);
    thread::scope(|scope| {
        for incoming in listener.incoming() {
            let mut stream = incoming?;
            match handle(api, &mut stream, &access, bundle) {
                Ok(None) => {}
                Ok(Some(probe)) => {
                    if probes.fetch_add(1, Ordering::SeqCst) >= MAX_PROBES {
                        probes.fetch_sub(1, Ordering::SeqCst);
                        if let Err(error) =
                            reply(&mut stream, error(429, "another service check is running"))
                        {
                            eprintln!("feed HTTP request ended: {error}");
                        }
                        continue;
                    }
                    let probes = &probes;
                    drop(
                        thread::Builder::new()
                            .name("service-probe".into())
                            .spawn_scoped(scope, move || {
                                let response = probe.respond(api);
                                if let Err(error) = reply(&mut stream, response) {
                                    eprintln!("feed HTTP request ended: {error}");
                                }
                                probes.fetch_sub(1, Ordering::SeqCst);
                            })?,
                    );
                }
                Err(error) => eprintln!("feed HTTP request ended: {error}"),
            }
        }
        Ok(())
    })
}

struct Deferred {
    header: String,
    body: Vec<u8>,
}

impl Deferred {
    fn respond(&self, api: &Api) -> Response {
        Header::parse(&self.header).map_or_else(
            || error(400, "invalid request headers"),
            |header| api.route(&header, &self.body),
        )
    }
}

fn read(stream: &mut TcpStream, buffer: &mut [u8], deadline: Instant) -> io::Result<usize> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "request deadline elapsed",
        ));
    }
    stream.set_read_timeout(Some(remaining))?;
    stream.read(buffer)
}

fn handle(
    api: &Api,
    stream: &mut TcpStream,
    access: &Access,
    bundle: Option<&WebBundle>,
) -> io::Result<Option<Deferred>> {
    stream.set_write_timeout(Some(TIMEOUT))?;
    let deadline = Instant::now() + TIMEOUT;
    let mut buffer = vec![0; HEADER_LIMIT + RESEARCH_BODY_LIMIT];
    let mut used = 0;
    let header_end = loop {
        if used >= HEADER_LIMIT {
            return reply(stream, error(431, "headers too large")).map(|()| None);
        }
        let Some(remaining) = buffer.get_mut(used..) else {
            return Ok(None);
        };
        let count = read(stream, remaining, deadline)?;
        if count == 0 {
            return Ok(None);
        }
        used += count;
        if let Some(end) = buffer
            .split_at(used)
            .0
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
        {
            break end;
        }
    };
    if header_end + 4 > HEADER_LIMIT {
        return reply(stream, error(431, "headers too large")).map(|()| None);
    }
    let (header_bytes, tail) = buffer.split_at_mut(header_end);
    let Some((raw_header, header)) = std::str::from_utf8(header_bytes)
        .ok()
        .and_then(|raw| Some((raw, Header::parse(raw)?)))
    else {
        return reply(stream, error(400, "invalid request headers")).map(|()| None);
    };
    let Some(body) = tail.get_mut(4..4 + header.length) else {
        return reply(stream, error(400, "invalid body length")).map(|()| None);
    };
    let mut filled = used - header_end - 4;
    if filled > body.len() {
        return reply(stream, error(400, "unexpected bytes after request")).map(|()| None);
    }
    while filled < body.len() {
        let Some(remaining) = body.get_mut(filled..) else {
            return Ok(None);
        };
        let count = read(stream, remaining, deadline)?;
        if count == 0 {
            return reply(stream, error(400, "truncated body")).map(|()| None);
        }
        filled += count;
    }
    let path = header.target.split('?').next().unwrap_or_default();
    if crate::services::is_probe(header.method, path) && access.authorizes(&header) {
        return Ok(Some(Deferred {
            header: raw_header.to_owned(),
            body: body.to_vec(),
        }));
    }
    dispatch(api, &header, body, access, bundle, stream).map(|()| None)
}

fn dispatch(
    api: &Api,
    header: &Header<'_>,
    body: &[u8],
    access: &Access,
    bundle: Option<&WebBundle>,
    mut output: impl Write,
) -> io::Result<()> {
    if !access.authorizes(header) {
        return reply(output, error(403, "request not authorized"));
    }
    let path = header.target.split('?').next().unwrap_or_default();
    if header.method == "GET"
        && body.is_empty()
        && let Some(destination) = legacy_guide_path(path)
        && header
            .target
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'#' | b'\\'))
    {
        let query = &header.target[path.len()..];
        return write!(
            output,
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://docs.glitch.trading{destination}{query}\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }
    if header.method == "GET"
        && body.is_empty()
        && let Some(file) = bundle.and_then(|bundle| bundle.get(path))
    {
        let clean = path.trim_end_matches('/');
        if (clean == "/data/markets" || clean.starts_with("/data/markets/"))
            && header.target.bytes().all(|byte| byte.is_ascii_graphic())
        {
            let destination = header.target.strip_prefix("/data").unwrap_or(header.target);
            return write!(
                output,
                "HTTP/1.1 308 Permanent Redirect\r\nLocation: {destination}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
        return file.write_response(output);
    }
    reply(output, api.route(header, body))
}

fn legacy_guide_path(path: &str) -> Option<&str> {
    if matches!(path, "/docs" | "/docs/") {
        return Some("/");
    }
    let destination = path.strip_prefix("/docs")?.strip_prefix('/')?;
    let valid = destination
        .strip_suffix('/')
        .unwrap_or(destination)
        .split('/')
        .all(|segment| {
            !segment.is_empty()
                && !matches!(segment, "." | "..")
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        });
    valid.then_some(&path["/docs".len()..])
}

fn reply(mut output: impl Write, (code, body): Response) -> io::Result<()> {
    let reason = match code {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    };
    let body = body.to_string();
    write!(
        output,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\n\
        Content-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\
        X-Content-Type-Options: nosniff\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::freshness::Policy;

    #[test]
    fn connector_definitions_share_the_bounded_request_size() {
        let accepts = |route: &str, length| {
            Header::parse(&format!("{route} HTTP/1.1\r\nContent-Length: {length}")).is_some()
        };
        for route in [
            "POST /api/feeds",
            "POST /api/connectors/test",
            "PATCH /api/feeds/user-rest",
        ] {
            assert!(accepts(route, FEED_DEFINITION_BODY_LIMIT));
            assert!(!accepts(route, FEED_DEFINITION_BODY_LIMIT + 1));
        }
        assert!(!accepts(
            "PATCH /api/feeds/user-rest/follow",
            BODY_LIMIT + 1
        ));
    }

    #[test]
    fn rest_connector_previews_wire_fixtures_without_registering_a_feed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let api = Api {
            registry: Registry::parse(include_str!("../../../config/data-feeds.toml"))?,
            root: root.path().into(),
            queue: Queue::new(rusqlite::Connection::open_in_memory()?)?,
            min_free_bytes: 0,
            markets: None,
            live_sources: None,
            news: None,
        };
        let (status, schema) = api.respond(
            &format!("GET {REST_SCHEMA_PATH} HTTP/1.1\r\nHost: localhost"),
            b"",
            "localhost",
        );
        assert_eq!(status, 200);
        let definition = schema
            .pointer("/examples/0")
            .ok_or("missing REST example")?;
        let preview = |body: Value| {
            let body = body.to_string();
            api.respond(
                &format!(
                    "POST {CONNECTOR_TEST_PATH} HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost\r\nContent-Type: application/json\r\nContent-Length: {}",
                    body.len()
                ),
                body.as_bytes(),
                "localhost",
            )
        };
        let wire_json = json!({"candles": [{
            "start_ms": 1704067200000_i64, "open": "42", "high": "44",
            "low": "41", "close": "43", "volume": "5"
        }]})
        .to_string();
        let input = json!({"definition": definition, "wire_json": wire_json});
        let (status, sample) = preview(input.clone());
        assert_eq!(status, 200);
        assert_eq!(sample.get("mock"), Some(&json!(true)));
        assert_eq!(sample.pointer("/rows/0/close"), Some(&json!("43")));
        assert_eq!(
            sample.pointer("/rows/0/end_ms"),
            Some(&json!(1704070800000_i64))
        );
        assert_eq!(preview(json!({"definition": definition})).0, 400);
        assert_eq!(
            preview(json!({"definition": definition, "wire_json": "{}"})).0,
            400
        );
        let mut live_request = input.as_object().ok_or("missing request object")?.clone();
        drop(live_request.insert("mode".into(), json!("public")));
        assert_eq!(preview(Value::Object(live_request)).0, 400);
        assert!(api.queue.user_feeds()?.is_empty());
        assert!(api.queue.list()?.is_empty());
        assert!(root.path().read_dir()?.next().is_none());
        Ok(())
    }

    #[test]
    fn market_recordings_use_the_read_only_api() -> Result<()> {
        use crate::markets::recordings::{self, Sources};
        let root = tempfile::tempdir()?;
        let sources = Sources::load(None)?;
        let now = now_ms()?;
        let input = json!({
            "received_ms": now,
            "event": {"kind": "ticker", "price": "120.5"},
        })
        .to_string();
        recordings::append(
            root.path(),
            &sources,
            "hyperliquid",
            "BTC",
            now,
            input.as_bytes(),
        )?;
        let api = Api {
            registry: Registry::parse(include_str!("../../../config/data-feeds.toml"))?,
            root: root.path().to_path_buf(),
            queue: Queue::new(rusqlite::Connection::open_in_memory()?)?,
            min_free_bytes: 0,
            markets: None,
            live_sources: Some(sources),
            news: None,
        };
        let request = |api: &Api, method, path| {
            api.respond(
                &format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost"),
                &[],
                "localhost",
            )
        };
        let path = "/api/markets/recordings/hyperliquid/BTC";
        let (status, page) = request(&api, "GET", path);
        assert_eq!(status, 200);
        assert_eq!(page.pointer("/events/0/price"), Some(&json!("120.5")));
        assert_eq!(request(&api, "POST", path).0, 405);
        assert_eq!(request(&api, "POST", "/api/live/venues").0, 405);
        let (status, venues) = request(&api, "GET", "/api/live/venues");
        assert_eq!(status, 200);
        let binance = venues
            .pointer("/venues/0")
            .ok_or("missing Binance status")?;
        assert_eq!(binance.get("venue"), Some(&json!("binance")));
        assert_eq!(binance.get("state"), Some(&json!("disabled")));
        assert_eq!(
            binance.get("instruments"),
            Some(&json!([
                "BTCUSDC", "ETHUSDC", "SOLUSDC", "BTCUSDT", "ETHUSDT", "SOLUSDT"
            ]))
        );
        assert_eq!(binance.get("requires_terms"), Some(&json!(true)));
        assert_eq!(binance.get("retention_hours"), Some(&json!(24)));
        assert_eq!(
            binance.get("payload_bytes_per_stream"),
            Some(&json!(8_388_608))
        );
        assert_eq!(request(&api, "POST", "/api/live/venues").0, 405);
        assert_eq!(
            request(&api, "GET", "/api/health").1.get("live_venues"),
            venues.get("venues")
        );
        Ok(())
    }

    #[test]
    fn recorded_markets_merge_rwa_archives_into_the_streamed_venue() -> Result<()> {
        use crate::markets::recordings::{self, BINANCE_LIVE_TERMS, Sources};
        let root = tempfile::tempdir()?;
        let config = root.path().join("live-sources.toml");
        std::fs::write(
            &config,
            include_str!("../../../config/live-sources.toml")
                .replace("real = false", "real = true")
                .replace(
                    "[venues.binance]\nreal = true",
                    &format!("[venues.binance]\nreal = true\nterms = \"{BINANCE_LIVE_TERMS}\""),
                ),
        )?;
        let sources = Sources::load(Some(&config))?;
        let now = now_ms()?;
        let book = json!({"received_ms": now, "event": {"kind": "book",
            "bids": [{"price": "3600", "size": "1"}], "asks": [{"price": "3601", "size": "1"}]}});
        recordings::append(
            root.path(),
            &sources,
            "hyperliquid",
            "xyz:GOLD",
            now,
            book.to_string().as_bytes(),
        )?;
        let api = Api {
            registry: Registry::parse(include_str!("../../../config/data-feeds.toml"))?,
            root: root.path().to_path_buf(),
            queue: Queue::new(rusqlite::Connection::open_in_memory()?)?,
            min_free_bytes: 0,
            markets: Some(crate::markets::MarketData::recorded_only(
                root.path(),
                &sources,
            )?),
            live_sources: Some(sources),
            news: None,
        };
        let request = |target| {
            api.respond(
                &format!("GET {target} HTTP/1.1\r\nHost: localhost"),
                &[],
                "localhost",
            )
        };
        let (status, catalog) = request("/api/markets");
        assert_eq!(status, 200);
        let markets = catalog
            .get("markets")
            .and_then(Value::as_array)
            .ok_or("missing markets")?;
        let gold = markets
            .iter()
            .filter(|row| row.get("pair").and_then(Value::as_str) == Some("xyz-GOLD-USD"))
            .collect::<Vec<_>>();
        assert_eq!(gold.len(), 1);
        assert_eq!(
            gold.first().and_then(|row| row.get("venues")),
            Some(&json!([{
                "id": "hyperliquid", "name": "Hyperliquid", "kind": "clob",
                "symbol": "xyz:GOLD", "instrument": "perpetual", "native_quote_currency": "USD",
                "archives": ["hl-xyz-gold-1h", "hl-xyz-gold-5m"], "live": true,
            }]))
        );
        assert!(
            markets
                .iter()
                .any(|row| row.get("pair").and_then(Value::as_str) == Some("xyz-TSLA-USD"))
        );
        let (status, view) = request("/api/markets/xyz-GOLD-USD/venues/hyperliquid/book");
        assert_eq!(status, 200);
        assert_eq!(view.get("mid"), Some(&json!("3600.500000000")));
        assert_eq!(request("/api/markets/xyz-TSLA-USD/quotes").0, 404);
        Ok(())
    }

    #[test]
    fn rwa_registry_is_visible_without_live_market_sources() -> Result<()> {
        let api = Api {
            registry: Registry::parse(include_str!("../../../config/data-feeds.toml"))?,
            root: PathBuf::new(),
            queue: Queue::new(rusqlite::Connection::open_in_memory()?)?,
            min_free_bytes: 0,
            markets: None,
            live_sources: None,
            news: None,
        };
        let request = |target| {
            api.respond(
                &format!("GET {target} HTTP/1.1\r\nHost: localhost"),
                &[],
                "localhost",
            )
        };
        let (status, feed) = request("/api/feeds/hl-xyz-gold-1h");
        assert_eq!(status, 200);
        assert_eq!(feed.get("archive_visible"), Some(&json!(true)));
        assert_eq!(
            feed.pointer("/feed/class").and_then(Value::as_str),
            Some("rwa")
        );
        let (status, archive) = request("/api/datasets/hl-xyz-gold-1h?period=2026-03");
        assert_eq!(status, 200);
        assert_eq!(
            archive.pointer("/feed/class").and_then(Value::as_str),
            Some("rwa")
        );
        let (status, catalog) = request("/api/markets");
        assert_eq!(status, 200);
        let gold = catalog
            .get("markets")
            .and_then(Value::as_array)
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row.get("pair").and_then(Value::as_str) == Some("xyz-GOLD-USD"))
            })
            .ok_or("missing gold registry market")?;
        assert_eq!(gold.get("class").and_then(Value::as_str), Some("rwa"));
        assert_eq!(
            gold.pointer("/venues/0/archives"),
            Some(&json!(["hl-xyz-gold-1h", "hl-xyz-gold-5m"]))
        );
        assert_eq!(request("/api/markets/xyz-GOLD-USD/quotes").0, 404);
        api.queue.hide_dataset("hl-xyz-gold-1h")?;
        let (status, feed) = request("/api/feeds/hl-xyz-gold-1h");
        assert_eq!(status, 200);
        assert_eq!(feed.get("archive_visible"), Some(&json!(false)));
        assert_eq!(
            request("/api/datasets/hl-xyz-gold-1h?period=2026-03").0,
            404
        );
        Ok(())
    }

    #[test]
    fn health_includes_only_affected_feeds_and_age() {
        let policy = Policy {
            interval: 1,
            static_archive: false,
            follows: true,
            max_lag_intervals: 2,
            stall_intervals: 5,
        };
        let latest = 60_000;
        let now = 300_000;
        let lagging = calculate(policy, now, Some(latest), Some(now - 2000), &[]);
        let stalled = calculate(policy, now, Some(latest), None, &[]);
        let live = calculate(policy, now, Some(now), Some(now), &[]);
        let entries: Vec<_> = [("a", &lagging), ("b", &stalled), ("c", &live)]
            .into_iter()
            .filter_map(|(id, sample)| health_entry(id, sample))
            .collect();
        assert_eq!(
            json!({"feeds": entries}),
            json!({"feeds": [
                {"id": "a", "follow_state": "lagging", "data_age_seconds": 240},
                {"id": "b", "follow_state": "stalled", "data_age_seconds": 240}
            ]})
        );
    }
}

#[cfg(test)]
mod serving_tests {
    use super::*;
    use std::fs;

    #[test]
    fn captured_pool_routes_require_proxy_access_and_get() -> Result<()> {
        let root = tempfile::tempdir()?;
        let now = now_ms()? / 1000 * 1000;
        fs::write(
            root.path().join("market-replay.json"),
            serde_json::to_vec(&json!({
                "chain_id": 1,
                "contract": "0xb4e16d0168e52d35cacd2c6185b44281ec28c9dc",
                "snapshots": [{
                    "block_number": 20,
                    "block_hash": format!("0x{:064x}", 20),
                    "block_timestamp_ms": now,
                    "get_reserves_result": format!(
                        "0x{:064x}{:064x}{:064x}", 2_500_000_000_000_u64, 10_u128.pow(21), 0
                    ),
                    "swap_logs": [{
                        "log_index": 0,
                        "data": format!("0x{:064x}{:064x}{:064x}{:064x}", 2_500_000_000_u64, 0, 0, 10_u128.pow(18)),
                    }],
                }],
                "secondary": {
                    "contract": "0x397ff1542f962076d0bfe58ea045ffa2d347aca0",
                    "snapshots": [{
                        "block_number": 20,
                        "block_hash": format!("0x{:064x}", 20),
                        "block_timestamp_ms": now,
                        "get_reserves_result": format!(
                            "0x{:064x}{:064x}{:064x}", 2_600_000_000_000_u64, 10_u128.pow(21), 0
                        ),
                    }],
                },
            }))?,
        )?;
        let api = Api {
            registry: Registry::parse(include_str!("../../../config/data-feeds.toml"))?,
            root: root.path().into(),
            queue: Queue::new(rusqlite::Connection::open_in_memory()?)?,
            min_free_bytes: 0,
            markets: Some(crate::markets::MarketData::replay_only(root.path(), now)?),
            live_sources: None,
            news: None,
        };
        let token = "a".repeat(64);
        let access = Access::new(
            "0.0.0.0:8080".parse()?,
            &["feeds.example.net".into()],
            Some(token.clone()),
        );
        let send = |method, path, host, origin, suffix: &str| -> Result<String> {
            let raw =
                format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}{suffix}");
            let header = Header::parse(&raw).ok_or("invalid fixture")?;
            let mut output = Vec::new();
            dispatch(&api, &header, &[], &access, None, &mut output)?;
            Ok(String::from_utf8(output)?)
        };
        let secondary_book = "/api/markets/ETH-USDC/venues/captured-pool-secondary/book";
        let book = "/api/markets/ETH-USDC/venues/captured-pool/book";
        let trades = "/api/markets/ETH-USDC/venues/captured-pool/trades";
        let candles = "/api/markets/ETH-USDC/venues/captured-pool/candles?interval=5m";
        let stats = "/api/markets/ETH-USDC/venues/captured-pool/stats";
        let host = "feeds.example.net";
        let origin = "https://feeds.example.net";
        let authorized = format!("\r\nX-Glitch-Proxy-Token: {token}");
        for (host, origin, suffix) in [
            (host, origin, ""),
            ("other.example.net", origin, authorized.as_str()),
            (host, "https://other.example.net", authorized.as_str()),
        ] {
            for path in [book, secondary_book, trades, candles, stats] {
                assert!(send("GET", path, host, origin, suffix)?.starts_with("HTTP/1.1 403"));
            }
        }
        let catalog = send("GET", "/api/markets", host, origin, &authorized)?;
        assert!(catalog.contains("captured-pool-secondary"));
        let response = send("GET", secondary_book, host, origin, &authorized)?;
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.contains("0x397ff1542f962076d0bfe58ea045ffa2d347aca0"));
        assert!(catalog.contains("xyz-GOLD-USD"));
        let response = send("GET", book, host, origin, &authorized)?;
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.contains("constant_product"));
        let response = send("GET", trades, host, origin, &authorized)?;
        assert!(response.starts_with("HTTP/1.1 200"));
        let (_, body) = response
            .split_once("\r\n\r\n")
            .ok_or("missing response body")?;
        let body: serde_json::Value = serde_json::from_str(body)?;
        assert_eq!(body.get("coverage"), Some(&json!("sampled_blocks")));
        assert_eq!(
            body.pointer("/trades/0/price"),
            Some(&json!("2500.00000000"))
        );
        let response = send("GET", candles, host, origin, &authorized)?;
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.contains("not_supported"));
        let response = send("GET", stats, host, origin, &authorized)?;
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.contains("not_supported"));
        for path in [book, trades, candles, stats] {
            assert!(send("POST", path, host, origin, &authorized)?.starts_with("HTTP/1.1 405"));
        }
        Ok(())
    }

    #[test]
    fn wildcard_listener_requires_the_proxy_token_even_with_matching_host_and_origin() -> Result<()>
    {
        let token = "a".repeat(64);
        let access = Access::new(
            "0.0.0.0:8080".parse()?,
            &["glitch.example".into()],
            Some(token.clone()),
        );
        let request = "POST /api/strategies HTTP/1.1\r\nHost: glitch.example\r\nOrigin: https://glitch.example";
        let accepts =
            |request: &str| Header::parse(request).is_some_and(|header| access.authorizes(&header));
        assert!(!accepts(request));
        assert!(!accepts(&format!(
            "{request}\r\nX-Glitch-Proxy-Token: {}",
            "b".repeat(64)
        )));
        assert!(accepts(&format!(
            "{request}\r\nX-Glitch-Proxy-Token: {token}"
        )));
        Ok(())
    }

    #[test]
    fn proxy_origins_must_match_the_request_host() -> Result<()> {
        let access = Access::new(
            "127.0.0.1:8080".parse()?,
            &["glitch.droak.sh".into(), "other.example".into()],
            None,
        );
        let accepts = |method, host, origin: Option<&str>| {
            let origin = origin.map_or_else(String::new, |value| format!("\r\nOrigin: {value}"));
            let raw = format!("{method} /api/health HTTP/1.1\r\nHost: {host}{origin}");
            Header::parse(&raw).is_some_and(|header| access.authorizes(&header))
        };
        assert!(accepts("GET", "glitch.droak.sh", None));
        assert!(accepts(
            "POST",
            "glitch.droak.sh",
            Some("https://glitch.droak.sh")
        ));
        assert!(accepts(
            "POST",
            "127.0.0.1:8080",
            Some("http://127.0.0.1:8080")
        ));
        assert!(!accepts("POST", "glitch.droak.sh", None));
        assert!(!accepts(
            "GET",
            "glitch.droak.sh",
            Some("https://other.example")
        ));
        assert!(!accepts(
            "POST",
            "glitch.droak.sh",
            Some("http://glitch.droak.sh")
        ));
        assert!(!accepts("GET", "attacker.example", None));
        Ok(())
    }

    #[test]
    fn proxy_sync_enqueues_only_for_matching_https_origin() -> Result<()> {
        let api = Api {
            registry: Registry::parse(crate::tests::REGISTRY)?,
            root: PathBuf::new(),
            queue: Queue::new(rusqlite::Connection::open_in_memory()?)?,
            min_free_bytes: 0,
            markets: None,
            live_sources: None,
            news: None,
        };
        let access = Access::new("127.0.0.1:8080".parse()?, &["glitch.droak.sh".into()], None);
        let body = br#"{"period":"2024-02"}"#;
        for (origin, status) in [
            ("http://glitch.droak.sh", "403 Forbidden"),
            ("https://glitch.droak.sh", "202 Accepted"),
        ] {
            let raw = format!(
                "POST /api/feeds/base/sync HTTP/1.1\r\nHost: glitch.droak.sh\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}",
                body.len()
            );
            let header = Header::parse(&raw).ok_or("invalid fixture")?;
            let mut output = Vec::new();
            dispatch(&api, &header, body, &access, None, &mut output)?;
            assert!(String::from_utf8(output)?.starts_with(&format!("HTTP/1.1 {status}")));
        }
        assert_eq!(api.queue.list()?.len(), 1);
        Ok(())
    }

    #[test]
    fn companies_api_is_read_only_and_empty_without_a_registry() -> Result<()> {
        let api = Api {
            registry: Registry::parse(crate::tests::REGISTRY)?,
            root: PathBuf::new(),
            queue: Queue::new(rusqlite::Connection::open_in_memory()?)?,
            min_free_bytes: 0,
            markets: None,
            live_sources: None,
            news: None,
        };
        let request = |method, path| {
            api.respond(
                &format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost"),
                &[],
                "localhost",
            )
        };
        let (status, list) = request("GET", "/api/companies?type=exchange&q=Example");
        assert_eq!(status, 200);
        assert_eq!(list.get("companies"), Some(&json!([])));
        assert_eq!(request("GET", "/api/companies/example-exchange").0, 404);
        assert_eq!(request("POST", "/api/companies/example-exchange").0, 405);
        Ok(())
    }

    #[test]
    fn dashboard_reserves_api_and_study_routes_and_serves_safe_assets() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("index.html"), "dashboard")?;
        fs::create_dir(root.path().join("assets"))?;
        fs::write(root.path().join("assets/app-B4A1Cd23.js"), "export {};")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            root.path().join("index.html"),
            root.path().join("assets/link.js"),
        )?;
        let bundle = WebBundle::load(root.path())?;
        let api = Api {
            registry: Registry::parse(include_str!("../../../config/data-feeds.toml"))?,
            root: root.path().into(),
            queue: Queue::new(rusqlite::Connection::open_in_memory()?)?,
            min_free_bytes: 0,
            markets: None,
            live_sources: None,
            news: None,
        };
        let access = Access::new("127.0.0.1:8080".parse()?, &["glitch.droak.sh".into()], None);
        let request = |target, host| -> Result<String> {
            let raw = format!("GET {target} HTTP/1.1\r\nHost: {host}");
            let header = Header::parse(&raw).ok_or("invalid fixture")?;
            let mut output = Vec::new();
            dispatch(&api, &header, &[], &access, Some(&bundle), &mut output)?;
            Ok(String::from_utf8(output)?)
        };
        let response = request("/feeds/base?period=2024-02", "glitch.droak.sh")?;
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.ends_with("\r\n\r\ndashboard"));
        for header in [
            "Content-Security-Policy:",
            "script-src 'self'",
            "connect-src 'self'",
            "frame-ancestors 'none'",
            "base-uri 'none'",
            "X-Content-Type-Options: nosniff",
            "Referrer-Policy: no-referrer",
            "Cache-Control: no-store",
        ] {
            assert!(response.contains(header), "{header}");
        }
        for path in ["/archive", "/archive/base"] {
            assert!(request(path, "glitch.droak.sh")?.ends_with("\r\n\r\ndashboard"));
        }
        for target in [
            "/strategies",
            "/strategies/",
            "/strategies/1",
            "/strategies/abc-123/",
            "/strategies?view=backtests",
            "/studies/",
            "/run/1",
            "/data/quality",
            "/data/live-sources",
            "/markets",
            "/markets/news",
            "/markets/companies",
            "/markets/ETH-USDC",
            "/markets/ETH-USDC/hyperliquid",
            "/markets/ETH-USDC/captured-pool",
            "/markets/ETH-USDC/captured-pool-secondary",
            "/markets/companies/example-exchange",
            "/containers/glitch-feeds/logs",
            "/containers/glitch-feeds/terminal",
        ] {
            let strategy = request(target, "glitch.droak.sh")?;
            assert!(strategy.starts_with("HTTP/1.1 200"), "{target}");
            assert!(strategy.contains("script-src 'self'"));
            assert!(strategy.ends_with("\r\n\r\ndashboard"));
        }
        for (old, destination) in [
            ("/data/markets", "/markets"),
            (
                "/data/markets/ETH-USDC?window=5m",
                "/markets/ETH-USDC?window=5m",
            ),
            (
                "/data/markets/ETH-USDC/hyperliquid",
                "/markets/ETH-USDC/hyperliquid",
            ),
        ] {
            let response = request(old, "glitch.droak.sh")?;
            assert!(response.starts_with("HTTP/1.1 308"));
            assert!(response.contains(&format!("Location: {destination}\r\n")));
        }
        for (old, destination) in [
            ("/docs", "/"),
            ("/docs/", "/"),
            ("/docs?source=bookmark", "/?source=bookmark"),
            (
                "/docs/reference/operator-cli.html",
                "/reference/operator-cli.html",
            ),
            ("/docs/search.json?version=1", "/search.json?version=1"),
            ("/docs/llms.txt", "/llms.txt"),
        ] {
            let response = request(old, "glitch.droak.sh")?;
            assert!(response.starts_with("HTTP/1.1 307"), "{old}: {response}");
            assert!(response.contains(&format!(
                "Location: https://docs.glitch.trading{destination}\r\n"
            )));
        }
        for target in [
            "/docs-other",
            "/docs//example.net",
            "/docs/%2e%2e/search.json",
        ] {
            assert!(request(target, "glitch.droak.sh")?.starts_with("HTTP/1.1 404"));
        }
        let asset = request("/assets/app-B4A1Cd23.js", "glitch.droak.sh")?;
        assert!(asset.contains("Content-Type: text/javascript"));
        assert!(asset.ends_with("export {};"));
        for target in [
            "/api/unknown",
            "/markets/companies/%2e%2e",
            "/markets/companies/example-exchange/extra",
            "/strategies/1/edit",
            "/strategies/%2e%2e",
            "/studies/unknown",
            "/assets/../index.html",
            "/feeds/%2e%2e",
            "/archive/%2e%2e",
            "/assets/%2e%2e/index.html",
            "/assets/link.js",
            "/assets/missing.js",
        ] {
            assert!(
                request(target, "glitch.droak.sh")?.starts_with("HTTP/1.1 404"),
                "{target}"
            );
        }
        assert!(request("/", "attacker.example")?.starts_with("HTTP/1.1 403"));
        Ok(())
    }
}
