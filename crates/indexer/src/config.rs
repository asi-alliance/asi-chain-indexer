use anyhow::{Context, Result, anyhow, ensure};
use std::env;
use std::ffi::OsStr;
use std::str::FromStr;
use std::time::Duration;

pub const NODE_PROTOCOL_PROFILE: &str = "uint256";

#[derive(Clone)]
pub struct Config {
    pub database: String,
    pub pool_size: u32,
    pub pool_timeout: Duration,
    pub host: String,
    pub grpc: u16,
    pub http: u16,
    pub timeout: Duration,
    pub grpc_limit: usize,
    pub trace_limit: usize,
    pub decimals: u32,
    pub listen: u16,
    pub start: i64,
    pub batch: i64,
    pub interval: Duration,
    pub delay: Duration,
    pub prefetch: usize,
    pub recovery_steps: usize,
    pub finality_window: i64,
    pub trust_empty_summaries: bool,
    pub transfers: bool,
    pub replay: crate::replay::Settings,
    pub pending_nodes: Vec<(String, u16)>,
    pub pending_diagnostics: bool,
    pub pending_interval: Duration,
    pub pending_timeout: Duration,
}

pub fn setting<T: FromStr>(name: &str, default: T) -> Result<T> {
    match env::var(name) {
        Ok(v) => v.parse().map_err(|_| anyhow!("invalid setting {name}")),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(e) => Err(e).context(name.to_owned()),
    }
}

/// Explicit connection string for migration commands. Unlike the service, the
/// migration CLI never falls back to a default database.
pub fn database_url() -> Result<String> {
    let value = env::var("DATABASE_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .context("set DATABASE_URL explicitly for migrate commands")?;
    Ok(value.replacen("postgresql+asyncpg://", "postgresql://", 1))
}

fn duration(name: &str, default: f64, min: f64) -> Result<Duration> {
    let v = setting(name, default)?;
    ensure!(v >= min, "{name} must be at least {min}");
    Duration::try_from_secs_f64(v).with_context(|| format!("invalid duration {name}"))
}

pub fn enabled(name: &str, default: bool) -> Result<bool> {
    match env::var(name) {
        Ok(v) => match v.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" => Ok(false),
            _ => Err(anyhow!("invalid boolean {name}")),
        },
        Err(env::VarError::NotPresent) => Ok(default),
        Err(e) => Err(e.into()),
    }
}

fn endpoints(s: &str) -> Result<Vec<(String, u16)>> {
    let mut nodes = Vec::new();
    for entry in s.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let authority: axum::http::uri::Authority = entry
            .parse()
            .context("invalid PENDING_DEPLOYS_NODES endpoint")?;
        let port = authority
            .port_u16()
            .filter(|v| *v > 0)
            .context("pending node requires a valid port")?;
        let host = authority
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']');
        ensure!(
            !host.is_empty() && !entry.contains('@'),
            "invalid pending node host"
        );
        let value = (host.to_owned(), port);
        if !nodes.contains(&value) {
            nodes.push(value);
        }
    }
    Ok(nodes)
}

fn validate_protocol_profile(profile: Option<&OsStr>) -> Result<()> {
    if let Some(value) = profile {
        ensure!(
            value == NODE_PROTOCOL_PROFILE,
            "unsupported NODE_PROTOCOL_PROFILE {value:?}, expected {NODE_PROTOCOL_PROFILE} or unset"
        );
    }
    Ok(())
}

impl Config {
    pub fn from_env() -> Result<Self> {
        validate_protocol_profile(env::var_os("NODE_PROTOCOL_PROFILE").as_deref())?;
        let trace_limit = setting("TRACE_MAX_RESPONSE_BYTES", 64 * 1024 * 1024)?;
        let config = Self {
            database: setting(
                "DATABASE_URL",
                "postgresql://indexer:indexer_pass@localhost:5432/asichain".to_owned(),
            )?
            .replacen("postgresql+asyncpg://", "postgresql://", 1),
            pool_size: setting("DATABASE_POOL_SIZE", 20)?,
            pool_timeout: duration("DATABASE_POOL_TIMEOUT", 10., 0.01)?,
            host: setting("NODE_HOST", "localhost".into())?,
            grpc: setting("GRPC_PORT", 40452)?,
            http: setting("HTTP_PORT", 40453)?,
            timeout: duration("NODE_TIMEOUT", 30., 0.001)?,
            grpc_limit: setting("GRPC_MAX_RECEIVE_MESSAGE_BYTES", 64 * 1024 * 1024)?,
            trace_limit,
            decimals: setting("NATIVE_TOKEN_DECIMALS", 18)?,
            listen: setting("MONITORING_PORT", 9090)?,
            start: setting("START_FROM_BLOCK", 0)?,
            batch: setting("BATCH_SIZE", 100)?,
            interval: duration("SYNC_INTERVAL", 5., 0.001)?,
            delay: duration("DELAY_BEFORE_NODE", 0.02, 0.)?,
            prefetch: setting("BLOCK_PREFETCH", 2)?,
            recovery_steps: setting("ANCESTOR_RECOVERY_STEPS", 64)?,
            finality_window: setting("FINALITY_RECENT_HEIGHTS", 64)?,
            trust_empty_summaries: enabled("TRUST_EMPTY_BLOCK_SUMMARIES", false)?,
            transfers: enabled("ENABLE_ASI_TRANSFER_EXTRACTION", true)?,
            replay: crate::replay::Settings::from_env(trace_limit)?,
            pending_nodes: endpoints(&env::var("PENDING_DEPLOYS_NODES").unwrap_or_default())?,
            pending_diagnostics: enabled("PENDING_DEPLOYS_DIAGNOSTICS", false)?,
            pending_interval: duration("PENDING_DEPLOYS_INTERVAL", 1., 0.2)?,
            pending_timeout: duration("PENDING_DEPLOYS_TIMEOUT", 0.5, 0.001)?,
        };
        ensure!(
            config.start >= 0
                && config.batch > 0
                && config.prefetch <= 16
                && config.recovery_steps > 0
                && config.finality_window > 0,
            "invalid sync bounds"
        );
        ensure!(
            (1..=i32::MAX as usize).contains(&config.trace_limit),
            "TRACE_MAX_RESPONSE_BYTES must be between 1 and 2147483647"
        );
        ensure!(
            config.decimals <= 77
                && (1..=i32::MAX as usize).contains(&config.grpc_limit)
                && config.pool_size > 0,
            "invalid database or node limits"
        );
        ensure!(
            config.pending_interval.as_secs_f64() <= 60.
                && config.pending_timeout.as_secs_f64() <= 30.,
            "invalid pending poll interval or timeout"
        );
        ensure!(
            config.pending_nodes.is_empty()
                || (config.pending_interval.as_secs_f64() <= 10.
                    && config.pending_timeout <= config.pending_interval),
            "pending node timeout must fit its interval, and interval must fit the 10s heartbeat"
        );
        ensure!(
            config.transfers || config.replay.workers == 0,
            "TRANSFER_REPLAY_WORKERS requires ENABLE_ASI_TRANSFER_EXTRACTION"
        );
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_uint256_or_an_unset_protocol_profile_is_accepted() {
        validate_protocol_profile(None).unwrap();
        validate_protocol_profile(Some(OsStr::new("uint256"))).unwrap();
        for value in ["classic", "other", "", "UINT256", "uint256 "] {
            let error = validate_protocol_profile(Some(OsStr::new(value))).unwrap_err();
            assert!(error.to_string().contains("NODE_PROTOCOL_PROFILE"));
            assert!(error.to_string().contains("uint256"));
        }
    }
}
