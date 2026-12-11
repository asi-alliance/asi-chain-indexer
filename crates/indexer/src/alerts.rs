use crate::{
    config::{enabled, setting},
    storage::Store,
};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use reqwest::{Client, Url};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::Mutex as AsyncMutex, time::timeout};

const KINDS: &[(&str, &str)] = &[
    ("node_unreachable", "Node unreachable"),
    ("database_unreachable", "Database unreachable"),
    ("sync_stalled", "Sync stalled"),
    ("pending_deploys_stalled", "Pending deploy refresh stalled"),
    ("chain_reorg_detected", "Chain reorg detected"),
    ("indexer_stopped", "Indexer stopped"),
    ("blocks_stuck", "Block sync stuck"),
    ("retention_margin_low", "Observer retention margin low"),
    ("sync_falling_behind", "Sync falling behind"),
];

struct Settings {
    webhook: Url,
    environment: String,
    username: Option<String>,
    channel: Option<String>,
    throttle: Duration,
    request_timeout: Duration,
    store_timeout: Duration,
    text_limit: usize,
}

#[derive(Default)]
struct Throttle {
    loaded: bool,
    last_sent: Option<f64>,
    suppressed: u64,
}

struct Event {
    message: &'static str,
    context: Vec<(&'static str, String)>,
}

// A burst can retain one pending message and a counter per kind. Unrelated
// kinds have independent workers, including while a webhook is timing out.
#[derive(Default)]
struct Pending {
    running: bool,
    batch: Option<(Event, u64)>,
}

struct Lane {
    title: &'static str,
    delivery: AsyncMutex<Throttle>,
    pending: Mutex<Pending>,
}
struct Delivery {
    config: Settings,
    client: Client,
    store: OnceLock<Store>,
    lanes: HashMap<&'static str, Lane>,
}

#[derive(Clone, Default)]
pub struct Alerts(Option<Arc<Delivery>>);

impl Alerts {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn from_env() -> Result<Self> {
        if !enabled("ALERTS_ENABLED", false)? {
            return Ok(Self::disabled());
        }
        let url = std::env::var("MATTERMOST_WEBHOOK_URL")
            .ok()
            .and_then(|value| Url::parse(&value).ok())
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
            .context("ALERTS_ENABLED requires an HTTP(S) MATTERMOST_WEBHOOK_URL")?;
        let text_limit = setting("ALERT_MAX_TEXT_LEN", 300usize)?;
        let request_timeout = Duration::from_secs(setting("ALERT_TIMEOUT_SEC", 5u64)?);
        let store_timeout = Duration::try_from_secs_f64(setting("ALERT_STORE_TIMEOUT_SEC", 1.0)?)
            .context("invalid ALERT_STORE_TIMEOUT_SEC")?;
        ensure!(text_limit >= 20, "ALERT_MAX_TEXT_LEN must be at least 20");
        ensure!(
            !request_timeout.is_zero(),
            "ALERT_TIMEOUT_SEC must be positive"
        );
        ensure!(
            !store_timeout.is_zero(),
            "ALERT_STORE_TIMEOUT_SEC must be positive"
        );
        let username = setting("MATTERMOST_USERNAME", "asi-indexer".to_string())?;
        Self::new(Settings {
            webhook: url,
            environment: setting("ALERT_ENVIRONMENT", "unknown".to_string())?,
            username: (!username.is_empty()).then_some(username),
            channel: std::env::var("MATTERMOST_CHANNEL")
                .ok()
                .filter(|v| !v.is_empty()),
            throttle: Duration::from_secs(setting("ALERT_THROTTLE_SEC", 3600u64)?),
            request_timeout,
            store_timeout,
            text_limit,
        })
    }

    fn new(config: Settings) -> Result<Self> {
        let client = Client::builder()
            .timeout(config.request_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let lanes = KINDS
            .iter()
            .map(|&(kind, title)| {
                (
                    kind,
                    Lane {
                        title,
                        delivery: AsyncMutex::default(),
                        pending: Mutex::default(),
                    },
                )
            })
            .collect();
        Ok(Self(Some(Arc::new(Delivery {
            config,
            client,
            lanes,
            store: OnceLock::new(),
        }))))
    }

    pub fn attach_store(&self, store: Store) {
        if let Some(inner) = &self.0 {
            let _ = inner.store.set(store);
        }
    }

    pub fn notify(&self, kind: &'static str, message: &'static str) {
        self.notify_with_context(kind, message, Vec::new());
    }

    pub fn notify_with_context(
        &self,
        kind: &'static str,
        message: &'static str,
        context: Vec<(&'static str, String)>,
    ) {
        let Some(inner) = &self.0 else { return };
        let Some(lane) = inner.lanes.get(kind) else {
            tracing::warn!("Unknown alert kind");
            return;
        };
        let mut pending = lane.pending.lock().expect("alert queue lock");
        if let Some((_, count)) = pending.batch.as_mut() {
            *count = count.saturating_add(1);
        } else {
            pending.batch = Some((Event { message, context }, 1));
        }
        if pending.running {
            return;
        }
        pending.running = true;
        drop(pending);
        let inner = inner.clone();
        tokio::spawn(async move {
            let lane = &inner.lanes[kind];
            loop {
                let batch = {
                    let mut pending = lane.pending.lock().expect("alert queue lock");
                    match pending.batch.take() {
                        Some(batch) => batch,
                        None => {
                            pending.running = false;
                            return;
                        }
                    }
                };
                inner.process(kind, lane, &batch.0, batch.1).await;
            }
        });
    }

    pub async fn notify_and_wait(&self, kind: &'static str, message: &'static str) {
        let Some(inner) = &self.0 else {
            return;
        };
        let Some(lane) = inner.lanes.get(kind) else {
            return;
        };
        let mut deadline = inner
            .config
            .request_timeout
            .saturating_add(Duration::from_secs(1));
        if inner.store.get().is_some() {
            deadline = deadline.saturating_add(inner.config.store_timeout.saturating_mul(2));
        }
        // Exit paths await delivery directly. They never queue behind other kinds.
        let event = Event {
            message,
            context: Vec::new(),
        };
        if timeout(deadline, inner.process(kind, lane, &event, 1))
            .await
            .is_err()
        {
            tracing::warn!(kind, "Alert delivery timed out");
        }
    }
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

impl Delivery {
    async fn process(&self, kind: &str, lane: &Lane, event: &Event, occurrences: u64) {
        let mut state = lane.delivery.lock().await;
        let key = format!("alert_last_sent:{kind}");
        if !state.loaded
            && let Some(store) = self.store.get()
        {
            match timeout(self.config.store_timeout, store.state(&key)).await {
                Ok(Ok(value)) => {
                    let stored = value
                        .and_then(|v| v.parse::<f64>().ok())
                        .filter(|v| v.is_finite());
                    if stored > state.last_sent {
                        state.last_sent = stored;
                    }
                    state.loaded = true;
                }
                _ => tracing::debug!(kind, "Alert throttle state unavailable"),
            }
        }
        for index in 0..occurrences {
            if state
                .last_sent
                .is_some_and(|last| now() - last < self.config.throttle.as_secs_f64())
            {
                state.suppressed = state.suppressed.saturating_add(occurrences - index);
                return;
            }
            let payload = self.payload(lane.title, event, state.suppressed);
            match self
                .client
                .post(self.config.webhook.clone())
                .json(&payload)
                .send()
                .await
            {
                Ok(response) if response.status().is_success() => {}
                Ok(response) => {
                    tracing::warn!(
                        kind,
                        status = response.status().as_u16(),
                        "Alert delivery rejected"
                    );
                    continue;
                }
                Err(_) => {
                    // reqwest errors may contain the entire webhook URL.
                    tracing::warn!(kind, "Alert delivery failed");
                    continue;
                }
            }
            let sent = now();
            state.last_sent = Some(sent);
            state.suppressed = 0;
            if let Some(store) = self.store.get() {
                let timestamp = sent.to_string();
                let save = store.set_state(&key, &timestamp);
                if !matches!(timeout(self.config.store_timeout, save).await, Ok(Ok(()))) {
                    tracing::debug!(kind, "Could not persist alert throttle state");
                }
            }
        }
    }

    fn payload(&self, title: &str, event: &Event, suppressed: u64) -> serde_json::Value {
        let config = &self.config;
        let mut lines = vec![
            format!(
                ":rotating_light: **[{}] asi-indexer — {title}**",
                config.environment
            ),
            format!("- error: {}", safe_text(event.message, config.text_limit)),
        ];
        for (key, value) in &event.context {
            lines.push(format!("- {key}: {}", safe_text(value, config.text_limit)));
        }
        if suppressed > 0 {
            lines.push(format!(
                "- suppressed: {suppressed} repeat(s) in the previous {}s window",
                config.throttle.as_secs()
            ));
        }
        let mut payload = json!({"text": lines.join("\n") + "\n"});
        if let Some(name) = &config.username {
            payload["username"] = json!(name);
        }
        if let Some(name) = &config.channel {
            payload["channel"] = json!(name);
        }
        payload
    }
}

fn safe_text(text: &str, limit: usize) -> String {
    static URI: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b[a-z][a-z0-9+.\-]*://\S+").expect("URI regex"));
    let redacted = URI.replace_all(text, "[redacted URL]");
    if redacted.chars().count() <= limit {
        return redacted.into_owned();
    }
    let mut trimmed: String = redacted.chars().take(limit.saturating_sub(1)).collect();
    trimmed.push('…');
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::StatusCode, routing::post};
    use serde_json::Value;
    use std::collections::VecDeque;
    use tokio::{net::TcpListener, sync::mpsc};

    fn settings(webhook: Url) -> Settings {
        Settings {
            webhook,
            username: Some("robot".into()),
            channel: Some("operators".into()),
            environment: "local".into(),
            throttle: Duration::from_secs(3600),
            request_timeout: Duration::from_secs(2),
            store_timeout: Duration::from_millis(100),
            text_limit: 300,
        }
    }

    async fn receiver(
        statuses: Vec<StatusCode>,
        delay: Duration,
    ) -> (
        Url,
        mpsc::UnboundedReceiver<Value>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/private-hook",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let (sent, received) = mpsc::unbounded_channel();
        let statuses = Arc::new(Mutex::new(VecDeque::from(statuses)));
        let app = Router::new().route(
            "/private-hook",
            post(move |Json(payload): Json<Value>| {
                let status = statuses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(StatusCode::OK);
                let _ = sent.send(payload);
                async move {
                    tokio::time::sleep(delay).await;
                    status
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, received, server)
    }

    #[tokio::test]
    async fn retries_rejection_and_reports_suppressed_repeats() {
        let (url, mut received, server) =
            receiver(vec![StatusCode::SERVICE_UNAVAILABLE], Duration::ZERO).await;
        let alerts = Alerts::new(settings(url)).unwrap();
        let kind = "node_unreachable";
        for _ in 0..4 {
            alerts
                .notify_and_wait(kind, "health check failed at startup")
                .await;
        }
        let payload = json!({
            "text": ":rotating_light: **[local] asi-indexer — Node unreachable**\n- error: health check failed at startup\n",
            "username": "robot", "channel": "operators"
        });
        assert_eq!(received.try_recv().unwrap(), payload);
        assert_eq!(received.try_recv().unwrap(), payload);
        assert!(received.try_recv().is_err());
        let lane = &alerts.0.as_ref().unwrap().lanes[kind];
        lane.delivery.lock().await.last_sent = Some(now() - 3601.);
        alerts.notify_and_wait(kind, "still offline").await;
        let next = received.try_recv().unwrap();
        assert!(
            next["text"]
                .as_str()
                .unwrap()
                .ends_with("- suppressed: 2 repeat(s) in the previous 3600s window\n")
        );
        server.abort();
    }

    #[tokio::test]
    async fn fatal_notification_waits_for_callback_and_times_out() {
        let (url, mut received, server) = receiver(vec![], Duration::from_secs(5)).await;
        let mut config = settings(url);
        config.request_timeout = Duration::from_millis(100);
        let alerts = Alerts::new(config).unwrap();
        let alert = tokio::spawn(async move {
            alerts
                .notify_and_wait("indexer_stopped", "fatal sync failure")
                .await;
        });
        let message = timeout(Duration::from_secs(2), received.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            message["text"]
                .as_str()
                .unwrap()
                .contains("Indexer stopped")
        );
        assert!(!alert.is_finished());
        timeout(Duration::from_secs(2), alert)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn background_context_is_bounded_and_redacts_urls() {
        let (url, mut received, server) = receiver(vec![], Duration::ZERO).await;
        let mut config = settings(url);
        config.text_limit = 20;
        config.username = None;
        config.channel = None;
        let alerts = Alerts::new(config).unwrap();
        alerts.notify_with_context(
            "blocks_stuck",
            "block processing failed",
            vec![
                ("cursor", "123".into()),
                (
                    "detail",
                    "postgresql+asyncpg://user:secret@host/database".into(),
                ),
            ],
        );
        let payload = timeout(Duration::from_secs(2), received.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            payload,
            json!({
                "text": ":rotating_light: **[local] asi-indexer — Block sync stuck**\n- error: block processing fa…\n- cursor: 123\n- detail: [redacted URL]\n"
            })
        );
        server.abort();
    }
}
