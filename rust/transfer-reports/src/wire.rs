//! Decode the node's UTF-8 envelope one deploy at a time. Only observations
//! that cross the worker boundary are materialized as Python objects.

use super::{CHANNEL, Obj, UNSPECIFIED, USER};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyInt, PyList, PyString};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::collections::{HashMap, HashSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    report: Report<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Report<'a> {
    block_info: Value,
    #[serde(borrow, default)]
    deploys: Vec<&'a RawValue>,
    #[serde(rename = "systemDeploys")]
    _system_deploys: Option<Value>,
    #[serde(rename = "postStateHash")]
    _post_state_hash: Option<Value>,
}

// Unusual shapes and invalid inputs go through the compatibility parser, which
// preserves Python's exact integer, exception and JSON decoding semantics.
enum Error {
    Unsupported,
    Python(PyErr),
}
use Error::Unsupported;
type Result<T> = std::result::Result<T, Error>;
impl From<std::convert::Infallible> for Error {
    fn from(never: std::convert::Infallible) -> Self {
        match never {}
    }
}
impl From<PyErr> for Error {
    fn from(value: PyErr) -> Self {
        Self::Python(value)
    }
}

fn array<'a>(object: &'a Value, key: &str) -> Result<&'a [Value]> {
    match object.as_object().ok_or(Unsupported)?.get(key) {
        None => Ok(&[]),
        Some(Value::Array(values)) => Ok(values),
        _ => Err(Unsupported),
    }
}

fn flag(value: Option<&Value>) -> Result<bool> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) => Ok(!s.is_empty()),
        _ => Err(Unsupported),
    }
}

fn byte_list(value: &Value) -> Result<Vec<u8>> {
    value
        .as_array()
        .ok_or(Unsupported)?
        .iter()
        .map(|v| {
            v.as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or(Unsupported)
        })
        .collect()
}

fn is_vault(channel: &Value) -> Result<bool> {
    if !channel.is_object() {
        return Ok(false);
    }
    if !array(channel, "exprs")?.is_empty() || !array(channel, "bundles")?.is_empty() {
        return Ok(false);
    }
    let [name] = array(channel, "unforgeables")? else {
        return Ok(false);
    };
    let bytes = byte_list(
        name.pointer("/unf_instance/GPrivateBody/id")
            .ok_or(Unsupported)?,
    )?;
    const HEX: &[u8] = b"0123456789abcdef";
    Ok(bytes.len() == 32
        && bytes
            .iter()
            .zip(CHANNEL.as_bytes().chunks_exact(2))
            .all(|(&b, pair)| pair == [HEX[(b >> 4) as usize], HEX[(b & 15) as usize]]))
}

fn expr(par: &Value) -> Result<&Value> {
    let [entry] = array(par, "exprs")? else {
        return Err(Unsupported);
    };
    if !array(par, "unforgeables")?.is_empty() {
        return Err(Unsupported);
    }
    entry
        .get("expr_instance")
        .filter(|v| v.is_object())
        .ok_or(Unsupported)
}

fn address(par: &Value) -> Result<Option<&str>> {
    match expr(par)?.get("GString") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        _ => Err(Unsupported),
    }
}

fn signed_amount<'py>(py: Python<'py>, par: &Value) -> Result<Obj<'py>> {
    let e = expr(par)?;
    if let Some(value) = e.get("GInt") {
        if let Some(i) = value.as_i64() {
            return Ok(i.into_pyobject(py)?.into_any());
        }
        if let Some(u) = value.as_u64() {
            return Ok(u.into_pyobject(py)?.into_any());
        }
        // A JSON integer wider than u64 may have been read as f64.
        return Err(Unsupported);
    }
    let bytes = byte_list(e.get("GBigInt").ok_or(Unsupported)?)?;
    let kwargs = PyDict::new(py);
    kwargs.set_item(pyo3::intern!(py, "signed"), true)?;
    Ok(py.get_type::<PyInt>().call_method(
        pyo3::intern!(py, "from_bytes"),
        (PyBytes::new(py, &bytes), "big"),
        Some(&kwargs),
    )?)
}

// With these values serde_json's compact spelling matches json.dumps with
// ensure_ascii=True. Floats, non-ASCII channel keys and DEL use the reference.
fn canonical_value(v: &Value) -> bool {
    fn ascii(s: &str) -> bool {
        s.is_ascii() && !s.as_bytes().contains(&127)
    }
    match v {
        Value::String(s) => ascii(s),
        Value::Number(n) => !n.is_f64(),
        Value::Array(a) => a.iter().all(canonical_value),
        Value::Object(o) => o.iter().all(|(k, v)| ascii(k) && canonical_value(v)),
        _ => true,
    }
}

fn channel_key(channel: &Value) -> Result<String> {
    if !channel.is_object() || !canonical_value(channel) {
        return Err(Unsupported);
    }
    let mut sorted = channel.clone();
    sorted.sort_all_objects();
    serde_json::to_string(&sorted).map_err(|_| Unsupported)
}

// The standard JSON decoder reuses dictionary keys within a document. Keep
// that property for response payloads so pickle can share their repeated keys.
#[derive(Default)]
struct Keys<'py>(HashMap<String, Bound<'py, PyString>>);

impl<'py> Keys<'py> {
    fn materialize(&mut self, py: Python<'py>, value: &Value) -> Result<Obj<'py>> {
        Ok(match value {
            Value::Null => py.None().into_bound(py),
            Value::Bool(v) => v.into_pyobject(py)?.to_owned().into_any(),
            Value::String(s) => PyString::new(py, s).into_any(),
            Value::Number(n) if n.is_i64() => {
                n.as_i64().ok_or(Unsupported)?.into_pyobject(py)?.into_any()
            }
            Value::Number(n) => n.as_u64().ok_or(Unsupported)?.into_pyobject(py)?.into_any(),
            Value::Array(a) => {
                let result = PyList::empty(py);
                for v in a {
                    result.append(self.materialize(py, v)?)?;
                }
                result.into_any()
            }
            Value::Object(o) => {
                let result = PyDict::new(py);
                for (k, v) in o {
                    let value = self.materialize(py, v)?;
                    if !self.0.contains_key(k) {
                        self.0.insert(k.clone(), PyString::new(py, k));
                    }
                    result.set_item(&self.0[k], value)?;
                }
                result.into_any()
            }
        })
    }
}

fn events<'py>(
    py: Python<'py>,
    deploy: &Value,
    keys: &mut Keys<'py>,
) -> Result<Bound<'py, PyList>> {
    let info = deploy.get("deployInfo").ok_or(Unsupported)?;
    let failed = flag(info.get("errored"))? || flag(info.get("systemDeployError"))?;
    let result = PyList::empty(py);
    let mut calls = 0usize;
    let mut responses = 0usize;
    let mut marked = false;
    for segment in array(deploy, "report")? {
        let phase = segment["phase"].as_str().ok_or(Unsupported)?;
        match phase {
            USER | "REPORT_PHASE_PRECHARGE" | "REPORT_PHASE_REFUND" => marked = true,
            UNSPECIFIED => (),
            _ => return Err(Unsupported),
        }
        if failed && phase == USER {
            continue;
        }
        let phase_object = PyString::new(py, phase);
        for event in segment
            .get("events")
            .and_then(Value::as_array)
            .ok_or(Unsupported)?
        {
            let event = event.as_object().ok_or(Unsupported)?;
            if let Some(comm) = event.get("Comm").filter(|v| !v.is_null()) {
                let channels = match comm.as_object().ok_or(Unsupported)?.get("consume") {
                    None | Some(Value::Null) => &[][..],
                    Some(consume) => array(consume, "channels")?,
                };
                let mut native = false;
                for ch in channels {
                    if is_vault(ch)? {
                        native = true;
                        break;
                    }
                }
                if native {
                    let [send] = array(comm, "produces")? else {
                        return Err(Unsupported);
                    };
                    if phase == UNSPECIFIED || channels.len() != 1 {
                        return Err(Unsupported);
                    }
                    let [from, _, to, raw, _, ret] =
                        array(send.get("data").ok_or(Unsupported)?, "pars")?
                    else {
                        return Err(Unsupported);
                    };
                    let key = channel_key(ret)?;
                    let fields = PyDict::new(py);
                    let kind = if phase == USER {
                        fields.set_item(pyo3::intern!(py, "event_index"), calls)?;
                        fields.set_item(pyo3::intern!(py, "from_address"), address(from)?)?;
                        fields.set_item(pyo3::intern!(py, "to_address"), address(to)?)?;
                        fields.set_item(pyo3::intern!(py, "amount"), signed_amount(py, raw)?)?;
                        calls += 1;
                        pyo3::intern!(py, "call")
                    } else {
                        pyo3::intern!(py, "fee")
                    };
                    fields.set_item(pyo3::intern!(py, "return_channel"), key)?;
                    result.append((kind, fields))?;
                }
            }
            if phase == UNSPECIFIED {
                continue;
            }
            if let Some(send) = event.get("Produce").filter(|v| !v.is_null()) {
                let Some(channel) = send
                    .as_object()
                    .ok_or(Unsupported)?
                    .get("channel")
                    .filter(|v| v.is_object())
                else {
                    continue;
                };
                let fields = PyDict::new(py);
                fields.set_item(pyo3::intern!(py, "return_channel"), channel_key(channel)?)?;
                let pars = match send.get("data") {
                    None | Some(Value::Null) => None,
                    Some(data) => data.as_object().ok_or(Unsupported)?.get("pars"),
                };
                let payload = match pars {
                    None => PyList::empty(py).into_any(),
                    Some(v) => keys.materialize(py, v)?,
                };
                fields.set_item(pyo3::intern!(py, "pars"), payload)?;
                fields.set_item(pyo3::intern!(py, "response_index"), responses)?;
                fields.set_item(pyo3::intern!(py, "phase"), &phase_object)?;
                result.append((pyo3::intern!(py, "response"), fields))?;
                responses += 1;
            }
        }
    }
    if !marked {
        return Err(Unsupported);
    }
    Ok(result)
}

fn decode<'py>(
    py: Python<'py>,
    bytes: &[u8],
    hash: &str,
    ids: &Bound<'py, PyList>,
) -> Result<Bound<'py, PyList>> {
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(|_| Unsupported)?;
    let report = envelope.report;
    if envelope.kind != "block-traces-report"
        || report.block_info["blockHash"].as_str() != Some(hash)
        || ids.len() != report.deploys.len()
    {
        return Err(Unsupported);
    }
    let mut seen = HashSet::new();
    let mut keys = Keys::default();
    let result = PyList::empty(py);
    for (expected, raw) in ids.iter().zip(report.deploys) {
        let deploy: Value = serde_json::from_str(raw.get()).map_err(|_| Unsupported)?;
        let sig = deploy
            .pointer("/deployInfo/sig")
            .and_then(Value::as_str)
            .ok_or(Unsupported)?;
        let expected = expected.cast_exact::<PyString>().map_err(|_| Unsupported)?;
        if !expected.eq(sig) || !seen.insert(sig.to_owned()) {
            return Err(Unsupported);
        }
        result.append((sig, events(py, &deploy, &mut keys)?))?;
    }
    Ok(result)
}

pub(super) fn trace<'py>(
    body: &Obj<'py>,
    hash: &Obj<'py>,
    ids: &Obj<'py>,
) -> PyResult<Option<Bound<'py, PyList>>> {
    let (Ok(body), Ok(hash), Ok(ids)) = (
        body.cast_exact::<PyBytes>(),
        hash.cast_exact::<PyString>(),
        ids.cast_exact::<PyList>(),
    ) else {
        return Ok(None);
    };
    let Ok(hash) = hash.extract::<String>() else {
        return Ok(None);
    };
    match decode(body.py(), body.as_bytes(), &hash, ids) {
        Ok(result) => Ok(Some(result)),
        Err(Unsupported) => Ok(None),
        Err(Error::Python(error)) => Err(error),
    }
}
