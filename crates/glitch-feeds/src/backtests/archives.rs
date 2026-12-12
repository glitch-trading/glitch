use serde::Serialize;
use serde_json::json;

use super::{Archive, HOUR_MS, Request};
use crate::{
    Result,
    coverage::{AssetClass, Feed, FetcherName},
    freshness::MINUTE_MS,
    http::{Api, Response},
};

const HOUR: i64 = 60;
const DEFAULT_HOURS: i64 = 48;
fn archive(feed: &Feed) -> Result<Option<Archive>> {
    let spot =
        feed.interval_minutes == HOUR && matches!(feed.fetcher, Some(FetcherName::BinanceKlines));
    let path = if spot {
        let (_, directory) =
            crate::binance::declaration(FetcherName::BinanceKlines, &feed.instrument, HOUR)?;
        std::path::Path::new(directory).join(&feed.id)
    } else if let Some(path) = feed.hourly_backtest_archive() {
        path.to_owned()
    } else {
        return Ok(None);
    };
    Ok(Some(Archive {
        path,
        instrument: feed.instrument.clone(),
        spot,
    }))
}

pub(super) fn select(api: &Api, request: &Request) -> Result<Option<Archive>> {
    let id = &request.feed_id;
    if api
        .queue
        .dataset_catalog()?
        .get(id)
        .is_some_and(|entry| entry.hidden)
    {
        return Ok(None);
    }
    let users = api.queue.user_feeds()?;
    let Some(feed) = api.registry.0.get(id).or_else(|| {
        users
            .iter()
            .map(|user| &user.feed)
            .find(|feed| &feed.id == id)
    }) else {
        return Ok(None);
    };
    let Some(archive) = archive(feed)? else {
        return Ok(None);
    };
    if archive.spot
        && !spot_ranges(api, id)?.iter().any(|&(start, end)| {
            start <= request.start / MINUTE_MS && request.end / MINUTE_MS <= end
        })
    {
        return Ok(None);
    }
    Ok(Some(archive))
}

fn spot_ranges(api: &Api, id: &str) -> Result<Vec<(i64, i64)>> {
    Ok(ranges(
        api.queue
            .windows(id)?
            .into_iter()
            .map(|window| (window.start, window.end)),
    ))
}

fn ranges(spans: impl IntoIterator<Item = (i64, i64)>) -> Vec<(i64, i64)> {
    let mut spans: Vec<_> = spans.into_iter().collect();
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
    merged.retain(|(start, end)| end - start >= 2 * HOUR);
    merged
}

#[derive(Serialize)]
struct CatalogEntry<'a> {
    id: &'a str,
    #[serde(rename = "class")]
    asset_class: AssetClass,
    ranges: Vec<[i64; 2]>,
    start: i64,
    end: i64,
}

pub(crate) fn catalog(api: &Api) -> Result<Response> {
    let mut archives = Vec::new();
    let catalog = api.queue.dataset_catalog()?;
    let users = api.queue.user_feeds()?;
    for feed in api
        .registry
        .0
        .values()
        .chain(users.iter().map(|user| &user.feed))
    {
        if catalog.get(&feed.id).is_some_and(|entry| entry.hidden) {
            continue;
        }
        let Some(archive) = archive(feed)? else {
            continue;
        };
        let coverage = if archive.spot {
            spot_ranges(api, &feed.id)?
        } else {
            let Ok(evidence) = feed.read(&api.root) else {
                continue;
            };
            ranges(
                evidence
                    .buckets
                    .into_iter()
                    .map(|minute| (minute, minute + HOUR)),
            )
        };
        let Some(&(start, end)) = coverage
            .iter()
            .rev()
            .find(|(start, end)| end - start >= DEFAULT_HOURS * HOUR)
            .or_else(|| coverage.iter().max_by_key(|(start, end)| end - start))
        else {
            continue;
        };
        archives.push(CatalogEntry {
            id: &feed.id,
            asset_class: feed.asset_class,
            ranges: coverage
                .into_iter()
                .map(|(start, end)| [start * MINUTE_MS, end * MINUTE_MS])
                .collect(),
            start: start.max(end - DEFAULT_HOURS * HOUR) * MINUTE_MS,
            end: end * MINUTE_MS,
        });
    }
    archives.sort_by(|a, b| {
        let key = |entry: &CatalogEntry<'_>| {
            (
                entry.end - entry.start == DEFAULT_HOURS * HOUR_MS,
                entry.end,
            )
        };
        key(b).cmp(&key(a)).then_with(|| a.id.cmp(b.id))
    });
    Ok((200, json!({"archives": archives})))
}
