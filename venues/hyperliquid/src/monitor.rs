//! Background monitor: keeps a live view of the account, evaluates alerts, emits fills.
//!
//! Data sources, in order of preference:
//! 1. Hyperliquid WebSocket (`ws.rs`): positions, order changes, fills and prices pushed
//!    as they happen. Order changes trigger a targeted REST refresh of that dex's orders.
//! 2. REST reconciliation: a full refresh on every (re)connect and every `RECONCILE_SECS`,
//!    so nothing depends on the stream alone.
//! 3. REST polling every `POLL_SECS` (positions *and* fills) while the WebSocket is down.
//!
//! Events fan out to every `StreamEvents` subscriber via a broadcast channel.

use std::{
    collections::{BTreeSet, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use tokio::sync::{broadcast, mpsc, Mutex, RwLock};
use tracing::{info, warn};
use venue_proto::v1::{event, Alert, Event, Fill, PriceAlert, Severity};

use crate::{
    alerts::{AlertEngine, Raised, Thresholds},
    config::Config,
    hl::{dex_of, InfoClient, UserFill},
    now_ms,
    snapshot::{Live, Scope, Snapshot},
    ws::{self, WsEvent},
};

/// State shared between the gRPC service and the monitor.
pub struct Shared {
    pub price_alerts: Mutex<Vec<PriceAlert>>,
    /// Conditions true as of the last evaluation; replayed to new subscribers.
    pub active_alerts: Mutex<Vec<Raised>>,
    /// Some data source (WebSocket or REST) is currently healthy.
    pub connected: AtomicBool,
    /// The WebSocket feed is up, so `live` is current to within about a second.
    pub ws_connected: AtomicBool,
    /// Latest evaluated snapshot (served to read RPCs while the feed is up).
    pub live: RwLock<Option<Snapshot>>,
    pub events: broadcast::Sender<Event>,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        let (events, _) = broadcast::channel(256);
        Arc::new(Self {
            price_alerts: Mutex::new(Vec::new()),
            active_alerts: Mutex::new(Vec::new()),
            connected: AtomicBool::new(false),
            ws_connected: AtomicBool::new(false),
            live: RwLock::new(None),
            events,
        })
    }

    pub fn emit(&self, severity: Severity, kind: event::Kind) {
        // No subscribers is fine: alerts are best-effort pushes; state is queryable.
        let _ = self.events.send(Event {
            time_ms: now_ms(),
            severity: severity.into(),
            kind: Some(kind),
        });
    }
}

const FAILS_BEFORE_ALERT: u32 = 3;

struct Monitor {
    cfg: Config,
    client: InfoClient,
    shared: Arc<Shared>,
    th: Thresholds,
    engine: AlertEngine,
    live: Live,
    have_baseline: bool,
    ws_up: bool,
    rest_fails: u32,
    alerted_down: bool,
    dirty: bool,
    pending_orders: BTreeSet<String>,
    fills_cursor: i64,
    seen_fills: HashSet<(u64, i64)>,
}

pub async fn run(cfg: Config, client: InfoClient, shared: Arc<Shared>) {
    let (tx, mut rx) = mpsc::channel::<WsEvent>(1024);
    let feed = tokio::spawn(ws::run(
        cfg.ws_url.clone(),
        cfg.address.clone(),
        client.clone(),
        tx,
    ));

    let mut m = Monitor {
        th: cfg.thresholds.clone(),
        cfg,
        client,
        shared,
        engine: AlertEngine::default(),
        live: Live::default(),
        have_baseline: false,
        ws_up: false,
        rest_fails: 0,
        alerted_down: false,
        dirty: false,
        pending_orders: BTreeSet::new(),
        // Start from "now" so a restart does not replay history as new fills.
        fills_cursor: now_ms(),
        seen_fills: HashSet::new(),
    };
    let mut reconcile = tokio::time::interval(m.cfg.reconcile);
    let mut fallback = tokio::time::interval(m.cfg.poll);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    for t in [&mut reconcile, &mut fallback, &mut tick] {
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    }

    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(ev) => m.on_ws(ev).await,
                None => break,
            },
            _ = reconcile.tick() => m.reconcile().await,
            _ = fallback.tick(), if !m.ws_up => {
                m.reconcile().await;
                m.poll_fills().await;
            }
            _ = tick.tick() => {
                m.refresh_pending_orders().await;
                if m.dirty {
                    m.evaluate().await;
                }
            }
        }
    }
    feed.abort();
}

impl Monitor {
    async fn on_ws(&mut self, ev: WsEvent) {
        match ev {
            WsEvent::Connected => {
                self.ws_up = true;
                self.shared.ws_connected.store(true, Ordering::Relaxed);
                // Anything may have changed while disconnected: full refresh and fill catch-up.
                self.reconcile().await;
                self.poll_fills().await;
            }
            WsEvent::Disconnected(why) => {
                if self.ws_up {
                    info!(reason = %why, "websocket down; falling back to REST polling");
                }
                self.ws_up = false;
                self.shared.ws_connected.store(false, Ordering::Relaxed);
            }
            WsEvent::State { dex, state } => {
                let new_dex =
                    !state.asset_positions.is_empty() && !self.live.metas.contains_key(&dex);
                self.live.states.insert(dex.clone(), *state);
                if new_dex {
                    // First position on this dex: fetch its orders (stops) and markets.
                    self.pending_orders.insert(dex);
                }
                self.dirty = true;
            }
            WsEvent::OrdersChanged { dex } => {
                self.pending_orders.insert(dex);
            }
            WsEvent::Fills(fills) => self.emit_fills(fills),
            WsEvent::Mids(mids) => {
                self.live.mids.extend(mids);
                self.dirty = true;
            }
        }
    }

    fn scope(&self, price_alert_dexes: Vec<String>) -> Scope {
        // Keep fetching orders for any dex we already track orders on (e.g. a resting entry
        // limit with SL/TP on a dex with no position yet).
        let mut extra = price_alert_dexes;
        extra.extend(
            self.live
                .orders
                .iter()
                .filter(|(_, o)| !o.is_empty())
                .map(|(d, _)| d.clone()),
        );
        Scope {
            all_orders: false,
            extra_dexes: extra,
        }
    }

    async fn reconcile(&mut self) {
        let alert_dexes: Vec<String> = self
            .shared
            .price_alerts
            .lock()
            .await
            .iter()
            .map(|a| dex_of(&a.symbol).to_string())
            .collect();
        let scope = self.scope(alert_dexes);
        match Live::fetch(&self.client, &self.cfg.address, &scope).await {
            Ok(fresh) => {
                self.live.replace_from(fresh);
                self.have_baseline = true;
                self.rest_fails = 0;
                if self.alerted_down {
                    self.alerted_down = false;
                    info!("hyperliquid API recovered");
                    self.shared.emit(
                        Severity::Info,
                        event::Kind::Alert(api_alert("Hyperliquid API reachable again")),
                    );
                }
                self.dirty = true;
            }
            Err(e) => {
                self.rest_fails += 1;
                warn!(error = %format!("{e:#}"), fails = self.rest_fails, ws = self.ws_up, "reconcile failed");
                // With the WebSocket up we still have live data; only alert when blind.
                if !self.ws_up && self.rest_fails >= FAILS_BEFORE_ALERT && !self.alerted_down {
                    self.alerted_down = true;
                    self.shared.emit(
                        Severity::Warn,
                        event::Kind::Alert(api_alert(&format!("Hyperliquid API failing: {e:#}"))),
                    );
                }
            }
        }
        self.shared
            .connected
            .store(self.ws_up || self.rest_fails == 0, Ordering::Relaxed);
    }

    /// Targeted refresh of orders (and markets, for newly active dexes) after a change.
    async fn refresh_pending_orders(&mut self) {
        if self.pending_orders.is_empty() || !self.have_baseline {
            return;
        }
        for dex in std::mem::take(&mut self.pending_orders) {
            match self.client.open_orders(&self.cfg.address, &dex).await {
                Ok(o) => {
                    self.live.orders.insert(dex.clone(), o);
                    self.dirty = true;
                }
                Err(e) => {
                    warn!(dex = %dex, error = %format!("{e:#}"), "orders refresh failed; will retry");
                    self.pending_orders.insert(dex);
                    continue;
                }
            }
            if self.live.active_dexes().contains(&dex) && !self.live.metas.contains_key(&dex) {
                match self.client.meta_and_ctxs(&dex).await {
                    Ok(meta) => {
                        self.live.metas.insert(dex, meta);
                    }
                    Err(e) => warn!(error = %format!("{e:#}"), "markets refresh failed"),
                }
            }
        }
    }

    async fn poll_fills(&mut self) {
        match self
            .client
            .fills_since(&self.cfg.address, self.fills_cursor)
            .await
        {
            Ok(f) => self.emit_fills(f),
            Err(e) => warn!(error = %format!("{e:#}"), "fills poll failed"),
        }
    }

    fn emit_fills(&mut self, fills: Vec<UserFill>) {
        // Ignore anything older than our start/cursor (e.g. replays after reconnect).
        let fills: Vec<UserFill> = fills
            .into_iter()
            .filter(|f| f.time >= self.fills_cursor)
            .collect();
        for f in new_fills(fills, &mut self.fills_cursor, &mut self.seen_fills) {
            self.shared
                .emit(Severity::Info, event::Kind::Fill(map_fill(&f)));
        }
    }

    async fn evaluate(&mut self) {
        if !self.have_baseline {
            return;
        }
        self.dirty = false;
        let snap = self.live.snapshot();
        let pending = self.shared.price_alerts.lock().await.clone();
        let ev = self.engine.evaluate(&snap, &self.th, &pending, now_ms());
        if !ev.fired_price_alerts.is_empty() {
            let fired = ev.fired_price_alerts;
            self.shared
                .price_alerts
                .lock()
                .await
                .retain(|a| !fired.contains(&a.alert_id));
        }
        *self.shared.active_alerts.lock().await = ev.active;
        *self.shared.live.write().await = Some(snap);
        for r in ev.raised {
            self.shared.emit(r.severity, event::Kind::Alert(r.alert));
        }
    }
}

fn api_alert(msg: &str) -> Alert {
    Alert {
        symbol: String::new(),
        code: "VENUE_API".into(),
        message: msg.into(),
    }
}

/// Dedupe fills across polls. The cursor stays at the newest fill time (inclusive
/// query), so same-millisecond fills are not lost; `seen` filters repeats.
pub fn new_fills(
    mut fills: Vec<UserFill>,
    cursor: &mut i64,
    seen: &mut HashSet<(u64, i64)>,
) -> Vec<UserFill> {
    fills.sort_by_key(|f| f.time);
    let fresh: Vec<UserFill> = fills
        .into_iter()
        .filter(|f| seen.insert((f.tid, f.time)))
        .collect();
    if let Some(last) = fresh.last() {
        *cursor = (*cursor).max(last.time);
    }
    // Entries older than the cursor can never be returned again by an inclusive query.
    let c = *cursor;
    seen.retain(|(_, t)| *t >= c);
    fresh
}

pub fn map_fill(f: &UserFill) -> Fill {
    Fill {
        symbol: f.coin.clone(),
        size: if f.side == "A" {
            format!("-{}", f.sz)
        } else {
            f.sz.clone()
        },
        price: f.px.clone(),
        fee: f.fee.clone(),
        closed_pnl: f.closed_pnl.clone(),
        order_id: f.oid.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(tid: u64, time: i64, side: &str) -> UserFill {
        UserFill {
            coin: "BTC".into(),
            px: "59000".into(),
            sz: "0.01".into(),
            side: side.into(),
            time,
            closed_pnl: "0".into(),
            fee: "0.1".into(),
            oid: 7,
            tid,
        }
    }

    #[test]
    fn dedupes_across_polls_including_same_ms() {
        let (mut cur, mut seen) = (0, HashSet::new());
        let a = new_fills(
            vec![fill(1, 10, "B"), fill(2, 20, "A")],
            &mut cur,
            &mut seen,
        );
        assert_eq!(a.len(), 2);
        assert_eq!(cur, 20);
        // Next poll (inclusive from 20) returns tid 2 again plus a same-ms tid 3.
        let b = new_fills(
            vec![fill(2, 20, "A"), fill(3, 20, "B")],
            &mut cur,
            &mut seen,
        );
        assert_eq!(b.iter().map(|f| f.tid).collect::<Vec<_>>(), vec![3]);
        let c = new_fills(
            vec![fill(2, 20, "A"), fill(3, 20, "B")],
            &mut cur,
            &mut seen,
        );
        assert!(c.is_empty());
    }

    #[test]
    fn sell_fill_is_negative() {
        assert_eq!(map_fill(&fill(1, 1, "A")).size, "-0.01");
        assert_eq!(map_fill(&fill(1, 1, "B")).size, "0.01");
    }
}
