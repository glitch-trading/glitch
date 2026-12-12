#![allow(clippy::indexing_slicing, clippy::unwrap_used)]

use super::*;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_websockets::ServerBuilder;

fn capture<'a>(root: &'a Path, sources: &'a Sources, instrument: &'a str) -> Capture<'a> {
    Capture::new(root, sources, "bitget", instrument).unwrap()
}

#[tokio::test]
async fn terminal_http_responses_do_not_reconnect() {
    for (status, reason) in [(429, "http_429"), (451, "http_451")] {
        let dir = tempfile::tempdir().unwrap();
        let sources = Sources::load(None).unwrap();
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let endpoint = format!("ws://{}/public", listener.local_addr().unwrap());
        let reply = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let mut length = 0;
            while !request[..length].ends_with(b"\r\n\r\n") {
                assert!(
                    length < request.len(),
                    "request headers exceed fixture limit"
                );
                let received = stream.read(&mut request[length..]).await.unwrap();
                assert!(received > 0, "connection closed before the request headers");
                length += received;
            }
            assert!(request[..length].starts_with(b"GET /public HTTP/1.1\r\n"));
            stream.write_all(format!(
                "HTTP/1.1 {status} Blocked\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ).as_bytes()).await.unwrap();
        };
        let collect = capture(dir.path(), &sources, "BTCUSDT").run(
            |_: &str, max_frame| client(&endpoint, max_frame),
            std::future::pending(),
            Some(ATTEMPTS),
        );
        let (health, ()) = timeout(Duration::from_secs(15), async {
            tokio::join!(collect, reply)
        })
        .await
        .unwrap();
        let health = health.unwrap();
        assert_eq!(health.state, "blocked");
        assert_eq!(health.blocked_reason, Some(reason));
        assert_eq!(health.reconnect_count, 0);
        assert!(!health.completed());
    }
}

async fn session(listener: &TcpListener, product: &str) -> WebSocketStream<TcpStream> {
    let (stream, _) = listener.accept().await.unwrap();
    let (_, mut socket) = ServerBuilder::new().accept(stream).await.unwrap();
    let request = socket.next().await.unwrap().unwrap();
    let subscription: serde_json::Value = serde_json::from_str(request.as_text().unwrap()).unwrap();
    assert_eq!(
        subscription,
        json!({"op":"subscribe","args":[
            {"instType":product,"topic":"books","symbol":"BTCUSDT"},
            {"instType":product,"topic":"publicTrade","symbol":"BTCUSDT"}
        ]})
    );
    socket
}

fn depth(product: &str, action: &str, seq: i64, previous: i64, size: &str) -> Message {
    Message::text(
        json!({
            "arg":{"instType":product,"topic":"books","symbol":"BTCUSDT"},
            "action":action,"data":[{
                "seq":seq,"pseq":previous,"ts":200,"b":[["10",size]],"a":[["11","1"]]
            }]
        })
        .to_string(),
    )
}

#[tokio::test]
async fn resubscribes_and_rebuilds_after_sequence_gap() {
    let dir = tempfile::tempdir().unwrap();
    let sources = Sources::load(None).unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("ws://{}/public", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let replay_frames = async {
        let product = "usdt-futures";
        let mut first = session(&listener, product).await;
        first.send(Message::ping("fixture")).await.unwrap();
        let pong = first.next().await.unwrap().unwrap();
        assert!(pong.is_pong());
        assert_eq!(&pong.as_payload()[..], b"fixture");
        for frame in [
            depth(product, "snapshot", 20, 0, "1"),
            depth(product, "update", 24, 19, "2"),
            depth(product, "update", 28, 25, "3"),
        ] {
            first.send(frame).await.unwrap();
        }
        let close = first.next().await.unwrap().unwrap();
        assert!(close.is_close());
        first.flush().await.unwrap();
        let mut second = session(&listener, product).await;
        second
            .send(depth(product, "snapshot", 1, 0, "4"))
            .await
            .unwrap();
        second.send(Message::text(json!({
            "arg":{"instType":product,"topic":"publicTrade","symbol":"BTCUSDT"},
            "action":"update","data":[{"i":"100","T":201,"S":"sell","p":"10.123456789012345678","v":"0.5"}]
        }).to_string())).await.unwrap();
        second.send(Message::text("{")).await.unwrap();
        assert!(second.next().await.unwrap().unwrap().is_close());
        second.flush().await.unwrap();
        let mut third = session(&listener, product).await;
        third.send(Message::close(None, "")).await.unwrap();
        let mut fourth = session(&listener, product).await;
        stop.send(()).unwrap();
        assert!(fourth.next().await.unwrap().unwrap().is_close());
    };
    let collect = capture(dir.path(), &sources, "BTCUSDT-PERP").run(
        |_: &str, max_frame| client(&endpoint, max_frame),
        async { stopped.await.unwrap() },
        Some(ATTEMPTS),
    );
    let (health, ()) = timeout(Duration::from_secs(15), async {
        tokio::join!(collect, replay_frames)
    })
    .await
    .unwrap();
    let health = health.unwrap();
    assert!(health.completed());
    assert_eq!(health.reconnect_count, 3);
    assert_eq!(health.records, 4);
    let (_, page) = super::super::replay(
        dir.path(),
        &sources,
        "bitget/BTCUSDT-PERP",
        "",
        now_ms().unwrap(),
    )
    .unwrap();
    let events = page["events"].as_array().unwrap();
    assert_eq!(events[1]["bids"][0]["size"], "1");
    assert_eq!(events[2]["reason"], "sequence");
    assert_eq!(events[3]["bids"][0]["size"], "4");
    assert_eq!(events[4]["price"], "10.123456789012345678");
    assert_eq!(events[4]["side"], "sell");
    assert_eq!(events[5]["reason"], "malformed");
    assert_eq!(events[6]["reason"], "disconnect");
    assert_eq!(events[7]["reason"], "capture_boundary");
}

#[test]
fn disabled_config_stops_before_touching_the_archive() {
    let sources = Sources::load(None).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let error = record(dir.path(), &sources, "BTCUSDT", 1).err().unwrap();
    assert!(error.to_string().contains("enabled instrument"));
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[tokio::test]
async fn oversized_message_ends_the_session_before_decoding() {
    let dir = tempfile::tempdir().unwrap();
    let sources = Sources::load(None).unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("ws://{}/public", listener.local_addr().unwrap());
    let mut capture = capture(dir.path(), &sources, "BTCUSDT");
    let collect = async {
        let (mut socket, _) = client(&endpoint, MAX_FRAME as usize)
            .unwrap()
            .connect()
            .await
            .unwrap();
        capture.session(&mut socket).await.unwrap()
    };
    let oversized = async {
        let mut socket = session(&listener, "spot").await;
        socket
            .send(Message::text("x".repeat(MAX_FRAME as usize + 1)))
            .await
            .unwrap();
    };
    let (gap, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(collect, oversized)
    })
    .await
    .unwrap();
    assert!(matches!(gap, Stop::Gap(GapReason::Overflow)));
    assert!(capture.batch.is_empty());
}

#[tokio::test]
async fn coinbase_accepts_a_full_book_snapshot_above_the_default_frame_limit() {
    let dir = tempfile::tempdir().unwrap();
    let sources = Sources::load(None).unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("ws://{}/", listener.local_addr().unwrap());
    let mut capture = Capture::new(dir.path(), &sources, "coinbase", "BTC-USD").unwrap();
    let side = |first: u32, step: i64| {
        (0..8_000_i64)
            .map(|index| json!([format!("{}.01", i64::from(first) + step * index), "1"]))
            .collect::<Vec<_>>()
    };
    let snapshot = json!({"type": "snapshot", "product_id": "BTC-USD",
        "bids": side(40_000, -1), "asks": side(50_000, 1)})
    .to_string();
    assert!(snapshot.len() > MAX_FRAME as usize);
    let max_frame = capture.max_frame;
    let collect = async {
        let (mut socket, _) = client(&endpoint, max_frame)
            .unwrap()
            .connect()
            .await
            .unwrap();
        capture.session(&mut socket).await.unwrap()
    };
    let serve = async {
        let (stream, _) = listener.accept().await.unwrap();
        let (_, mut socket) = ServerBuilder::new().accept(stream).await.unwrap();
        let request = socket.next().await.unwrap().unwrap();
        let subscription: serde_json::Value =
            serde_json::from_str(request.as_text().unwrap()).unwrap();
        assert_eq!(subscription["channels"], json!(["level2_batch", "matches"]));
        socket.send(Message::text(snapshot)).await.unwrap();
        socket.close().await.unwrap();
    };
    let (stop, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(collect, serve)
    })
    .await
    .unwrap();
    assert!(matches!(stop, Stop::Gap(GapReason::Disconnect)));
    assert_eq!(capture.health.books, 1);
}

#[tokio::test]
async fn binance_snapshot_refusal_blocks_the_stream() {
    let dir = tempfile::tempdir().unwrap();
    let sources = Sources::load(None).unwrap();
    let rest = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("ws://{}/stream", listener.local_addr().unwrap());
    sources.endpoints.force(
        services::REST_BINANCE_USD_M,
        &format!("http://{}/", rest.local_addr().unwrap()),
    );
    let mut capture = Capture::new(dir.path(), &sources, "binance", "BTCUSDT").unwrap();
    capture.http = reqwest::Client::new();
    let collect = async {
        let (mut socket, _) = client(&endpoint, MAX_FRAME as usize)
            .unwrap()
            .connect()
            .await
            .unwrap();
        capture.session(&mut socket).await.unwrap()
    };
    let refuse = async {
        let (mut stream, _) = rest.accept().await.unwrap();
        let mut request = [0; 1024];
        let length = stream.read(&mut request).await.unwrap();
        assert!(
            request[..length].starts_with(b"GET /fapi/v1/depth?symbol=BTCUSDT&limit=1000 HTTP/1.1")
        );
        stream
            .write_all(
                b"HTTP/1.1 451 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    };
    let serve = async {
        let (stream, _) = listener.accept().await.unwrap();
        let (_, mut socket) = ServerBuilder::new().accept(stream).await.unwrap();
        let diff = json!({"stream": "btcusdt@depth@100ms", "data": {"e": "depthUpdate",
            "E": 200, "s": "BTCUSDT", "U": 5, "u": 6, "pu": 4,
            "b": [["10", "1"]], "a": [["11", "1"]]}});
        socket.send(Message::text(diff.to_string())).await.unwrap();
        let _ = socket.next().await;
    };
    let (stop, (), ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(collect, refuse, serve)
    })
    .await
    .unwrap();
    assert!(matches!(stop, Stop::Blocked("http_451")));
}

#[test]
fn venue_state_rolls_up_stream_states() {
    let stream = |state, blocked_reason| StreamHealth {
        instrument: "BTC".into(),
        health: Health {
            state,
            blocked_reason,
            ..Health::default()
        },
    };
    let live = || stream("live", None);
    assert_eq!(summarize(false, &[live()]).state, "disabled");
    assert_eq!(summarize(true, &[]).state, "connecting");
    assert_eq!(summarize(true, &[live(), live()]).state, "live");
    assert_eq!(
        summarize(true, &[live(), stream("reconnecting", None)]).state,
        "degraded"
    );
    let blocked = summarize(true, &[live(), stream("blocked", Some("http_429"))]);
    assert_eq!(
        (blocked.state, blocked.blocked_reason),
        ("blocked", Some("http_429"))
    );
}

#[tokio::test]
async fn replacing_the_endpoint_ends_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let sources = Sources::load(None).unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("ws://{}/ws", listener.local_addr().unwrap());
    let mut capture = Capture::new(dir.path(), &sources, "hyperliquid", "BTC").unwrap();
    let collect = async {
        let (mut socket, _) = client(&endpoint, MAX_FRAME as usize)
            .unwrap()
            .connect()
            .await
            .unwrap();
        sources
            .endpoints
            .force(services::WS_HYPERLIQUID, "wss://replacement.example.com/ws");
        capture.session(&mut socket).await.unwrap()
    };
    let serve = async {
        let (stream, _) = listener.accept().await.unwrap();
        let (_, mut socket) = ServerBuilder::new().accept(stream).await.unwrap();
        while let Some(Ok(_)) = socket.next().await {}
    };
    let (stop, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(collect, serve)
    })
    .await
    .unwrap();
    assert!(matches!(stop, Stop::Gap(GapReason::Disconnect)));
    assert_eq!(
        capture.current_endpoint(),
        "wss://replacement.example.com/ws"
    );
}

async fn probe_server(listener: TcpListener, subscriptions: usize, frames: Vec<Value>) {
    let (stream, _) = listener.accept().await.unwrap();
    let (_, mut socket) = ServerBuilder::new().accept(stream).await.unwrap();
    for _ in 0..subscriptions {
        let frame = socket.next().await.unwrap().unwrap();
        assert!(frame.as_text().unwrap().contains("subscribe"));
    }
    for frame in frames {
        socket.send(Message::text(frame.to_string())).await.unwrap();
    }
    while let Some(Ok(_)) = socket.next().await {}
}

async fn run_probe(
    venue: &str,
    instrument: &str,
    subscriptions: usize,
    frames: Vec<Value>,
    deadline: Duration,
) -> Vec<Value> {
    let sources = Sources::load(None).unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = ws_url(
        venue,
        instrument,
        &format!("ws://{}/stream", listener.local_addr().unwrap()),
    );
    let (checks, ()) = tokio::join!(
        probe(
            &sources,
            venue,
            instrument,
            client(&endpoint, MAX_FRAME as usize).unwrap(),
            deadline
        ),
        probe_server(listener, subscriptions, frames)
    );
    checks
        .iter()
        .map(|check| serde_json::to_value(check).unwrap())
        .collect()
}

fn hyperliquid_book(coin: &str) -> Value {
    json!({"channel": "l2Book", "data": {"coin": coin, "time": 1_767_225_600_000_i64,
        "levels": [[{"px": "10", "sz": "1", "n": 1}], [{"px": "11", "sz": "2", "n": 1}]]}})
}

#[tokio::test]
async fn probe_passes_on_the_first_decoded_book() {
    let ack = json!({"channel": "subscriptionResponse", "data": {}});
    let checks = run_probe(
        "hyperliquid",
        "BTC",
        3,
        vec![ack, hyperliquid_book("BTC")],
        Duration::from_secs(5),
    )
    .await;
    let names: Vec<_> = checks.iter().map(|check| check["name"].clone()).collect();
    assert_eq!(names, ["connect", "subscribe", "market data"]);
    assert!(checks.iter().all(|check| check["ok"] == true), "{checks:?}");
    assert!(checks[2]["detail"].as_str().unwrap().contains("book"));
}

#[tokio::test]
async fn binance_probe_skips_depth_diffs_and_accepts_a_trade() {
    let diff = json!({"stream": "btcusdc@depth@100ms", "data": {"e": "depthUpdate",
        "E": 200, "s": "BTCUSDC", "U": 5, "u": 6, "b": [["10", "1"]], "a": []}});
    let trade = json!({"stream": "btcusdc@trade", "data": {"e": "trade", "E": 201,
        "s": "BTCUSDC", "t": 71, "p": "10", "q": "1", "T": 1_767_225_600_200_i64, "m": true}});
    let checks = run_probe(
        "binance",
        "BTCUSDC",
        0,
        vec![diff, trade],
        Duration::from_secs(5),
    )
    .await;
    assert!(checks.iter().all(|check| check["ok"] == true), "{checks:?}");
    assert!(checks[2]["detail"].as_str().unwrap().contains("trade"));
}

#[tokio::test]
async fn probe_rejects_a_message_the_decoder_refuses() {
    let checks = run_probe(
        "hyperliquid",
        "BTC",
        3,
        vec![hyperliquid_book("ETH")],
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        (&checks[2]["name"], &checks[2]["ok"]),
        (&json!("market data"), &json!(false))
    );
    assert!(checks[2]["detail"].as_str().unwrap().contains("malformed"));
}

#[tokio::test]
async fn probe_fails_when_no_market_data_arrives_in_time() {
    let checks = run_probe(
        "hyperliquid",
        "BTC",
        3,
        Vec::new(),
        Duration::from_millis(300),
    )
    .await;
    assert_eq!(
        (&checks[2]["name"], &checks[2]["ok"]),
        (&json!("market data"), &json!(false))
    );
}

#[tokio::test]
async fn probe_reports_a_refused_upgrade() {
    let sources = Sources::load(None).unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("ws://{}/ws", listener.local_addr().unwrap());
    let refuse = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 1024];
        let _read = stream.read(&mut request).await.unwrap();
        stream
            .write_all(
                b"HTTP/1.1 451 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    };
    let (checks, ()) = tokio::join!(
        probe(
            &sources,
            "hyperliquid",
            "BTC",
            client(&endpoint, MAX_FRAME as usize).unwrap(),
            Duration::from_secs(5)
        ),
        refuse
    );
    assert_eq!(checks.len(), 1);
    let check = serde_json::to_value(&checks[0]).unwrap();
    assert_eq!(
        (&check["name"], &check["ok"]),
        (&json!("connect"), &json!(false))
    );
    assert!(check["detail"].as_str().unwrap().contains("451"));
}

#[tokio::test]
async fn public_resolver_refuses_private_addresses() {
    for host in [
        "127.0.0.1",
        "[::1]",
        "10.0.0.8",
        "localhost",
        "router.local",
    ] {
        assert!(
            PublicResolver.resolve(host, 443).await.is_err(),
            "{host} resolved"
        );
    }
}
