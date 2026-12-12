#![allow(clippy::unwrap_used)]

use super::*;
use crate::{Cell, declare_study};
use serde_json::json;

const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HOST: &str = "127.0.0.1:8080";
const COMPARISON: &[u8] = br#"{"study":"Archive","metric":"Net","sample_unit":"trips","rows":[{"id":"failed","n":0,"score":null,"note":"No data"},{"id":"base","n":30,"score":"-1.08"}]}"#;

fn response(viewer: &Viewer, method: &str, path: &str, host: &str) -> String {
    let request = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n\r\n");
    let mut output = Vec::new();
    viewer
        .respond(request.as_bytes(), HOST, None, &mut output)
        .unwrap();
    String::from_utf8(output).unwrap()
}

#[test]
fn dashboard_trial_appears_in_runs_and_ledger() {
    use crate::evidence::dashboard;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registry.sqlite3");
    let mut registry = Registry::open_rw(&path).unwrap();
    dashboard::import(
        &mut registry,
        1,
        vec![dashboard::Attempt {
            identity: HASH.into(),
            strategy_id: "breakout".into(),
            provenance: json!({}),
            outcome: Some(json!({"state": "cancelled"})),
            start: false,
            claim_owner: None,
        }],
    )
    .unwrap();
    drop(registry);

    let viewer = Viewer::open(&path, None, None).unwrap();
    assert_eq!(
        api_json(&viewer, "runs").pointer("/runs/0/study"),
        Some(&json!("Dashboard backtest"))
    );
    for endpoint in ["runs", "studies"] {
        assert_eq!(
            api_json(&viewer, endpoint).pointer("/runs/0/strategy_id"),
            Some(&json!("breakout"))
        );
    }
    let detail = api_json(&viewer, "runs/1");
    assert_eq!(detail.get("strategy_id"), Some(&json!("breakout")));
    assert_eq!(detail.get("trial_number"), Some(&json!(1)));
    assert!(
        detail
            .get("outcome_json")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|outcome| outcome.contains("cancelled"))
    );
    assert_eq!(
        api_json(&viewer, "ledger")
            .get("trials")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(2)
    );
}

#[test]
fn head_matches_get_headers_without_a_body() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("registry.db");
    drop(Registry::open_rw(&db).unwrap());
    let mut viewer = Viewer::open(&db, None, None).unwrap();
    let web = dir.path().join("web");
    fs::create_dir(&web).unwrap();
    fs::write(web.join("index.html"), "<title>Fixture</title>").unwrap();
    fs::write(web.join("favicon.svg"), "<svg/>").unwrap();
    viewer.enable_web(&web).unwrap();

    for path in [
        "/healthz",
        "/api/lab/studies",
        "/studies",
        "/studies/",
        "/favicon.svg",
    ] {
        let get = response(&viewer, "GET", path, HOST);
        let (headers, _) = get.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            response(&viewer, "HEAD", path, HOST),
            format!("{headers}\r\n\r\n")
        );
    }

    let health = response(&viewer, "GET", "/healthz", HOST);
    assert!(health.starts_with("HTTP/1.1 200 OK"));
    assert!(health.contains("Content-Type: text/plain; charset=utf-8"));
    assert!(health.contains("Cache-Control: no-store"));
    assert_eq!(health.split_once("\r\n\r\n").unwrap().1, "ok\n");

    for (path, host, status) in [
        ("/../ledger", HOST, "404"),
        ("/healthz", "other.example", "400"),
    ] {
        let head = response(&viewer, "HEAD", path, host);
        assert!(head.starts_with(&format!("HTTP/1.1 {status}")));
        assert!(head.ends_with("\r\n\r\n"));
    }
    for method in ["POST", "PUT", "DELETE"] {
        let rejected = response(&viewer, method, "/healthz", HOST);
        assert!(rejected.starts_with("HTTP/1.1 405"));
        assert!(rejected.contains("Allow: GET, HEAD\r\n"));
    }
}

#[test]
fn proxy_listener_requires_one_matching_host_and_token() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("registry.db");
    drop(Registry::open_rw(&db).unwrap());
    let viewer = Viewer::open(&db, None, None).unwrap();
    let proxy = http::Proxy {
        host: "lab.test",
        token: HASH.into(),
    };
    let token = format!("X-Glitch-Proxy-Token: {HASH}\r\n");
    for (host, headers, expected) in [
        ("lab.test", token.clone(), "200"),
        ("wrong.test", token.clone(), "403"),
        ("lab.test", String::new(), "403"),
        ("lab.test", format!("{token}{token}"), "403"),
        ("lab.test", format!("Host: lab.test\r\n{token}"), "403"),
    ] {
        for path in ["/api/lab/studies", "/healthz"] {
            let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n");
            let mut output = Vec::new();
            viewer
                .respond(request.as_bytes(), HOST, Some(&proxy), &mut output)
                .unwrap();
            assert!(
                String::from_utf8(output)
                    .unwrap()
                    .starts_with(&format!("HTTP/1.1 {expected}"))
            );
        }
    }
}

#[test]
fn routes_use_archive_and_never_mutate_registry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registry.db");
    let comparison = dir.path().join("comparison.json");
    std::fs::write(&comparison, COMPARISON).unwrap();
    let registry = Registry::open_rw(&path).unwrap();
    let cell = Cell {
        id: "<script>".into(),
        dataset: serde_json::from_value(json!({
            "id": "BTC", "content_sha256": HASH, "provenance_sha256": HASH,
            "coverage_start_ms": 1, "coverage_end_ms": 2
        }))
        .unwrap(),
        config: json!({"cost": "0.001"}),
    };
    let id = declare_study(&registry, 1, HASH, &[cell]).unwrap();
    crate::run_study(
        &registry,
        id,
        HASH,
        &crate::DatasetCatalog::default(),
        &BTreeMap::new(),
        |_| unreachable!("missing dataset must produce an unavailable result"),
    )
    .unwrap();
    drop(registry);
    let mut inspections = crate::evidence::InspectionLedger::open(&path, "owner").unwrap();
    let window = crate::evidence::Window::new("BTC", 10, 20).unwrap();
    inspections.seal(&window, 1).unwrap();
    inspections.unseal(&window, "owner", 2).unwrap();
    assert_eq!(
        inspections.read(&window, 3).unwrap(),
        crate::evidence::Access::Holdout
    );
    drop(inspections);
    let before = std::fs::read(&path).unwrap();
    let viewer = Viewer::open(&path, Some(HASH), Some(&comparison)).unwrap();
    let studies = api_json(&viewer, "studies");
    assert_eq!(
        studies.pointer("/runs/0").unwrap(),
        &json!({
            "id": id.to_string(), "study": null, "evidence": "EXPLORATORY",
            "recorded_trials": 1, "declared_cells": 1, "inherited_trials": "unknown"
        })
    );
    assert_eq!(
        studies.pointer("/series_quality").unwrap().as_bool(),
        Some(false)
    );
    assert_eq!(
        api_json(&viewer, "runs").pointer("/runs").unwrap(),
        studies.pointer("/runs").unwrap()
    );
    let evidence = api_json(&viewer, "ledger");
    assert_eq!(
        evidence.pointer("/live_eligible").unwrap().as_bool(),
        Some(false)
    );
    assert_eq!(
        evidence
            .pointer("/inspections")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(
        evidence
            .pointer("/inspections/2/payload_json")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("holdout")
    );
    let comparison_api = api_json(&viewer, "compare");
    assert_eq!(comparison_api.pointer("/rows/0/score").unwrap(), "-1.08");
    assert_eq!(
        comparison_api.pointer("/rows/0/n").unwrap().as_u64(),
        Some(30)
    );
    assert_eq!(
        comparison_api.pointer("/rows/1/score").unwrap(),
        &serde_json::Value::Null
    );
    assert_eq!(
        comparison_api.pointer("/rows/1/n").unwrap().as_u64(),
        Some(0)
    );
    assert!(
        response(&viewer, "GET", "/api/lab/maker-competition", HOST).starts_with("HTTP/1.1 404")
    );
    assert!(response(&viewer, "POST", "/api/lab/studies", HOST).starts_with("HTTP/1.1 405"));
    assert!(
        response(&viewer, "GET", "/api/lab/studies", "other.example").starts_with("HTTP/1.1 400")
    );
    let detail = api_json(&viewer, &format!("runs/{id}"));
    assert_eq!(
        detail.pointer("/summary").unwrap(),
        studies.pointer("/runs/0").unwrap()
    );
    assert_eq!(detail.pointer("/live_eligible"), Some(&json!(false)));
    assert_eq!(detail.pointer("/cells/0/id"), Some(&json!("<script>")));
    assert!(
        detail
            .pointer("/cells/0/outcome_json")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("unavailable")
    );
    assert!(
        detail
            .pointer("/cells/0/inputs_json")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("0.001")
    );
    for method in ["POST", "PUT", "DELETE"] {
        assert!(response(&viewer, method, "/", HOST).starts_with("HTTP/1.1 405"));
    }
    assert!(response(&viewer, "GET", "/", "other.example").starts_with("HTTP/1.1 400"));
    for path in [
        "/run/999",
        "/../ledger",
        "/%2e%2e/ledger",
        "/ledger?file=elsewhere",
    ] {
        assert!(response(&viewer, "GET", path, HOST).starts_with("HTTP/1.1 404"));
    }
    let unknown_code = Viewer::open(&path, None, None).unwrap();
    assert_eq!(
        api_json(&unknown_code, &format!("runs/{id}")).pointer("/summary/evidence"),
        Some(&json!("STALE + EXPLORATORY"))
    );
    let stale = api_json(&unknown_code, &format!("runs/{id}"));
    assert_eq!(
        stale.pointer("/evidence/badge"),
        Some(&json!("EXPLORATORY"))
    );
    assert_eq!(stale.pointer("/evidence/stale"), Some(&json!(true)));
    assert_eq!(
        stale.pointer("/evidence/consistent_return_demonstrated"),
        Some(&json!(false))
    );
    assert_eq!(stale.pointer("/evidence/changed_paths"), Some(&json!([])));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(Viewer::open(&dir.path().join("missing.db"), None, None).is_err());
    std::fs::write(dir.path().join("registry.db-wal"), b"unsettled").unwrap();
    assert!(Viewer::open(&path, None, None).is_err());
}

#[test]
fn binds_only_loopback_or_explicit_tailnet_literals() {
    for bind in [
        "127.0.0.1:0",
        "[::1]:8080",
        "100.64.0.1:8080",
        "[fd7a:115c:a1e0::1]:8080",
    ] {
        assert!(parse_bind(bind).is_ok(), "{bind}");
    }
    for bind in [
        "0.0.0.0:8080",
        "[::]:8080",
        "localhost:8080",
        "192.168.1.1:8080",
        "100.128.0.1:8080",
        "[fd7a:115c:a1e1::1]:8080",
    ] {
        assert!(parse_bind(bind).is_err(), "{bind}");
    }
}

#[test]
fn paper_diagnostics_preserve_order_markers_and_exact_drawdowns() {
    let report = json!({
        "equity_usdc": [{"time_ms": 10, "value": "100"}, {"time_ms": 30, "value": "75"}],
        "decisions": [
            {"time_ms": 10, "token": "<mint>", "stage": "executed"},
            {"time_ms": 20, "token": "<mint>", "stage": "filtered", "reason": "<thin>"}
        ],
        "price_impact_bps": ["0", "11"],
        "fill_slippage_bps": ["-12"],
        "token_prices": {"<mint>": [
            {"time_ms": 10, "value": "2", "marker": "entry"},
            {"time_ms": 30, "value": "1", "marker": "exit"}
        ]},
        "null_baseline": {"metric": "Net (%)", "strategy": "-25", "baseline": "0"}
    });
    let data = super::paper::report(&report);
    assert_eq!(
        data.pointer("/charts/0/points/0/time_ms"),
        Some(&json!("10"))
    );
    assert_eq!(
        data.pointer("/charts/1/points/1/value"),
        Some(&json!("-25.00"))
    );
    assert_eq!(data.pointer("/decisions/1/token"), Some(&json!("<mint>")));
    assert_eq!(
        data.pointer("/histograms/0/bins/0"),
        Some(&json!(["<thin>", 1]))
    );
    assert_eq!(
        data.pointer("/histograms/1/bins/4"),
        Some(&json!(["> 10", 1]))
    );
    assert_eq!(
        data.pointer("/histograms/2/bins/0"),
        Some(&json!(["< -10", 1]))
    );
    assert_eq!(
        data.pointer("/token_prices/0/points/1/marker"),
        Some(&json!("exit"))
    );
    assert_eq!(data.pointer("/baseline/strategy"), Some(&json!("-25")));
    let invalid = super::paper::report(&json!({
        "equity_usdc": [{"time_ms": 30, "value": "2"}, {"time_ms": 20, "value": "1"}],
        "fill_slippage_bps": ["invalid"]
    }));
    assert_eq!(invalid.pointer("/charts"), Some(&json!([])));
    assert_eq!(invalid.pointer("/histograms"), Some(&json!([])));
}

#[test]
fn completed_registry_outcome_renders_without_the_dataset_files() {
    use glitch_stats::{adaptive_scoring, scoring};

    let scoring = scoring::evaluate(
        &serde_json::from_value(json!({
            "label_source": "synthetic", "base_rate": 0.5,
            "base_rate_known_at_ms": 0, "bins": 2
        }))
        .unwrap(),
        &serde_json::from_value(json!({
            "label_source": "synthetic",
            "rows": [
                {"label_source": "synthetic", "forecast_at_ms": 10, "settles_at_ms": 13,
                 "outcome": false, "model": 0.25},
                {"label_source": "synthetic", "forecast_at_ms": 14, "settles_at_ms": 18,
                 "outcome": true, "model": 0.75}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let report = serde_json::to_value(adaptive_scoring::Report {
        cutoff_ms: 20,
        unresolved: 0,
        released_at_or_after_cutoff: 0,
        scoring,
    })
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("registry.sqlite");
    let source = dir.path().join("source");
    fs::write(&source, b"example").unwrap();
    let digest = glitch_canon::sha256_hex(b"example");
    let dataset = serde_json::from_value(json!({
        "id": "solana-fixture", "content_sha256": digest, "provenance_sha256": digest,
        "coverage_start_ms": 10, "coverage_end_ms": 20
    }))
    .unwrap();
    let mut catalog = crate::DatasetCatalog::default();
    catalog.register(dataset, &source, &source).unwrap();
    let cell = Cell {
        id: "Solana <fixture>".into(),
        dataset: catalog.get("solana-fixture").unwrap().clone(),
        config: json!({}),
    };
    let registry = Registry::open_rw(&db).unwrap();
    let id = declare_study(&registry, 1, HASH, &[cell]).unwrap();
    crate::run_study(
        &registry,
        id,
        HASH,
        &catalog,
        &[("solana-fixture".into(), (source.clone(), source.clone()))].into(),
        |_| Outcome::Completed {
            metrics: [
                (
                    "equity_usdc".into(),
                    json!([{"time_ms": 10, "value": "100"}]),
                ),
                ("synthetic_adaptive_v1".into(), report.clone()),
            ]
            .into(),
        },
    )
    .unwrap();
    drop(registry);
    fs::remove_file(source).unwrap();

    let viewer = Viewer::open(&db, Some(HASH), None).unwrap();
    let body = api_json(&viewer, &format!("runs/{id}"));
    let route = format!("/api/lab/calibration/{id}");
    let calibration = response(&viewer, "GET", &route, HOST);
    assert!(calibration.starts_with("HTTP/1.1 200"));
    assert!(calibration.contains("Solana &lt;fixture&gt;"));
    assert!(
        calibration.contains(r#"<tr><th scope="row">0</th><td>1</td><td>0.25</td><td>0</td></tr>"#)
    );
    assert!(
        calibration.contains(r#"<tr><th scope="row">1</th><td>1</td><td>0.75</td><td>1</td></tr>"#)
    );
    let (headers, _) = calibration.split_once("\r\n\r\n").unwrap();
    assert_eq!(
        response(&viewer, "HEAD", &route, HOST),
        format!("{headers}\r\n\r\n")
    );
    assert_eq!(
        body.pointer("/summary/evidence"),
        Some(&json!("EXPLORATORY"))
    );
    assert_eq!(body.pointer("/summary/recorded_trials"), Some(&json!(1)));
    assert_eq!(
        body.pointer("/cells/0/diagnostics/charts/0/title"),
        Some(&json!("Equity (USDC)"))
    );
    assert!(body.pointer("/cells/0/outcome_json").unwrap().is_string());
}

#[test]
fn series_quality_view_shows_quarantine_without_mutating_the_archive() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("registry.db");
    drop(Registry::open_rw(&db).unwrap());
    let archive = dir.path().join("series.json");
    let bytes = b"invalid archive";
    fs::write(&archive, bytes).unwrap();

    let viewer = Viewer::open_with_archive(&db, None, None, Some(&archive), None).unwrap();
    let data = api_json(&viewer, "series-quality");
    assert_eq!(data.pointer("/status").unwrap(), "quarantined");
    assert_eq!(
        data.pointer("/live_eligible").unwrap().as_bool(),
        Some(false)
    );
    assert_eq!(
        api_json(&viewer, "studies")
            .pointer("/series_quality")
            .unwrap()
            .as_bool(),
        Some(true)
    );
    assert!(data.to_string().contains("malformed_archive"));
    assert!(data.to_string().contains(&glitch_canon::sha256_hex(bytes)));
    assert_eq!(fs::read(archive).unwrap(), bytes);
}

#[test]
fn maker_competition_route_renders_the_same_sensitivity_as_static_export() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("registry.db");
    drop(Registry::open_rw(&db).unwrap());
    let path = dir.path().join("competition.json");
    let fixture = include_str!("../../../glitch-engine/tests/fixtures/maker-competition-v1.json");
    fs::write(&path, fixture.replace("thin-queue", "<script>")).unwrap();
    let viewer = Viewer::open_with_archive(&db, None, None, None, Some(&path)).unwrap();
    let data = api_json(&viewer, "maker-competition");
    assert_eq!(
        data.pointer("/live_eligible").unwrap().as_bool(),
        Some(false)
    );
    assert_eq!(data.pointer("/model/seed").unwrap().as_u64(), Some(437));
    assert_eq!(data.pointer("/strategies/0/id").unwrap(), "<script>");
    assert_eq!(
        data.pointer("/strategies/0/levels/1/relative_intensity")
            .unwrap(),
        "0.5x"
    );
    assert_eq!(
        data.pointer("/strategies/0/levels/2/blocked_loss_reserve")
            .unwrap(),
        "2.50"
    );
    assert_eq!(
        api_json(&viewer, "studies")
            .pointer("/maker_competition")
            .unwrap()
            .as_bool(),
        Some(true)
    );
    let html = maker_competition_html(&path).unwrap();
    for marker in [
        "&lt;script&gt;",
        "0.5x",
        "-2.50",
        "Live eligible: false",
        "Fail",
        "Pass",
    ] {
        assert!(html.contains(marker), "missing {marker}");
    }
    assert!(!html.contains("<script>"));
}

#[test]
fn without_bundle_serves_no_html() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("registry.db");
    drop(Registry::open_rw(&db).unwrap());
    let viewer = Viewer::open(&db, None, None).unwrap();
    for path in [
        "/", "/studies", "/runs", "/run/1", "/funnel", "/feeds", "/jobs",
    ] {
        let reply = response(&viewer, "GET", path, HOST);
        assert!(reply.starts_with("HTTP/1.1 404"));
        assert!(reply.contains("Content-Type: application/json"));
    }
    assert_eq!(
        api_json(&viewer, "funnel").pointer("/runs"),
        Some(&json!([]))
    );
}

#[test]
fn web_bundle_serves_spa_assets_and_canonical_study_routes() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry.db");
    drop(Registry::open_rw(&registry).unwrap());
    let web = dir.path().join("dist");
    fs::create_dir_all(web.join("assets")).unwrap();
    fs::write(web.join("index.html"), "<main>Dashboard app</main>").unwrap();
    fs::write(web.join("assets/index-Ab1-_XyZ.js"), "console.log('test')").unwrap();
    fs::write(web.join("assets/plain.css"), "html {}").unwrap();
    fs::write(web.join("favicon.svg"), "<svg/>").unwrap();
    fs::write(web.join("assets/private.json"), "{}").unwrap();
    let mut viewer = Viewer::open(&registry, None, None).unwrap();
    viewer.enable_web(&web).unwrap();

    for path in [
        "/",
        "/feeds",
        "/feeds/btc-1m?period=2024-02",
        "/jobs",
        "/index.html",
    ] {
        let html = response(&viewer, "GET", path, HOST);
        assert!(html.starts_with("HTTP/1.1 200"));
        assert!(html.ends_with("<main>Dashboard app</main>"));
        assert!(html.contains("Cache-Control: no-store"));
        assert!(html.contains(&format!(
            "Content-Security-Policy: {}",
            glitch_web::DASHBOARD_CSP
        )));
        assert!(html.contains("Referrer-Policy: no-referrer"));
        assert!(html.contains("X-Content-Type-Options: nosniff"));
    }

    let asset = response(&viewer, "GET", "/assets/index-Ab1-_XyZ.js", HOST);
    assert!(asset.contains("Content-Type: text/javascript; charset=utf-8"));
    assert!(asset.contains("Cache-Control: public, max-age=31536000, immutable"));
    assert!(asset.ends_with("console.log('test')"));
    assert!(
        response(&viewer, "GET", "/assets/plain.css", HOST).contains("Cache-Control: no-store")
    );
    assert!(response(&viewer, "GET", "/favicon.svg", HOST).contains("Content-Type: image/svg+xml"));

    for path in [
        "/assets/missing.js",
        "/assets/private.json",
        "/api/feeds",
        "/api/jobs",
        "/run/00",
        "/run/1/extra",
        "/run/+1",
        "/api/lab/runs/999",
        "/feeds/..",
        "/assets/../index.html",
        "/assets/%2e%2e/index.html",
        concat!("/../../state", "/wallet", ".json"),
        "/feeds/a%2fb",
        "/feeds/a\\b",
        "//feeds",
        "/unknown",
    ] {
        assert!(
            response(&viewer, "GET", path, HOST).starts_with("HTTP/1.1 404"),
            "{path}"
        );
    }

    for (old, canonical) in [
        ("/studies/", "/studies"),
        ("/studies/runs", "/runs"),
        ("/studies/funnel", "/funnel"),
        ("/studies/run/999", "/run/999"),
        ("/studies/ledger", "/ledger"),
        ("/studies/compare", "/compare"),
        ("/studies/series-quality", "/series-quality"),
        ("/studies/maker-competition", "/maker-competition"),
    ] {
        let redirect = response(&viewer, "GET", old, HOST);
        assert!(redirect.starts_with("HTTP/1.1 308"));
        assert!(redirect.contains(&format!("Location: {canonical}\r\n")));
        let rendered = response(&viewer, "GET", canonical, HOST);
        assert!(rendered.starts_with("HTTP/1.1 200"));
        assert!(rendered.ends_with("<main>Dashboard app</main>"));
    }
    assert!(
        response(&viewer, "POST", "/assets/index-Ab1-_XyZ.js", HOST).starts_with("HTTP/1.1 405")
    );
    assert!(response(&viewer, "GET", "/feeds", "other.example").starts_with("HTTP/1.1 400"));
}

fn api_json(viewer: &Viewer, endpoint: &str) -> serde_json::Value {
    let output = response(viewer, "GET", &format!("/api/lab/{endpoint}"), HOST);
    assert!(output.starts_with("HTTP/1.1 200"));
    assert!(output.contains("Content-Type: application/json\r\n"));
    assert!(output.contains("Cache-Control: no-store"));
    serde_json::from_str(output.split_once("\r\n\r\n").unwrap().1).unwrap()
}

#[test]
fn funnel_api_keeps_nested_failure_and_trial_counts() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("registry.db");
    let registry = Registry::open_rw(&db).unwrap();
    for event in [
        json!({"event": "idea_written", "idea": {"id": "test", "run": "night",
            "hypothesis":"hypothesis", "rationale":"rationale", "failure_mode":"failure"},
            "inputs":{"seed":1}, "n_trials_to_date":4}),
        json!({"event":"gate_started", "n_trials_to_date":5, "ladder_trials":null}),
        json!({"event":"gated", "verdict":{"status":"CONTAMINATED", "gates":{
            "sample_size":{"value":20,"status":"PASS"}, "costs":{"status":"PASS"},
            "look_ahead":{"status":"FAIL","shifted_gates":{
                "unseen_data":{"status":"CONTAMINATED","reason":"Prior inspection"}
            }}
        }}}),
    ] {
        registry
            .append(
                Table::LedgerEntries,
                1,
                &json!({"declaration_sha256":HASH,"event":event}),
            )
            .unwrap();
    }
    drop(registry);
    let viewer = Viewer::open(&db, None, None).unwrap();
    let funnel = api_json(&viewer, "funnel");
    assert_eq!(funnel.pointer("/live_eligible"), Some(&json!(false)));
    assert_eq!(funnel.pointer("/runs/0/stages/2/count"), Some(&json!(1)));
    assert_eq!(funnel.pointer("/runs/0/stages/3/count"), Some(&json!(0)));
    assert_eq!(
        funnel.pointer("/runs/0/ideas/0/status"),
        Some(&json!("CONTAMINATED · exploratory only"))
    );
    assert_eq!(funnel.pointer("/runs/0/ideas/0/written_n"), Some(&json!(4)));
    assert_eq!(funnel.pointer("/runs/0/ideas/0/started_n"), Some(&json!(5)));
    assert_eq!(
        funnel.pointer("/runs/0/ideas/0/verdict/gates/look_ahead/shifted_gates/unseen_data/reason"),
        Some(&json!("Prior inspection"))
    );
}

fn open_fixture(dir: &Path) -> Viewer {
    use crate::test_fixture::{
        COMPARISON, MAKER_COMPETITION, SERIES_ARCHIVE, evaluator_hash, seed,
    };

    let root = dir.join("fixture");
    let registry = seed(&root).unwrap();
    Viewer::open_with_archive(
        &registry,
        Some(&evaluator_hash()),
        Some(&root.join(COMPARISON)),
        Some(&root.join(SERIES_ARCHIVE)),
        Some(&root.join(MAKER_COMPETITION)),
    )
    .unwrap()
}

#[test]
fn fixture_reports_use_real_report_readers() {
    let dir = tempfile::tempdir().unwrap();
    let viewer = open_fixture(dir.path());
    for endpoint in ["compare", "series-quality", "maker-competition"] {
        let report = api_json(&viewer, endpoint);
        assert_eq!(report.get("live_eligible"), Some(&json!(false)));
    }
    let comparison = api_json(&viewer, "compare");
    assert_eq!(comparison.pointer("/rows/0/id"), Some(&json!("Candidate")));
    assert_eq!(
        comparison.pointer("/rows/2/score"),
        Some(&serde_json::Value::Null)
    );
    let quality = api_json(&viewer, "series-quality");
    assert_eq!(quality.get("status"), Some(&json!("validated")));
    assert_eq!(quality.get("instrument_count"), Some(&json!(4)));
    let maker = api_json(&viewer, "maker-competition");
    assert_eq!(
        maker.pointer("/strategies/0/levels/2/blocked_loss_reserve"),
        Some(&json!("2.50"))
    );
}

#[test]
fn fixture_populates_every_lab_evidence_view() {
    let dir = tempfile::tempdir().unwrap();
    let viewer = open_fixture(dir.path());

    let runs = api_json(&viewer, "runs");
    assert_eq!(
        runs.pointer("/runs/0/evidence"),
        Some(&json!("EXPLORATORY"))
    );
    assert_eq!(runs.pointer("/runs/0/recorded_trials"), Some(&json!(2)));
    let detail = api_json(&viewer, "runs/1");
    assert_eq!(detail.get("live_eligible"), Some(&json!(false)));
    assert_eq!(
        detail.pointer("/cells/0/diagnostics/charts/1/title"),
        Some(&json!("Drawdown (%)"))
    );
    assert_eq!(
        detail.pointer("/cells/0/diagnostics/decisions/3/stage"),
        Some(&json!("filtered"))
    );
    let outcome = detail
        .pointer("/cells/1/outcome_json")
        .unwrap()
        .as_str()
        .unwrap();
    let outcome: serde_json::Value = serde_json::from_str(outcome).unwrap();
    assert_eq!(outcome.get("status"), Some(&json!("unavailable")));
    let funnel = api_json(&viewer, "funnel");
    assert_eq!(
        funnel.pointer("/runs/0/ideas/0/status"),
        Some(&json!("Rejected"))
    );
    let ledger = api_json(&viewer, "ledger");
    assert_eq!(
        ledger.get("inspections").unwrap().as_array().unwrap().len(),
        3
    );
    assert_eq!(ledger.get("trials").unwrap().as_array().unwrap().len(), 6);
    assert!(response(&viewer, "GET", "/api/lab/runs/999", HOST).starts_with("HTTP/1.1 404"));

    let other = tempfile::tempdir().unwrap();
    assert_eq!(viewer.api, open_fixture(other.path()).api);
}

#[test]
fn registered_pre_twap_provenance_appears_in_run_view() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("registry.sqlite");
    let payload_path = dir.path().join("archive.json");
    let manifest_path = dir.path().join("manifest.json");
    let (payload, manifest, pin) = crate::catalog_test::pinned_fixture();
    fs::write(&payload_path, payload).unwrap();
    fs::write(&manifest_path, manifest).unwrap();
    let mut registry = Registry::open_rw(&db).unwrap();
    let entry = crate::catalog::Catalog::register_archive(
        &mut registry,
        123,
        &payload_path,
        &manifest_path,
        1,
        &pin,
    )
    .unwrap();
    crate::catalog::Catalog::register(
        &mut registry,
        123,
        crate::catalog::Kind::HlTicks,
        &payload_path,
        &manifest_path,
        1000..3000,
    )
    .unwrap();
    let id = declare_study(
        &registry,
        1,
        HASH,
        &[Cell {
            id: "archive".into(),
            dataset: entry.record().clone(),
            config: json!({}),
        }],
    )
    .unwrap();
    drop(registry);
    let before = fs::read(&db).unwrap();
    fs::remove_file(payload_path).unwrap();
    fs::remove_file(manifest_path).unwrap();
    let viewer = Viewer::open(&db, Some(HASH), None).unwrap();
    let coverage = response(&viewer, "GET", "/api/lab/coverage", HOST);
    assert!(coverage.starts_with("HTTP/1.1 200"));
    assert!(coverage.contains("<svg"));
    assert!(coverage.contains("2050–2100 (50 ms)"));
    assert!(coverage.contains("pre_twap: true"));
    assert!(coverage.contains("pre_framework_inspected: true"));
    assert!(coverage.contains("Regime windows"));
    assert!(coverage.contains("coarse: true"));
    assert!(coverage.contains("Gap evidence unavailable."));
    assert!(coverage.contains("coarse: unavailable · pre_twap: unavailable"));
    let (headers, _) = coverage.split_once("\r\n\r\n").unwrap();
    assert_eq!(
        response(&viewer, "HEAD", "/api/lab/coverage", HOST),
        format!("{headers}\r\n\r\n")
    );
    assert!(coverage.contains(&format!("id=\"{}\"", entry.record().id())));
    let run_path = format!("/api/lab/calibration/{id}");
    let calibration = response(&viewer, "GET", &run_path, HOST);
    assert!(calibration.starts_with("HTTP/1.1 200"));
    assert!(calibration.contains("Calibration report unavailable."));
    assert!(!calibration.contains("<table"));
    for route in [
        "/api/lab/calibration/0",
        "/api/lab/calibration/01",
        "/api/lab/calibration/999",
    ] {
        assert!(response(&viewer, "GET", route, HOST).starts_with("HTTP/1.1 404"));
    }
    assert!(response(&viewer, "POST", "/api/lab/coverage", HOST).starts_with("HTTP/1.1 405"));
    assert_eq!(fs::read(&db).unwrap(), before);
    let body = api_json(&viewer, &format!("runs/{id}"));
    assert_eq!(
        body.pointer("/cells/0/coverage_href"),
        Some(&json!(format!("/api/lab/coverage#{}", entry.record().id())))
    );
    assert_eq!(
        body.pointer("/summary/evidence"),
        Some(&json!("EXPLORATORY"))
    );
    assert_eq!(
        body.pointer("/evidence_reason"),
        Some(&json!(
            "archive predates the current settlement/delay regime"
        ))
    );
    assert_eq!(body.pointer("/live_eligible"), Some(&json!(false)));
}
