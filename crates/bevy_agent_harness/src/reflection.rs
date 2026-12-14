//! Name resolution and typed comparisons shared by BRP clients and scripts.
use crate::client_free_short_name as short_name;
use anyhow::{Context, Result, bail};
use bevy::remote::error_codes;
use serde_json::Value;
use std::cmp::Ordering;

pub(crate) fn resolve_in(name: &str, registry: &[String], kind: &str) -> Result<String> {
    if registry.iter().any(|r| r == name) {
        return Ok(name.to_string());
    }
    let short = short_name(name);
    // Match "Foo" against "a::b::Foo", and "b::Foo" against "a::b::Foo".
    let mut matches: Vec<&String> = registry
        .iter()
        .filter(|r| {
            r.ends_with(name) && r[..r.len() - name.len()].ends_with("::")
                || short_name(r) == short && !name.contains("::")
        })
        .collect();
    matches.sort();
    matches.dedup();
    match matches.as_slice() {
        [one] => Ok((*one).clone()),
        [] => {
            // Suggest close names.
            let lower = short.to_ascii_lowercase();
            let mut suggestions: Vec<&String> = registry
                .iter()
                .filter(|r| short_name(r).to_ascii_lowercase().contains(&lower))
                .take(8)
                .collect();
            suggestions.sort();
            if suggestions.is_empty() {
                bail!("unknown {kind} `{name}`")
            } else {
                bail!(
                    "unknown {kind} `{name}`; did you mean one of: {}",
                    suggestions
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
        many => bail!(
            "{kind} `{name}` is ambiguous: {}",
            many.iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Bevy can emit RESOURCE_ERROR before a registered resource has an entity.
/// Other reflection and serialization failures should not be retried.
pub fn missing_resource(code: i64, message: &str) -> bool {
    code == i64::from(error_codes::RESOURCE_NOT_PRESENT)
        || (code == i64::from(error_codes::RESOURCE_ERROR)
            && (message.contains("Resource entity does not exist")
                || message.contains("Resource not registered:")))
}

/// Compare serialized fields, preserving integer precision for entity IDs.
pub fn compare(actual: &Value, op: &str, expected: &Value) -> Result<bool> {
    // Avoid rounding distinct integer ids to the same f64.
    let integer = |v: &Value| {
        v.as_i64()
            .map(i128::from)
            .or_else(|| v.as_u64().map(i128::from))
    };
    let numeric = match (integer(actual), integer(expected)) {
        (Some(a), Some(b)) => Some(a.cmp(&b)),
        _ => actual
            .as_f64()
            .zip(expected.as_f64())
            .and_then(|(a, b)| a.partial_cmp(&b)),
    };
    let equal = numeric.map_or_else(|| actual == expected, Ordering::is_eq);
    Ok(match op {
        "=" | "==" => equal,
        "!=" => !equal,
        _ => {
            let order = numeric.context("ordering comparisons require a number")?;
            match op {
                ">" => order.is_gt(),
                ">=" => order.is_ge(),
                "<" => order.is_lt(),
                "<=" => order.is_le(),
                _ => bail!("unknown comparison operator `{op}`"),
            }
        }
    })
}
