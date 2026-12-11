use blake2::{Blake2b, digest::consts::U32};
use regex::Regex;
use sha3::{Digest, Keccak256};
use std::sync::LazyLock;

pub fn asi_address(address: &str) -> String {
    let normalized = address.trim().to_ascii_lowercase();
    let key = normalized.strip_prefix("0x").unwrap_or(&normalized);
    let xy = match key.len() {
        128 => key,
        130 if key.starts_with("04") => &key[2..],
        _ => return address.to_owned(),
    };
    let Ok(bytes) = hex::decode(xy) else {
        return address.to_owned();
    };
    let first = Keccak256::digest(bytes);
    let mut payload = vec![0; 4];
    payload.extend_from_slice(&Keccak256::digest(&first[12..]));
    let sum = Blake2b::<U32>::digest(&payload);
    payload.extend_from_slice(&sum[..4]);
    bs58::encode(payload).into_string()
}
pub fn valid_vault_address(address: &str) -> bool {
    if !address.starts_with("1111") || !(40..=54).contains(&address.len()) {
        return false;
    }
    let Ok(decoded) = bs58::decode(address).into_vec() else {
        return false;
    };
    decoded.len() == 40
        && decoded.starts_with(&[0; 4])
        && decoded[36..] == Blake2b::<U32>::digest(&decoded[..36])[..4]
}

static POS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"@PoS!\s*\(\s*"(bond|withdraw|delegate|undelegate|completeUndelegate|claimDelegatorRewards)""#).unwrap()
});
static VAULT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"@(?:ASIVault|SystemVault)!\s*\(\s*"findOrCreate""#).unwrap());
static TRANSFER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"!\s*\(\s*"transfer""#).unwrap());
static REGISTRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"rho:registry:(lookup|insertSigned|insertArbitrary|insert)").unwrap()
});

pub(super) fn classify(term: &str) -> (&'static str, Option<&'static str>) {
    if !term.contains("@PoS!") && !term.contains("Vault!") && !term.contains("rho:registry:") {
        return ("smart_contract", None);
    }
    let bytes = term.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        let kind = if bytes[i..].starts_with(b"//") {
            i += bytes[i..]
                .iter()
                .position(|v| *v == b'\n')
                .unwrap_or(bytes.len() - i);
            b'/'
        } else if bytes[i..].starts_with(b"/*") {
            i += 2;
            let mut depth = 1;
            while i < bytes.len() && depth > 0 {
                if bytes[i..].starts_with(b"/*") {
                    i += 2;
                    depth += 1
                } else if bytes[i..].starts_with(b"*/") {
                    i += 2;
                    depth -= 1
                } else {
                    i += 1
                }
            }
            b'/'
        } else if bytes[i] == b'"' || bytes[i] == 96 {
            let quote = bytes[i];
            i += 1;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if b == quote {
                    break;
                } else if b == b'\\' {
                    i = (i + 1).min(bytes.len());
                }
            }
            quote
        } else {
            i += 1;
            continue;
        };
        spans.push((start, i, kind));
    }
    let kind = |index: usize| {
        spans
            .get(spans.partition_point(|&(_, end, _)| end <= index))
            .filter(|&&(s, _, _)| s <= index)
            .map(|&(_, _, k)| k)
    };
    let literal = |v: &str| {
        spans
            .iter()
            .any(|&(s, e, k)| k == 96 && term[s..e].contains(v))
    };
    let pos_marker = literal("rho:system:pos");
    if pos_marker
        && let Some(cap) = POS
            .captures_iter(term)
            .find(|c| kind(c.get(0).unwrap().start()).is_none())
    {
        let action = match &cap[1] {
            "bond" => "pos_bond",
            "withdraw" => "pos_withdraw",
            "delegate" => "pos_delegate",
            "undelegate" => "pos_undelegate",
            "completeUndelegate" => "pos_complete_undelegate",
            _ => "pos_claim_rewards",
        };
        return ("validator_operation", Some(action));
    }
    if VAULT.find_iter(term).any(|m| {
        kind(m.start()).is_none()
            && (m.as_str().contains("ASIVault") || literal("rho:vault:system"))
    }) && TRANSFER.find_iter(term).any(|m| kind(m.start()).is_none())
    {
        return ("asi_transfer", Some("vault_transfer"));
    }
    if let Some(cap) = REGISTRY
        .captures_iter(term)
        .find(|c| kind(c.get(0).unwrap().start()) == Some(96))
    {
        return (
            "registry_lookup",
            Some(if &cap[1] == "lookup" {
                "registry_lookup"
            } else {
                "registry_insert"
            }),
        );
    }
    if pos_marker && term.match_indices("@PoS!").any(|(i, _)| kind(i).is_none()) {
        return ("validator_operation", Some("pos_other"));
    }
    ("smart_contract", None)
}
