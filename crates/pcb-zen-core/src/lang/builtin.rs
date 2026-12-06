use std::fmt;

use allocative::Allocative;
use anyhow::anyhow;
use pcb_sch::physical::*;
use serde::Serialize;
use starlark::{
    Error,
    any::ProvidesStaticType,
    collections::SmallMap,
    environment::{GlobalsBuilder, MethodsBuilder},
    eval::{Arguments, Evaluator},
    starlark_module, starlark_simple_value,
    values::{
        Absent, Freeze, StarlarkValue, Value, ValueOf,
        dict::StarlarkDict,
        list::{AllocList, StarlarkList},
        none::{NoneOr, NoneType},
        starlark_value,
        string::StarlarkStr,
        tuple::StarlarkTuple,
    },
};

use crate::{
    attrs,
    lang::{
        electrical_check::ElectricalCheck, evaluator_ext::EvaluatorExt, net::*,
        param_decl::invoke_builtin_io, part::PartValue, stackup::BoardConfig,
    },
};

#[derive(Clone, Copy, Debug, ProvidesStaticType, Freeze, Allocative, Serialize)]
pub struct Builtin;

impl fmt::Display for Builtin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("builtin")
    }
}

starlark_simple_value!(Builtin);

#[starlark_value(type = "builtin", methods = builtin_methods)]
impl<'v> StarlarkValue<'v> for Builtin {}

#[starlark_module]
pub fn builtin_globals(builder: &mut GlobalsBuilder) {
    const builtin: Builtin = Builtin;

    fn r#enum<'v>(
        #[starlark(args)] args: ValueOf<'v, StarlarkTuple<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let variants = args
            .values()
            .map(|v| {
                v.unpack_str()
                    .map(str::to_owned)
                    .ok_or_else(|| Error::new_other(anyhow!("All enum variants must be strings")))
            })
            .collect::<starlark::Result<Vec<_>>>()?;
        Ok(eval
            .heap()
            .alloc(crate::lang::r#enum::EnumType::new(variants)?)
            .to_value())
    }
}

#[starlark_module]
#[allow(non_snake_case)]
fn builtin_methods(methods: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn Mass(#[allow(unused_variables)] this: &Builtin) -> starlark::Result<PhysicalValueType> {
        Ok(PhysicalValueType::new(PhysicalUnitDims::MASS))
    }

    #[starlark(attribute)]
    fn Length(#[allow(unused_variables)] this: &Builtin) -> starlark::Result<PhysicalValueType> {
        Ok(PhysicalValueType::new(PhysicalUnitDims::LENGTH))
    }

    #[starlark(attribute)]
    fn Current(#[allow(unused_variables)] this: &Builtin) -> starlark::Result<PhysicalValueType> {
        Ok(PhysicalValueType::new(PhysicalUnitDims::CURRENT))
    }

    #[starlark(attribute)]
    fn Time(#[allow(unused_variables)] this: &Builtin) -> starlark::Result<PhysicalValueType> {
        Ok(PhysicalValueType::new(PhysicalUnitDims::TIME))
    }

    #[starlark(attribute)]
    fn Temperature(
        #[allow(unused_variables)] this: &Builtin,
    ) -> starlark::Result<PhysicalValueType> {
        Ok(PhysicalValueType::new(PhysicalUnitDims::TEMP))
    }

    fn add_board_config<'v>(
        #[allow(unused_variables)] this: &Builtin,
        name: &str,
        default: bool,
        config: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let config_key = format!("board_config.{name}");
        if let Some(ctx) = eval.context_value() {
            let module = ctx.module();
            let props = module.properties();
            if props.contains_key(&config_key) {
                return Err(Error::new_other(anyhow!(
                    "Board config '{name}' already exists"
                )));
            }
            if default
                && let Some(existing) = props
                    .get("default_board_config")
                    .and_then(|v| v.unpack_str())
            {
                return Err(Error::new_other(anyhow!(
                    "Default board config already set to '{existing}'. Cannot set '{name}' as default."
                )));
            }
        }
        if default {
            eval.add_property("default_board_config", eval.heap().alloc(name).to_value());
        }

        let config_json = config
            .to_json()
            .map_err(|e| Error::new_other(anyhow!("Failed to convert config to JSON: {e}")))?;
        let _board_config = BoardConfig::from_json_str(&config_json)
            .map_err(|e| Error::new_other(anyhow!("Board config validation failed: {e}")))?;
        let pretty = serde_json::from_str::<serde_json::Value>(&config_json)
            .and_then(|v| serde_json::to_string_pretty(&v))
            .map_err(|e| Error::new_other(anyhow!("Failed to pretty-print JSON: {e}")))?;

        eval.add_property(&config_key, eval.heap().alloc(pretty).to_value());
        Ok(NoneType)
    }

    fn net_type<'v>(
        #[allow(unused_variables)] this: &Builtin,
        name: &str,
        #[starlark(kwargs)] kwargs: StarlarkDict<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        if name == "NotConnected" {
            return Err(Error::new_other(anyhow!(
                "NotConnected is an open-net constructor, not a net type"
            )));
        }
        let mut kw_map = SmallMap::with_capacity(kwargs.len());
        for (k, v) in kwargs.entries() {
            let key = k
                .unpack_str()
                .ok_or_else(|| Error::new_other(anyhow!("net_type kwargs keys must be strings")))?;
            kw_map.insert(key.to_owned(), v);
        }
        Ok(eval
            .heap()
            .alloc(NetType::new(name.to_owned(), kw_map, eval)?)
            .to_value())
    }

    fn not_connected<'v>(
        #[allow(unused_variables)] this: &Builtin,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        instantiate_not_connected(args, eval)
    }

    fn io<'v>(
        #[allow(unused_variables)] this: &Builtin,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        invoke_builtin_io(args, eval)
    }

    fn Part<'v>(
        #[allow(unused_variables)] this: &Builtin,
        #[starlark(require = named)] mpn: &str,
        #[starlark(require = named)] manufacturer: &str,
        #[starlark(require = named, default = Absent)] qualifications: Option<
            StarlarkList<'v, StarlarkStr>,
        >,
        #[starlark(require = named, default = NoneType)] datasheet: NoneOr<&str>,
    ) -> starlark::Result<PartValue> {
        if mpn.trim().is_empty() {
            return Err(Error::new_other(anyhow!(
                "`mpn` must be a non-empty string"
            )));
        }
        if manufacturer.trim().is_empty() {
            return Err(Error::new_other(anyhow!(
                "`manufacturer` must be a non-empty string"
            )));
        }
        let datasheet = match datasheet {
            NoneOr::None => None,
            NoneOr::Other(s) if s.trim().is_empty() => {
                return Err(Error::new_other(anyhow!(
                    "`datasheet` must be a non-empty string when provided"
                )));
            }
            NoneOr::Other(s) => Some(s.to_owned()),
        };
        let qualifications = qualifications
            .map(|list| {
                list.try_items::<&str>()
                    .map(|item| item.map(str::to_owned))
                    .collect::<starlark::Result<Vec<_>>>()
            })
            .transpose()?
            .unwrap_or_default();
        Ok(PartValue::new(
            mpn.to_owned(),
            manufacturer.to_owned(),
            qualifications,
            datasheet,
        ))
    }

    fn add_electrical_check<'v>(
        #[allow(unused_variables)] this: &Builtin,
        #[starlark(require = named)] name: &str,
        #[starlark(require = named)] check_fn: Value<'v>,
        #[starlark(require = named, default = Absent)] inputs: Option<
            StarlarkDict<'v, StarlarkStr, Value<'v>>,
        >,
        #[starlark(require = named, default = "error")] severity: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        if !["error", "warning", "advice"].contains(&severity) {
            return Err(Error::new_other(anyhow!(
                "Invalid severity '{severity}'. Must be 'error', 'warning', or 'advice'"
            )));
        }
        let call_site = eval.call_stack_top_location();
        let mut inputs_map = SmallMap::new();
        if let Some(dict) = inputs {
            for entry in dict.try_items::<&str, Value<'v>>() {
                let (k, v) = entry?;
                inputs_map.insert(k.to_owned(), v);
            }
        }
        let check = ElectricalCheck {
            name: name.to_owned(),
            inputs: inputs_map,
            check_func: check_fn,
            severity: severity.to_owned(),
            source_path: call_site
                .as_ref()
                .map(|cs| cs.filename().to_string())
                .unwrap_or_default(),
            call_span: call_site.map(|cs| cs.resolve_span()),
        };
        if let Some(ctx) = eval.context_value() {
            ctx.add_child(None, eval.heap().alloc(check).to_value(), None);
        }
        Ok(NoneType)
    }

    fn add_property<'v>(
        #[allow(unused_variables)] this: &Builtin,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = pos)] value: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        crate::lang::module::warn_legacy_module_dnp_add_property(eval, name);
        eval.add_property(name, value);
        Ok(NoneType)
    }

    fn add_component_modifier<'v>(
        #[allow(unused_variables)] this: &Builtin,
        modifier_fn: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        if modifier_fn.get_type() != "function" {
            return Err(Error::new_other(anyhow!(
                "Component modifier must be a function, got {}",
                modifier_fn.get_type()
            )));
        }
        if let Some(ctx) = eval.context_value() {
            ctx.module_mut().add_component_modifier(modifier_fn);
        }
        Ok(NoneType)
    }

    fn current_module_path<'v>(
        #[allow(unused_variables)] this: &Builtin,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let heap = eval.heap();
        let Some(ctx) = eval.context_value() else {
            return Ok(heap.alloc(AllocList::EMPTY).to_value());
        };
        let module = ctx.module();
        let segments: Vec<Value> = module
            .path()
            .segments
            .iter()
            .map(|s| heap.alloc(s.as_str()).to_value())
            .collect();
        Ok(heap.alloc(AllocList(segments)).to_value())
    }

    fn set_sim_setup<'v>(
        #[allow(unused_variables)] this: &Builtin,
        #[starlark(require = named, default = NoneType)] file: NoneOr<&str>,
        #[starlark(require = named, default = NoneType)] content: NoneOr<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let setup_content = match (file, content) {
            (NoneOr::Other(path), NoneOr::None) => {
                let eval_ctx = eval
                    .eval_context()
                    .ok_or_else(|| Error::new_other(anyhow!("No eval context available")))?;
                let current_file = eval_ctx
                    .source_path()
                    .ok_or_else(|| Error::new_other(anyhow!("No source path available")))?;
                let resolved_path = eval_ctx
                    .get_config()
                    .resolve_path(path, std::path::Path::new(&current_file))
                    .map_err(|e| {
                        Error::new_other(anyhow!("Failed to resolve sim setup file path: {e}"))
                    })?;
                eval_ctx
                    .file_provider()
                    .read_file(&resolved_path)
                    .map_err(|e| {
                        Error::new_other(anyhow!(
                            "Failed to read sim setup file '{}': {e}",
                            resolved_path.display()
                        ))
                    })?
            }
            (NoneOr::None, NoneOr::Other(text)) => text.to_owned(),
            (NoneOr::Other(_), NoneOr::Other(_)) => {
                return Err(Error::new_other(anyhow!(
                    "set_sim_setup() accepts either 'file' or 'content', not both"
                )));
            }
            (NoneOr::None, NoneOr::None) => {
                return Err(Error::new_other(anyhow!(
                    "set_sim_setup() requires either 'file' or 'content' argument"
                )));
            }
        };

        if eval
            .context_value()
            .is_some_and(|ctx| ctx.module().properties().contains_key(attrs::SIM_SETUP))
        {
            return Err(Error::new_other(anyhow!(
                "Sim setup already set. set_sim_setup() can only be called once per module."
            )));
        }

        let heap = eval.heap();
        eval.add_property(attrs::SIM_SETUP, heap.alloc(setup_content).to_value());

        // Store the outermost call-site span so LSP points at the user's source file.
        let call_stack = eval.call_stack();
        let frame_span = call_stack
            .frames
            .iter()
            .find_map(|f| f.location.as_ref())
            .or(eval.call_stack_top_location().as_ref())
            .map(|loc| loc.resolve_span());
        if let Some(span) = frame_span {
            let span_str = format!(
                "{}:{}:{}:{}",
                span.begin.line, span.begin.column, span.end.line, span.end.column
            );
            eval.add_property(attrs::SIM_SETUP_SPAN, heap.alloc(span_str).to_value());
        }
        Ok(NoneType)
    }
}
