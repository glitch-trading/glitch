use super::*;

const FULL: &[u8] = include_bytes!("../../tests/fixtures/coinbase/full.json");
const EMPTY: &[u8] = include_bytes!("../../tests/fixtures/coinbase/empty.json");
const MALFORMED: &[u8] = include_bytes!("../../tests/fixtures/coinbase/malformed.json");
const REVERSE: &[u8] = include_bytes!("../../tests/fixtures/coinbase/reverse.json");

#[test]
fn normalizes_coinbase_arrays_without_filling_sparse_buckets() -> Result<(), Error> {
    let window = Window {
        start: 0,
        end: 18_000,
    };
    let rows = normalize(Product::Btc, window, 60, 18_000_000, FULL)?;
    assert_eq!(rows.len(), 300);
    let first = rows.first().ok_or(Error::CoinbaseLedger)?;
    assert_eq!(first.start_ms, 0);
    assert_eq!(rows.last().map(|row| row.end_ms), Some(18_000_000));
    assert_eq!(first.volume, "0.00000001");
    assert_eq!(first.open, "101");
    assert_eq!(first.low, "100");
    assert_eq!(first.high, "103");
    assert_eq!(first.close, "102");
    let rows = normalize(Product::Eth, window, 60, 18_000_000, REVERSE)?;
    assert_eq!(
        rows.iter().map(|row| row.start_ms).collect::<Vec<_>>(),
        [0, 120_000]
    );
    assert!(normalize(Product::Sol, window, 60, 18_000_000, EMPTY)?.is_empty());
    assert!(matches!(
        normalize(Product::Btc, window, 60, 18_000_000, MALFORMED),
        Err(Error::CoinbaseQuarantine(_))
    ));
    let window = Window {
        start: 60,
        end: 180,
    };
    let overlap = normalize(Product::Btc, window, 60, 180_000, REVERSE)?;
    assert_eq!(overlap.len(), 1);
    assert_eq!(overlap.first().map(|row| row.start_ms), Some(120_000));
    for (bytes, reason) in [
        (
            br"[[60,100,103,101,104,1]]".as_slice(),
            glitch_data::archived_series::Reason::InvalidPrice,
        ),
        (
            br"[[60,100,103,101,102,-1]]",
            glitch_data::archived_series::Reason::InvalidVolume,
        ),
        (
            br"[[60,100,103,101,102,1],[60,100,103,101,102,1]]",
            glitch_data::archived_series::Reason::TimestampOrder,
        ),
    ] {
        let result = normalize(Product::Btc, window, 60, 180_000, bytes);
        assert!(
            matches!(result, Err(Error::CoinbaseQuarantine(failure)) if failure.reason == reason)
        );
    }
    Ok(())
}

#[test]
fn sparse_empty_windows_resume_and_checksums_fail_closed() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let request = Backfill::new(Product::Btc, 60, 0, 18_060)?;
    let mut attempted = Vec::new();
    let result = run(dir.path(), request, |window| {
        attempted.push(window);
        if window.start == 0 {
            return Err(Error::RateLimited);
        }
        Ok(PageResponse {
            received_ms: 18_060_000,
            round_trip_ms: 125,
            bytes: EMPTY.to_vec(),
        })
    });
    assert!(matches!(result, Err(Error::RateLimited)));
    assert_eq!(
        attempted,
        [
            Window {
                start: 60,
                end: 18_060
            },
            Window { start: 0, end: 60 }
        ]
    );

    let summary = run(dir.path(), request, |window| {
        assert_eq!(window, Window { start: 0, end: 60 });
        Ok(PageResponse {
            received_ms: 18_060_000,
            round_trip_ms: 125,
            bytes: EMPTY.to_vec(),
        })
    })?;
    assert_eq!(summary.reused_windows, 1);
    assert_eq!(summary.fetched_windows, 1);
    assert_eq!(summary.candles, 0);

    let path = dir.path().join("BTC-USD-60-60-18060.json");
    let bytes = std::fs::read(&path)?;
    let mut record: Record = serde_json::from_slice(&bytes)?;
    assert_eq!(record.retrieved_at_ms, 18_060_000);
    assert_eq!(record.round_trip_ms, 125);
    assert_eq!(record.window.end, 18_060);
    assert_eq!(LIVE, LiveCapability::Poll);
    assert_eq!(POLL_OFFSET_MS, 10_000);
    record.round_trip_ms += 1;
    std::fs::write(path, serde_json::to_vec(&record)?)?;
    assert!(matches!(
        run(dir.path(), request, |_| Err(Error::BudgetExhausted)),
        Err(Error::CoinbaseLedger)
    ));
    Ok(())
}

#[test]
fn terminal_status_and_window_bounds() -> Result<(), Error> {
    assert!(matches!(status(429, b""), Err(Error::RateLimited)));
    assert!(matches!(status(451, b""), Err(Error::GeoBlocked)));
    assert!(matches!(
        status(403, br#"{"message":"Unavailable in your country"}"#),
        Err(Error::GeoBlocked)
    ));
    assert!(matches!(
        status(403, b"Forbidden"),
        Err(Error::HttpStatus(403))
    ));
    assert!(Backfill::new(Product::Btc, 600, 0, 600).is_err());
    assert!(Backfill::new(Product::Btc, 60, 0, 61).is_err());
    assert_eq!(iso8601(1_767_225_600), "2026-01-01T00:00:00Z");
    Ok(())
}

#[test]
fn sends_required_header_on_second_candle_page() -> Result<(), Error> {
    use crate::{RequestBudget, pacing::Pacer};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let server = std::thread::spawn(move || -> std::io::Result<()> {
        let (stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut reader = BufReader::new(stream);
        for (start, end, query, require_agent) in [
            (
                1_767_585_600,
                1_768_665_600,
                "start=2026-01-05T04:00:00Z&end=2026-01-17T15:59:59Z",
                false,
            ),
            (
                1_767_225_600,
                1_767_585_600,
                "start=2026-01-01T00:00:00Z&end=2026-01-05T03:59:59Z",
                true,
            ),
        ] {
            let mut line = String::new();
            reader.read_line(&mut line)?;
            assert_eq!(
                line,
                format!("GET /products/BTC-USD/candles?granularity=3600&{query} HTTP/1.1\r\n")
            );
            let mut has_agent = false;
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line)?, 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    has_agent |=
                        name.eq_ignore_ascii_case("user-agent") && !value.trim().is_empty();
                }
            }

            let (status, body) = if require_agent && !has_agent {
                (
                    "400 Bad Request",
                    r#"{"message":"User-Agent header is required."}"#.to_owned(),
                )
            } else {
                let candles: Vec<_> = (start..end)
                    .step_by(3600)
                    .map(|timestamp| [timestamp, 100, 103, 101, 102, 1])
                    .collect();
                ("200 OK", serde_json::to_string(&candles)?)
            };
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )?;
        }
        Ok(())
    });
    let mut client = CoinbaseClient(PublicClient::coinbase_at(
        endpoint,
        Pacer::at(dir.path().join("pace")),
    )?);
    let request = Backfill::new(Product::Btc, 3600, 1_767_225_600, 1_768_665_600)?;
    let mut budget = RequestBudget::new(2)?;
    let result = client.backfill(dir.path(), request, &mut budget.scope());
    server
        .join()
        .map_err(|_| std::io::Error::other("fixture thread failed"))??;
    let summary = result?;
    assert_eq!(summary.fetched_windows, 2);
    assert_eq!(summary.candles, 400);
    assert_eq!(budget.requests(), 2);
    Ok(())
}
