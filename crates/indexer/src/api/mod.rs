mod reads;
mod status;
#[cfg(test)]
mod tests;

use crate::{
    config::{self, Config},
    metrics::Metrics,
    node::NodeClient,
    pending::Diagnostics,
    storage::valid_vault_address,
};
use axum::{
    Extension, Json, Router,
    extract::{MatchedPath, Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    sync::{Arc, Mutex, Weak, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::sync::{OnceCell, watch};

type HttpResult = Result<Response, ApiError>;
type BalanceReceiver = watch::Receiver<Option<(StatusCode, Value)>>;

#[derive(Clone, Debug)]
struct ApiError(StatusCode, &'static str);
impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        tracing::error!(error=%err,"Monitoring database query failed");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}
#[derive(Clone, PartialEq, Eq)]
enum CacheKey {
    Counts,
    Transfers(i64, i64, Option<String>, Option<String>),
    Address(String, i64, i64),
}
impl CacheKey {
    fn endpoint(&self) -> &'static str {
        match self {
            Self::Counts => "status",
            Self::Transfers(..) => "transfers",
            Self::Address(..) => "address_transfers",
        }
    }
}
type CountsLoad = OnceCell<Result<Arc<Value>, ApiError>>;

#[derive(Default)]
struct Cache {
    generation: u64,
    entries: VecDeque<(CacheKey, Arc<Value>)>,
    loading_counts: Weak<CountsLoad>,
}

impl Cache {
    // Only the callers own the load. Dropping every request cancels it,
    // and a completed error or evicted value never acts as a cache hit.
    fn counts_load(&mut self) -> Arc<CountsLoad> {
        if let Some(load) = self.loading_counts.upgrade()
            && !load.initialized()
        {
            return load;
        }
        let load = Arc::new(CountsLoad::new());
        self.loading_counts = Arc::downgrade(&load);
        load
    }
}

struct App {
    db: PgPool,
    node: NodeClient,
    metrics: Arc<Metrics>,
    config: Config,
    cache: Mutex<Cache>,
    cache_capacity: usize,
    balances: Mutex<HashMap<String, BalanceReceiver>>,
}
type Shared = Arc<App>;

impl App {
    async fn cached(
        &self,
        key: CacheKey,
        load: impl Future<Output = Result<Value, ApiError>>,
    ) -> Result<Arc<Value>, ApiError> {
        if self.cache_capacity == 0 {
            return Ok(Arc::new(load.await?));
        }
        let endpoint = key.endpoint();
        let (generation, counts) = {
            let mut cache = self.cache.lock().expect("cache lock");
            let generation = self.metrics.generation.load(Ordering::Acquire);
            if cache.generation != generation {
                self.metrics
                    .cache_evictions
                    .with_label_values(&["invalidate"])
                    .inc_by(cache.entries.len() as u64);
                cache.entries.clear();
                cache.loading_counts = Weak::new();
                cache.generation = generation;
            }
            if let Some(pos) = cache.entries.iter().position(|(k, _)| k == &key) {
                let pair = cache.entries.remove(pos).expect("existing entry");
                let value = Arc::clone(&pair.1);
                cache.entries.push_back(pair);
                self.metrics.cache_hits.with_label_values(&[endpoint]).inc();
                return Ok(value);
            }
            let counts = (key == CacheKey::Counts).then(|| cache.counts_load());
            (generation, counts)
        };
        self.metrics
            .cache_misses
            .with_label_values(&[endpoint])
            .inc();
        let fill = || self.fill_cache(generation, key, load);
        match counts {
            Some(cell) => cell.get_or_init(fill).await.clone(),
            None => fill().await,
        }
    }

    async fn fill_cache(
        &self,
        generation: u64,
        key: CacheKey,
        load: impl Future<Output = Result<Value, ApiError>>,
    ) -> Result<Arc<Value>, ApiError> {
        let value = Arc::new(load.await?);
        let mut cache = self.cache.lock().expect("cache lock");
        if generation == self.metrics.generation.load(Ordering::Acquire) {
            cache.entries.retain(|(k, _)| k != &key);
            cache.entries.push_back((key, Arc::clone(&value)));
            if cache.entries.len() > self.cache_capacity {
                cache.entries.pop_front();
                self.metrics
                    .cache_evictions
                    .with_label_values(&["capacity"])
                    .inc();
            }
            self.metrics.cache_entries.set(cache.entries.len() as f64);
        }
        Ok(value)
    }
}

pub fn router(
    pool: PgPool,
    node: NodeClient,
    metrics: Arc<Metrics>,
    config: &Config,
    diagnostics: Option<Diagnostics>,
) -> anyhow::Result<Router> {
    let enabled = config::enabled("READ_CACHE_ENABLED", true)?;
    let capacity: usize = config::setting("READ_CACHE_MAX_ENTRIES", 256)?;
    anyhow::ensure!(capacity > 0, "READ_CACHE_MAX_ENTRIES must be positive");
    metrics.cache_enabled.set(if enabled { 1. } else { 0. });
    let sampler = Arc::downgrade(&metrics);
    tokio::spawn(async move {
        let period = Duration::from_millis(100);
        loop {
            let due = tokio::time::Instant::now() + period;
            tokio::time::sleep_until(due).await;
            let Some(metrics) = sampler.upgrade() else {
                break;
            };
            metrics.wake_delay(due.elapsed().as_secs_f64());
        }
    });
    let app = Arc::new(App {
        db: pool,
        node,
        metrics,
        config: config.clone(),
        cache: Mutex::default(),
        cache_capacity: if enabled { capacity } else { 0 },
        balances: Mutex::default(),
    });
    let mut router = Router::new();
    if let Some(diagnostics) = diagnostics {
        router = router.route(
            "/api/pending-deploys/{sig}/height",
            get(reads::pending_height).layer(Extension(diagnostics)),
        );
    }
    Ok(router
        .route("/health", get(status::health))
        .route("/ready", get(status::ready))
        .route("/readiness", get(status::ready))
        .route("/metrics", get(status::metrics))
        .route("/status", get(status::status))
        .route("/api/blocks", get(reads::blocks))
        .route("/api/blocks/search", get(reads::search_blocks))
        .route("/api/blocks/{block_number}", get(reads::block))
        .route("/api/deployments", get(reads::deployments))
        .route("/api/deployments/search", get(reads::search_deployments))
        .route("/api/deployments/{deploy_id}", get(reads::deployment))
        .route("/api/transfers", get(reads::transfers))
        .route("/api/validators", get(reads::validators))
        .route("/api/stats/network", get(status::network))
        .route("/api/address/{address}", get(balance))
        .route(
            "/api/address/{address}/transfers",
            get(reads::address_transfers),
        )
        .layer(middleware::from_fn_with_state(app.clone(), observe))
        .with_state(app))
}

/// Exercise the real read handlers without the cache, sampler or observer traffic.
#[cfg(test)]
pub(crate) fn uncached_reads(
    db: PgPool,
    metrics: Arc<Metrics>,
    config: Config,
) -> anyhow::Result<Router> {
    let app = Arc::new(App {
        db,
        node: NodeClient::new("127.0.0.1", 1, 1, "classic", Duration::from_secs(2), 1024)?,
        metrics,
        config,
        cache: Mutex::default(),
        cache_capacity: 0,
        balances: Mutex::default(),
    });
    Ok(Router::new()
        .route("/status", get(status::status))
        .route("/api/blocks", get(reads::blocks))
        .layer(middleware::from_fn_with_state(app.clone(), observe))
        .with_state(app))
}

async fn observe(State(s): State<Shared>, req: Request, next: Next) -> Response {
    let start = Instant::now();
    let route = req.extensions().get::<MatchedPath>().cloned();
    let method = match req.method().as_str() {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "OPTIONS" => "OPTIONS",
        _ => "OTHER",
    };
    let response = next.run(req).await;
    s.metrics.request(
        route.as_ref().map_or("unmatched", MatchedPath::as_str),
        method,
        response.status().as_u16(),
        start.elapsed().as_secs_f64(),
    );
    response
}

async fn balance(State(s): State<Shared>, Path(address): Path<String>) -> HttpResult {
    if !valid_vault_address(&address) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Invalid ASI vault address",
        ));
    }
    let mut result = {
        let mut in_flight = s.balances.lock().expect("balance lock");
        if let Some(existing) = in_flight.get(&address) {
            existing.clone()
        } else {
            if in_flight.len() >= 4 {
                let mut busy = ApiError(StatusCode::SERVICE_UNAVAILABLE, "Balance lookup busy")
                    .into_response();
                busy.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
                return Ok(busy);
            }
            let (tx, rx) = watch::channel(None);
            in_flight.insert(address.clone(), rx.clone());
            let state = Arc::clone(&s);
            tokio::spawn(async move {
                let value = match state.node.address_balance(&address).await {
                    Ok(value) if !value.is_null() => (StatusCode::OK, value),
                    _ => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"error":"Balance unavailable"}),
                    ),
                };
                let mut in_flight = state.balances.lock().expect("balance lock");
                tx.send_replace(Some(value));
                in_flight.remove(&address);
            });
            rx
        }
    };
    let guard = result
        .wait_for(Option::is_some)
        .await
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "Balance unavailable"))?;
    let (status, value) = guard.as_ref().expect("completed lookup");
    Ok((*status, Json(value)).into_response())
}
