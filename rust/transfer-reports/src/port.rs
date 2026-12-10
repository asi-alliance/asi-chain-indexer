//! PyO3 port of the replay report parser. The Python object model preserves wire
//! integers, JSON key formatting, exception types and the callers' tuple API.
#![forbid(unsafe_code)]

mod wire;

use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyInt, PyList, PySet, PyString};

type Obj<'py> = Bound<'py, PyAny>;
const USER: &str = "REPORT_PHASE_USER";
const UNSPECIFIED: &str = "REPORT_PHASE_UNSPECIFIED";
const CHANNEL: &str = "72d0f333c719323406901bca34c2935e4d92c31402fa80a2c273422e923af550";

fn unavailable(py: Python<'_>, message: &str) -> PyResult<PyErr> {
    let class = py
        .import("src._transfer_reports_python")?
        .getattr("ReportUnavailable")?;
    Ok(PyErr::from_value(class.call1((message,))?))
}

fn optional<'py>(obj: &Obj<'py>, key: &str) -> PyResult<Option<Obj<'py>>> {
    if let Ok(dict) = obj.cast_exact::<PyDict>() {
        return dict.get_item(key);
    }
    // Preserve dict.get semantics (including an explicitly present None).
    let sentinel = PyDict::new(obj.py());
    let value = obj.call_method1("get", (key, &sentinel))?;
    Ok((!value.is(&sentinel)).then_some(value))
}

fn get<'py>(obj: &Obj<'py>, key: &str) -> PyResult<Obj<'py>> {
    Ok(optional(obj, key)?.unwrap_or_else(|| obj.py().None().into_bound(obj.py())))
}

fn list<'py>(obj: &Obj<'py>, key: &str) -> PyResult<Obj<'py>> {
    Ok(optional(obj, key)?.unwrap_or_else(|| PyList::empty(obj.py()).into_any()))
}

fn dict<'py>(obj: &Obj<'py>, key: &str) -> PyResult<Obj<'py>> {
    Ok(optional(obj, key)?.unwrap_or_else(|| PyDict::new(obj.py()).into_any()))
}

fn dict_or_empty<'py>(obj: &Obj<'py>, key: &str) -> PyResult<Obj<'py>> {
    let value = get(obj, key)?;
    Ok(if value.is_truthy()? {
        value
    } else {
        PyDict::new(obj.py()).into_any()
    })
}

#[pyfunction]
fn private_name(par: &Obj<'_>) -> PyResult<Option<String>> {
    if !par.is_instance_of::<PyDict>()
        || get(par, "exprs")?.is_truthy()?
        || get(par, "bundles")?.is_truthy()?
    {
        return Ok(None);
    }
    let names = list(par, "unforgeables")?;
    if names.len()? != 1 {
        return Ok(None);
    }
    let instance = dict(&names.get_item(0)?, "unf_instance")?;
    let data = get(&dict(&instance, "GPrivateBody")?, "id")?;
    if !data.is_instance_of::<PyList>() || data.len()? != 32 {
        return Ok(None);
    }
    let bytes = par.py().get_type::<PyBytes>().call1((data,))?;
    Ok(Some(bytes.call_method0("hex")?.extract()?))
}

#[pyfunction]
fn channel_key(par: &Obj<'_>) -> PyResult<Option<String>> {
    if !par.is_instance_of::<PyDict>() {
        return Ok(None);
    }
    let py = par.py();
    let kwargs = PyDict::new(py);
    kwargs.set_item("sort_keys", true)?;
    kwargs.set_item("separators", (",", ":"))?;
    Ok(Some(
        py.import("json")?
            .getattr("dumps")?
            .call((par,), Some(&kwargs))?
            .extract()?,
    ))
}

#[pyfunction]
fn expression<'py>(par: &Obj<'py>) -> PyResult<Obj<'py>> {
    if par.is_instance_of::<PyDict>() {
        let exprs = list(par, "exprs")?;
        if exprs.len()? == 1 && !get(par, "unforgeables")?.is_truthy()? {
            return dict(&exprs.get_item(0)?, "expr_instance");
        }
    }
    Ok(PyDict::new(par.py()).into_any())
}

#[pyfunction]
fn signed_integer<'py>(par: &Obj<'py>) -> PyResult<Obj<'py>> {
    let py = par.py();
    let expr = expression(par)?;
    if expr.contains("GInt")? {
        let value = expr.get_item("GInt")?;
        if value.is_exact_instance_of::<PyInt>() {
            return Ok(value);
        }
    }
    if expr.contains("GBigInt")? {
        let data = expr.get_item("GBigInt")?;
        if data.is_instance_of::<PyList>() {
            let bytes = py.get_type::<PyBytes>().call1((data,))?;
            let kwargs = PyDict::new(py);
            kwargs.set_item("signed", true)?;
            return py
                .get_type::<PyInt>()
                .call_method("from_bytes", (bytes, "big"), Some(&kwargs));
        }
    }
    Err(unavailable(
        py,
        "Unsupported native transfer amount in replay trace",
    )?)
}

#[pyfunction]
fn deploy_events<'py>(deploy_report: &Obj<'py>) -> PyResult<Bound<'py, PyList>> {
    let py = deploy_report.py();
    let deploy = deploy_report.get_item("deployInfo")?;
    let failed =
        get(&deploy, "errored")?.is_truthy()? || get(&deploy, "systemDeployError")?.is_truthy()?;
    let segments = list(deploy_report, "report")?;
    let phases = PySet::empty(py)?;
    for segment in segments.try_iter()? {
        phases.add(get(&segment?, "phase")?)?;
    }
    let known = PySet::new(
        py,
        [
            USER,
            "REPORT_PHASE_PRECHARGE",
            "REPORT_PHASE_REFUND",
            UNSPECIFIED,
        ],
    )?;
    if phases.is_empty()
        || !phases.call_method1("issubset", (&known,))?.is_truthy()?
        || (phases.len() == 1 && phases.contains(UNSPECIFIED)?)
    {
        return Err(unavailable(
            py,
            "Native transfer indexing requires phase-marked replay reports",
        )?);
    }
    let observations = PyList::empty(py);
    let mut calls = 0usize;
    let mut responses = 0usize;
    for segment in segments.try_iter()? {
        let segment = segment?;
        let phase = segment.get_item("phase")?;
        let user = phase.eq(USER)?;
        if failed && user {
            continue;
        }
        for event in segment.get_item("events")?.try_iter()? {
            let event = event?;
            let comm = dict_or_empty(&event, "Comm")?;
            let channels = list(&dict_or_empty(&comm, "consume")?, "channels")?;
            let mut native = false;
            for channel in channels.try_iter()? {
                if private_name(&channel?)?.as_deref() == Some(CHANNEL) {
                    native = true;
                    break;
                }
            }
            if phase.eq(UNSPECIFIED)? {
                if native {
                    return Err(unavailable(
                        py,
                        "Unmarked native transfer in replay report",
                    )?);
                }
                continue;
            }
            if native {
                let produces = list(&comm, "produces")?;
                if channels.len()? != 1 || produces.len()? != 1 {
                    return Err(unavailable(py, "Malformed native transfer COMM")?);
                }
                let pars = list(&dict_or_empty(&produces.get_item(0)?, "data")?, "pars")?;
                let key = if pars.len()? == 6 {
                    channel_key(&pars.get_item(5)?)?
                } else {
                    None
                };
                let Some(ret) = key else {
                    return Err(unavailable(py, "Unsupported native transfer arguments")?);
                };
                let data = PyDict::new(py);
                if user {
                    data.set_item("event_index", calls)?;
                    data.set_item(
                        "from_address",
                        get(&expression(&pars.get_item(0)?)?, "GString")?,
                    )?;
                    data.set_item(
                        "to_address",
                        get(&expression(&pars.get_item(2)?)?, "GString")?,
                    )?;
                    data.set_item("amount", signed_integer(&pars.get_item(3)?)?)?;
                    calls += 1;
                }
                data.set_item("return_channel", ret)?;
                observations.append((if user { "call" } else { "fee" }, data))?;
            }
            let produce = get(&event, "Produce")?;
            if produce.is_truthy()?
                && let Some(key) = channel_key(&get(&produce, "channel")?)?
            {
                let data = PyDict::new(py);
                data.set_item("return_channel", key)?;
                data.set_item("pars", list(&dict_or_empty(&produce, "data")?, "pars")?)?;
                data.set_item("response_index", responses)?;
                data.set_item("phase", &phase)?;
                observations.append(("response", data))?;
                responses += 1;
            }
        }
    }
    Ok(observations)
}

#[pyfunction]
fn validate_movement<'py>(call: &Obj<'py>) -> PyResult<Obj<'py>> {
    let py = call.py();
    for field in ["from_address", "to_address"] {
        let value = get(call, field)?;
        if !value.is_instance_of::<PyString>() || !value.is_truthy()? || value.len()? > 150 {
            return Err(unavailable(
                py,
                "Malformed successful native transfer identity",
            )?);
        }
    }
    let raw = py
        .import("src.amounts")?
        .getattr("amount")?
        .call1((call.get_item("amount")?,))?;
    if raw.eq(0)? {
        return Err(unavailable(py, "Node reported a successful zero transfer")?);
    }
    Ok(raw)
}

#[pyfunction]
fn observe<'py>(
    tracker: &Obj<'py>,
    kind: &Obj<'py>,
    data: &Obj<'py>,
) -> PyResult<Option<(Obj<'py>, bool)>> {
    let py = tracker.py();
    let ret = data.get_item("return_channel")?;
    let calls = tracker.getattr("calls")?.get_item(&ret)?;
    let completed = tracker.getattr("completed")?;
    let fees = tracker.getattr("fees")?;
    let mut waiting = Vec::new();
    for call in calls.try_iter()? {
        let call = call?;
        if !completed.contains(call.get_item("id")?)? {
            waiting.push(call);
        }
    }
    if kind.eq("call")? || kind.eq("fee")? {
        if !waiting.is_empty() || fees.get_item(&ret)?.is_truthy()? {
            return Err(unavailable(
                py,
                "Concurrent native calls share a result channel",
            )?);
        }
        if kind.eq("fee")? {
            fees.set_item(&ret, fees.get_item(&ret)?.add(1)?)?;
        } else {
            calls.call_method1("append", (data,))?;
        }
        return Ok(None);
    }
    let fee_count = fees.get_item(&ret)?;
    if fee_count.is_truthy()? {
        fees.set_item(&ret, fee_count.sub(1)?)?;
        return Ok(None);
    }
    if !calls.is_truthy()? {
        return Ok(None);
    }
    let [call] = waiting.as_slice() else {
        return Err(unavailable(
            py,
            "Missing or ambiguous native transfer result",
        )?);
    };
    let pars = data.get_item("pars")?;
    if pars.len()? == 1 {
        let tuple = dict(&expression(&pars.get_item(0)?)?, "ETupleBody")?;
        let values = list(&tuple, "ps")?;
        if values.len()? == 2 {
            let flag = get(&expression(&values.get_item(0)?)?, "GBool")?;
            if flag.is_exact_instance_of::<PyBool>() {
                let success = flag.is_truthy()?;
                if success {
                    validate_movement(call)?;
                }
                completed.call_method1("add", (call.get_item("id")?,))?;
                return Ok(Some((call.clone(), success)));
            }
        }
    }
    Err(unavailable(py, "Malformed native transfer result")?)
}

#[pyfunction]
fn transfer_results<'py>(deploy_report: &Obj<'py>) -> PyResult<Bound<'py, PyList>> {
    let py = deploy_report.py();
    let tracker = py
        .import("src._transfer_reports_python")?
        .getattr("TransferTracker")?
        .call0()?;
    let results = PyList::empty(py);
    for observation in deploy_events(deploy_report)?.iter() {
        let kind = observation.get_item(0)?;
        let data = observation.get_item(1)?;
        if kind.eq("call")? {
            data.set_item("id", data.get_item("event_index")?)?;
        }
        if let Some((call, true)) = observe(&tracker, &kind, &data)? {
            let movement = PyDict::new(py);
            for field in ["event_index", "from_address", "to_address", "amount"] {
                movement.set_item(field, call.get_item(field)?)?;
            }
            results.append(movement)?;
        }
    }
    Ok(results)
}

#[pyfunction]
fn block_events<'py>(
    report: &Obj<'py>,
    block_hash: &Obj<'py>,
    deploy_ids: &Obj<'py>,
) -> PyResult<Bound<'py, PyList>> {
    let py = report.py();
    if !get(&dict(report, "blockInfo")?, "blockHash")?.eq(block_hash)? {
        return Err(unavailable(py, "Replay trace block hash mismatch")?);
    }
    let reports = list(report, "deploys")?;
    let ids = PyList::empty(py);
    for deploy in reports.try_iter()? {
        ids.append(deploy?.get_item("deployInfo")?.get_item("sig")?)?;
    }
    if ids.len() != PySet::new(py, ids.iter())?.len()
        || !ids.eq(py.get_type::<PyList>().call1((deploy_ids,))?)?
    {
        return Err(unavailable(
            py,
            "Replay trace deployment set or order mismatch",
        )?);
    }
    let result = PyList::empty(py);
    for (sig, deploy) in ids.iter().zip(reports.try_iter()?) {
        result.append((sig, deploy_events(&deploy?)?))?;
    }
    Ok(result)
}

#[pyfunction]
fn trace_events<'py>(
    body: &Obj<'py>,
    block_hash: &Obj<'py>,
    deploy_ids: &Obj<'py>,
) -> PyResult<Bound<'py, PyList>> {
    let py = body.py();
    if let Some(result) = wire::trace(body, block_hash, deploy_ids)? {
        return Ok(result);
    }
    let data = py.import("json")?.call_method1("loads", (body,))?;
    if !data.is_instance_of::<PyDict>()
        || !get(&data, "type")?.eq("block-traces-report")?
        || !get(&data, "report")?.is_instance_of::<PyDict>()
    {
        return Err(unavailable(py, "Observer did not return a replay trace")?);
    }
    block_events(&data.get_item("report")?, block_hash, deploy_ids)
}

#[pyfunction]
fn block_transfers<'py>(
    report: &Obj<'py>,
    block_hash: &Obj<'py>,
    deploy_ids: &Obj<'py>,
) -> PyResult<Bound<'py, PyDict>> {
    block_events(report, block_hash, deploy_ids)?;
    let result = PyDict::new(report.py());
    for deploy in report.get_item("deploys")?.try_iter()? {
        let deploy = deploy?;
        result.set_item(
            deploy.get_item("deployInfo")?.get_item("sig")?,
            transfer_results(&deploy)?,
        )?;
    }
    Ok(result)
}

#[pymodule]
fn _native(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(observe, module)?)?;
    module.add_function(wrap_pyfunction!(private_name, module)?)?;
    module.add_function(wrap_pyfunction!(channel_key, module)?)?;
    module.add_function(wrap_pyfunction!(expression, module)?)?;
    module.add_function(wrap_pyfunction!(signed_integer, module)?)?;
    module.add_function(wrap_pyfunction!(deploy_events, module)?)?;
    module.add_function(wrap_pyfunction!(validate_movement, module)?)?;
    module.add_function(wrap_pyfunction!(transfer_results, module)?)?;
    module.add_function(wrap_pyfunction!(block_events, module)?)?;
    module.add_function(wrap_pyfunction!(trace_events, module)?)?;
    module.add_function(wrap_pyfunction!(block_transfers, module)?)?;
    Ok(())
}
