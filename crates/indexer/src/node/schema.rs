use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use num_bigint::BigUint;
use prost_reflect::{
    DescriptorPool, DynamicMessage, FieldDescriptor, ReflectMessage, Value as Wire,
};
use serde_json::{Map, Number, Value};
use std::{str::FromStr, sync::OnceLock};

pub(super) fn pool() -> &'static DescriptorPool {
    static POOL: OnceLock<DescriptorPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/uint256.pb"));
        DescriptorPool::decode(bytes.as_slice()).expect("compiled uint256 node descriptors")
    })
}

pub(super) fn normalize(mut message: DynamicMessage) -> Result<Value> {
    let desc = message.descriptor();
    // Reject obsolete tags and malformed encodings of current monetary fields,
    // including in nested messages. Unrelated new fields remain compatible.
    let monetary_tags: &[u32] = match desc.full_name() {
        "casper.BondInfo" | "casper.BondProto" => &[2, 3],
        "casper.DeployInfo" => &[7, 16],
        "casper.Status" => &[7, 18],
        "casper.DeployDataProto" => &[7, 15],
        "casper.TransferInfo" => &[3, 6],
        _ => &[],
    };
    ensure!(
        !message
            .unknown_fields()
            .any(|f| monetary_tags.contains(&f.number())),
        "monetary schema does not match uint256 on {}",
        desc.full_name()
    );
    let mut object = Map::with_capacity(desc.fields().len());
    for field in desc.fields() {
        let value = message
            .take_field(&field)
            .unwrap_or_else(|| Wire::default_value_for_field(&field));
        let json = normalize_field(&field, value)?;
        object.insert(field.json_name().to_owned(), json);
    }
    Ok(Value::Object(object))
}

fn normalize_field(field: &FieldDescriptor, value: Wire) -> Result<Value> {
    match field.full_name() {
        "casper.BondInfo.stake" | "casper.DeployInfo.phloPrice" | "casper.Status.minPhloPrice" => {
            let Wire::String(raw) = value else {
                bail!("expected a decimal amount")
            };
            return Ok(Value::Number(amount_number(&raw)?));
        }
        "casper.BondProto.stake" | "casper.DeployDataProto.phloPrice" => {
            let Wire::Bytes(raw) = value else {
                bail!("expected a binary amount")
            };
            ensure!(
                raw.len() == 32,
                "uint256 monetary wire field must contain 32 bytes"
            );
            return Ok(Value::Number(Number::from_str(
                &BigUint::from_bytes_be(&raw).to_string(),
            )?));
        }
        "casper.TransferInfo.amountRaw" => {
            let Wire::String(raw) = value else {
                bail!("expected a transfer amount string")
            };
            return Ok(canonical_signed(&raw).then_some(raw).into());
        }
        _ => {}
    }
    Ok(match value {
        Wire::Message(m) => normalize(m)?,
        Wire::List(items) => Value::Array(
            items
                .into_iter()
                .map(|v| normalize_field(field, v))
                .collect::<Result<_>>()?,
        ),
        Wire::Map(_) => bail!("unexpected map in node message: {}", field.full_name()),
        Wire::Bytes(b) => {
            if matches!(
                field.full_name(),
                "casper.DeployDataProto.sig" | "casper.DeployDataProto.deployer"
            ) {
                hex::encode(b).into()
            } else {
                STANDARD.encode(b).into()
            }
        }
        Wire::String(s) => s.into(),
        Wire::Bool(v) => v.into(),
        Wire::I32(v) | Wire::EnumNumber(v) => v.into(),
        Wire::I64(v) => v.into(),
        Wire::U32(v) => v.into(),
        Wire::U64(v) => v.into(),
        Wire::F32(v) => v.into(),
        Wire::F64(v) => v.into(),
    })
}

fn canonical_unsigned(s: &str) -> bool {
    s == "0"
        || (matches!(s.as_bytes().first(), Some(b'1'..=b'9'))
            && s.bytes().all(|b| b.is_ascii_digit()))
}

fn canonical_signed(s: &str) -> bool {
    match s.strip_prefix('-') {
        Some(magnitude) => magnitude != "0" && canonical_unsigned(magnitude),
        None => canonical_unsigned(s),
    }
}

pub(super) fn amount_number(s: &str) -> Result<Number> {
    const MAX: &str =
        "115792089237316195423570985008687907853269984665640564039457584007913129639935";
    ensure!(
        s.len() <= MAX.len() && canonical_unsigned(s) && (s.len() < MAX.len() || s <= MAX),
        "invalid uint256 amount"
    );
    Number::from_str(s).context("invalid decimal amount")
}
