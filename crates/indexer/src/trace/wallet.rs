//! Protocol 7 wallet owners. Preserve multiplicity when canonicalizing compound owners.
use super::{array, bytes, expr, truth};
use crate::storage::asi_address;
use anyhow::Result;
use blake2::{Blake2b, Digest, digest::consts::U32};
use serde_json::Value;

pub(super) fn tuple(par: &Value) -> Option<&[Value]> {
    Some(expr(par)?.pointer("/ETupleBody/ps")?.as_array()?.as_slice())
}

// A scalar or tuple occupies exactly one expression. Nil has none.
// Accept both omitted and explicitly empty defaults, never extra processes.
pub(super) fn plain_par(par: &Value, expressions: usize) -> bool {
    par.as_object().is_some_and(|fields| {
        fields.get("exprs").map_or(expressions == 0, |v| {
            v.as_array().is_some_and(|v| v.len() == expressions)
        }) && fields.iter().all(|(name, value)| match name.as_str() {
            "exprs" => true,
            "connective_used" => value.as_bool() == Some(false),
            "sends" | "receives" | "news" | "matches" | "unforgeables" | "bundles"
            | "connectives" | "conditionals" | "locally_free" | "cost_signed_terms"
            | "cost_stacks" => value.as_array().is_some_and(Vec::is_empty),
            _ => false,
        })
    })
}

fn sized(out: &mut Vec<u8>, value: &[u8]) -> Result<()> {
    out.extend_from_slice(&u32::try_from(value.len())?.to_be_bytes());
    out.extend_from_slice(value);
    Ok(())
}

// Keep unsupported owners unresolved for rejected calls. Reconciliation requires
// both identities before accepting a successful movement.
pub(super) fn owner(par: &Value) -> Result<Option<String>> {
    let mut pending = vec![par];
    let mut components = Vec::new();
    while let Some(value) = pending.pop() {
        if truth(value.get("bundles")) {
            return Ok(None);
        }
        if let Some(items) = tuple(value) {
            if items.is_empty() {
                return Ok(None);
            }
            pending.extend(items);
            continue;
        }
        let address = if let Some(address) = expr(value).and_then(|v| v["GString"].as_str()) {
            address.to_owned()
        } else {
            let [name] = array(value, "unforgeables")? else {
                return Ok(None);
            };
            if truth(value.get("exprs")) {
                return Ok(None);
            }
            let name = &name["unf_instance"];
            if let Some(slot) = name.pointer("/GPrivateBody/id") {
                let mut component = vec![2];
                sized(&mut component, &bytes(slot)?)?;
                components.push(component);
                continue;
            }
            let Some(key) = name.pointer("/GDeployerIdBody/public_key") else {
                return Ok(None);
            };
            let key = bytes(key)?;
            if key.len() != 64 && !(key.len() == 65 && key[0] == 4) {
                return Ok(None);
            }
            asi_address(&hex::encode(key))
        };
        if components.is_empty() && pending.is_empty() {
            return Ok(Some(address));
        }
        let mut component = vec![1];
        sized(&mut component, address.as_bytes())?;
        components.push(component);
    }
    let mut hash = Blake2b::<U32>::new();
    hash.update(b"f1r3fly/rev-stack/wallet/v1");
    if let [single] = components.as_slice() {
        hash.update(single);
    } else {
        components.sort_unstable();
        hash.update([3]);
        hash.update(u32::try_from(components.len())?.to_be_bytes());
        for component in components {
            hash.update(u32::try_from(component.len())?.to_be_bytes());
            hash.update(component);
        }
    }
    Ok(Some(format!("wallet:{}", hex::encode(hash.finalize()))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compound_owner_flattens_sorts_and_preserves_duplicates() -> Result<()> {
        let tuple = |ps: Vec<Value>| json!({"exprs":[{"expr_instance":{"ETupleBody":{"ps":ps}}}]});
        let address = json!({"exprs":[{"expr_instance":{"GString":"sender"}}]});
        let slot = json!({"unforgeables":[{"unf_instance":{"GPrivateBody":{"id":[1,2,3]}}}]});
        let single = tuple(vec![address.clone()]);
        assert_eq!(owner(&single)?.as_deref(), Some("sender"));
        assert_eq!(owner(&tuple(vec![]))?, None);
        let flat = owner(&tuple(vec![address.clone(), slot.clone()]))?;
        assert!(flat.as_ref().is_some_and(|id| id.starts_with("wallet:")));
        assert_eq!(flat, owner(&tuple(vec![slot.clone(), single.clone()]))?);
        assert_ne!(flat, owner(&tuple(vec![address, slot, single]))?);
        Ok(())
    }
}
