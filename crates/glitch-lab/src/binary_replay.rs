use std::{
    error::Error,
    fs::{self, File},
    io::Read,
    path::Path,
    time::SystemTime,
};

use glitch_canon::{DecimalString, Strict, sha256_hex};
use glitch_data::pm_archive;
use glitch_engine::contract::{
    BINARY_BOOK_V1, CostModel, EngineSpec, FundingPolicy, TerminalPolicy, run,
};
use glitch_num::Dec;
use glitch_polymarket::{
    Side,
    shared_binary::{BinaryBook, Signal},
};
use glitch_store::{ArtifactStore, Registry, TrialAppend};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    code_manifest,
    evidence::trials::{Entry, Event},
    study::canonical_json,
};

pub(crate) const USAGE: &str =
    "glitch-lab replay-binary-book PAYLOAD MANIFEST MANIFEST_SHA256 PLAN [--home PATH]";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    condition_id: String,
    end_ms: u64,
    cash: DecimalString,
    signals: Vec<SignalInput>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SignalInput {
    as_of_ms: u64,
    side: Direction,
    prob_up: DecimalString,
    #[serde(default)]
    prob_lower: Option<DecimalString>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Direction {
    Up,
    Down,
}

pub(crate) fn command(args: &[String]) -> Result<String, Box<dyn Error>> {
    let (payload, manifest, pin, plan, home) = match args {
        [payload, manifest, pin, plan] => (payload, manifest, pin, plan, "reports/lab"),
        [payload, manifest, pin, plan, flag, home] if flag == "--home" => {
            (payload, manifest, pin, plan, home.as_str())
        }
        _ => return Err(format!("Usage: {USAGE}").into()),
    };
    let archive = pm_archive::load(Path::new(payload), Path::new(manifest), pin)?;
    if !fs::metadata(plan)?.is_file() {
        return Err("binary replay plan must be a regular file".into());
    }
    let mut bytes = Vec::new();
    const MAX_PLAN_BYTES: u64 = 1024 * 1024;
    File::open(plan)?
        .take(MAX_PLAN_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PLAN_BYTES {
        return Err("binary replay plan exceeds 1 MiB".into());
    }
    let plan: Plan = Strict::decode(&bytes)?;
    let plan_json = canonical_json(&plan)?;
    let feed =
        archive.binary_replay_feed(&plan.condition_id, plan.end_ms, plan.cash.as_str().parse()?)?;
    let signals = plan
        .signals
        .iter()
        .map(|signal| {
            Ok(Signal {
                as_of_ms: signal.as_of_ms,
                side: match signal.side {
                    Direction::Up => Side::Up,
                    Direction::Down => Side::Down,
                },
                prob_up: signal.prob_up.as_str().parse()?,
                prob_lower: signal
                    .prob_lower
                    .as_ref()
                    .map(|value| value.as_str().parse())
                    .transpose()?,
            })
        })
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    let spec = EngineSpec {
        engine: BINARY_BOOK_V1.into(),
        costs: CostModel {
            fee_bps_taker: None,
            slippage_bps: Dec::parse("0")?,
            funding_policy: FundingPolicy::CreditAndDebit,
            taker_delay_ms: 50,
            regime_tag: Some(feed.regime().into()),
        },
        terminal_policy: TerminalPolicy::LeaveOpenCensored,
        reconciliation_tolerance: Dec::parse("0")?,
        seed: None,
    };
    let result = run(&BinaryBook, &spec, &feed, &signals)?;
    let home = Path::new(home);
    let artifact_dir = home.join("artifacts");
    fs::create_dir_all(&artifact_dir)?;
    let artifacts = ArtifactStore::new(artifact_dir);
    let code_sha256 = code_manifest::freeze_build(&artifacts)?;
    let plan_sha256 = artifacts.put(plan_json.as_bytes())?;
    let inputs: Map<String, Value> = [
        ("engine", json!(BINARY_BOOK_V1)),
        ("schema_version", json!(1)),
        ("code_sha256", json!(code_sha256)),
        ("data_sha256", json!(archive.provenance().sha256)),
        ("manifest_sha256", json!(archive.manifest_sha256())),
        ("plan_sha256", json!(plan_sha256)),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    let identity = sha256_hex(canonical_json(&inputs)?.as_bytes());
    let mut report = inputs.clone();
    report.insert(
        "provenance".into(),
        serde_json::to_value(archive.provenance())?,
    );
    report.insert("result".into(), serde_json::to_value(result)?);
    report.insert("live_eligible".into(), json!(false));
    let report_sha256 = artifacts.put(canonical_json(&report)?.as_bytes())?;
    let ledger = serde_json::to_value(Entry {
        declaration_sha256: identity.clone(),
        event: Event::BinaryReplayRecorded {
            report_sha256: report_sha256.clone(),
        },
    })?;
    let mut record = inputs;
    record.insert("kind".into(), json!("binary_book_replay"));
    record.insert("identity".into(), json!(identity));
    record.insert("report_sha256".into(), json!(report_sha256));
    let created_ms = i64::try_from(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis(),
    )?;
    Registry::open_rw(&home.join("registry.sqlite3"))?.append_trial_runs(
        created_ms,
        |entries, _| {
            for entry in entries {
                let existing: Value = serde_json::from_str(&entry.payload_json)?;
                if existing.get("declaration_sha256").and_then(Value::as_str) == Some(&identity) {
                    if existing != ledger {
                        return Err(glitch_store::Error::InvalidIdentity);
                    }
                    return Ok(((), Vec::new()));
                }
            }
            Ok((
                (),
                vec![TrialAppend {
                    ledger,
                    run: Some(Value::Object(record.clone())),
                }],
            ))
        },
    )?;
    Ok(format!("{}\n", canonical_json(&record)?))
}
