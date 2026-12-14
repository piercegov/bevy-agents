//! Evaluate against the current world, including writes earlier in this frame.
//! Use the same registered names, serialized shapes and write guards as BRP.
use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, bail, ensure};
use bevy::prelude::{Entity, In, Name, Transform, Vec3, World};
use bevy::remote::{BrpResult, builtin_methods as brp, error_codes};
use serde_json::{Value, json};

use super::syntax::{Expr, Field};
use crate::reflection::{self, resolve_in};

// An absent value can appear on the next update. A typo, ambiguous name or
// failed serializer should fail immediately, even inside a wait.
#[derive(Debug)]
struct Missing;
impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not present")
    }
}

pub(super) fn checked<T>(r: BrpResult<T>) -> Result<T> {
    r.map_err(|e| {
        let err = anyhow!("BRP {}: {}", e.code, e.message);
        if matches!(
            e.code,
            error_codes::COMPONENT_NOT_PRESENT | error_codes::ENTITY_NOT_FOUND
        ) || reflection::missing_resource(e.code.into(), &e.message)
        {
            err.context(Missing)
        } else {
            err
        }
    })
}

#[derive(Default)]
pub(super) struct Env {
    pub scopes: Vec<HashMap<String, Value>>,
    components: Vec<String>,
    resources: Vec<String>,
    resolved: HashMap<(bool, String), String>,
}

impl Env {
    pub fn new(world: &World, vars: HashMap<String, Value>) -> Result<Self> {
        Ok(Self {
            scopes: vec![vars],
            components: serde_json::from_value(checked(
                brp::process_remote_list_components_request(In(None), world),
            )?)?,
            resources: serde_json::from_value(checked(
                brp::process_remote_list_resources_request(In(None), world),
            )?)?,
            resolved: HashMap::new(),
        })
    }

    pub fn var(&self, name: &str) -> Option<&Value> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }

    pub fn bind(&mut self, name: &str, value: Value) -> Result<()> {
        ensure!(
            value.to_string().len() <= 1024 * 1024,
            "variable `${name}` exceeds 1 MiB"
        );
        self.scopes
            .last_mut()
            .unwrap()
            .insert(name.to_owned(), value);
        Ok(())
    }

    fn resolve(&mut self, component: bool, name: &str) -> Result<String> {
        let key = (component, name.to_owned());
        if let Some(full) = self.resolved.get(&key) {
            return Ok(full.clone());
        }
        let full = if component {
            resolve_in(name, &self.components, "component")?
        } else {
            resolve_in(name, &self.resources, "resource")?
        };
        self.resolved.insert(key, full.clone());
        Ok(full)
    }

    pub fn slot(&mut self, world: &mut World, field: &Field) -> Result<Slot> {
        let id = field
            .entity
            .as_ref()
            .map(|e| entity(&self.eval(world, e)?))
            .transpose()?;
        let name = self.resolve(id.is_some(), &field.name)?;
        Ok(Slot { id, name })
    }

    fn query(&mut self, world: &mut World, names: &[String]) -> Result<Vec<Entity>> {
        let with = names
            .iter()
            .map(|name| self.resolve(true, name))
            .collect::<Result<Vec<_>>>()?;
        // An explicitly registered type with no instances yet is an empty set.
        let rows = checked(brp::process_remote_query_request(
            In(Some(
                json!({"data": {}, "filter": {"with": with}, "strict": false}),
            )),
            world,
        ))?;
        let mut matches = rows
            .as_array()
            .context("invalid query response")?
            .iter()
            .map(|row| entity(&row["entity"]))
            .collect::<Result<Vec<_>>>()?;
        matches.sort_unstable_by_key(|e| e.index());
        Ok(matches)
    }

    pub fn eval(&mut self, world: &mut World, expr: &Expr) -> Result<Value> {
        use Expr::*;
        Ok(match expr {
            Literal(value) => value.clone(),
            Variable(name) => self
                .var(name)
                .with_context(|| format!("unknown variable `${name}`"))?
                .clone(),
            Index(base, index) => {
                let mut value = self.eval(world, base)?;
                let item = if let Some(key) = index.as_str() {
                    value.get_mut(key)
                } else {
                    value.get_mut(usize::try_from(index.as_u64().unwrap())?)
                };
                item.with_context(|| format!("missing index {index}"))?
                    .take()
            }
            Named(arg) => {
                let name = self.eval(world, arg)?;
                let name = name.as_str().context("named expects a string")?;
                let mut query = world.query::<(Entity, &Name)>();
                let mut ids = query.iter(world).filter(|(_, n)| n.as_str() == name);
                let (id, _) = ids
                    .next()
                    .ok_or_else(|| anyhow!("no entity named `{name}`").context(Missing))?;
                ensure!(
                    ids.next().is_none(),
                    "ambiguous entity name `{name}`, use all or nearest"
                );
                json!(id)
            }
            Read(field) => {
                let slot = self.slot(world, field)?;
                select(slot.read(world)?, &field.path)?
            }
            Array(items) => items
                .iter()
                .map(|item| self.eval(world, item))
                .collect::<Result<Value>>()?,
            Object(items) => Value::Object(
                items
                    .iter()
                    .map(|(key, item)| Ok((key.to_owned(), self.eval(world, item)?)))
                    .collect::<Result<_>>()?,
            ),
            All(names) => json!(self.query(world, names)?),
            Nearest(name, origin) => {
                let point = self.eval(world, origin)?;
                let (center, exclude, flat) = if let Some(values) = point.as_array() {
                    if values.len() == 2 {
                        let [x, z]: [f32; 2] = serde_json::from_value(point)?;
                        (Vec3::new(x, 0., z), None, true)
                    } else {
                        (
                            serde_json::from_value(point).context("expected [x,y,z] or [x,z]")?,
                            None,
                            false,
                        )
                    }
                } else {
                    let id = entity(&point)?;
                    (
                        world
                            .get::<Transform>(id)
                            .context("origin has no Transform")?
                            .translation,
                        Some(id),
                        false,
                    )
                };
                let ids = self.query(world, std::slice::from_ref(name))?;
                let nearest = ids
                    .into_iter()
                    .filter(|id| Some(*id) != exclude)
                    .filter_map(|id| {
                        let mut delta = world.get::<Transform>(id)?.translation - center;
                        if flat {
                            delta.y = 0.;
                        }
                        delta.is_finite().then_some((id, delta.length_squared()))
                    })
                    .min_by(|a, b| a.1.total_cmp(&b.1))
                    .with_context(|| format!("no other {name} with a finite Transform"))?;
                json!(nearest.0)
            }
            Exists(arg) => match self.eval(world, arg) {
                Ok(value) => json!(world.get_entity(entity(&value)?).is_ok()),
                Err(e) if e.is::<Missing>() => Value::Bool(false),
                Err(e) => return Err(e),
            },
            Len(arg) => json!(
                self.eval(world, arg)?
                    .as_array()
                    .context("len expects an array")?
                    .len()
            ),
            Range(arg) => {
                let n = self
                    .eval(world, arg)?
                    .as_u64()
                    .filter(|n| *n <= 10_000)
                    .context("range expects 0..=10000")?;
                (0..n).map(Value::from).collect()
            }
            Binary(left, op, right) => {
                let a = self.eval(world, left)?;
                let b = self.eval(world, right)?;
                binary(a, op, b)?
            }
        })
    }

    /// Evaluate each operand exactly once and keep both for assertion diagnostics.
    pub fn observe(&mut self, world: &mut World, expr: &Expr, waiting: bool) -> Result<Value> {
        let (actual, op, expected) = match expr {
            Expr::Binary(a, op @ ("==" | "!=" | "<" | ">" | "<=" | ">="), b) => {
                (self.eval(world, a), *op, self.eval(world, b)?)
            }
            _ => (self.eval(world, expr), "==", Value::Bool(true)),
        };
        let actual = match actual {
            Err(e) if waiting && e.is::<Missing>() => {
                return Ok(
                    json!({"matched":false, "op":op, "expected":expected, "actual":null, "missing":format!("{e:#}")}),
                );
            }
            other => other?,
        };
        let mut obs = json!({"actual":actual, "op":op, "expected":expected, "matched":false});
        match compare(&actual, op, &expected) {
            Ok(matched) => obs["matched"] = json!(matched),
            Err(error) => obs["comparison_error"] = json!(error.to_string()),
        }
        Ok(obs)
    }
}

// Use scalar numeric semantics inside vectors and objects too. For example,
// Transform serializes as floats even after setting the position to [0,0,0].
fn compare(a: &Value, op: &str, b: &Value) -> Result<bool> {
    if matches!(op, "==" | "!=") {
        let equal = match (a, b) {
            (Value::Array(xs), Value::Array(ys)) => {
                xs.len() == ys.len()
                    && xs
                        .iter()
                        .zip(ys)
                        .all(|(x, y)| compare(x, "==", y).unwrap_or(false))
            }
            (Value::Object(xs), Value::Object(ys)) => {
                xs.len() == ys.len()
                    && xs.iter().all(|(key, x)| {
                        ys.get(key)
                            .is_some_and(|y| compare(x, "==", y).unwrap_or(false))
                    })
            }
            _ => return reflection::compare(a, op, b),
        };
        return Ok(equal == (op == "=="));
    }
    reflection::compare(a, op, b)
}

fn entity(value: &Value) -> Result<Entity> {
    value
        .as_u64()
        .and_then(Entity::try_from_bits)
        .with_context(|| format!("expected an entity ID, got {value}"))
}

fn select(mut value: Value, path: &str) -> Result<Value> {
    use bevy::reflect::{Access, ParsedPath};
    for part in ParsedPath::parse(path)
        .map_err(|e| anyhow!("invalid path: {e}"))?
        .0
    {
        let next = match part.access {
            Access::Field(key) if value.is_array() => ["x", "y", "z", "w"]
                .iter()
                .position(|&axis| axis == key.as_ref())
                .and_then(|i| value.get_mut(i)),
            Access::Field(key) => value.get_mut(key.as_ref()),
            Access::TupleIndex(index) | Access::ListIndex(index) => value.get_mut(index),
            Access::FieldIndex(_) => bail!("use .field or [index]"),
        };
        value = next
            .with_context(|| format!("missing field in `{path}`, check the serialized shape"))?
            .take();
    }
    Ok(value)
}

fn binary(a: Value, op: &str, b: Value) -> Result<Value> {
    if !matches!(op, "+" | "-" | "*" | "/") {
        return Ok(json!(compare(&a, op, &b)?));
    }
    if let (Some(a), Some(b)) = (a.as_array(), b.as_array()) {
        ensure!(
            a.len() == b.len() && matches!(op, "+" | "-"),
            "expected equal length vectors with + or -"
        );
        return a
            .iter()
            .zip(b)
            .map(|(a, b)| {
                ensure!(
                    a.is_number() && b.is_number(),
                    "vector operands must be numeric"
                );
                binary(a.clone(), op, b.clone())
            })
            .collect();
    }
    if let (Some(s), "+") = (a.as_str(), op) {
        return Ok(Value::String(format!(
            "{s}{}",
            b.as_str().map_or_else(|| b.to_string(), str::to_owned)
        )));
    }
    if let (Some(a), Some(b)) = (a.as_i64(), b.as_i64())
        && op != "/"
    {
        return Ok(json!(
            match op {
                "+" => a.checked_add(b),
                "-" => a.checked_sub(b),
                _ => a.checked_mul(b),
            }
            .context("integer overflow")?
        ));
    }
    let (a, b) = a
        .as_f64()
        .zip(b.as_f64())
        .context("arithmetic requires numbers")?;
    let result = match op {
        "+" => a + b,
        "-" => a - b,
        "*" => a * b,
        _ => a / b,
    };
    ensure!(result.is_finite(), "non-finite arithmetic result");
    Ok(json!(result))
}

/// Resolve entity names only at checkpoint time. Never retarget a respawn.
#[derive(Clone)]
pub(super) struct Slot {
    id: Option<Entity>,
    name: String,
}

impl Slot {
    pub fn read(&self, world: &World) -> Result<Value> {
        let name = &self.name;
        if let Some(id) = self.id {
            let params = json!({"entity": id, "components": [name], "strict": true});
            let mut result = checked(brp::process_remote_get_components_request(
                In(Some(params)),
                world,
            ))?;
            Ok(result
                .get_mut(name)
                .context("missing component response")?
                .take())
        } else {
            let params = json!({"resource": name});
            Ok(checked(brp::process_remote_get_resources_request(
                In(Some(params)),
                world,
            ))?["value"]
                .take())
        }
    }

    pub fn write(&self, world: &mut World, path: &str, value: Value, insert: bool) -> Result<()> {
        let name = &self.name;
        let (method, params) = match (self.id, insert) {
            (Some(id), true) => (
                "world.insert_components",
                json!({"entity":id,"components":{(name):value}}),
            ),
            (None, true) => (
                "world.insert_resources",
                json!({"resource":name,"value":value}),
            ),
            (Some(id), false) => (
                "world.mutate_components",
                json!({"entity":id,"component":name,"path":path,"value":value}),
            ),
            (None, false) => (
                "world.mutate_resources",
                json!({"resource":name,"path":path,"value":value}),
            ),
        };
        checked(super::super::batch::edit(
            world,
            json!({"method":method,"params":params}),
        ))?;
        Ok(())
    }
}
