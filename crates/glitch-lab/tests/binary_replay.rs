#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::{fs, path::Path, process::Command};

use glitch_canon::{Jcs, Strict, sha256_hex};
use glitch_num::Dec;
use glitch_store::{ArtifactStore, Registry, Table};
use serde_json::{Value, json};

fn write(path: &Path, value: &Value) -> String {
    let bytes = serde_json::to_vec(value).unwrap();
    fs::write(path, &bytes).unwrap();
    sha256_hex(&bytes)
}

#[test]
fn pinned_replay_persists_canonical_reports_and_observed_redemption() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let payload = root.join("payload.json");
    let manifest = root.join("manifest.json");
    let plan = root.join("plan.json");
    let registry = root.join("registry.sqlite3");
    let artifacts = ArtifactStore::new(root.join("artifacts"));
    let condition = format!("0x{}", "a".repeat(64));
    let payload_hash = write(
        &payload,
        &json!({
            "contracts": [{"condition_id":condition,"up_token":"1","down_token":"2","asset":"BTC",
                "interval_seconds":300,"start_ms":1000,"end_ms":301000,"strike":"100",
                "strike_source":"authoritative","oracle":"chainlink_twap60","twap_seconds":60,
                "up_inclusive":true,"tick_size":"0.01","min_shares":"1","fee_rate":"0.05",
                "fee_exponent":1,"rule_hash":"b".repeat(64),"regime":"fixture"}],
            "books":[{"kind":"snapshot","token":"1","source_ms":1100,"received_ms":1100,
                "sequence":{"kind":"sequence","value":1},"bids":[{"price":"0.4","size":"5"}],
                "asks":[{"price":"0.95","size":"5"}]}],
            "fills":[],"twap":[],
            "outcomes":[{"condition_id":condition,"side":"up","resolution_ms":301100,"redemption_ms":301200}]
        }),
    );
    let manifest_hash = write(
        &manifest,
        &json!({
            "schema_version":1,"source_url":"https://example.net/archive","licence":"CC0-1.0",
            "retrieved_on":"2026-12-03","byte_count":fs::metadata(&payload).unwrap().len(),"sha256":payload_hash,
            "coverage":{"start_ms":1000,"end_ms":400000},"regimes":[{"id":"fixture",
                "window":{"start_ms":1000,"end_ms":400000},"twap":"prospective","tag":{
                    "kind":"documented","maker_fee_rate":"0","fee_rate":"0.05","fee_exponent":1,
                    "rebate_schedule_id":"test","settlement_rule":"chainlink_twap60","up_inclusive":true,
                    "taker_delay_ms":50,"exchange_generation":"test","effective_from_ms":1000,
                    "source_urls":["https://example.net/regime"],"retrieved_on":"2026-12-03","evidence":"synthetic"
                }}],"book_resolution":"event","known_gaps":{"kind":"documented","windows":[]}
        }),
    );

    let run = |pin: &str, end_ms: u64| {
        write(
            &plan,
            &json!({"condition_id":condition,"end_ms":end_ms,"cash":"10",
            "signals":[{"as_of_ms":1100,"side":"up","prob_up":"1"}]}),
        );
        Command::new(env!("CARGO_BIN_EXE_glitch-lab"))
            .arg("replay-binary-book")
            .args([&payload, &manifest])
            .arg(pin)
            .arg(&plan)
            .arg("--home")
            .arg(root)
            .output()
            .unwrap()
    };
    assert!(!run(&"0".repeat(64), 301200).status.success());
    assert!(!registry.exists());
    let original = fs::read(&payload).unwrap();
    fs::write(&payload, b"{}").unwrap();
    assert!(!run(&manifest_hash, 301200).status.success());
    assert!(!registry.exists());
    fs::write(&payload, original).unwrap();
    let first = run(&manifest_hash, 301200);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    println!("{}", String::from_utf8_lossy(&first.stdout));
    assert_eq!(first.stdout, run(&manifest_hash, 301200).stdout);
    assert!(run(&manifest_hash, 301199).status.success());
    let db = Registry::open_ro(&registry).unwrap();
    let runs = db.records(Table::Runs).unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(db.records(Table::LedgerEntries).unwrap().len(), 2);
    for (row, matches_redemption) in runs.iter().zip([true, false]) {
        let record: Value = serde_json::from_str(&row.payload_json).unwrap();
        let digest = record["report_sha256"].as_str().unwrap();
        let report = artifacts.get(digest).unwrap();
        assert_eq!(sha256_hex(&report), digest);
        assert_eq!(
            Jcs::encode(&Strict::value(&report).unwrap())
                .unwrap()
                .as_bytes(),
            report
        );
        let value: Value = serde_json::from_slice(&report).unwrap();
        assert_eq!(value["data_sha256"], payload_hash);
        assert_eq!(value["manifest_sha256"], manifest_hash);
        assert!(
            artifacts
                .get(value["code_sha256"].as_str().unwrap())
                .is_ok()
        );
        let ledger = &value["result"]["ledger"];
        assert_eq!(
            ledger["censored_positions"].as_array().unwrap().is_empty(),
            matches_redemption
        );
        let events = ledger["events"].as_array().unwrap();
        let settlement = events.iter().find(|event| event["kind"] == "settlement");
        if matches_redemption {
            let item = settlement.unwrap();
            assert_eq!(item["event"]["time"]["effective_ms"], 301200);
            assert_eq!(item["event"]["time"]["source_ms"], 301100);
            assert_amount(&item["event"]["pnl"], "0.25");
            let fill = events.iter().find(|event| event["kind"] == "fill").unwrap();
            assert_amount(&fill["event"]["fee"], "0.01188");
        } else {
            assert!(settlement.is_none());
        }
    }
}

fn assert_amount(value: &Value, expected: &str) {
    let actual = Dec::parse(value.as_str().unwrap()).unwrap();
    assert!(
        actual.compare(&Dec::parse(expected).unwrap()).is_eq(),
        "{actual:?}"
    );
}
