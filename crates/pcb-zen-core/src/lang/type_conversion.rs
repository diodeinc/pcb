use pcb_sch::PhysicalUnit;
use pcb_sch::physical::{PhysicalUnitDims, PhysicalValue, PhysicalValueType};
use starlark::eval::Evaluator;
use starlark::values::{Value, float::StarlarkFloat, typing::TypeCompiled};

use crate::lang::r#enum::{EnumType, EnumValue};
use crate::lang::net::{NetType, NetValue, compatible_net_type_view};

fn has_type_name<'v>(typ: Value<'v>, names: &[&str]) -> bool {
    names.contains(&typ.get_type()) || names.contains(&typ.to_string().as_str())
}

fn is_supported_scalar<'v>(value: Value<'v>) -> bool {
    value.unpack_str().is_some()
        || value.unpack_i32().is_some()
        || value.downcast_ref::<StarlarkFloat>().is_some()
}

fn try_physical_conversion_for_unit<'v>(
    value: Value<'v>,
    unit: PhysicalUnitDims,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Option<Value<'v>>> {
    Ok(is_supported_scalar(value)
        .then(|| {
            let ctor = eval.heap().alloc(PhysicalValueType::new(unit)).to_value();
            eval.eval_function(ctor, &[value], &[]).ok()
        })
        .flatten())
}

/// Return a typed compatibility view of a connected net, preserving identity for canonical kind merge.
pub(crate) fn try_net_conversion<'v>(
    value: Value<'v>,
    expected_typ: Value<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Option<Value<'v>>> {
    let Some(expected) = expected_typ
        .downcast_ref::<NetType>()
        .map(|nt| nt.type_name.as_str())
    else {
        return Ok(None);
    };
    let Some(nv) = value.downcast_ref::<NetValue>().filter(|nv| !nv.is_open()) else {
        return Ok(None);
    };
    Ok(compatible_net_type_view(nv.net_type_name(), expected)
        .map(|target| nv.with_net_type(target, eval.heap())))
}

/// Attempt to convert a plain string/scalar to an enum variant.
pub(crate) fn try_enum_conversion<'v>(
    value: Value<'v>,
    typ: Value<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Option<Value<'v>>> {
    Ok(
        (typ.downcast_ref::<EnumType>().is_some() && value.downcast_ref::<EnumValue>().is_none())
            .then(|| eval.eval_function(typ, &[value], &[]).ok())
            .flatten(),
    )
}

/// Attempt to convert scalar/string inputs to a PhysicalValue via PhysicalValueType.
pub(crate) fn try_physical_conversion<'v>(
    value: Value<'v>,
    typ: Value<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Option<Value<'v>>> {
    Ok(
        (typ.downcast_ref::<PhysicalValueType>().is_some() && is_supported_scalar(value))
            .then(|| eval.eval_function(typ, &[value], &[]).ok())
            .flatten(),
    )
}

/// Attempt physical-value conversion by inspecting a compiled `field(...)` type.
pub(crate) fn try_physical_conversion_from_compiled_type<'v>(
    value: Value<'v>,
    typ: &TypeCompiled<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Option<Value<'v>>> {
    for variant in typ.as_ty().iter_union() {
        let Some(unit) = variant.as_name().and_then(|name| {
            PhysicalUnit::from_quantity(name)
                .map(PhysicalUnitDims::from)
                .or_else(|| name.parse().ok())
        }) else {
            continue;
        };
        if let Some(converted) = try_physical_conversion_for_unit(value, unit, eval)? {
            return Ok(Some(converted));
        }
    }
    Ok(None)
}

/// Attempt physical-value conversion by inferring the unit from a typed default.
pub(crate) fn try_physical_conversion_from_default<'v>(
    value: Value<'v>,
    default: Option<Value<'v>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Option<Value<'v>>> {
    let Some(physical) = default.and_then(|d| d.downcast_ref::<PhysicalValue>()) else {
        return Ok(None);
    };
    try_physical_conversion_for_unit(value, physical.unit, eval)
}

/// Try the same implicit conversions used by module placeholders.
pub(crate) fn try_implicit_type_conversion<'v>(
    value: Value<'v>,
    typ: Value<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Option<Value<'v>>> {
    if let Some(raw) = value.unpack_str() {
        if has_type_name(typ, &["bool", "Bool"]) {
            if raw.eq_ignore_ascii_case("true") {
                return Ok(Some(Value::new_bool(true)));
            }
            if raw.eq_ignore_ascii_case("false") {
                return Ok(Some(Value::new_bool(false)));
            }
        }
        if has_type_name(typ, &["int", "Int"])
            && let Ok(parsed) = raw.parse::<i32>()
        {
            return Ok(Some(eval.heap().alloc(parsed).to_value()));
        }
        if has_type_name(typ, &["float", "Float"])
            && let Ok(parsed) = raw.parse::<f64>()
        {
            return Ok(Some(eval.heap().alloc(StarlarkFloat(parsed)).to_value()));
        }
    }

    if let Some(v) = try_net_conversion(value, typ, eval)?
        .or(try_enum_conversion(value, typ, eval)?)
        .or(try_physical_conversion(value, typ, eval)?)
    {
        return Ok(Some(v));
    }

    if has_type_name(typ, &["float", "Float"])
        && let Some(i) = value.unpack_i32()
    {
        return Ok(Some(eval.heap().alloc(StarlarkFloat(i as f64)).to_value()));
    }
    Ok(None)
}
