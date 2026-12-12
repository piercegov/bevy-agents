//! Match the serialized shape shown by `resource get`. This also works with
//! games that only implement Bevy's built-in resource methods.
use std::cmp::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use bevy::reflect::{Access, ParsedPath};
use bevy::remote::error_codes;
use bevy_agent_harness::client::{BrpClient, RpcError};
use serde_json::{Value, json};

struct Condition<'a> {
    name: &'a str,
    path: ParsedPath,
    op: &'a str,
    expected: Value,
}

impl<'a> Condition<'a> {
    fn parse(expr: &'a str) -> Result<Self> {
        let syntax = "expected Resource.field=JSON, e.g. Loading.done=true";
        let split = expr.find(['=', '!', '>', '<']).context(syntax)?;
        let lhs = expr[..split].trim();
        let rest = &expr[split..];
        let op = ["==", "!=", ">=", "<=", "=", ">", "<"]
            .into_iter()
            .find(|op| rest.starts_with(op))
            .context(syntax)?;
        let expected: Value = serde_json::from_str(rest[op.len()..].trim())
            .context("expected a JSON value (quote strings, e.g. 'Level.name=\"Inn\"')")?;
        ensure!(
            matches!(op, "=" | "==" | "!=") || expected.is_number(),
            "ordering comparisons require a number"
        );
        let (name, field) = lhs.split_at(lhs.find(['.', '[']).unwrap_or(lhs.len()));
        ensure!(!name.is_empty(), "{syntax}");
        let path =
            ParsedPath::parse(field).map_err(|e| anyhow::anyhow!("invalid field path: {e}"))?;
        Ok(Self {
            name,
            path,
            op,
            expected,
        })
    }

    fn select<'v>(&self, mut value: &'v Value) -> Result<&'v Value> {
        for part in &self.path.0 {
            value = match &part.access {
                Access::Field(key) => value.get(key.as_ref()),
                Access::TupleIndex(index) | Access::ListIndex(index) => value.get(*index),
                Access::FieldIndex(_) => bail!("use a named field or [index]"),
            }
            .with_context(|| {
                format!(
                    "missing {} in {}{}; inspect `resource get {}` for its JSON shape",
                    part.access, self.name, self.path, self.name
                )
            })?;
        }
        Ok(value)
    }

    fn matches(&self, actual: &Value) -> Result<bool> {
        // Avoid rounding distinct integer ids to the same f64.
        let integer = |v: &Value| {
            v.as_i64()
                .map(i128::from)
                .or_else(|| v.as_u64().map(i128::from))
        };
        let numeric = match (integer(actual), integer(&self.expected)) {
            (Some(a), Some(b)) => Some(a.cmp(&b)),
            _ => actual
                .as_f64()
                .zip(self.expected.as_f64())
                .and_then(|(a, b)| a.partial_cmp(&b)),
        };
        let equal = numeric.map_or_else(|| actual == &self.expected, Ordering::is_eq);
        Ok(match self.op {
            "=" | "==" => equal,
            "!=" => !equal,
            _ => {
                let order =
                    numeric.context("ordering comparisons require a numeric resource field")?;
                match self.op {
                    ">" => order.is_gt(),
                    ">=" => order.is_ge(),
                    "<" => order.is_lt(),
                    "<=" => order.is_le(),
                    _ => unreachable!(),
                }
            }
        })
    }
}

#[derive(Debug)]
pub(super) struct Observation(pub Value);

impl std::fmt::Display for Observation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "waiting for `{}`", self.0["condition"].as_str().unwrap())?;
        if let Some(last) = self.0.get("last") {
            write!(f, " (last observed {last})")?;
        }
        Ok(())
    }
}

fn absent(e: &anyhow::Error) -> bool {
    // Bevy 0.20 can emit RESOURCE_ERROR before the registered type has a
    // resource entity. Serialization/reflection failures are permanent errors.
    e.downcast_ref::<RpcError>().is_some_and(|rpc| {
        rpc.code == i64::from(error_codes::RESOURCE_NOT_PRESENT)
            || (rpc.code == i64::from(error_codes::RESOURCE_ERROR)
                && (rpc.message.contains("Resource entity does not exist")
                    || rpc.message.contains("Resource not registered:")))
    })
}

pub(super) fn wait(client: &BrpClient, expr: &str, timeout: Duration) -> Result<Value> {
    let started = Instant::now();
    let mut report = json!({ "condition": expr, "matched": false });
    let mut poll = || -> Result<()> {
        let condition = Condition::parse(expr)?;
        ensure!(!timeout.is_zero(), "timed out before the first observation");
        let mut client = client.with_timeout(timeout);
        let resource = match client.resolve_resource(condition.name) {
            Err(_) if started.elapsed() >= timeout => {
                bail!("timed out resolving resource `{}`", condition.name)
            }
            result => result?,
        };
        report["resource"] = json!(resource);
        loop {
            client.timeout = timeout.saturating_sub(started.elapsed());
            if client.timeout.is_zero() {
                break;
            }
            match client.get_resource(&resource) {
                Ok(value) => {
                    report["last"] = condition.select(&value)?.clone();
                    if condition.matches(&report["last"])? {
                        return Ok(());
                    }
                }
                Err(e) if absent(&e) => (),
                Err(_) if started.elapsed() >= timeout => break,
                Err(e) => return Err(e),
            }
            std::thread::sleep(
                Duration::from_millis(30).min(timeout.saturating_sub(started.elapsed())),
            );
        }
        if report.get("last").is_none() {
            bail!("timed out without observing the field; is the resource present?");
        }
        bail!("timed out after {:.3}s", timeout.as_secs_f64())
    };
    let result = poll();
    report["elapsed_ms"] = json!(started.elapsed().as_millis());
    if let Err(error) = result {
        return Err(error.context(Observation(report)));
    }
    report["matched"] = json!(true);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(expr: &str, resource: Value) -> Result<bool> {
        let c = Condition::parse(expr)?;
        c.matches(c.select(&resource)?)
    }

    #[test]
    fn typed_comparisons_and_nested_fields() {
        let v =
            json!({ "done": true, "items": [{ "label": "two=2", "pitch": -0.2 }], "empty": null });
        for expr in [
            "game::Loading.done=true",
            "Loading.items[0].pitch<=-0.2",
            "Loading.items[0].pitch>-1",
            "Loading.items[0].label=\"two=2\"",
            "Loading.empty=null",
            "Loading.done!=\"true\"",
        ] {
            assert!(matches(expr, v.clone()).unwrap(), "{expr}");
        }
        assert!(!matches("Loading.done=\"true\"", v.clone()).unwrap());
        assert!(matches("Loading.missing=null", v.clone()).is_err());
        assert!(matches("Loading.done>1", v).is_err());
        assert!(matches("Score==2", json!(2.0)).unwrap());
        assert!(!matches("Score=9007199254740992", json!(9007199254740993_u64)).unwrap());
        assert!(matches("Score>=-3", json!(0)).unwrap());
        assert!(matches("Score<1", json!(2)).is_ok_and(|matched| !matched));
    }

    #[test]
    fn invalid_conditions_are_actionable() {
        for expr in [
            "",
            "Loading.done",
            "=true",
            "Loading.done=",
            "Loading.done=yes",
            "Loading.done<true",
            "Loading.done!==2",
            "List[abc]=1",
        ] {
            assert!(Condition::parse(expr).is_err(), "{expr}");
        }
    }
}
