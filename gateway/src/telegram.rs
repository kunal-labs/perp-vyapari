//! Telegram transport: owner-only command handling and pushing venue events.

use std::{sync::Arc, time::Duration};

use anyhow::{bail, Context, Result};
use teloxide::{
    prelude::*,
    types::{MessageId, ParseMode, ThreadId},
};
use tokio_stream::StreamExt;
use tracing::{info, warn};
use venue_proto::v1::{event, StreamEventsRequest};

use crate::{app::App, format};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner(pub u64);

/// Read the bot token from a file (never from argv or plain env, never logged).
pub fn read_token(path: &str) -> Result<String> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read TELEGRAM_TOKEN_FILE {path}"))?;
    let t = raw.trim().to_string();
    // Format: <bot id digits>:<secret>. Validate shape without echoing it.
    let ok = t.split_once(':').is_some_and(|(id, s)| {
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && s.len() >= 30
    });
    if !ok {
        bail!("TELEGRAM_TOKEN_FILE does not contain a bot token");
    }
    Ok(t)
}

pub fn parse_owner(raw: Option<String>) -> Result<Owner> {
    let raw = raw.context("TELEGRAM_OWNER_ID is required (your numeric Telegram user id)")?;
    let id: u64 = raw
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("TELEGRAM_OWNER_ID must be numeric (not a @username)"))?;
    if id == 0 {
        bail!("TELEGRAM_OWNER_ID must be non-zero");
    }
    Ok(Owner(id))
}

/// Where alerts and fills are posted: a chat (the owner's DM by default, or a group)
/// and optionally a forum topic in that group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dest {
    pub chat: i64,
    pub thread: Option<i32>,
}

/// `TELEGRAM_CHAT_ID` (e.g. `-1004339119014` for a supergroup) and `TELEGRAM_THREAD_ID`
/// (forum topic id, e.g. `16`). Without a chat id, notifications go to the owner's DM.
pub fn parse_dest(owner: Owner, chat: Option<String>, thread: Option<String>) -> Result<Dest> {
    let chat = match chat.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => owner.0 as i64,
        Some(c) => c
            .parse()
            .map_err(|_| anyhow::anyhow!("TELEGRAM_CHAT_ID must be a numeric chat id"))?,
    };
    let thread = match thread.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(t) => {
            let id: i32 = t
                .parse()
                .map_err(|_| anyhow::anyhow!("TELEGRAM_THREAD_ID must be a numeric topic id"))?;
            if id <= 0 {
                bail!("TELEGRAM_THREAD_ID must be positive");
            }
            Some(id)
        }
    };
    if thread.is_some() && chat > 0 {
        bail!("TELEGRAM_THREAD_ID needs TELEGRAM_CHAT_ID set to a group (negative id)");
    }
    Ok(Dest { chat, thread })
}

/// Commands are accepted only from the owner, either in a private chat with the bot or in
/// the configured notification group. Everything else is silently ignored.
pub fn accepts(msg: &Message, owner: Owner, dest: Dest) -> bool {
    let from_owner = msg.from.as_ref().is_some_and(|u| u.id.0 == owner.0);
    from_owner && (msg.chat.is_private() || msg.chat.id.0 == dest.chat)
}

async fn send(bot: &Bot, chat: i64, thread: Option<i32>, text: String) {
    for chunk in split_message(&text, 4000) {
        let mut req = bot
            .send_message(ChatId(chat), chunk)
            .parse_mode(ParseMode::Html);
        if let Some(t) = thread {
            req = req.message_thread_id(ThreadId(MessageId(t)));
        }
        if let Err(e) = req.await {
            warn!(error = %e, chat, thread, "telegram send failed");
        }
    }
}

/// Split on line boundaries to stay under Telegram's 4096-char message limit.
pub fn split_message(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in text.split_inclusive('\n') {
        if cur.chars().count() + line.chars().count() > max && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        cur.push_str(line);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Long-poll Telegram until `shutdown` resolves.
pub async fn run(
    bot: Bot,
    owner: Owner,
    dest: Dest,
    app: App,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let me = bot
        .get_me()
        .await
        .context("telegram getMe failed (bad token?)")?;
    info!(bot = %me.username(), chat = dest.chat, thread = dest.thread, "telegram connected");

    for name in app.venue_names() {
        tokio::spawn(forward_events(bot.clone(), dest, app.clone(), name));
    }

    let app = Arc::new(app);
    let handler = Update::filter_message().endpoint(
        |bot: Bot, msg: Message, owner: Owner, dest: Dest, app: Arc<App>| async move {
            if !accepts(&msg, owner, dest) {
                let from = msg.from.as_ref().map(|u| u.id.0).unwrap_or_default();
                warn!(
                    from,
                    chat = msg.chat.id.0,
                    "ignored message (not the owner, or not an allowed chat)"
                );
                return respond(());
            }
            if let Some(text) = msg.text() {
                if let Some(reply) = app.handle(text).await {
                    // Reply where the command was sent (DM, group, or the same forum topic).
                    send(&bot, msg.chat.id.0, msg.thread_id.map(|t| t.0 .0), reply).await;
                }
            }
            respond(())
        },
    );

    let mut dispatcher = Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![owner, dest, app])
        .build();
    let token = dispatcher.shutdown_token();
    tokio::spawn(async move {
        shutdown.await;
        info!("shutdown requested");
        if let Ok(f) = token.shutdown() {
            f.await;
        }
    });
    dispatcher.dispatch().await;
    Ok(())
}

/// Subscribe to one venue's event stream forever, pushing user-facing events to the owner.
/// Reconnects with backoff and tells the owner when a venue goes silent / comes back.
async fn forward_events(bot: Bot, dest: Dest, app: App, name: String) {
    const SILENT_AFTER: Duration = Duration::from_secs(60);
    let mut backoff = Duration::from_secs(1);
    let mut down_since: Option<tokio::time::Instant> = None;
    let mut told_down = false;

    loop {
        let Some(mut client) = app.client(&name) else {
            return;
        };
        match client.stream_events(StreamEventsRequest {}).await {
            Ok(resp) => {
                let mut stream = resp.into_inner();
                backoff = Duration::from_secs(1);
                if told_down {
                    send(
                        &bot,
                        dest.chat,
                        dest.thread,
                        format!(
                            "✅ <b>{}</b> venue service reachable again",
                            format::esc(&name)
                        ),
                    )
                    .await;
                }
                down_since = None;
                told_down = false;
                loop {
                    match tokio::time::timeout(SILENT_AFTER, stream.next()).await {
                        Ok(Some(Ok(ev))) => {
                            if let Some(event::Kind::Heartbeat(h)) = &ev.kind {
                                if !h.venue_stream_connected {
                                    tracing::debug!(venue = %name, "venue reports exchange API not connected");
                                }
                            }
                            if let Some(text) = format::event(&name, &ev) {
                                send(&bot, dest.chat, dest.thread, text).await;
                            }
                        }
                        Ok(Some(Err(s))) => {
                            warn!(venue = %name, error = %s, "event stream error");
                            break;
                        }
                        Ok(None) => {
                            warn!(venue = %name, "event stream ended");
                            break;
                        }
                        Err(_) => {
                            warn!(venue = %name, "no events or heartbeats for {SILENT_AFTER:?}");
                            break;
                        }
                    }
                }
            }
            Err(s) => warn!(venue = %name, error = %s, "cannot subscribe to events"),
        }
        let since = *down_since.get_or_insert_with(tokio::time::Instant::now);
        if !told_down && since.elapsed() >= SILENT_AFTER {
            send(
                &bot,
                dest.chat,
                dest.thread,
                format!(
                    "⚠️ <b>{}</b> venue service unreachable for over a minute; alerts paused",
                    format::esc(&name)
                ),
            )
            .await;
            told_down = true;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn owner_must_be_numeric() {
        assert_eq!(parse_owner(Some(" 12345 ".into())).unwrap(), Owner(12345));
        assert!(parse_owner(Some("kunallimaye".into())).is_err());
        assert!(parse_owner(Some("0".into())).is_err());
        assert!(parse_owner(None).is_err());
    }

    #[test]
    fn token_file_shape_checked_without_echo() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, "123456:{}", "A".repeat(35)).unwrap();
        assert!(read_token(f.path().to_str().unwrap()).is_ok());

        let mut bad = tempfile::NamedTempFile::new().unwrap();
        writeln!(bad, "SECRETVALUE").unwrap();
        let err = read_token(bad.path().to_str().unwrap()).unwrap_err();
        assert!(!format!("{err:#}").contains("SECRETVALUE"));
    }

    #[test]
    fn owner_filter_requires_private_chat_from_owner() {
        let mk = |from: u64, chat_type: &str| -> Message {
            serde_json::from_value(serde_json::json!({
                "message_id": 1, "date": 0,
                // Private chat ids equal the user id; group ids are negative.
                "chat": {"id": if chat_type == "private" { from as i64 } else { -5 }, "type": chat_type, "title": "t", "first_name": "x"},
                "from": {"id": from, "is_bot": false, "first_name": "x"},
                "text": "/pos"
            }))
            .unwrap()
        };
        let dm = Dest {
            chat: 42,
            thread: None,
        };
        assert!(accepts(&mk(42, "private"), Owner(42), dm));
        assert!(!accepts(&mk(7, "private"), Owner(42), dm));
        assert!(
            !accepts(&mk(42, "group"), Owner(42), dm),
            "group not configured"
        );
    }

    #[test]
    fn owner_accepted_in_configured_group_only() {
        let msg = |from: u64, chat: i64| -> Message {
            serde_json::from_value(serde_json::json!({
                "message_id": 5, "date": 0, "message_thread_id": 16, "is_topic_message": true,
                "chat": {"id": chat, "type": "supergroup", "title": "Kunal xChange", "is_forum": true},
                "from": {"id": from, "is_bot": false, "first_name": "x"},
                "text": "/pos@VyapariAgent"
            }))
            .unwrap()
        };
        let group = Dest {
            chat: -1004339119014,
            thread: Some(16),
        };
        assert!(accepts(&msg(42, -1004339119014), Owner(42), group));
        assert_eq!(msg(42, -1004339119014).thread_id.map(|t| t.0 .0), Some(16));
        assert!(
            !accepts(&msg(7, -1004339119014), Owner(42), group),
            "other members ignored"
        );
        assert!(
            !accepts(&msg(42, -1009999999999), Owner(42), group),
            "other groups ignored"
        );
    }

    #[test]
    fn destination_parsing() {
        let o = Owner(523450312);
        assert_eq!(
            parse_dest(o, None, None).unwrap(),
            Dest {
                chat: 523450312,
                thread: None
            }
        );
        assert_eq!(
            parse_dest(o, Some("-1004339119014".into()), Some("16".into())).unwrap(),
            Dest {
                chat: -1004339119014,
                thread: Some(16)
            }
        );
        assert!(parse_dest(o, Some("kunal-xchange".into()), None).is_err());
        assert!(parse_dest(o, Some("-1004339119014".into()), Some("0".into())).is_err());
        assert!(
            parse_dest(o, None, Some("16".into())).is_err(),
            "topic needs a group"
        );
    }

    #[test]
    fn splits_long_messages_on_lines() {
        let text = "aaaa\nbbbb\ncccc\n";
        assert_eq!(split_message(text, 10), vec!["aaaa\nbbbb\n", "cccc\n"]);
        assert_eq!(split_message("short", 10), vec!["short"]);
    }
}
