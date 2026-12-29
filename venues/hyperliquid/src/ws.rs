//! Hyperliquid WebSocket feed: pushes account changes instead of polling.
//!
//! Subscriptions (one connection):
//! - `clearinghouseState` per perp dex: positions, margin, liquidation prices
//! - `openOrders` per perp dex and `orderUpdates`: used as *triggers* to refresh that dex's
//!   orders over REST (`frontendOpenOrders` carries the trigger/stop details we rely on)
//! - `userFills`: fills as they happen (the initial snapshot is skipped)
//! - `allMids` per perp dex: live prices for price alerts and liquidation distance
//!
//! The loop pings every 30 s (Hyperliquid closes idle connections after 60 s), treats 60 s
//! without any message as a dead connection, and reconnects with backoff, re-subscribing
//! from scratch. Correctness never depends on the stream alone: the monitor also reconciles
//! over REST on connect and periodically.

use std::{collections::HashMap, time::Duration};

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

use crate::hl::{dex_of, ClearinghouseState, InfoClient, UserFill};

#[derive(Debug, Clone)]
pub enum WsEvent {
    Connected,
    Disconnected(String),
    State {
        dex: String,
        state: Box<ClearinghouseState>,
    },
    OrdersChanged {
        dex: String,
    },
    Fills(Vec<UserFill>),
    Mids(HashMap<String, String>),
}

/// `https://api.hyperliquid.xyz` -> `wss://api.hyperliquid.xyz/ws`
pub fn ws_url(api_url: &str) -> String {
    let base = api_url.trim_end_matches('/');
    let base = base
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    format!("{base}/ws")
}

pub fn subscriptions(user: &str, dexes: &[String]) -> Vec<Value> {
    let mut subs = vec![
        json!({"type": "userFills", "user": user}),
        json!({"type": "orderUpdates", "user": user}),
    ];
    for d in dexes {
        let with_dex = |mut v: Value| {
            if !d.is_empty() {
                v["dex"] = Value::String(d.clone());
            }
            v
        };
        subs.push(with_dex(
            json!({"type": "clearinghouseState", "user": user}),
        ));
        subs.push(with_dex(json!({"type": "openOrders", "user": user})));
        subs.push(with_dex(json!({"type": "allMids"})));
    }
    subs
}

/// Parse one server message into zero or more events (pure; unit-tested).
pub fn parse(text: &str) -> Vec<WsEvent> {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return vec![];
    };
    let data = &v["data"];
    let dex = || data["dex"].as_str().unwrap_or_default().to_string();
    match v["channel"].as_str().unwrap_or_default() {
        "clearinghouseState" => {
            serde_json::from_value::<ClearinghouseState>(data["clearinghouseState"].clone())
                .map(|state| {
                    vec![WsEvent::State {
                        dex: dex(),
                        state: Box::new(state),
                    }]
                })
                .unwrap_or_default()
        }
        "openOrders" => vec![WsEvent::OrdersChanged { dex: dex() }],
        "orderUpdates" => {
            let mut dexes: Vec<String> = data
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|u| u["order"]["coin"].as_str())
                        .map(|c| dex_of(c).to_string())
                        .collect()
                })
                .unwrap_or_default();
            dexes.sort();
            dexes.dedup();
            dexes
                .into_iter()
                .map(|dex| WsEvent::OrdersChanged { dex })
                .collect()
        }
        "userFills" => {
            if data["isSnapshot"].as_bool().unwrap_or(false) {
                return vec![]; // history replay on subscribe, not new fills
            }
            serde_json::from_value::<Vec<UserFill>>(data["fills"].clone())
                .map(|f| {
                    if f.is_empty() {
                        vec![]
                    } else {
                        vec![WsEvent::Fills(f)]
                    }
                })
                .unwrap_or_default()
        }
        "allMids" => serde_json::from_value::<HashMap<String, String>>(data["mids"].clone())
            .map(|m| vec![WsEvent::Mids(m)])
            .unwrap_or_default(),
        _ => vec![], // subscriptionResponse, pong, error
    }
}

const PING_EVERY: Duration = Duration::from_secs(30);
const STALE_AFTER: Duration = Duration::from_secs(60);

/// Run forever, sending events to `tx`. Returns only if the receiver is dropped.
pub async fn run(url: String, user: String, client: InfoClient, tx: mpsc::Sender<WsEvent>) {
    let mut backoff = Duration::from_secs(1);
    loop {
        let reason = match session(&url, &user, &client, &tx).await {
            Ok(()) => return, // receiver gone: shutting down
            Err(e) => format!("{e:#}"),
        };
        warn!(error = %reason, "hyperliquid websocket disconnected");
        if tx.send(WsEvent::Disconnected(reason)).await.is_err() {
            return;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// One connection. `Ok(())` means the event receiver was dropped; errors mean reconnect.
async fn session(
    url: &str,
    user: &str,
    client: &InfoClient,
    tx: &mpsc::Sender<WsEvent>,
) -> anyhow::Result<()> {
    let dexes = client.perp_dexes().await?;
    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(url),
    )
    .await
    .map_err(|_| anyhow::anyhow!("connect timed out"))??;
    for s in subscriptions(user, &dexes) {
        ws.send(Message::text(
            json!({"method": "subscribe", "subscription": s}).to_string(),
        ))
        .await?;
    }
    info!(dexes = dexes.len(), "hyperliquid websocket connected");
    if tx.send(WsEvent::Connected).await.is_err() {
        return Ok(());
    }

    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    let mut last_msg = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = ping.tick() => {
                if last_msg.elapsed() > STALE_AFTER {
                    anyhow::bail!("no messages for {STALE_AFTER:?}");
                }
                ws.send(Message::text(r#"{"method":"ping"}"#)).await?;
            }
            msg = ws.next() => {
                let msg = match msg {
                    None => anyhow::bail!("stream ended"),
                    Some(m) => m?,
                };
                last_msg = tokio::time::Instant::now();
                match msg {
                    Message::Text(t) => {
                        for ev in parse(t.as_str()) {
                            if tx.send(ev).await.is_err() {
                                return Ok(());
                            }
                        }
                    }
                    Message::Ping(p) => ws.send(Message::Pong(p)).await?,
                    Message::Close(c) => anyhow::bail!("server closed: {c:?}"),
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_from_api_base() {
        assert_eq!(
            ws_url("https://api.hyperliquid.xyz"),
            "wss://api.hyperliquid.xyz/ws"
        );
        assert_eq!(
            ws_url("https://api.hyperliquid-testnet.xyz/"),
            "wss://api.hyperliquid-testnet.xyz/ws"
        );
        assert_eq!(ws_url("http://127.0.0.1:9000"), "ws://127.0.0.1:9000/ws");
    }

    #[test]
    fn subscriptions_cover_every_dex() {
        let s = subscriptions("0xabc", &["".into(), "xyz".into()]);
        assert_eq!(s.len(), 2 + 3 * 2);
        assert!(s.contains(&json!({"type": "clearinghouseState", "user": "0xabc", "dex": "xyz"})));
        assert!(s.contains(&json!({"type": "clearinghouseState", "user": "0xabc"})));
        assert!(s.contains(&json!({"type": "allMids", "dex": "xyz"})));
    }

    #[test]
    fn parses_state_orders_fills_mids() {
        let st = r#"{"channel":"clearinghouseState","data":{"dex":"xyz","user":"0xabc","clearinghouseState":
            {"marginSummary":{"accountValue":"1.0","totalNtlPos":"0","totalRawUsd":"0","totalMarginUsed":"0"},
             "crossMaintenanceMarginUsed":"0","withdrawable":"0","assetPositions":[],"time":5}}}"#;
        assert!(matches!(&parse(st)[..], [WsEvent::State { dex, .. }] if dex == "xyz"));

        let ou = r#"{"channel":"orderUpdates","data":[{"order":{"coin":"xyz:NVDA"},"status":"open"},
            {"order":{"coin":"BTC"},"status":"canceled"},{"order":{"coin":"xyz:TSLA"},"status":"open"}]}"#;
        let dexes: Vec<String> = parse(ou)
            .into_iter()
            .map(|e| match e {
                WsEvent::OrdersChanged { dex } => dex,
                _ => panic!(),
            })
            .collect();
        assert_eq!(dexes, vec!["".to_string(), "xyz".to_string()]);

        let snap = r#"{"channel":"userFills","data":{"isSnapshot":true,"user":"0xabc","fills":[{"coin":"BTC","px":"1","sz":"1","side":"B","time":1,"oid":1,"tid":1}]}}"#;
        assert!(parse(snap).is_empty(), "history snapshot is not new fills");
        let live = snap.replace(r#""isSnapshot":true,"#, "");
        assert!(matches!(&parse(&live)[..], [WsEvent::Fills(f)] if f.len() == 1));

        let mids = r#"{"channel":"allMids","data":{"dex":"xyz","mids":{"xyz:NVDA":"182.5"}}}"#;
        assert!(matches!(&parse(mids)[..], [WsEvent::Mids(m)] if m["xyz:NVDA"] == "182.5"));

        assert!(parse(r#"{"channel":"pong"}"#).is_empty());
        assert!(parse("not json").is_empty());
    }
}
