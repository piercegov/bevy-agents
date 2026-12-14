//! HTTP JSON-RPC batches are serviced across frames. Apply a bounded set of
//! edit *kinds* in one exclusive BRP handler instead, using Bevy's own methods.
use bevy::prelude::*;
use bevy::remote::{BrpError, BrpResult, builtin_methods as brp};
use serde_json::{Value, json};

use super::invalid_params;

/// The built-in mutation handlers assume a live entity and a mutable component.
/// Guard those preconditions before calling them (names may have been resolved
/// several frames ago).
fn check_mutable(world: &World, name: &str) -> Result<(), BrpError> {
    let registry = world.resource::<AppTypeRegistry>().read();
    let info = registry
        .get_with_type_path(name)
        .and_then(|ty| world.components().get_id(ty.type_id()))
        .and_then(|id| world.components().get_info(id))
        .ok_or_else(|| invalid_params(format!("unregistered component or resource `{name}`")))?;
    if !info.mutable() {
        return Err(invalid_params(format!("`{name}` is immutable")));
    }
    Ok(())
}

pub(super) fn edit(world: &mut World, mut edit: Value) -> BrpResult {
    let params = edit
        .get_mut("params")
        .ok_or_else(|| invalid_params("missing params"))?
        .take();
    match edit["method"].as_str() {
        Some(brp::BRP_MUTATE_COMPONENTS_METHOD) => {
            let entity = params["entity"]
                .as_u64()
                .and_then(Entity::try_from_bits)
                .ok_or_else(|| invalid_params("invalid entity id"))?;
            if world.get_entity(entity).is_err() {
                return Err(BrpError::entity_not_found(entity));
            }
            check_mutable(world, params["component"].as_str().unwrap_or_default())?;
            brp::process_remote_mutate_components_request(In(Some(params)), world)
        }
        Some(brp::BRP_MUTATE_RESOURCE_METHOD) => {
            check_mutable(world, params["resource"].as_str().unwrap_or_default())?;
            brp::process_remote_mutate_resources_request(In(Some(params)), world)
        }
        Some(brp::BRP_INSERT_RESOURCE_METHOD) => {
            brp::process_remote_insert_resources_request(In(Some(params)), world)
        }
        Some(brp::BRP_INSERT_COMPONENTS_METHOD) => {
            brp::process_remote_insert_components_request(In(Some(params)), world)
        }
        _ => Err(invalid_params(
            "expected a component or resource mutation or insertion",
        )),
    }
}

/// Ordered and fail-fast. Edits before a runtime error are not rolled back.
pub fn apply(In(params): In<Option<Value>>, world: &mut World) -> BrpResult {
    let mut params = params.unwrap_or_default();
    let edits = params
        .get_mut("edits")
        .and_then(Value::as_array_mut)
        .filter(|edits| !edits.is_empty())
        .ok_or_else(|| invalid_params("expected nonempty edits array"))?;
    for (index, item) in edits.iter_mut().enumerate() {
        edit(world, item.take()).map_err(|mut error| {
            error.data = Some(json!({ "index": index, "applied": index, "cause": error.data }));
            error
        })?;
    }
    Ok(json!({
        "applied": edits.len(),
        "frame": world.get_resource::<bevy::diagnostic::FrameCount>().map(|f| f.0),
    }))
}
