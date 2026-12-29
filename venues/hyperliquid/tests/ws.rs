//! WebSocket feed end to end: fake Hyperliquid (REST + WebSocket) -> venue-hl -> gRPC events.

use std::time::Duration;

use serde_json::json;
use tokio::net::TcpListener;
use tokio_stream::StreamExt;
use venue_hl::{config::Config, now_ms, testing::FakeHl};
use venue_proto::v1::{
    event, venue_service_client::VenueServiceClient, AddPriceAlertRequest, Event, PriceDirection,
    StreamEventsRequest,
};

const ADDR: &str = "0x00000000000000000000000000000000000000cc";
type Client = VenueServiceClient<tonic::transport::Channel>;

/// Long REST intervals, so anything that happens fast in these tests came from the WebSocket.
async fn start(fake: &FakeHl) -> Client {
    let api = fake.start().await;
    let cfg = Config::from_lookup(|k| match k {
        "HL_ADDRESS" => Some(ADDR.into()),
        "HL_API_URL" => Some(api.clone()),
        "POLL_SECS" => Some("300".into()),
        "RECONCILE_SECS" => Some("300".into()),
        "HEARTBEAT_SECS" => Some("1".into()),
        _ => None,
    })
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(venue_hl::serve(cfg, listener, std::future::pending()));
    let client = VenueServiceClient::connect(url).await.unwrap();
    // Wait until the feed has subscribed: 2 user streams + 3 per dex ("", xyz, flx).
    for _ in 0..50 {
        if fake.subscription_count().await >= 11 {
            return client;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "venue never subscribed; got {}",
        fake.subscription_count().await
    );
}

async fn next_matching(
    s: &mut tonic::Streaming<Event>,
    within: Duration,
    f: impl Fn(&event::Kind) -> bool,
) -> Option<event::Kind> {
    let deadline = tokio::time::Instant::now() + within;
    while let Ok(Some(Ok(ev))) = tokio::time::timeout_at(deadline, s.next()).await {
        if let Some(k) = ev.kind {
            if f(&k) {
                return Some(k);
            }
        }
    }
    None
}

#[tokio::test]
async fn subscribes_to_every_dex() {
    let fake = FakeHl::with_defaults();
    start(&fake).await;
    let subs = fake.subscriptions.lock().await.clone();
    for dex in ["xyz", "flx"] {
        assert!(
            subs.contains(&json!({"type": "clearinghouseState", "user": ADDR, "dex": dex})),
            "{subs:?}"
        );
        assert!(subs.contains(&json!({"type": "allMids", "dex": dex})));
    }
    assert!(subs.contains(&json!({"type": "userFills", "user": ADDR})));
    assert!(subs.contains(&json!({"type": "orderUpdates", "user": ADDR})));
}

#[tokio::test]
async fn new_unprotected_position_alerts_within_seconds() {
    let fake = FakeHl::with_defaults();
    let mut c = start(&fake).await;
    let mut s = c
        .stream_events(StreamEventsRequest {})
        .await
        .unwrap()
        .into_inner();

    // A position opens on the flx dex with no stop: pushed over the WebSocket only.
    let state = json!({"marginSummary":{"accountValue":"50","totalNtlPos":"100","totalRawUsd":"0","totalMarginUsed":"10"},
        "crossMaintenanceMarginUsed":"1","withdrawable":"0",
        "assetPositions":[{"type":"oneWay","position":{"coin":"flx:GOLD","szi":"1.0","leverage":{"type":"cross","value":5},
          "entryPx":"2400","positionValue":"2400","unrealizedPnl":"0","liquidationPx":"2000","marginUsed":"480"}}],
        "time": now_ms()});
    fake.push(json!({"channel": "clearinghouseState", "data": {"dex": "flx", "user": ADDR, "clearinghouseState": state}}));

    let hit = next_matching(
        &mut s,
        Duration::from_secs(4),
        |k| matches!(k, event::Kind::Alert(a) if a.code == "NO_STOP" && a.symbol == "flx:GOLD"),
    )
    .await;
    let Some(event::Kind::Alert(a)) = hit else {
        panic!("no NO_STOP alert for flx:GOLD")
    };
    assert!(a.message.contains("entry 2400"), "{}", a.message);
}

#[tokio::test]
async fn order_change_triggers_refresh_and_clears_condition() {
    let fake = FakeHl::with_defaults();
    let mut c = start(&fake).await;
    // ETH short starts without a stop. The trader adds one: REST now shows it, and the
    // WebSocket announces an order update on the main dex.
    fake.set(
        "frontendOpenOrders",
        json!([{"coin":"ETH","side":"B","limitPx":"3500","sz":"2","oid":99,"timestamp":0,"isTrigger":true,
                "triggerPx":"3300","reduceOnly":true,"orderType":"Stop Market"}]),
    )
    .await;
    fake.push(
        json!({"channel": "orderUpdates", "data": [{"order": {"coin": "ETH"}, "status": "open"}]}),
    );

    // The live view (served while the feed is up) should show the stop within ~2 s.
    let mut protected = false;
    for _ in 0..30 {
        let ps = c
            .list_positions(venue_proto::v1::ListPositionsRequest {})
            .await
            .unwrap()
            .into_inner()
            .positions;
        if ps.iter().any(|p| p.symbol == "ETH" && p.has_exchange_stop) {
            protected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        protected,
        "ETH stop never picked up from the order-update trigger"
    );
}

#[tokio::test]
async fn fills_and_price_alerts_from_the_stream() {
    let fake = FakeHl::with_defaults();
    let mut c = start(&fake).await;
    c.add_price_alert(AddPriceAlertRequest {
        symbol: "xyz:NVDA".into(),
        direction: PriceDirection::Above.into(),
        price: "200".into(),
    })
    .await
    .unwrap();
    let mut s = c
        .stream_events(StreamEventsRequest {})
        .await
        .unwrap()
        .into_inner();

    fake.push(json!({"channel": "allMids", "data": {"dex": "xyz", "mids": {"xyz:NVDA": "201.5"}}}));
    assert!(
        next_matching(
            &mut s,
            Duration::from_secs(4),
            |k| matches!(k, event::Kind::Alert(a) if a.code == "PRICE")
        )
        .await
        .is_some(),
        "price alert did not fire from a pushed mid"
    );

    let fill = json!({"coin":"BTC","px":"60000","sz":"0.01","side":"A","time": now_ms() + 1000,"closedPnl":"5","fee":"0.2","oid":1,"tid":42});
    fake.push(json!({"channel": "userFills", "data": {"isSnapshot": true, "user": ADDR, "fills": [fill.clone()]}}));
    fake.push(json!({"channel": "userFills", "data": {"user": ADDR, "fills": [fill]}}));
    let got = next_matching(&mut s, Duration::from_secs(4), |k| {
        matches!(k, event::Kind::Fill(_))
    })
    .await;
    let Some(event::Kind::Fill(f)) = got else {
        panic!("no fill event")
    };
    assert_eq!((f.symbol.as_str(), f.size.as_str()), ("BTC", "-0.01"));
}

#[tokio::test]
async fn falls_back_to_rest_polling_when_websocket_is_down() {
    let fake = FakeHl::with_defaults();
    let api = fake.start().await;
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_ws = format!("ws://{}/ws", dead.local_addr().unwrap());
    drop(dead);
    let cfg = Config::from_lookup(|k| match k {
        "HL_ADDRESS" => Some(ADDR.into()),
        "HL_API_URL" => Some(api.clone()),
        "HL_WS_URL" => Some(dead_ws.clone()),
        "POLL_SECS" => Some("1".into()),
        "RECONCILE_SECS" => Some("300".into()),
        _ => None,
    })
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(venue_hl::serve(cfg, listener, std::future::pending()));
    let mut c = VenueServiceClient::connect(url).await.unwrap();
    let mut s = c
        .stream_events(StreamEventsRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(
        next_matching(
            &mut s,
            Duration::from_secs(5),
            |k| matches!(k, event::Kind::Alert(a) if a.code == "NO_STOP" && a.symbol == "ETH")
        )
        .await
        .is_some(),
        "no alert via REST fallback"
    );
    assert_eq!(
        fake.subscription_count().await,
        0,
        "nothing should have reached the fake websocket"
    );
}
