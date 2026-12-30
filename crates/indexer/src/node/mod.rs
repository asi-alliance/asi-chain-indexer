mod rpc;
mod schema;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use rpc::tests::sync_mock;

use crate::metrics::Metrics;
use anyhow::{Context, Result, bail, ensure};
use prost_reflect::Value as Wire;
use reqwest::{Client, Url};
use rpc::{Rpc, payload, take_value};
pub use schema::Profile;
use schema::amount_number;
use serde_json::{Value, json};
use std::{
    fmt,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tonic::transport::Endpoint;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MissingBlock {
    pub block_hash: String,
    pub block_height: i64,
    pub prune_floor: i64,
}

#[derive(Debug, Default)]
pub struct HeightPage {
    pub blocks: Vec<Value>,
    pub pruned: Vec<MissingBlock>,
    pub unavailable: Vec<MissingBlock>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Available,
    Pruned,
    Unavailable,
    Missing,
}

#[derive(Debug)]
pub struct ReplayHistoryGone(pub String);
impl fmt::Display for ReplayHistoryGone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "observer replay history is gone for {} (HTTP 410)",
            self.0
        )
    }
}
impl std::error::Error for ReplayHistoryGone {}

#[derive(Debug)]
pub struct ReplayUnsupported(pub String);
impl fmt::Display for ReplayUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "observer does not support replay for {} (HTTP 501). A compatible reporting source is required",
            self.0
        )
    }
}
impl std::error::Error for ReplayUnsupported {}

#[derive(Debug)]
pub struct ReplayTooLarge {
    hash: String,
    limit: usize,
    bytes: u64,
}

impl fmt::Display for ReplayTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "replay trace for {} exceeds effective TRACE_MAX_RESPONSE_BYTES={} (at least {} bytes)",
            self.hash, self.limit, self.bytes
        )
    }
}

impl std::error::Error for ReplayTooLarge {}

#[derive(Clone)]
pub struct NodeClient {
    rpc: Rpc,
    http: Client,
    base: Url,
    precision: Arc<OnceLock<u32>>,
    metrics: Option<Arc<Metrics>>,
}

struct RequestTimer<'a> {
    metrics: &'a Metrics,
    operation: &'static str,
    started: Instant,
}

impl Drop for RequestTimer<'_> {
    fn drop(&mut self) {
        self.metrics
            .node_request(self.operation, self.started.elapsed().as_secs_f64());
    }
}

impl NodeClient {
    pub fn new(
        host: &str,
        grpc_port: u16,
        http_port: u16,
        profile: Profile,
        timeout: Duration,
        max_grpc_bytes: usize,
    ) -> Result<Self> {
        ensure!(
            max_grpc_bytes > 0 && max_grpc_bytes <= i32::MAX as usize,
            "invalid gRPC receive size"
        );
        ensure!(!timeout.is_zero(), "node timeout must be positive");
        let host = if host.parse::<std::net::Ipv6Addr>().is_ok() {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        let mut base = Url::parse("http://localhost/")?;
        base.set_host(Some(&host))?;
        base.set_port(Some(grpc_port))
            .map_err(|_| anyhow::anyhow!("invalid gRPC port"))?;
        let channel = Endpoint::from_shared(base.to_string())?
            .connect_timeout(timeout)
            .connect_lazy();
        base.set_port(Some(http_port))
            .map_err(|_| anyhow::anyhow!("invalid HTTP port"))?;
        let http = Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            rpc: Rpc {
                profile,
                channel,
                timeout,
                max_bytes: max_grpc_bytes,
            },
            http,
            base,
            precision: Arc::default(),
            metrics: None,
        })
    }

    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    fn timer(&self, operation: &'static str) -> Option<RequestTimer<'_>> {
        self.metrics.as_deref().map(|metrics| RequestTimer {
            metrics,
            operation,
            started: Instant::now(),
        })
    }

    fn short_timeout(&self) -> Duration {
        self.rpc.timeout.min(Duration::from_secs(5))
    }

    fn url(&self, parts: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("HTTP base URL")
            .clear()
            .extend(parts.iter().copied());
        url
    }

    async fn get_json(&self, url: Url) -> Result<Value> {
        Ok(self
            .http
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn read(&self, name: &'static str, fields: &[(&str, Wire)], key: &str) -> Result<Value> {
        let _timer = self.timer(match name {
            "getBlock" => "block",
            other => other,
        });
        let response = self.rpc.unary(name, fields, self.rpc.timeout).await?;
        self.rpc.profile.normalize(payload(response, key)?)
    }

    pub async fn status(&self) -> Result<Value> {
        self.read("status", &[], "status").await
    }

    pub async fn require_native_precision(&self, expected: u32) -> Result<()> {
        let status = self.status().await?;
        let has_metadata = ["nativeTokenName", "nativeTokenSymbol"]
            .iter()
            .any(|k| status[k].as_str().is_some_and(|s| !s.is_empty()));
        let actual = if has_metadata {
            status["nativeTokenDecimals"]
                .as_u64()
                .context("missing native token decimals")?
        } else {
            8
        };
        ensure!(
            actual == u64::from(expected),
            "node native token decimals {actual} differ from configured {expected}"
        );
        ensure!(
            self.precision.get_or_init(|| expected) == &expected,
            "observer token precision changed"
        );
        Ok(())
    }

    pub async fn observer_id(&self) -> Result<Option<String>> {
        let status = self.status().await?;
        let id = status["address"]
            .as_str()
            .and_then(|a| a.strip_prefix("rnode://"))
            .and_then(|a| a.split_once('@'))
            .map(|(id, _)| id);
        Ok(id
            .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|id| {
                format!(
                    "{}/{}/{}",
                    status["networkId"].as_str().unwrap_or_default(),
                    status["shardId"].as_str().unwrap_or_default(),
                    id.to_ascii_lowercase()
                )
            }))
    }

    pub async fn block_details(&self, hash: &str) -> Result<Value> {
        self.read(
            "getBlock",
            &[("hash", Wire::String(hash.to_owned()))],
            "blockInfo",
        )
        .await
    }

    pub async fn blocks_by_height(&self, start: i64, end: i64) -> Result<HeightPage> {
        let _timer = self.timer("blocks_by_height");
        tokio::time::timeout(self.rpc.timeout, async {
            let mut stream = self
                .rpc
                .stream(
                    "getBlocksByHeights",
                    &[
                        ("startBlockNumber", Wire::I64(start)),
                        ("endBlockNumber", Wire::I64(end)),
                    ],
                )
                .await?;
            let mut page = HeightPage::default();
            while let Some(response) = stream.message().await? {
                if response.has_field_by_name("pruned") {
                    page.pruned
                        .push(rpc::missing(payload(response, "pruned")?)?);
                } else if response.has_field_by_name("unavailable") {
                    page.unavailable
                        .push(rpc::missing(payload(response, "unavailable")?)?);
                } else {
                    page.blocks.push(
                        self.rpc
                            .profile
                            .normalize(payload(response, "blockInfo")?)?,
                    );
                }
            }
            Ok(page)
        })
        .await
        .context("node height range deadline exceeded")?
    }

    pub async fn main_chain(&self, depth: i32) -> Result<Vec<Value>> {
        let _timer = self.timer("main_chain");
        tokio::time::timeout(self.rpc.timeout, async {
            let mut stream = self
                .rpc
                .stream("showMainChain", &[("depth", Wire::I32(depth))])
                .await?;
            let mut blocks = Vec::new();
            while let Some(response) = stream.message().await? {
                blocks.push(
                    self.rpc
                        .profile
                        .normalize(payload(response, "blockInfo")?)?,
                );
            }
            Ok(blocks)
        })
        .await
        .context("node main chain deadline exceeded")?
    }

    pub async fn last_finalized_block(&self) -> Result<Value> {
        let _timer = self.timer("last_finalized_block");
        let response = self
            .rpc
            .unary("lastFinalizedBlock", &[], self.rpc.timeout)
            .await?;
        self.rpc
            .profile
            .normalize(payload(payload(response, "blockInfo")?, "blockInfo")?)
    }

    pub async fn is_block_finalized(&self, hash: &str) -> Result<Option<bool>> {
        let timer = self.timer("is_finalized");
        let mut response = self
            .rpc
            .unary(
                "isFinalized",
                &[("hash", Wire::String(hash.to_owned()))],
                self.short_timeout(),
            )
            .await?;
        drop(timer);
        match take_value(&mut response, "isFinalized")? {
            Wire::Bool(true) => Ok(Some(true)),
            Wire::Bool(false) => Ok((self.block_availability(hash).await?
                != Availability::Missing)
                .then_some(false)),
            _ => bail!("invalid finality result"),
        }
    }

    pub async fn block_availability(&self, hash: &str) -> Result<Availability> {
        let _timer = self.timer("block_availability");
        ensure!(valid_hash(hash), "invalid block hash");
        let hash = hash.to_ascii_lowercase();
        tokio::time::timeout(self.short_timeout(), self.check_availability(&hash))
            .await
            .context("node block availability deadline exceeded")?
    }

    async fn check_availability(&self, hash: &str) -> Result<Availability> {
        let response = self
            .http
            .get(self.url(&["api", "block", hash, "availability"]))
            .send()
            .await?;
        let mut status = response.status().as_u16();
        if status == 200 {
            ensure!(
                response.json::<bool>().await?,
                "unexpected false block availability response"
            );
            return Ok(Availability::Available);
        }
        let mut body: Value = response.json().await?;
        // Only a missing route identifies a legacy observer. Recheck on each
        // call so an upgrade or rollback takes effect without a restart.
        if status == 404 && body["error"] == "endpoint_not_found" {
            let legacy = self
                .http
                .get(self.url(&["api", "block", hash]))
                .send()
                .await?;
            status = legacy.status().as_u16();
            if status == 200 {
                return Ok(Availability::Available);
            }
            body = legacy.json().await?;
        }
        match (status, body["error"].as_str()) {
            (410, Some("block_pruned")) => Ok(Availability::Pruned),
            (503, Some("block_unavailable")) => Ok(Availability::Unavailable),
            (404, Some("block_not_found")) => Ok(Availability::Missing),
            _ => bail!("unclassified observer block response (HTTP {status})"),
        }
    }

    pub async fn retention_floor(&self) -> Result<Option<i64>> {
        let _timer = self.timer("retention_floor");
        let mut url = self.url(&["api", "blocks", "1", "1"]);
        url.query_pairs_mut().append_pair("include_missing", "true");
        Ok(self.get_json(url).await?["pruneFloor"]
            .as_i64()
            .filter(|n| *n >= 0))
    }

    pub async fn trace_bytes(&self, hash: &str, limit: usize) -> Result<Vec<u8>> {
        let _timer = self.timer("trace");
        let mut response = self
            .http
            .get(self.url(&["reporting", "trace"]))
            .query(&[("blockHash", hash)])
            .send()
            .await?;
        if response.status().as_u16() == 410 {
            return Err(ReplayHistoryGone(hash.to_owned()).into());
        }
        if response.status().as_u16() == 501 {
            return Err(ReplayUnsupported(hash.to_owned()).into());
        }
        ensure!(
            response.status().is_success(),
            "observer trace failed (HTTP {})",
            response.status()
        );
        let check_size = |bytes: u64| -> Result<()> {
            if bytes > limit as u64 {
                if let Some(metrics) = &self.metrics {
                    metrics.trace_size(bytes, true);
                }
                return Err(ReplayTooLarge {
                    hash: hash.to_owned(),
                    limit,
                    bytes,
                }
                .into());
            }
            Ok(())
        };
        // A declared size can reject a response early. Chunked bodies still
        // need a check before each append, independently of the gRPC limit.
        let declared = response.content_length().unwrap_or(0);
        check_size(declared)?;
        let mut body = Vec::new();
        body.try_reserve_exact(declared as usize)
            .context("cannot reserve replay response buffer")?;
        while let Some(chunk) = response.chunk().await? {
            check_size(body.len() as u64 + chunk.len() as u64)?;
            if body.len() + chunk.len() > body.capacity() {
                let target = body
                    .capacity()
                    .saturating_mul(2)
                    .max(body.len() + chunk.len())
                    .min(limit);
                body.try_reserve_exact(target - body.len())
                    .context("cannot grow replay response buffer")?;
            }
            body.extend_from_slice(&chunk);
        }
        if let Some(metrics) = &self.metrics {
            metrics.trace_size(body.len() as u64, false);
        }
        Ok(body)
    }

    pub async fn address_balance(&self, address: &str) -> Result<Value> {
        let _timer = self.timer("address_balance");
        let decimals = self
            .precision
            .get()
            .context("native token precision has not been verified")?;
        let data: Value = if self.rpc.profile == Profile::CaCanary {
            tokio::time::timeout(self.short_timeout(), self.canary_balance(address))
                .await
                .context("native balance deadline exceeded")??
        } else {
            let response = self
                .http
                .get(self.url(&["api", "balance", address]))
                .timeout(self.short_timeout())
                .send()
                .await?;
            ensure!(
                response.status().as_u16() == 200,
                "observer balance failed (HTTP {})",
                response.status()
            );
            response.json().await?
        };
        ensure!(
            data["address"].as_str() == Some(address),
            "observer returned a different address"
        );
        let balance = data["balance"].as_str().context("invalid balance")?;
        amount_number(balance)?;
        let hash = data["blockHash"]
            .as_str()
            .filter(|h| valid_hash(h))
            .context("invalid balance block hash")?;
        let height = data["blockNumber"]
            .as_i64()
            .filter(|h| *h >= 0)
            .context("invalid balance height")?;
        Ok(
            json!({"address":address,"balance":balance,"token_decimals":decimals,"block_hash":hash,"block_number":height}),
        )
    }

    async fn canary_balance(&self, address: &str) -> Result<Value> {
        ensure!(
            crate::storage::valid_vault_address(address),
            "invalid wallet address"
        );
        let block = self.last_finalized_block().await?;
        let hash = block["blockHash"]
            .as_str()
            .filter(|h| valid_hash(h))
            .context("missing finalized hash")?;
        let height = block["blockNumber"]
            .as_i64()
            .filter(|h| *h >= 0)
            .context("missing finalized height")?;
        // Only a checksum-validated base58 address can enter this fixed read.
        let term = format!(
            r#"new wallet(`rho:rev:wallet`), ret in {{ wallet!("balance", "{address}", *ret) }}"#
        );
        let reply: Value = self
            .http
            .post(self.url(&["api", "explore-deploy-by-block-hash"]))
            .json(&json!({"term":term,"blockHash":hash,"usePreStateHash":false}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let balance = wallet_balance(&reply, hash, height)?;
        Ok(json!({"address":address,"balance":balance,"blockHash":hash,"blockNumber":height}))
    }

    pub async fn pending_deploys(
        &self,
        filter: Option<&str>,
        diagnostics: bool,
    ) -> Result<crate::pending::Snapshot> {
        let filter = filter.unwrap_or_default();
        let key = hex::decode(
            filter
                .strip_prefix("0x")
                .or_else(|| filter.strip_prefix("0X"))
                .unwrap_or(filter),
        )?;
        let _timer = self.timer("pending_deploys");
        let response = self
            .rpc
            .unary_response(
                "getPendingDeploys",
                &[("deployerPubkey", Wire::Bytes(key.into()))],
                self.rpc.timeout,
            )
            .await?;
        let (metadata, message, _) = response.into_parts();
        let mut data = self.rpc.profile.normalize(payload(message, "payload")?)?;
        normalize_pending(self.rpc.profile, &mut data)?;
        crate::pending::Snapshot::new(data, diagnostics.then_some(&metadata))
    }

    pub async fn active_validators(&self) -> Result<Vec<Value>> {
        let _timer = self.timer("active_validators");
        if self.rpc.profile == Profile::CaCanary {
            let data = self
                .http
                .post(self.url(&["api", "explore-deploy"]))
                .json(&json!({"term":CANARY_VALIDATORS_QUERY}))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            return canary_validators(&data);
        }
        let data = self.get_json(self.url(&["api", "validators"])).await?;
        let validators = data["validators"]
            .as_array()
            .context("invalid validator list")?;
        validators
            .iter()
            .map(|v| {
                let key = v["publicKey"].as_str().context("invalid validator key")?;
                validator(key, &v["stake"])
            })
            .collect()
    }

    pub async fn bonds(&self) -> Result<Value> {
        let mut block = self.last_finalized_block().await?;
        Ok(json!({"bonds":block["bonds"].take()}))
    }

    pub async fn epoch_info(&self) -> Result<Value> {
        let _timer = self.timer("epoch");
        let data = self.get_json(self.url(&["api", "epoch"])).await?;
        Ok(
            json!({"current_epoch":data["currentEpoch"],"epoch_length":data["epochLength"],
            "quarantine_length":data["quarantineLength"],"blocks_until_next_epoch":data["blocksUntilNextEpoch"],
            "last_finalized_block_number":data["lastFinalizedBlockNumber"],"block_hash":data["blockHash"]}),
        )
    }
}

fn normalize_pending(profile: Profile, payload: &mut Value) -> Result<()> {
    let entries = payload["deploys"]
        .as_array_mut()
        .context("pending deploy list missing")?;
    for entry in entries {
        let deploy = &mut entry["deploy"];
        ensure!(deploy.is_object(), "missing pending deploy");
        if profile == Profile::CostAccountedRho
            && deploy["deployId"].as_str().is_some_and(|id| !id.is_empty())
        {
            deploy["sig"] = deploy["deployId"].clone();
            // A threshold policy has no distinguished first signer.
            deploy["deployer"] = deploy
                .pointer("/authorizationV61/policy/allOf/members/0/publicKey")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into();
        }
    }
    Ok(())
}

fn validator(key: &str, stake: &Value) -> Result<Value> {
    let stake = match stake {
        Value::Number(n) => amount_number(&n.to_string())?,
        Value::String(s) => amount_number(s)?,
        _ => bail!("invalid validator stake"),
    };
    Ok(json!({"validator":key,"stake":stake}))
}

// The canary PoS contract lacks the delegation getter used by /api/validators.
// Read bonds and membership together against the same finalized state.
const CANARY_VALIDATORS_QUERY: &str = r#"new ret, rl(`rho:registry:lookup`), posCh in {
  rl!(`rho:system:pos`, *posCh) |
  for (@(_, pos) <- posCh) {
    new bondsCh, activeCh in {
      @pos!("getBonds", *bondsCh) |
      @pos!("getActiveValidators", *activeCh) |
      for (@bonds <- bondsCh & @active <- activeCh) {
        ret!((bonds, active))
      }
    }
  }
}"#;

fn canary_validators(data: &Value) -> Result<Vec<Value>> {
    let [snapshot] = data["expr"]
        .as_array()
        .context("missing PoS snapshot")?
        .as_slice()
    else {
        bail!("expected a single PoS snapshot")
    };
    let [bonds, active] = snapshot["ExprTuple"]["data"]
        .as_array()
        .context("missing PoS tuple")?
        .as_slice()
    else {
        bail!("expected bonds and active validators")
    };
    let bonds = bonds["ExprMap"]["data"]
        .as_object()
        .context("invalid PoS bonds")?;
    let active = active["ExprSet"]["data"]
        .as_array()
        .context("invalid PoS membership")?;
    let mut seen = std::collections::HashSet::new();
    active
        .iter()
        .map(|member| {
            let key = member["ExprBytes"]["data"]
                .as_str()
                .context("invalid active validator")?;
            ensure!(
                !key.is_empty() && seen.insert(key),
                "empty or duplicate active validator"
            );
            let bond = bonds.get(key).context("active validator without a bond")?;
            validator(key, &bond["ExprBigInt"]["data"])
        })
        .collect()
}

fn wallet_balance(reply: &Value, hash: &str, height: i64) -> Result<String> {
    let block = reply["block"].get("blockInfo").unwrap_or(&reply["block"]);
    ensure!(
        block["blockHash"] == hash && block["blockNumber"].as_i64() == Some(height),
        "wallet response differs from finalized block"
    );
    let [result] = reply["expr"]
        .as_array()
        .context("missing wallet response")?
        .as_slice()
    else {
        bail!("expected a single wallet response")
    };
    let [flag, amount] = result["ExprTuple"]["data"]
        .as_array()
        .context("missing wallet tuple")?
        .as_slice()
    else {
        bail!("invalid wallet tuple")
    };
    ensure!(flag["ExprBool"]["data"] == true, "wallet balance refused");
    let value = match (amount.get("ExprInt"), amount.get("ExprBigInt")) {
        (Some(v), None) | (None, Some(v)) => &v["data"],
        _ => bail!("expected a single wallet amount"),
    };
    let raw = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => bail!("invalid wallet amount"),
    };
    amount_number(&raw)?;
    Ok(raw)
}

fn valid_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
