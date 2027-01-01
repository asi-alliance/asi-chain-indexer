//! Decode observer replay reports into the compact observations used by durable reconciliation.
mod wallet;
use crate::node::Profile;
use anyhow::{Context, Result, anyhow, bail, ensure};
use num_bigint::BigInt;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::collections::HashSet;

const TRANSFER: &str = "72d0f333c719323406901bca34c2935e4d92c31402fa80a2c273422e923af550";
const USER: &str = "REPORT_PHASE_USER";
const UNSPECIFIED: &str = "REPORT_PHASE_UNSPECIFIED";

#[derive(Debug)]
pub struct DeployEvents {
    pub id: String,
    pub events: Vec<Event>,
}
#[derive(Debug)]
pub enum Event {
    Fee {
        channel: String,
    },
    Call {
        channel: String,
        kind: NativeChannel,
        from: Option<String>,
        to: Option<String>,
        amount: String,
        index: i32,
    },
    Response {
        channel: String,
        reply: Option<Reply>,
        phase: &'static str,
        index: i32,
    },
}
impl Event {
    pub fn channel(&self) -> &str {
        match self {
            Self::Call { channel, .. } | Self::Fee { channel } | Self::Response { channel, .. } => {
                channel
            }
        }
    }
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(rename = "type")]
    kind: String,
    #[serde(borrow)]
    report: Report<'a>,
}
#[derive(Deserialize)]
struct Report<'a> {
    #[serde(rename = "blockInfo")]
    info: BlockInfo,
    #[serde(borrow, default)]
    deploys: Vec<&'a RawValue>,
}
#[derive(Deserialize)]
struct BlockInfo {
    #[serde(rename = "blockHash")]
    hash: String,
}

pub fn decode(
    profile: Profile,
    body: &[u8],
    hash: &str,
    ids: &[&str],
) -> Result<Vec<DeployEvents>> {
    // Keep the worker available to HTTP and finality tasks while decoding large reports.
    // block_in_place borrows the wire buffer, avoiding a second copy of the HTTP body.
    if body.len() >= 256 * 1024
        && tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            matches!(
                handle.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            )
        })
    {
        return tokio::task::block_in_place(|| decode_report(profile, body, hash, ids));
    }
    decode_report(profile, body, hash, ids)
}

fn decode_report(
    profile: Profile,
    body: &[u8],
    hash: &str,
    ids: &[&str],
) -> Result<Vec<DeployEvents>> {
    let wire: Envelope = serde_json::from_slice(body).context("invalid replay envelope")?;
    ensure!(
        wire.kind == "block-traces-report",
        "observer did not return a replay trace"
    );
    ensure!(
        wire.report.info.hash == hash,
        "replay trace block hash mismatch"
    );
    ensure!(
        wire.report.deploys.len() == ids.len(),
        "replay deployment count mismatch"
    );
    let mut seen = HashSet::new();
    ids.iter()
        .zip(wire.report.deploys)
        .map(|(&id, raw)| {
            let d: Value = serde_json::from_str(raw.get())?;
            ensure!(
                d.pointer("/deployInfo/sig").and_then(Value::as_str) == Some(id) && seen.insert(id),
                "replay deployment set or order mismatch"
            );
            Ok(DeployEvents {
                id: id.to_owned(),
                events: deploy_events(profile, &d)?,
            })
        })
        .collect()
}

fn array<'a>(v: &'a Value, key: &str) -> Result<&'a [Value]> {
    match v.as_object().context("expected object in replay")?.get(key) {
        None => Ok(&[]),
        Some(Value::Array(a)) => Ok(a),
        _ => bail!("expected array for {key}"),
    }
}

fn truth(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.),
    }
}

pub(crate) fn ascii_json(s: &str) -> String {
    // json.dumps defaults to ASCII and emits surrogate pairs for non-BMP characters.
    let mut result = String::new();
    use std::fmt::Write;
    for c in s.chars() {
        if c < '\u{7f}' {
            result.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                write!(result, "\\u{unit:04x}").expect("String writes are infallible");
            }
        }
    }
    result
}
fn channel_key(channel: &Value) -> Result<String> {
    ensure!(channel.is_object(), "invalid native return channel");
    let mut key = String::new();
    canonical_json(channel, &mut key)?;
    Ok(key)
}

fn canonical_json(value: &Value, out: &mut String) -> Result<()> {
    match value {
        Value::Object(object) => {
            let mut fields = object.iter().collect::<Vec<_>>();
            fields.sort_unstable_by_key(|(k, _)| *k);
            out.push('{');
            for (i, (k, v)) in fields.into_iter().enumerate() {
                if i > 0 {
                    out.push(',')
                }
                out.push_str(&ascii_json(&serde_json::to_string(k)?));
                out.push(':');
                canonical_json(v, out)?;
            }
            out.push('}');
        }
        Value::Array(values) => {
            out.push('[');
            for (i, v) in values.iter().enumerate() {
                if i > 0 {
                    out.push(',')
                }
                canonical_json(v, out)?;
            }
            out.push(']');
        }
        Value::Number(n) => {
            let raw = n.to_string();
            if raw.contains(['.', 'e', 'E']) {
                let f = raw.parse::<f64>()?;
                if f.is_infinite() {
                    out.push_str(if f.is_sign_negative() {
                        "-Infinity"
                    } else {
                        "Infinity"
                    });
                } else {
                    let shortest = format!("{f:?}");
                    if let Some((mantissa, exponent)) = shortest.split_once('e') {
                        use std::fmt::Write;
                        write!(out, "{mantissa}e{:+03}", exponent.parse::<i32>()?)?;
                    } else {
                        out.push_str(&shortest)
                    }
                }
            } else {
                out.push_str(if raw == "-0" { "0" } else { &raw })
            }
        }
        Value::String(s) => out.push_str(&ascii_json(&serde_json::to_string(s)?)),
        Value::Bool(v) => out.push_str(if *v { "true" } else { "false" }),
        Value::Null => out.push_str("null"),
    }
    Ok(())
}
fn expr(par: &Value) -> Option<&Value> {
    if truth(par.get("unforgeables")) {
        return None;
    }
    let [e] = par.get("exprs")?.as_array()?.as_slice() else {
        return None;
    };
    e.get("expr_instance")
}
fn bytes(v: &Value) -> Result<Vec<u8>> {
    v.as_array()
        .context("expected byte vector")?
        .iter()
        .map(|n| {
            n.as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .context("invalid byte")
        })
        .collect()
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeChannel {
    Vault,
    Wallet,
}

#[derive(Debug, PartialEq, Eq)]
enum Payload {
    Nil,
    Message,
    Other,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reply {
    success: bool,
    payload: Payload,
}

impl Reply {
    // Vault and wallet replies both use a boolean tuple. Only the original
    // call (possibly in another block) identifies the expected payload.
    pub fn outcome(self, kind: NativeChannel) -> Option<bool> {
        match (kind, self.success, self.payload) {
            (NativeChannel::Vault, success, _) => Some(success),
            (NativeChannel::Wallet, true, Payload::Nil) => Some(true),
            (NativeChannel::Wallet, false, Payload::Message) => Some(false),
            _ => None,
        }
    }
}

fn native_reply(send: &Value) -> Option<Reply> {
    let [one] = send.pointer("/data/pars")?.as_array()?.as_slice() else {
        return None;
    };
    let [flag, value] = wallet::tuple(one)? else {
        return None;
    };
    let success = expr(flag)?.get("GBool")?.as_bool()?;
    let payload = if !wallet::plain_par(one, 1) || !wallet::plain_par(flag, 1) {
        Payload::Other
    } else if wallet::plain_par(value, 0) {
        Payload::Nil
    } else if wallet::plain_par(value, 1) && expr(value).is_some_and(|v| v["GString"].is_string()) {
        Payload::Message
    } else {
        Payload::Other
    };
    Some(Reply { success, payload })
}

fn native_channel(profile: Profile, par: &Value) -> Result<Option<NativeChannel>> {
    if !par.is_object() || truth(par.get("exprs")) || truth(par.get("bundles")) {
        return Ok(None);
    }
    let [name] = array(par, "unforgeables")? else {
        return Ok(None);
    };
    let Some(id) = name.pointer("/unf_instance/GPrivateBody/id") else {
        return Ok(None);
    };
    match id.as_array().map(Vec::len) {
        Some(1) if profile == Profile::CaCanary && bytes(id)? == [69] => {
            Ok(Some(NativeChannel::Wallet))
        }
        Some(32) if hex::encode(bytes(id)?) == TRANSFER => Ok(Some(NativeChannel::Vault)),
        _ => Ok(None),
    }
}
fn signed_amount(par: &Value) -> Result<String> {
    let x = expr(par).context("unsupported native amount")?;
    if let Some(Value::Number(i)) = x.get("GInt") {
        let s = i.to_string();
        ensure!(
            s.trim_start_matches('-')
                .bytes()
                .all(|b| b.is_ascii_digit()),
            "invalid GInt"
        );
        return Ok(if s == "-0" { "0".to_owned() } else { s });
    }
    Ok(BigInt::from_signed_bytes_be(&bytes(
        x.get("GBigInt").context("unsupported native amount")?,
    )?)
    .to_string())
}

fn native_event(
    kind: NativeChannel,
    pars: &[Value],
    phase: &str,
    index: i32,
) -> Result<Option<Event>> {
    let (request, ret) = match (kind, pars) {
        (NativeChannel::Vault, [from, _, to, raw, _, ret]) => (Some((from, to, raw)), ret),
        (NativeChannel::Wallet, [method, args, ret]) => {
            ensure!(ret.is_object(), "invalid wallet return channel");
            let method = expr(method)
                .and_then(|v| v["GString"].as_str())
                .context("invalid wallet method")?;
            if method != "transfer" {
                return Ok(None);
            }
            // A well-formed wallet invocation can still pass a value the
            // contract refuses. Keep its channel so a later refusal can close it.
            ensure!(args.is_object(), "invalid wallet argument Par");
            let request = match wallet::tuple(args) {
                Some([from, to, raw]) => {
                    ensure!(
                        from.is_object() && to.is_object() && raw.is_object(),
                        "invalid wallet transfer Par"
                    );
                    Some((from, to, raw))
                }
                Some(_) => None,
                None => {
                    ensure!(
                        !expr(args).is_some_and(|x| x.get("ETupleBody").is_some()),
                        "invalid wallet tuple encoding"
                    );
                    None
                }
            };
            (request, ret)
        }
        _ => bail!("unsupported native transfer arguments"),
    };
    let channel = channel_key(ret)?;
    if phase != USER {
        return Ok(Some(Event::Fee { channel }));
    }
    let address = |par: &Value| -> Result<Option<String>> {
        if matches!(kind, NativeChannel::Wallet) {
            return wallet::owner(par);
        }
        match expr(par).and_then(|x| x.get("GString")) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            _ => bail!("invalid native transfer address type"),
        }
    };
    // requested_amount is non-null text. An empty value records that no
    // numeric amount was supplied, and can never confirm a movement.
    let (from, to, amount) = if let Some((from, to, raw)) = request {
        let amount = if kind == NativeChannel::Wallet
            && !expr(raw).is_some_and(|x| x.get("GInt").is_some() || x.get("GBigInt").is_some())
        {
            String::new()
        } else {
            signed_amount(raw)?
        };
        (address(from)?, address(to)?, amount)
    } else {
        (None, None, String::new())
    };
    Ok(Some(Event::Call {
        channel,
        kind,
        from,
        to,
        amount,
        index,
    }))
}

fn deploy_events(profile: Profile, d: &Value) -> Result<Vec<Event>> {
    let info = d.get("deployInfo").context("missing deployInfo")?;
    let failed = truth(info.get("errored")) || truth(info.get("systemDeployError"));
    let mut out = Vec::new();
    let (mut calls, mut responses) = (0, 0);
    let mut marked = false;
    for seg in array(d, "report")? {
        let phase = match seg["phase"].as_str() {
            Some(USER) => USER,
            Some("REPORT_PHASE_PRECHARGE") => "REPORT_PHASE_PRECHARGE",
            Some("REPORT_PHASE_REFUND") => "REPORT_PHASE_REFUND",
            Some(UNSPECIFIED) => UNSPECIFIED,
            _ => bail!("native transfer indexing requires phase-marked reports"),
        };
        marked |= phase != UNSPECIFIED;
        if failed && phase == USER {
            continue;
        }
        for e in seg
            .get("events")
            .and_then(Value::as_array)
            .context("missing replay events")?
        {
            ensure!(e.is_object(), "expected event object");
            if let Some(comm) = e.get("Comm").filter(|v| truth(Some(v))) {
                let channels = match comm.get("consume").filter(|v| truth(Some(v))) {
                    Some(c) => array(c, "channels")?,
                    None => &[],
                };
                let native = channels
                    .iter()
                    .find_map(|ch| native_channel(profile, ch).transpose())
                    .transpose()?;
                if let Some(kind) = native {
                    ensure!(
                        phase != UNSPECIFIED && channels.len() == 1,
                        "unmarked or malformed native transfer COMM"
                    );
                    let [send] = array(comm, "produces")? else {
                        bail!("malformed native transfer COMM")
                    };
                    if let Some(event) =
                        native_event(kind, array(&send["data"], "pars")?, phase, calls)?
                    {
                        calls += i32::from(matches!(event, Event::Call { .. }));
                        out.push(event);
                    }
                }
            }
            if phase == UNSPECIFIED {
                continue;
            }
            if let Some(send) = e.get("Produce").filter(|v| truth(Some(v))) {
                ensure!(send.is_object(), "malformed produce");
                if let Some(channel) = send.get("channel").filter(|v| v.is_object()) {
                    out.push(Event::Response {
                        channel: channel_key(channel)?,
                        reply: native_reply(send),
                        phase,
                        index: responses,
                    });
                    responses += 1;
                }
            }
        }
    }
    if !marked {
        return Err(anyhow!(
            "native transfer indexing requires phase-marked replay reports"
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wallet_acknowledgement_requires_boolean_tuple_and_matching_payload() {
        let reply = |pars: Value| native_reply(&json!({"data":{"pars":pars}}));
        let tuple = |success: bool, value: Value| {
            let flag = json!({"exprs":[{"expr_instance":{"GBool":success}}]});
            json!([{"exprs":[{"expr_instance":{"ETupleBody":{"ps":[flag,value]}}}]}])
        };
        let wallet = |pars| reply(pars).and_then(|r| r.outcome(NativeChannel::Wallet));
        let message = json!({"exprs":[{"expr_instance":{"GString":"Insufficient funds"}}]});
        assert_eq!(wallet(tuple(true, json!({}))), Some(true));
        assert_eq!(wallet(tuple(false, message.clone())), Some(false));
        assert_eq!(wallet(tuple(true, message)), None);
        assert_eq!(wallet(tuple(false, json!({}))), None);
        assert_eq!(
            reply(tuple(false, json!({})))
                .unwrap()
                .outcome(NativeChannel::Vault),
            Some(false)
        );
        let explicit = json!({
            "sends": [], "receives": [], "news": [], "exprs": [], "matches": [],
            "unforgeables": [], "bundles": [], "connectives": [], "conditionals": [],
            "locally_free": [], "connective_used": false, "cost_signed_terms": [],
            "cost_stacks": []
        });
        assert_eq!(wallet(tuple(true, explicit.clone())), Some(true));
        for pars in [
            json!([]),
            json!([{}, {}]),
            json!([{}]),
            json!([explicit]),
            json!([null]),
        ] {
            assert_eq!(reply(pars), None);
        }
        for malformed in [
            json!(null),
            json!({"exprs":[{}]}),
            json!({"connective_used":true}),
            json!({"unexpected":[]}),
        ] {
            assert_eq!(wallet(tuple(true, malformed.clone())), None);
            assert_eq!(wallet(tuple(false, malformed)), None);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[ignore = "large signed-wire and scheduler stress test, run in release mode"]
    async fn two_million_digit_rejection_keeps_scheduler_responsive() -> Result<()> {
        let digits = 2_000_000usize;
        let magnitude = BigInt::from(10u32).pow((digits - 1) as u32) + BigInt::from(7u32);
        let signed = (-magnitude).to_signed_bytes_be();
        let par = |kind: &str, value: Value| json!({"exprs":[{"expr_instance":{(kind):value}}]});
        let name = json!({"unforgeables":[{"unf_instance":{"GPrivateBody":{"id":hex::decode(TRANSFER)?}}}]});
        let call = json!({"Comm":{"consume":{"channels":[name]},"produces":[{"data":{"pars":[par("GString",json!("from")),{},par("GString",json!("to")),par("GBigInt",json!(signed)),{},{}]}}]}});
        let wire = serde_json::to_vec(
            &json!({"type":"block-traces-report","report":{"blockInfo":{"blockHash":"large"},"deploys":[{"deployInfo":{"sig":"d"},"report":[{"phase":USER,"events":[call]}]}]}}),
        )?;
        let (start_tx, start_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = start_tx.send(());
            decode(Profile::Uint256, &wire, "large", &["d"])
        });
        start_rx.await?;
        let mut ticks = 0;
        let mut longest = std::time::Duration::ZERO;
        while !task.is_finished() {
            let start = std::time::Instant::now();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            longest = longest.max(start.elapsed());
            ticks += 1;
        }
        let reports = task.await??;
        let Event::Call { amount, .. } = &reports[0].events[0] else {
            bail!("missing large invocation")
        };
        ensure!(
            amount.len() == digits + 1
                && amount.starts_with("-1")
                && amount.ends_with('7')
                && amount[2..digits].bytes().all(|b| b == b'0'),
            "inexact large signed amount"
        );
        ensure!(
            ticks > 1 && longest < std::time::Duration::from_secs(1),
            "scheduler stalled: {ticks} ticks, longest {longest:?}"
        );
        println!(
            "Preserved {digits} decimal digits, {ticks} timer ticks, longest interval {longest:?}"
        );
        Ok(())
    }
    #[test]
    fn exact_signed_wire_values() {
        let raw = vec![255u8; 32];
        assert_eq!(
            signed_amount(&json!({"exprs":[{"expr_instance":{"GBigInt":raw}}]})).unwrap(),
            "-1"
        );
        let s = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
        let value: Value = serde_json::from_str(&format!(
            r#"{{"exprs":[{{"expr_instance":{{"GInt":{s}}}}}]}}"#
        ))
        .unwrap();
        assert_eq!(signed_amount(&value).unwrap(), s);
    }
    #[test]
    fn missing_or_unmarked_report_rejected() {
        assert!(decode(Profile::Uint256, br#"{"type":"block-traces-report","report":{"blockInfo":{"blockHash":"h"},"deploys":[]}}"#,"h",&["d"]).is_err());
        assert!(
            deploy_events(
                Profile::Uint256,
                &json!({"deployInfo":{},"report":[{"phase":UNSPECIFIED,"events":[]}]})
            )
            .is_err()
        );
    }
    #[test]
    fn canonical_channel_order_and_unicode() {
        assert_eq!(
            channel_key(&json!({"z":"🌏","a":true})).unwrap(),
            r#"{"a":true,"z":"\ud83c\udf0f"}"#
        );
    }
}
