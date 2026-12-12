mod archives;
pub(crate) mod evidence;
mod performance;

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value, json};

use crate::{
    Queue, Result,
    coverage::valid_id,
    http::{Response, error, now_ms},
    strategies::valid_sha256,
};

const HOUR_MS: i64 = 3_600_000;
const MAX_HOURS: i64 = 512;
const MAX_ACTIVE: i64 = 32;
const MAX_TRIALS: i64 = 4096;
const MAX_LOG_BYTES: usize = 8 * 1024;
pub(crate) const MAX_RESULT_BYTES: usize = 512 * 1024;

pub fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS backtests (
            id INTEGER PRIMARY KEY,
            strategy_id TEXT NOT NULL,
            strategy_sha256 TEXT NOT NULL,
            trial_number INTEGER NOT NULL,
            request TEXT NOT NULL,
            archive TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('queued','running','done','failed','cancelled')),
            cancel_requested INTEGER NOT NULL DEFAULT 0,
            error TEXT,
            log TEXT NOT NULL DEFAULT '',
            data_sha256 TEXT,
            result TEXT,
            UNIQUE(strategy_id, trial_number),
            FOREIGN KEY (strategy_id, strategy_sha256)
                REFERENCES strategy_versions(strategy_id, sha256)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS backtests_state ON backtests(state, id);
         CREATE INDEX IF NOT EXISTS backtests_strategy ON backtests(strategy_id, id DESC);",
    )?;
    drop_mock_column(db)?;
    evidence::initialize(db)?;
    db.execute_batch(
        "UPDATE backtests SET evidence_interrupted=1, state=CASE WHEN cancel_requested THEN 'cancelled' ELSE 'failed' END,
            error=CASE WHEN cancel_requested THEN NULL ELSE 'worker interrupted' END
            WHERE state='running';",
    )?;
    Ok(())
}

fn drop_mock_column(db: &Connection) -> Result<()> {
    let present: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('backtests') WHERE name='mock')",
        [],
        |row| row.get(0),
    )?;
    if !present {
        return Ok(());
    }
    let mock_rows: i64 = db.query_row(
        "SELECT count(*) FROM backtests WHERE mock != 0",
        [],
        |row| row.get(0),
    )?;
    if mock_rows != 0 {
        return Err(format!(
            "jobs database holds {mock_rows} mock backtests; use a fresh database"
        )
        .into());
    }
    db.execute_batch("ALTER TABLE backtests DROP COLUMN mock;")?;
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub version: String,
    pub feed_id: String,
    pub start: i64,
    pub end: i64,
    pub fee_bps: Number,
    pub params: Value,
}

impl Request {
    fn valid(&self, now: i64) -> bool {
        valid_sha256(&self.version)
            && valid_id(&self.feed_id)
            && self.start >= 0
            && self.end <= now
            && self.end > self.start
            && self.end - self.start >= 2 * HOUR_MS
            && self.start % HOUR_MS == 0
            && self.end % HOUR_MS == 0
            && self.end - self.start <= MAX_HOURS * HOUR_MS
            && self
                .fee_bps
                .as_f64()
                .is_some_and(|fee| (0.0..10_000.0).contains(&fee))
            && (self.params.is_object() || self.params.is_null())
            && self.params.to_string().len() <= 4096
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Archive {
    pub path: PathBuf,
    pub instrument: String,
    #[serde(default)]
    pub spot: bool,
}

pub(crate) trait ArchiveSelector {
    fn select(&self, request: &Request) -> Result<Option<Archive>>;
}

impl ArchiveSelector for crate::http::Api {
    fn select(&self, request: &Request) -> Result<Option<Archive>> {
        archives::select(self, request)
    }
}

pub(crate) use archives::catalog;

pub(crate) trait Runner {
    fn run(&self, work: Work<'_>) -> Outcome;
}

pub(crate) struct Work<'a> {
    pub archive_root: &'a Path,
    pub archive: Archive,
    pub source: String,
    pub request: Request,
    pub check_cancel: &'a dyn Fn() -> Result<bool>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Summary {
    pub net_return: Number,
    pub max_drawdown: Number,
    pub trades: u64,
    pub sharpe: Option<Number>,
    #[serde(skip_deserializing)]
    pub metrics: Vec<performance::Metric>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Point {
    pub t: i64,
    pub v: Number,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Metrics {
    pub summary: Summary,
    pub equity: Vec<Point>,
    pub drawdown: Vec<Point>,
    pub fills: Vec<Value>,
    #[serde(skip_serializing)]
    pub closed_pnl: Vec<Number>,
}

pub(crate) struct Outcome {
    pub data_sha256: Option<String>,
    pub log: String,
    pub result: std::result::Result<Metrics, String>,
}

pub fn enqueue(
    queue: &Queue,
    strategy_id: &str,
    body: &[u8],
    selector: &impl ArchiveSelector,
) -> Result<Response> {
    let Ok(request) = serde_json::from_slice::<Request>(body) else {
        return Ok(error(400, "invalid backtest request"));
    };
    if !request.valid(now_ms()?) {
        return Ok(error(
            400,
            "invalid version, UTC range (2 to 512 whole hours), fee or params",
        ));
    }
    let Some(archive) = selector.select(&request)? else {
        return Ok(error(404, "unknown hourly candle archive"));
    };
    let db = queue.db()?;
    let available: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM strategies JOIN strategy_versions ON id=strategy_id
         WHERE id=?1 AND deleted=0 AND sha256=?2)",
        params![strategy_id, request.version],
        |row| row.get(0),
    )?;
    if !available {
        return Ok(error(404, "unknown strategy or version"));
    }
    let full: bool = db.query_row(
        "SELECT (SELECT count(*) FROM backtests WHERE state IN ('queued','running')) >= ?1
             OR (SELECT count(*) FROM backtests) >= ?2",
        params![MAX_ACTIVE, MAX_TRIALS],
        |row| row.get(0),
    )?;
    if full {
        return Ok(error(
            409,
            "backtest queue or trial storage capacity reached",
        ));
    }
    let id: i64 = db.query_row(
        "INSERT INTO backtests (strategy_id, strategy_sha256, trial_number, request, archive, state, attempt_nonce)
         VALUES (?1, ?2, (SELECT coalesce(max(id),0)+1 FROM backtests),
                 ?3, ?4, 'queued', lower(hex(randomblob(16)))) RETURNING id",
        params![strategy_id, request.version, serde_json::to_string(&request)?,
            serde_json::to_string(&archive)?],
        |row| row.get(0),
    )?;
    if let Err(error) = queue.sync_evidence(&db) {
        eprintln!("backtest evidence pending: {error}");
    }
    Ok((202, json!({"backtest_id": id})))
}

pub fn work_one(queue: &Queue, root: &Path, runner: &impl Runner) -> Result<bool> {
    let db = queue.db()?;
    let next = db
        .query_row(
            "SELECT id FROM backtests WHERE state='queued' ORDER BY id LIMIT 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    let Some(next) = next else {
        queue.sync_evidence(&db)?;
        return Ok(false);
    };
    db.execute(
        "UPDATE backtests SET claim_nonce=coalesce(claim_nonce, lower(hex(randomblob(16)))) WHERE id=?1 AND state='queued'",
        [next],
    )?;
    queue.sync_backtest(&db, Some(next))?;
    let claimed = db.query_row(
        "UPDATE backtests SET state='running'
         WHERE id=?1 AND state='queued'
         RETURNING id, request, archive, (SELECT source FROM strategy_sources WHERE sha256=strategy_sha256)",
        [next],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?)),
    ).optional()?;
    drop(db);
    let Some((id, request, archive, source)) = claimed else {
        return Ok(true);
    };
    let check_cancel = || {
        Ok(queue.db()?.query_row(
            "SELECT cancel_requested FROM backtests WHERE id=?1",
            [id],
            |row| row.get(0),
        )?)
    };
    let outcome = match (
        serde_json::from_str(&request),
        serde_json::from_str(&archive),
    ) {
        (Ok(request), Ok(archive)) => runner.run(Work {
            archive_root: root,
            request,
            archive,
            source,
            check_cancel: &check_cancel,
        }),
        _ => Outcome {
            data_sha256: None,
            log: String::new(),
            result: Err("invalid persisted backtest input".into()),
        },
    };
    finish(queue, id, outcome)?;
    Ok(true)
}

fn finish(queue: &Queue, id: i64, outcome: Outcome) -> Result<()> {
    let data_sha256 = outcome.data_sha256.filter(|value| valid_sha256(value));
    let log = bounded(outcome.log);
    let result = outcome.result.and_then(|mut metrics| {
        if data_sha256.is_none() {
            return Err("runner did not supply a valid data hash".into());
        }
        metrics.summary.metrics = performance::calculate(&metrics);
        let serialized = serde_json::to_string(&metrics).map_err(|_| "invalid runner output")?;
        if serialized.len() > MAX_RESULT_BYTES {
            return Err("runner output exceeds storage limit".into());
        }
        Ok(serialized)
    });
    let (result, failure) = match result {
        Ok(result) => (Some(result), None),
        Err(failure) => (None, Some(bounded(failure))),
    };
    let db = queue.db()?;
    db.execute(
        "UPDATE backtests SET
            state=CASE WHEN cancel_requested THEN 'cancelled' WHEN ?2 IS NULL THEN 'failed' ELSE 'done' END,
            error=CASE WHEN cancel_requested THEN NULL ELSE ?3 END,
            log=?4, data_sha256=?5, result=CASE WHEN cancel_requested THEN NULL ELSE ?2 END
         WHERE id=?1 AND state='running'",
        params![id, result, failure, log, data_sha256],
    )?;
    queue.sync_evidence(&db)
}

fn bounded(mut text: String) -> String {
    text.truncate(text.floor_char_boundary(MAX_LOG_BYTES.min(text.len())));
    text
}

pub fn route(
    queue: &Queue,
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
) -> Result<Response> {
    if path == "/api/backtests" {
        return if method == "GET" {
            list(queue, query)
        } else {
            Ok(error(405, "method not allowed"))
        };
    }
    if query.is_empty()
        && let Some(id) = path
            .strip_prefix("/api/backtests/")
            .and_then(|tail| tail.strip_suffix("/notes"))
            .and_then(positive_id)
    {
        return crate::research_notes::notes(queue, method, id, body);
    }
    if !query.is_empty() || !body.is_empty() {
        return Ok(error(400, "unexpected query or body"));
    }
    let Some(tail) = path.strip_prefix("/api/backtests/") else {
        return Ok(error(404, "unknown route"));
    };
    let (token, cancel) = tail
        .strip_suffix("/cancel")
        .map_or((tail, false), |id| (id, true));
    let Some(id) = positive_id(token) else {
        return Ok(error(404, "unknown backtest"));
    };
    match (method, cancel) {
        ("GET", false) => detail(queue, id),
        ("POST", true) => cancel_run(queue, id),
        _ => Ok(error(405, "method not allowed")),
    }
}

pub(crate) fn positive_id(token: &str) -> Option<i64> {
    token
        .bytes()
        .all(|c| c.is_ascii_digit())
        .then(|| token.parse::<i64>().ok())
        .flatten()
        .filter(|id| *id > 0)
}

fn cancel_run(queue: &Queue, id: i64) -> Result<Response> {
    let db = queue.db()?;
    db.execute(
        "UPDATE backtests SET state=CASE WHEN state='queued' THEN 'cancelled' ELSE state END,
            claim_nonce=CASE WHEN state='queued' THEN NULL ELSE claim_nonce END,
            cancel_requested=1 WHERE id=?1 AND state IN ('queued','running','cancelled')",
        [id],
    )?;
    queue.sync_evidence(&db)?;
    let state: Option<String> = db
        .query_row("SELECT state FROM backtests WHERE id=?1", [id], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(match state.as_deref() {
        Some("cancelled") => (200, json!({"cancelled": true})),
        Some("running") => (202, json!({"cancel_requested": true})),
        Some(_) => error(409, "backtest has already finished or was refused"),
        _ => error(404, "unknown backtest"),
    })
}

const METADATA: &str = "id, strategy_id, state, strategy_sha256, data_sha256,
    coalesce((SELECT s.trial_number FROM backtest_evidence_sync s WHERE s.id=backtests.id), id),
    error, cancel_requested, json_extract(request, '$.feed_id')";

fn metadata(row: &Row<'_>) -> rusqlite::Result<Value> {
    let state: String = row.get(2)?;
    Ok(json!({
        "backtest_id": row.get::<_, i64>(0)?, "strategy_id": row.get::<_, String>(1)?,
        "live_eligible": false, "state": state,
        "strategy_sha256": row.get::<_, String>(3)?, "data_sha256": row.get::<_, Option<String>>(4)?,
        "trial_number": row.get::<_, i64>(5)?, "error": row.get::<_, Option<String>>(6)?,
        "cancel_requested": state == "running" && row.get::<_, bool>(7)?,
        "feed_id": row.get::<_, String>(8)?,
    }))
}

fn detail(queue: &Queue, id: i64) -> Result<Response> {
    let db = queue.db()?;
    let record = db
        .query_row(
            &format!("SELECT {METADATA}, log, result, request FROM backtests WHERE id=?1"),
            [id],
            |row| {
                Ok((
                    metadata(row)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, String>(11)?,
                ))
            },
        )
        .optional()?;
    let Some((mut entry, log, result, request)) = record else {
        return Ok(error(404, "unknown backtest"));
    };
    let result: Value = result
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or(Value::Null);
    let fields = entry.as_object_mut().ok_or("invalid backtest metadata")?;
    drop(fields.insert("request".into(), serde_json::from_str(&request)?));
    drop(fields.insert(
        "summary".into(),
        result.get("summary").cloned().unwrap_or(Value::Null),
    ));
    for field in ["equity", "drawdown", "fills"] {
        drop(fields.insert(
            field.into(),
            result.get(field).cloned().unwrap_or_else(|| json!([])),
        ));
    }
    drop(fields.insert("log".into(), json!(log)));
    Ok((200, entry))
}

fn list(queue: &Queue, query: &str) -> Result<Response> {
    let mut strategy = None;
    let mut before = None;
    for pair in query.split('&').filter(|_| !query.is_empty()) {
        match pair.split_once('=') {
            Some(("strategy_id", id)) if strategy.is_none() && valid_id(id) => strategy = Some(id),
            Some(("before", id)) if before.is_none() => {
                let Some(id) = positive_id(id) else {
                    return Ok(error(400, "invalid before cursor"));
                };
                before = Some(id);
            }
            _ => {
                return Ok(error(
                    400,
                    "expected optional strategy_id and before cursor",
                ));
            }
        }
    }
    let db = queue.db()?;
    let mut stmt = db.prepare(&format!(
        "SELECT {METADATA}, json_extract(result, '$.summary') FROM backtests
         WHERE (?1 IS NULL OR strategy_id=?1) AND (?2 IS NULL OR id<?2)
         ORDER BY id DESC LIMIT 51"
    ))?;
    let mut entries = stmt
        .query_map(params![strategy, before], |row| {
            Ok((metadata(row)?, row.get::<_, Option<String>>(9)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next_before = if entries.len() > 50 {
        drop(entries.pop());
        entries
            .last()
            .and_then(|(entry, _)| entry.get("backtest_id"))
            .and_then(Value::as_i64)
    } else {
        None
    };
    let entries = entries
        .into_iter()
        .map(|(mut entry, summary)| {
            let fields = entry.as_object_mut().ok_or("invalid backtest metadata")?;
            let summary = summary
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or(Value::Null);
            drop(fields.insert("summary".into(), summary));
            Ok(entry)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((
        200,
        json!({"backtests": entries, "next_before": next_before}),
    ))
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::{coverage::Registry, http::Api, sandbox_runner::SandboxRunner, strategies::sha256};

    fn api(queue: Queue) -> Result<Api> {
        Ok(Api {
            registry: Registry::parse(include_str!("../../../config/data-feeds.toml"))?,
            root: PathBuf::from("fixture-archive"),
            queue,
            min_free_bytes: 0,
            markets: None,
            live_sources: None,
            news: None,
        })
    }

    fn send(
        api: &Api,
        method: &str,
        path: &str,
        body: Option<Value>,
        same_origin: bool,
    ) -> Response {
        let body = body.map_or_else(String::new, |value| value.to_string());
        let origin = if same_origin {
            "http://localhost:8080"
        } else {
            "https://other.invalid"
        };
        let header = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost:8080\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}",
            body.len()
        );
        api.respond(&header, body.as_bytes(), "localhost:8080")
    }

    #[test]
    fn synced_spot_feed_lists_only_contiguous_hourly_ranges() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut api = api(Queue::new(Connection::open_in_memory()?)?)?;
        api.root = root.path().to_owned();
        let (_, connectors) = send(&api, "GET", "/api/connectors", None, true);
        let spot = connectors["connectors"]
            .as_array()
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|entry| entry["kind"] == "binance_klines")
            })
            .ok_or("missing spot connector")?;
        let id = "user-spot-hourly";
        assert_eq!(
            send(
                &api,
                "POST",
                "/api/feeds",
                Some(json!({
                    "id": id, "connector": spot["kind"], "instrument": "BTCUSDT",
                    "interval_minutes": 60, "start": "2025-01-01",
                    "terms_acceptance": spot["terms_notice"]["version"],
                })),
                true
            )
            .0,
            201
        );
        let catalog = || send(&api, "GET", "/api/backtests/archives", None, true).1;
        assert_eq!(catalog()["archives"], json!([]));
        assert_eq!(
            send(
                &api,
                "POST",
                &format!("/api/feeds/{id}/sync"),
                Some(json!({"period": "2025-01-01..2025-01-03"})),
                true
            )
            .0,
            202
        );
        let start = 1_735_689_600_000;
        let day = 24 * HOUR_MS;
        assert!(api.run_next_checked(
            |_| Err(crate::CollectError::InvalidCoinbaseRequest),
            |unit, _, _| match unit.period() {
                "2025-01-02" => Err("fixture gap".into()),
                "2025-01-03" => Ok(vec![glitch_collect::binance::CandleWindow {
                    from_rest: false,
                    start_ms: u64::try_from(start + 2 * day)?,
                    end_ms: u64::try_from(start + 3 * day)?,
                    retrieved_at_ms: u64::try_from(start + 3 * day)?,
                    source_rtt_ms: 0,
                }]),
                _ => Err("unexpected collection day".into()),
            },
            crate::Remote::unavailable("fixture is offline"),
            || Ok(()),
        )?);
        assert_eq!(catalog()["archives"][0]["id"], id);
        assert_eq!(
            catalog()["archives"][0]["ranges"],
            json!([[start + 2 * day, start + 3 * day]])
        );
        let (_, strategy) = send(
            &api,
            "POST",
            "/api/strategies",
            Some(json!({"name": "Spot replay", "source": "# fixture"})),
            true,
        );
        let path = format!(
            "/api/strategies/{}/backtests",
            strategy["id"].as_str().ok_or("missing strategy")?
        );
        let run = |start, end| {
            send(
                &api,
                "POST",
                &path,
                Some(json!({
                    "version": strategy["version"], "feed_id": id, "start": start, "end": end,
                    "fee_bps": 4.5, "params": null,
                })),
                true,
            )
            .0
        };
        assert_eq!(run(start + day, start + 3 * day), 404);
        assert_eq!(run(start + 2 * day, start + 3 * day), 202);
        Ok(())
    }

    #[test]
    fn research_drafts_and_notes_use_the_write_guard_and_preserve_runs() -> Result<()> {
        let api = api(Queue::new(Connection::open_in_memory()?)?)?;
        let ideas = "/api/strategies/ideas";
        let draft = json!({
            "hypothesis": "Breakouts persist",
            "rationale": "Momentum",
            "failure_mode": "Costs exceed the edge"
        });
        assert_eq!(send(&api, "POST", ideas, Some(draft.clone()), false).0, 403);
        assert_eq!(send(&api, "GET", ideas, None, true).1["ideas"], json!([]));
        let (status, created) = send(&api, "POST", ideas, Some(draft), true);
        assert_eq!(status, 201);
        let draft_id = created["id"].as_str().ok_or("missing draft ID")?;
        let path = format!("{ideas}/{draft_id}");
        let edit = json!({
            "revision": 1,
            "hypothesis": "Breakouts persist after fees",
            "rationale": "Momentum",
            "failure_mode": "Costs exceed the edge"
        });
        assert_eq!(send(&api, "PUT", &path, Some(edit.clone()), false).0, 403);
        assert_eq!(send(&api, "PUT", &path, Some(edit.clone()), true).0, 200);
        assert_eq!(send(&api, "PUT", &path, Some(edit), true).0, 409);
        let (_, list) = send(&api, "GET", ideas, None, true);
        assert_eq!(list["ideas"][0]["revision"], 2);
        assert_eq!(
            list["ideas"][0]["hypothesis"],
            "Breakouts persist after fees"
        );

        let note = json!({"body": "Check outlier fills"});
        assert_eq!(
            send(
                &api,
                "POST",
                "/api/backtests/999/notes",
                Some(note.clone()),
                true
            )
            .0,
            404
        );
        let (_, template) = send(&api, "GET", "/api/strategies/breakout", None, true);
        let id = queue_trial(&api, "breakout", &template["version"])?;
        let run = format!("/api/backtests/{id}");
        let notes = format!("{run}/notes");
        let before = send(&api, "GET", &run, None, true);
        assert_eq!(send(&api, "POST", &notes, Some(note.clone()), false).0, 403);
        assert_eq!(
            send(
                &api,
                "POST",
                &notes,
                Some(json!({"body": " ", "overwrite": true})),
                true
            )
            .0,
            400
        );
        assert_eq!(send(&api, "GET", &notes, None, true).1["notes"], json!([]));
        assert_eq!(send(&api, "POST", &notes, Some(note), true).0, 201);
        assert_eq!(
            send(
                &api,
                "POST",
                &notes,
                Some(json!({"body": "Correction: check archive gaps"})),
                true
            )
            .0,
            201
        );
        assert_eq!(send(&api, "DELETE", &notes, None, true).0, 405);
        let (_, result) = send(&api, "GET", &notes, None, true);
        assert_eq!(result["notes"][0]["body"], "Correction: check archive gaps");
        assert_eq!(result["notes"][1]["body"], "Check outlier fills");
        assert_eq!(send(&api, "GET", &run, None, true), before);
        Ok(())
    }

    fn request(version: &Value, id: &str) -> Value {
        json!({"version": version, "feed_id": id, "start": HOUR_MS,
               "end": 3 * HOUR_MS, "fee_bps": 4.5, "params": {"lookback": 24}})
    }

    fn queue_trial(api: &Api, id: &str, version: &Value) -> Result<i64> {
        let (code, entry) = send(
            api,
            "POST",
            &format!("/api/strategies/{id}/backtests"),
            Some(request(version, "hl-btc-1h")),
            true,
        );
        assert_eq!(code, 202, "{entry}");
        entry["backtest_id"]
            .as_i64()
            .ok_or_else(|| "missing backtest ID".into())
    }

    struct FixtureRunner<'a> {
        queue: &'a Queue,
        cancel: Option<i64>,
    }

    impl Runner for FixtureRunner<'_> {
        fn run(&self, work: Work<'_>) -> Outcome {
            assert_eq!(work.source, "# original");
            assert_eq!(work.archive_root, Path::new("fixture-archive"));
            assert_eq!(work.request.feed_id, "hl-btc-1h");
            assert_eq!(
                work.archive.path,
                Path::new("datasets/btc-initial-4800h.json")
            );
            assert!(matches!((work.check_cancel)(), Ok(false)));
            if let Some(id) = self.cancel {
                assert!(matches!(cancel_run(self.queue, id), Ok((202, _))));
                assert!(matches!((work.check_cancel)(), Ok(true)));
            }
            Outcome {
                data_sha256: Some(sha256(b"fixture data")),
                log: "fixture runner".into(),
                result: Ok(Metrics {
                    summary: Summary {
                        net_return: Number::from(0),
                        max_drawdown: Number::from(0),
                        trades: 0,
                        sharpe: None,
                        metrics: Vec::new(),
                    },
                    equity: vec![Point {
                        t: HOUR_MS,
                        v: Number::from(1),
                    }],
                    drawdown: Vec::new(),
                    fills: Vec::new(),
                    closed_pnl: Vec::new(),
                }),
            }
        }
    }

    #[test]
    fn strategy_versions_and_backtest_lifecycle() -> Result<()> {
        let api = api(Queue::new(Connection::open_in_memory()?)?)?;
        let (_, templates) = send(&api, "GET", "/api/strategies", None, true);
        assert_eq!(templates["strategies"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            send(&api, "DELETE", "/api/strategies/breakout", None, true).0,
            409
        );
        let create = json!({"name": "Example", "source": "# original"});
        assert_eq!(
            send(&api, "POST", "/api/strategies", Some(create.clone()), false).0,
            403
        );
        let (code, first) = send(&api, "POST", "/api/strategies", Some(create), true);
        assert_eq!(code, 201);
        let id = first["id"].as_str().ok_or("missing strategy ID")?;
        assert_eq!(first["version"], sha256(b"# original"));
        let strategy_path = format!("/api/strategies/{id}");
        let (code, updated) = send(
            &api,
            "PUT",
            &strategy_path,
            Some(json!({"source": "# revision"})),
            true,
        );
        assert_eq!(code, 200);
        assert_ne!(updated["version"], first["version"]);
        assert_eq!(updated["versions"].as_array().map(Vec::len), Some(2));
        let (_, unchanged) = send(
            &api,
            "PUT",
            &strategy_path,
            Some(json!({"source": "# revision"})),
            true,
        );
        assert_eq!(unchanged, updated);

        let enqueue_path = format!("{strategy_path}/backtests");
        let mut bad = request(&first["version"], "hl-btc-1h");
        bad["end"] = json!(2 * HOUR_MS + 1);
        assert_eq!(send(&api, "POST", &enqueue_path, Some(bad), true).0, 400);
        let non_hourly = request(&first["version"], "hl-btc-5m");
        assert_eq!(
            send(&api, "POST", &enqueue_path, Some(non_hourly), true).0,
            404
        );
        let live = request(&first["version"], "cb-btc-1m");
        assert_eq!(send(&api, "POST", &enqueue_path, Some(live), true).0, 404);

        let success = queue_trial(&api, id, &first["version"])?;
        let failed = queue_trial(&api, id, &first["version"])?;
        let running_cancel = queue_trial(&api, id, &first["version"])?;
        let queued_cancel = queue_trial(&api, id, &first["version"])?;
        assert_eq!(send(&api, "DELETE", &strategy_path, None, true).0, 200);
        assert_eq!(send(&api, "GET", &strategy_path, None, true).0, 404);
        let deleted_input = request(&first["version"], "hl-btc-1h");
        assert_eq!(
            send(&api, "POST", &enqueue_path, Some(deleted_input), true).0,
            404
        );
        assert_eq!(
            send(
                &api,
                "POST",
                &format!("/api/backtests/{queued_cancel}/cancel"),
                None,
                true
            )
            .0,
            200
        );
        assert!(work_one(
            &api.queue,
            &api.root,
            &FixtureRunner {
                queue: &api.queue,
                cancel: None
            }
        )?);
        assert!(work_one(&api.queue, &api.root, &SandboxRunner(None))?);
        assert!(work_one(
            &api.queue,
            &api.root,
            &FixtureRunner {
                queue: &api.queue,
                cancel: Some(running_cancel)
            }
        )?);
        assert!(!work_one(&api.queue, &api.root, &SandboxRunner(None))?);
        for (index, (run, state)) in [
            (success, "done"),
            (failed, "failed"),
            (running_cancel, "cancelled"),
            (queued_cancel, "cancelled"),
        ]
        .into_iter()
        .enumerate()
        {
            let (code, entry) = send(&api, "GET", &format!("/api/backtests/{run}"), None, true);
            assert_eq!(code, 200);
            assert_eq!(entry["state"], state);
            assert_eq!(entry["trial_number"], index + 1);
            assert_eq!(entry["live_eligible"], false);
            assert_eq!(entry["strategy_sha256"], first["version"]);
            if run == success {
                assert_eq!(entry["summary"]["trades"], 0);
                let metrics = entry["summary"]["metrics"]
                    .as_array()
                    .ok_or("missing metrics")?;
                assert_eq!(metrics.len(), 8);
                assert!(metrics.iter().all(|metric| metric["value"].is_null()
                    && metric["score"].is_null()
                    && metric["reason"].is_string()));
                assert!(entry.get("closed_pnl").is_none());
                assert_eq!(entry["equity"], json!([{"t": HOUR_MS, "v": 1}]));
                assert_eq!(entry["data_sha256"], sha256(b"fixture data"));
            } else {
                if run == failed {
                    assert_eq!(
                        entry["error"],
                        "sandbox supervisor unavailable: configure absolute GLITCH_BACKTEST_PYTHON"
                    );
                }
                assert!(entry["summary"].is_null());
            }
        }
        let (_, history) = send(
            &api,
            "GET",
            &format!("/api/backtests?strategy_id={id}&before={queued_cancel}"),
            None,
            true,
        );
        assert_eq!(history["backtests"].as_array().map(Vec::len), Some(3));
        assert_eq!(
            history["backtests"][2]["summary"]["metrics"]
                .as_array()
                .map(Vec::len),
            Some(8)
        );
        Ok(())
    }

    #[test]
    fn admission_caps_and_version_ownership() -> Result<()> {
        let api = api(Queue::new(Connection::open_in_memory()?)?)?;
        let (_, template) = send(&api, "GET", "/api/strategies/breakout", None, true);
        let version = &template["version"];
        let (code, _) = send(
            &api,
            "PUT",
            "/api/strategies/breakout",
            Some(json!({"source": "# edit"})),
            true,
        );
        assert_eq!(code, 409);
        let (code, _) = send(
            &api,
            "POST",
            "/api/strategies",
            Some(json!({"name": "Too large", "source": "a".repeat(8193)})),
            true,
        );
        assert_eq!(code, 400);
        let (code, draft) = send(
            &api,
            "POST",
            "/api/strategies",
            Some(json!({"name": "Large draft", "source": "a".repeat(8192)})),
            true,
        );
        assert_eq!(code, 201);
        let id = draft["id"].as_str().ok_or("missing draft ID")?;
        let (code, _) = send(
            &api,
            "POST",
            &format!("/api/strategies/{id}/backtests"),
            Some(request(version, "hl-btc-1h")),
            true,
        );
        assert_eq!(code, 404);
        let first = queue_trial(&api, "breakout", version)?;
        for _ in 1..MAX_ACTIVE {
            queue_trial(&api, "breakout", version)?;
        }
        let (code, _) = send(
            &api,
            "POST",
            "/api/strategies/breakout/backtests",
            Some(request(version, "hl-btc-1h")),
            true,
        );
        assert_eq!(code, 409);
        assert_eq!(cancel_run(&api.queue, first)?.0, 200);
        let accepted = queue_trial(&api, "breakout", version)?;
        assert_eq!(
            detail(&api.queue, accepted)?.1["trial_number"],
            MAX_ACTIVE + 1
        );
        Ok(())
    }

    #[test]
    fn trial_number_is_global_across_drafts() -> Result<()> {
        let api = api(Queue::new(Connection::open_in_memory()?)?)?;
        for (number, name) in [(1, "First"), (2, "Second")] {
            let (code, draft) = send(
                &api,
                "POST",
                "/api/strategies",
                Some(json!({"name": name, "source": "# same immutable source"})),
                true,
            );
            assert_eq!(code, 201);
            let id = draft["id"].as_str().ok_or("missing strategy ID")?;
            let trial = queue_trial(&api, id, &draft["version"])?;
            assert_eq!(detail(&api.queue, trial)?.1["trial_number"], number);
        }
        Ok(())
    }

    #[test]
    fn strategy_api_exposes_explicit_research_links_without_rewriting_history() -> Result<()> {
        use glitch_lab::registry_command;
        use glitch_store::{Registry as EvidenceRegistry, Table};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("registry.sqlite3");
        let registry = EvidenceRegistry::open_rw(&path)?;
        let run = registry.append(Table::Runs, 1, &json!({"summary": "legacy run"}))?;
        let inspection = registry.append(
            Table::Inspections,
            2,
            &json!({"observation": "legacy inspection"}),
        )?;
        let idea = registry.append(Table::LedgerEntries, 3, &json!({
            "declaration_sha256": "frozen",
            "event": {
                "event": "idea_written", "inputs": {}, "n_trials_to_date": 0,
                "idea": {"id": "idea-a", "run": "cohort", "hypothesis": "test", "rationale": "reason", "failure_mode": "failure"}
            },
        }))?;
        let gate = registry.append(
            Table::LedgerEntries,
            4,
            &json!({
                "declaration_sha256": "frozen",
                "event": {"event": "gate_started", "n_trials_to_date": 1},
            }),
        )?;
        let frozen = registry
            .get(Table::LedgerEntries, idea)?
            .ok_or("missing idea")?;

        let link = |id: i64, kind: &str| -> Result<()> {
            let args = [
                id.to_string(),
                "--kind".into(),
                kind.into(),
                "--strategy".into(),
                "breakout".into(),
                "--home".into(),
                dir.path().display().to_string(),
                "--json".into(),
            ];
            let result = registry_command::dispatch("link-strategy", &args)
                .ok_or("missing link-strategy command")?
                .map_err(|error| error.to_string())?;
            assert_eq!(serde_json::from_str::<Value>(&result)?["status"], "linked");
            Ok(())
        };
        link(run, "run")?;
        link(inspection, "inspection")?;
        link(idea, "ledger")?;
        link(gate, "ledger")?;
        assert!(link(run + 1, "run").is_err());
        assert_eq!(registry.records(Table::Artifacts)?.len(), 3);

        let queue = Queue::open(
            Connection::open_in_memory()?,
            Some(EvidenceRegistry::open_rw(&path)?),
        )?;
        let api = api(queue)?;
        let (status, evidence) = send(&api, "GET", "/api/strategies/breakout/evidence", None, true);
        assert_eq!(status, 200);
        assert_eq!(evidence["n_trials_to_date"], 1);
        assert_eq!(evidence["runs"][0]["run"]["summary"], "legacy run");
        assert_eq!(evidence["ideas"][0]["idea"]["id"], "idea-a");
        assert_eq!(evidence["ledger"][0]["payload_json"], frozen.payload_json);
        assert_eq!(
            evidence["ledger"][0]["payload_sha256"],
            frozen.payload_sha256
        );
        assert_eq!(evidence["ledger"].as_array().map(Vec::len), Some(2));
        let stored = registry
            .get(Table::Inspections, inspection)?
            .ok_or("missing inspection")?;
        assert_eq!(
            evidence["inspections"][0]["payload_sha256"],
            stored.payload_sha256
        );
        let (status, runs) = send(&api, "GET", "/api/strategies/breakout/runs", None, true);
        assert_eq!(status, 200);
        assert_eq!(runs["runs"], evidence["runs"]);
        let (status, other) = send(&api, "GET", "/api/strategies/funding/evidence", None, true);
        assert_eq!(status, 200);
        for key in ["runs", "ledger", "ideas", "inspections"] {
            assert_eq!(other[key], json!([]));
        }
        assert_eq!(other["n_trials_to_date"], 1);
        registry.verify()?;
        Ok(())
    }

    #[test]
    fn legacy_backfill_and_new_replay_share_lab_trial_numbers() -> Result<()> {
        use glitch_lab::evidence::dashboard;
        use glitch_store::{Registry as EvidenceRegistry, Table};

        let dir = tempfile::tempdir()?;
        let jobs = dir.path().join("jobs.sqlite3");
        let research = dir.path().join("registry.sqlite3");
        let legacy = api(Queue::new(Connection::open(&jobs)?)?)?;
        let (_, draft) = send(
            &legacy,
            "POST",
            "/api/strategies",
            Some(json!({"name": "Research trial", "source": "# original"})),
            true,
        );
        let strategy = draft["id"].as_str().ok_or("missing strategy ID")?;
        let cancelled = queue_trial(&legacy, strategy, &draft["version"])?;
        assert_eq!(cancel_run(&legacy.queue, cancelled)?.0, 200);
        let interrupted = queue_trial(&legacy, strategy, &draft["version"])?;
        legacy.queue.db()?.execute(
            "UPDATE backtests SET state='running' WHERE id=?1",
            [interrupted],
        )?;
        legacy.queue.db()?.execute_batch(
            "DROP TABLE backtest_evidence_sync; DROP TABLE backtest_evidence_source;
             DROP TABLE backtest_evidence_checkpoint; ALTER TABLE backtests DROP COLUMN attempt_nonce;",
        )?;
        drop(legacy);

        let registry = EvidenceRegistry::open_rw(&research)?;
        let existing = registry.append(
            Table::LedgerEntries,
            1,
            &json!({
                "declaration_sha256": "frozen",
                "event": {"event": "gate_started", "n_trials_to_date": 4, "ladder_trials": 3},
            }),
        )?;
        let frozen = registry.get(Table::LedgerEntries, existing)?;
        let open = || {
            Queue::open(
                Connection::open(&jobs)?,
                Some(EvidenceRegistry::open_rw(&research)?),
            )
        };
        let current = api(open()?)?;
        let id = queue_trial(&current, strategy, &draft["version"])?;
        assert_eq!(detail(&current.queue, id)?.1["trial_number"], 7);
        let fixture = FixtureRunner {
            queue: &current.queue,
            cancel: None,
        };
        assert!(work_one(&current.queue, &current.root, &fixture)?);
        assert_eq!(
            send(
                &current,
                "DELETE",
                &format!("/api/strategies/{strategy}"),
                None,
                true
            )
            .0,
            200
        );
        drop(current);

        let restarted = api(open()?)?;
        let (status, evidence) = send(
            &restarted,
            "GET",
            &format!("/api/strategies/{strategy}/evidence"),
            None,
            true,
        );
        assert_eq!(status, 200);
        assert_eq!(evidence["n_trials_to_date"], 7);
        assert_eq!(evidence["ledger"].as_array().map(Vec::len), Some(6));
        let runs = evidence["runs"].as_array().ok_or("missing runs")?;
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0]["outcome"]["state"], "cancelled");
        assert!(runs[1]["outcome"].is_null());
        assert_eq!(runs[2]["outcome"]["state"], "done");
        assert_eq!(runs[2]["outcome"]["data_sha256"], sha256(b"fixture data"));
        assert_eq!(
            runs[2]["run"]["provenance"]["strategy_sha256"],
            draft["version"]
        );
        assert_eq!(dashboard::total_trials(&registry)?, 7);
        assert_eq!(registry.get(Table::LedgerEntries, existing)?, frozen);
        registry.verify()?;

        let published = dir.path().join("published");
        std::fs::create_dir(&published)?;
        let snapshot = published.join("registry.sqlite3");
        EvidenceRegistry::export_snapshot(&research, &snapshot)?;
        glitch_lab::viewer::Viewer::open(&snapshot, None, None)?;
        let viewer_registry = EvidenceRegistry::open_ro(&snapshot)?;
        assert_eq!(dashboard::total_trials(&viewer_registry)?, 7);
        for table in [Table::Runs, Table::RunEvents, Table::LedgerEntries] {
            assert_eq!(viewer_registry.records(table)?, registry.records(table)?);
        }
        Ok(())
    }

    #[test]
    fn large_legacy_import_keeps_acknowledgements_across_restarts() -> Result<()> {
        use glitch_lab::evidence::dashboard::total_trials;
        use glitch_store::Registry as EvidenceRegistry;

        let dir = tempfile::tempdir()?;
        let jobs = dir.path().join("jobs.sqlite3");
        let research = dir.path().join("registry.sqlite3");
        let legacy = api(Queue::new(Connection::open(&jobs)?)?)?;
        let (_, template) = send(&legacy, "GET", "/api/strategies/breakout", None, true);
        let id = queue_trial(&legacy, "breakout", &template["version"])?;
        legacy.queue.db()?.execute(
            "INSERT INTO backtests (id, strategy_id, strategy_sha256, trial_number, request, archive, state)
             SELECT n, strategy_id, strategy_sha256, n, request, archive, 'cancelled'
             FROM (WITH RECURSIVE seq(n) AS (VALUES(2) UNION ALL SELECT n+1 FROM seq WHERE n<2048)
                   SELECT n FROM seq), backtests WHERE id=?1", [id],
        )?;
        drop(legacy);

        let open = || {
            Queue::open(
                Connection::open(&jobs)?,
                Some(EvidenceRegistry::open_rw(&research)?),
            )
        };
        let imported = open()?;
        assert_eq!(total_trials(&*imported.evidence()?)?, 2048);
        imported.db()?.execute_batch(
            "CREATE TRIGGER forbid_ack_delete BEFORE DELETE ON backtest_evidence_sync
                BEGIN SELECT RAISE(ABORT, 'unexpected reimport'); END;
             CREATE TRIGGER forbid_ack_insert BEFORE INSERT ON backtest_evidence_sync
                BEGIN SELECT RAISE(ABORT, 'unexpected reimport'); END;",
        )?;
        drop(imported);

        let restarted = open()?;
        assert_eq!(total_trials(&*restarted.evidence()?)?, 2048);
        restarted
            .db()?
            .execute_batch("DROP TRIGGER forbid_ack_delete; DROP TRIGGER forbid_ack_insert;")?;
        drop(restarted);

        let replacement = dir.path().join("replacement.sqlite3");
        let recovered = Queue::open(
            Connection::open(&jobs)?,
            Some(EvidenceRegistry::open_rw(&replacement)?),
        )?;
        assert_eq!(total_trials(&*recovered.evidence()?)?, 2048);
        Ok(())
    }

    #[test]
    fn restored_jobs_allocate_new_trials_and_reject_mismatched_replays() -> Result<()> {
        use glitch_lab::evidence::dashboard::total_trials;
        use glitch_store::Registry as EvidenceRegistry;

        let dir = tempfile::tempdir()?;
        let jobs = dir.path().join("jobs.sqlite3");
        let backup = dir.path().join("backup.sqlite3");
        let research = dir.path().join("registry.sqlite3");
        let open = |path| {
            Queue::open(
                Connection::open(path)?,
                Some(EvidenceRegistry::open_rw(&research)?),
            )
        };
        let original = api(open(&jobs)?)?;
        let (_, template) = send(&original, "GET", "/api/strategies/breakout", None, true);
        original
            .queue
            .db()?
            .execute("VACUUM INTO ?1", [backup.to_string_lossy().as_ref()])?;
        let prior = queue_trial(&original, "breakout", &template["version"])?;
        let queued_backup = dir.path().join("queued-backup.sqlite3");
        original
            .queue
            .db()?
            .execute("VACUUM INTO ?1", [queued_backup.to_string_lossy().as_ref()])?;
        assert_eq!(cancel_run(&original.queue, prior)?.0, 200);

        let queued_clone = api(open(&queued_backup)?)?;
        let unavailable = crate::sandbox_runner::SandboxRunner(None);
        assert!(work_one(
            &queued_clone.queue,
            &queued_clone.root,
            &unavailable
        )?);
        assert_eq!(detail(&queued_clone.queue, prior)?.1["state"], "failed");
        assert_eq!(cancel_run(&queued_clone.queue, prior)?.0, 409);
        assert!(!work_one(
            &queued_clone.queue,
            &queued_clone.root,
            &unavailable
        )?);
        assert_eq!(total_trials(&*queued_clone.queue.evidence()?)?, 1);

        let restored = api(open(&backup)?)?;
        let reused = queue_trial(&restored, "breakout", &template["version"])?;
        assert_eq!(reused, prior);
        assert_eq!(detail(&restored.queue, reused)?.1["trial_number"], 2);
        assert_eq!(total_trials(&*restored.queue.evidence()?)?, 2);

        restored.queue.db()?.execute(
            "UPDATE backtests SET request=json_set(request, '$.fee_bps', 5) WHERE id=?1",
            [reused],
        )?;
        assert!(work_one(&restored.queue, &restored.root, &unavailable)?);
        assert_eq!(
            detail(&restored.queue, reused)?.1["error"],
            "replay refused: conflicting research trial"
        );
        assert_eq!(cancel_run(&restored.queue, reused)?.0, 409);
        let next = queue_trial(&restored, "breakout", &template["version"])?;
        assert!(work_one(&restored.queue, &restored.root, &unavailable)?);
        assert_eq!(detail(&restored.queue, next)?.1["state"], "failed");
        assert_eq!(total_trials(&*restored.queue.evidence()?)?, 3);
        drop(restored);
        let reopened = open(&backup)?;
        assert!(!work_one(
            &reopened,
            Path::new("fixture-archive"),
            &unavailable
        )?);
        Ok(())
    }

    #[test]
    fn restored_running_rows_cannot_finish_the_original_claim() -> Result<()> {
        use glitch_lab::evidence::dashboard;
        use glitch_store::{Registry as EvidenceRegistry, Table};

        let dir = tempfile::tempdir()?;
        let jobs = dir.path().join("jobs.sqlite3");
        let research = dir.path().join("registry.sqlite3");
        let open = |path| {
            Queue::open(
                Connection::open(path)?,
                Some(EvidenceRegistry::open_rw(&research)?),
            )
        };
        let original = api(open(&jobs)?)?;
        let (_, template) = send(&original, "GET", "/api/strategies/breakout", None, true);
        let id = queue_trial(&original, "breakout", &template["version"])?;
        let during_claim = dir.path().join("during-claim.sqlite3");
        let during_run = dir.path().join("during-run.sqlite3");
        let after_run = dir.path().join("restore-after-run.sqlite3");
        {
            let db = original.queue.db()?;
            db.execute(
                "UPDATE backtests SET claim_nonce='test-owner' WHERE id=?1",
                [id],
            )?;
            original.queue.sync_backtest(&db, Some(id))?;
            db.execute("VACUUM INTO ?1", [during_claim.to_string_lossy().as_ref()])?;
            db.execute("UPDATE backtests SET state='running' WHERE id=?1", [id])?;
            for backup in [&during_run, &after_run] {
                db.execute("VACUUM INTO ?1", [backup.to_string_lossy().as_ref()])?;
            }
        }

        let registry = EvidenceRegistry::open_rw(&research)?;
        let frozen = registry.records(Table::LedgerEntries)?;
        let clone = open(&during_run)?;
        assert_eq!(detail(&clone, id)?.1["state"], "failed");
        assert_eq!(registry.records(Table::LedgerEntries)?, frozen);
        drop(clone);

        finish(
            &original.queue,
            id,
            Outcome {
                data_sha256: Some(sha256(b"original data")),
                log: String::new(),
                result: Ok(Metrics {
                    summary: Summary {
                        net_return: Number::from(0),
                        max_drawdown: Number::from(0),
                        trades: 0,
                        sharpe: None,
                        metrics: Vec::new(),
                    },
                    equity: Vec::new(),
                    drawdown: Vec::new(),
                    fills: Vec::new(),
                    closed_pnl: Vec::new(),
                }),
            },
        )?;
        drop(original);
        let completed = registry.records(Table::LedgerEntries)?;
        assert!(
            completed
                .iter()
                .any(|row| row.payload_json.contains(&sha256(b"original data")))
        );
        let original = open(&jobs)?;
        assert_eq!(detail(&original, id)?.1["state"], "done");
        let restored = api(open(&after_run)?)?;
        assert_eq!(detail(&restored.queue, id)?.1["state"], "failed");
        assert_eq!(registry.records(Table::LedgerEntries)?, completed);
        assert_eq!(cancel_run(&restored.queue, id)?.0, 409);

        let cancel_restore = dir.path().join("cancel-restore.sqlite3");
        std::fs::copy(&during_claim, &cancel_restore)?;
        let cancel_clone = open(&cancel_restore)?;
        assert_eq!(cancel_run(&cancel_clone, id)?.0, 409);
        assert_eq!(
            detail(&cancel_clone, id)?.1["error"],
            "replay refused: conflicting research trial"
        );
        drop(cancel_clone);
        assert_eq!(detail(&open(&cancel_restore)?, id)?.1["state"], "failed");

        let claim_gap = api(open(&during_claim)?)?;
        let next = queue_trial(&claim_gap, "breakout", &template["version"])?;
        let unavailable = crate::sandbox_runner::SandboxRunner(None);
        assert!(work_one(&claim_gap.queue, &claim_gap.root, &unavailable)?);
        assert_eq!(
            detail(&claim_gap.queue, id)?.1["error"],
            "replay refused: conflicting research trial"
        );
        assert_eq!(cancel_run(&claim_gap.queue, id)?.0, 409);
        assert!(work_one(&claim_gap.queue, &claim_gap.root, &unavailable)?);
        assert_eq!(detail(&claim_gap.queue, next)?.1["state"], "failed");
        assert_eq!(dashboard::total_trials(&registry)?, 2);
        drop(claim_gap);
        let restarted = open(&during_claim)?;
        assert!(!work_one(
            &restarted,
            Path::new("fixture-archive"),
            &unavailable
        )?);
        Ok(())
    }

    #[test]
    fn restart_preserves_pending_and_accounts_for_interruption() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("jobs.sqlite3");
        let first = api(Queue::new(Connection::open(&path)?)?)?;
        let (_, template) = send(&first, "GET", "/api/strategies/funding", None, true);
        let interrupted = queue_trial(&first, "funding", &template["version"])?;
        let cancelled = queue_trial(&first, "funding", &template["version"])?;
        let pending = queue_trial(&first, "funding", &template["version"])?;
        first.queue.db()?.execute(
            "UPDATE backtests SET state='running', cancel_requested=(id=?2) WHERE id IN (?1,?2)",
            params![interrupted, cancelled],
        )?;
        drop(first);

        let recovered = api(Queue::new(Connection::open(&path)?)?)?;
        for (id, state) in [
            (interrupted, "failed"),
            (cancelled, "cancelled"),
            (pending, "queued"),
        ] {
            let (_, entry) = detail(&recovered.queue, id)?;
            assert_eq!(entry["state"], state);
        }
        Ok(())
    }

    #[test]
    fn startup_drops_the_mock_column_and_refuses_mock_rows() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE backtests (id INTEGER PRIMARY KEY, mock INTEGER NOT NULL);
             INSERT INTO backtests VALUES (1, 0);",
        )?;
        drop_mock_column(&db)?;
        let present: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('backtests') WHERE name='mock')",
            [],
            |row| row.get(0),
        )?;
        assert!(!present);
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE backtests (id INTEGER PRIMARY KEY, mock INTEGER NOT NULL);
             INSERT INTO backtests VALUES (1, 1);",
        )?;
        assert!(drop_mock_column(&db).is_err());
        Ok(())
    }
}
