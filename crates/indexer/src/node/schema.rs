use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use num_bigint::BigUint;
use prost_reflect::{
    DescriptorPool, DynamicMessage, FieldDescriptor, ReflectMessage, Value as Wire,
};
use serde_json::{Map, Number, Value};
use std::{str::FromStr, sync::OnceLock};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Classic,
    Uint256,
    CostAccountedRho,
    CaCanary,
}

impl FromStr for Profile {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> Result<Self> {
        match name {
            "classic" => Ok(Self::Classic),
            "uint256" => Ok(Self::Uint256),
            "cost-accounted-rho" => Ok(Self::CostAccountedRho),
            "ca-canary" => Ok(Self::CaCanary),
            _ => bail!("unsupported NODE_PROTOCOL_PROFILE {name}"),
        }
    }
}

impl std::fmt::Display for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Classic => "classic",
            Self::Uint256 => "uint256",
            Self::CostAccountedRho => "cost-accounted-rho",
            Self::CaCanary => "ca-canary",
        })
    }
}

impl Profile {
    pub(super) fn uses_uint256(self) -> bool {
        matches!(self, Self::Uint256 | Self::CaCanary)
    }

    pub fn pool(self) -> &'static DescriptorPool {
        static CLASSIC: OnceLock<DescriptorPool> = OnceLock::new();
        static UINT256: OnceLock<DescriptorPool> = OnceLock::new();
        static COST_ACCOUNTED_RHO: OnceLock<DescriptorPool> = OnceLock::new();
        static CA_CANARY: OnceLock<DescriptorPool> = OnceLock::new();
        let (cache, bytes): (_, &[u8]) = match self {
            Self::Classic => (
                &CLASSIC,
                include_bytes!(concat!(env!("OUT_DIR"), "/classic.pb")),
            ),
            Self::Uint256 => (
                &UINT256,
                include_bytes!(concat!(env!("OUT_DIR"), "/uint256.pb")),
            ),
            Self::CostAccountedRho => (
                &COST_ACCOUNTED_RHO,
                include_bytes!(concat!(env!("OUT_DIR"), "/cost-accounted-rho.pb")),
            ),
            Self::CaCanary => (
                &CA_CANARY,
                include_bytes!(concat!(env!("OUT_DIR"), "/ca-canary.pb")),
            ),
        };
        cache.get_or_init(|| DescriptorPool::decode(bytes).expect("compiled Indexer descriptors"))
    }

    pub fn normalize(self, mut message: DynamicMessage) -> Result<Value> {
        let desc = message.descriptor();
        let reserved: &[u32] = match desc.full_name() {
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
                .any(|f| reserved.contains(&f.number())),
            "monetary schema does not match NODE_PROTOCOL_PROFILE on {}",
            desc.full_name()
        );
        let mut object = Map::with_capacity(desc.fields().len());
        for field in desc.fields() {
            // Synthesizing an absent child would recurse forever on SigCompound.whynot.
            let json = match message.take_field(&field) {
                None if field.supports_presence() => Value::Null,
                value => self.normalize_field(
                    &field,
                    value.unwrap_or_else(|| Wire::default_value_for_field(&field)),
                )?,
            };
            object.insert(field.json_name().to_owned(), json);
        }
        if desc.full_name() == "casper.TransferInfo" {
            let raw = object
                .get("amountRaw")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let amount = if !raw.is_empty() {
                canonical_signed(raw).then(|| raw.to_owned())
            } else if !self.uses_uint256() {
                object
                    .get("amount")
                    .and_then(Value::as_i64)
                    .filter(|n| *n != -1)
                    .map(|n| n.to_string())
            } else {
                None
            };
            object.insert("amountRaw".into(), amount.into());
        }
        Ok(Value::Object(object))
    }

    fn normalize_field(self, field: &FieldDescriptor, value: Wire) -> Result<Value> {
        if self.uses_uint256() {
            match (field.parent_message().name(), field.name()) {
                ("BondInfo", "stake")
                | ("DeployInfo", "phloPrice")
                | ("Status", "minPhloPrice") => {
                    let Wire::String(raw) = value else {
                        bail!("expected a decimal amount")
                    };
                    return Ok(Value::Number(amount_number(&raw)?));
                }
                ("BondProto", "stake") | ("DeployDataProto", "phloPrice") => {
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
                _ => {}
            }
        }
        Ok(match value {
            Wire::Message(m) => self.normalize(m)?,
            Wire::List(items) => Value::Array(
                items
                    .into_iter()
                    .map(|v| self.normalize_field(field, v))
                    .collect::<Result<_>>()?,
            ),
            Wire::Map(_) => bail!("unexpected map in node message: {}", field.full_name()),
            Wire::Bytes(b) => {
                if matches!(
                    (field.parent_message().full_name(), field.name()),
                    ("casper.DeployDataProto", "sig" | "deployer" | "deployId")
                        | ("casper.PrincipalV61", "publicKey")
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
