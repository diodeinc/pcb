#![allow(clippy::needless_lifetimes)]

use std::collections::HashSet;
use std::path::Path;

use allocative::Allocative;
use anyhow::anyhow;
use pcb_sch::physical::PhysicalValue;
use starlark::{
    Error,
    any::ProvidesStaticType,
    collections::SmallMap,
    environment::GlobalsBuilder,
    eval::Evaluator,
    starlark_complex_value,
    values::{
        Freeze, NoSerialize, StarlarkValue, Trace, Value, dict::StarlarkDict, list::StarlarkList,
        starlark_value,
    },
};

use crate::lang::evaluator_ext::EvaluatorExt;

#[derive(Clone, Trace, ProvidesStaticType, NoSerialize, Allocative, Freeze)]
#[repr(C)]
pub struct SpiceModelValue<'v> {
    pub definition: String,
    pub name: String,
    pub nets: Vec<Value<'v>>,
    pub args: SmallMap<String, String>,
}

impl<'v> std::fmt::Debug for SpiceModelValue<'v> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpiceModel")
            .field("definition", &self.definition)
            .field("name", &self.name)
            .field("nets", &self.nets)
            .field("args", &self.args)
            .finish()
    }
}

starlark_complex_value!(pub SpiceModelValue);

#[starlark_value(type = "SpiceModel")]
impl<'v> StarlarkValue<'v> for SpiceModelValue<'v>
where
    Self: ProvidesStaticType<'v>,
{
    #[allow(non_snake_case)]
    #[starlark(constructor)]
    fn SpiceModel(
        #[starlark(require = pos)] definition: Value<'v>,
        #[starlark(require = pos)] name: Value<'v>,
        nets: Value<'v>,
        args: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<SpiceModelValue<'v>> {
        let path = definition
            .unpack_str()
            .ok_or_else(|| Error::new_other(anyhow!("`path` must be a string")))?;
        let name = name
            .unpack_str()
            .ok_or_else(|| Error::new_other(anyhow!("`name` must be a string")))?
            .to_owned();
        let inputs_list = StarlarkList::from_value(nets)
            .ok_or_else(|| Error::new_other(anyhow!("`nets` must be a list of Net")))?;
        let params_dict = StarlarkDict::from_value(args)
            .ok_or_else(|| Error::new_other(anyhow!("`args` must be a map")))?;

        let mut parsed_args = SmallMap::with_capacity(params_dict.len());
        for (k_val, v_val) in params_dict.entries() {
            let param_name = k_val
                .unpack_str()
                .ok_or_else(|| Error::new_other(anyhow!("parameter names must be strings")))?;
            let v_str = if let Some(s) = v_val.unpack_str() {
                s.to_owned()
            } else if let Some(pv) = v_val.downcast_ref::<PhysicalValue>() {
                pv.to_spice_string()
            } else {
                return Err(Error::new_other(anyhow!(
                    "parameter values must be a string or PhysicalValue"
                )));
            };
            parsed_args.insert(param_name.to_owned(), v_str);
        }

        let parsed_nets = inputs_list
            .values()
            .map(|net_val| {
                if net_val.get_type() != "Net" {
                    Err(Error::new_other(anyhow!(
                        "Expected Net, got {}",
                        net_val.get_type()
                    )))
                } else {
                    Ok(net_val)
                }
            })
            .collect::<starlark::Result<Vec<_>>>()?;

        let eval_ctx = eval.eval_context().unwrap();
        let current_file = eval_ctx
            .source_path()
            .ok_or_else(|| Error::new_other(anyhow!("No source path available")))?;
        let (definition, circuit) =
            resolve_spice_subcircuit(eval_ctx, Path::new(&current_file), path, &name)?;
        validate_spice_model(&circuit, parsed_nets.len(), &parsed_args)?;

        Ok(SpiceModelValue {
            definition,
            name,
            nets: parsed_nets,
            args: parsed_args,
        })
    }
}

impl<'v> std::fmt::Display for SpiceModelValue<'v> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "SpiceModel({}, nets={:?}, args={:?})",
            self.name, self.nets, self.args
        )
    }
}

impl<'v> SpiceModelValue<'v> {
    pub fn nets(&self) -> &Vec<Value<'v>> {
        &self.nets
    }

    pub fn args(&self) -> &SmallMap<String, String> {
        &self.args
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn definition(&self) -> &str {
        &self.definition
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SubCircuit {
    pub(crate) nets: Vec<String>,
    pub(crate) params: HashSet<String>,
}

#[derive(Clone)]
pub(crate) struct CachedSpiceModel {
    pub(crate) definition: String,
    pub(crate) circuit: SubCircuit,
}

pub(crate) fn resolve_spice_subcircuit(
    eval_ctx: &crate::EvalContext,
    resolve_from: &Path,
    path: &str,
    name: &str,
) -> starlark::Result<(String, SubCircuit)> {
    let resolved_path = eval_ctx
        .resolve_path_cached(path, resolve_from)
        .map_err(|e| Error::new_other(anyhow!("Failed to resolve spice model path: {e}")))?;

    let cache_key = (resolved_path, name.to_string());
    let cached = if let Some(cached) = eval_ctx.caches().spice_cache.get(&cache_key) {
        cached
    } else {
        let definition = eval_ctx
            .file_provider()
            .read_file(&cache_key.0)
            .map_err(|e| {
                Error::new_other(anyhow!(
                    "Failed to read spice model file '{}': {e}",
                    cache_key.0.display()
                ))
            })?;
        let loaded = CachedSpiceModel {
            circuit: get_sub_circuit(&definition, name)?,
            definition,
        };
        eval_ctx
            .caches()
            .spice_cache
            .insert(cache_key, loaded.clone());
        loaded
    };
    Ok((cached.definition, cached.circuit))
}

pub(crate) fn validate_spice_model(
    circuit: &SubCircuit,
    nets_len: usize,
    args: &SmallMap<String, String>,
) -> starlark::Result<()> {
    if nets_len != circuit.nets.len() {
        return Err(Error::new_other(anyhow!(
            "Expected {} nets, {nets_len} provided",
            circuit.nets.len()
        )));
    }
    let missing: Vec<_> = circuit
        .params
        .iter()
        .filter(|p| !args.contains_key(*p))
        .collect();
    if !missing.is_empty() {
        return Err(Error::new_other(anyhow!(
            "Required argument(s) {missing:?} not provided"
        )));
    }
    let unexpected: Vec<_> = args
        .keys()
        .filter(|p| !circuit.params.contains(*p))
        .collect();
    if !unexpected.is_empty() {
        return Err(Error::new_other(anyhow!(
            "Unexpected argument(s) {unexpected:?} "
        )));
    }
    Ok(())
}

fn parse_params(s: &str, circuit: &mut SubCircuit) -> anyhow::Result<()> {
    for p in s.split_whitespace() {
        let name = p.split('=').next().unwrap_or("");
        if name.is_empty() {
            anyhow::bail!("Invalid PARAMS syntax: '{p}'");
        }
        circuit.params.insert(name.to_string());
    }
    Ok(())
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

fn get_sub_circuit(s: &str, name: &str) -> anyhow::Result<SubCircuit> {
    let mut lines = s.lines();
    let rest = loop {
        let Some(line) = lines.next() else {
            anyhow::bail!("cannot find subckt named {name}");
        };
        let Some(after_kw) = strip_prefix_ignore_ascii_case(line, ".subckt") else {
            continue;
        };
        if !after_kw.starts_with(char::is_whitespace) {
            continue;
        }
        let after_ws = after_kw.trim_start();
        let Some(after_name) = strip_prefix_ignore_ascii_case(after_ws, name) else {
            continue;
        };
        if after_name.is_empty()
            || !after_name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            break after_name;
        }
    };

    let (nets_part, params_part) = rest
        .as_bytes()
        .windows(7)
        .position(|w| w.eq_ignore_ascii_case(b"params:"))
        .map_or((rest, ""), |idx| (&rest[..idx], &rest[idx + 7..]));

    let mut circuit = SubCircuit {
        nets: nets_part.split_whitespace().map(str::to_string).collect(),
        params: HashSet::new(),
    };
    parse_params(params_part, &mut circuit)?;
    for line in lines {
        let Some(after_plus) = line.trim_start().strip_prefix('+') else {
            break;
        };
        let Some(params) = strip_prefix_ignore_ascii_case(after_plus.trim_start(), "params:")
        else {
            break;
        };
        parse_params(params, &mut circuit)?;
    }
    Ok(circuit)
}

pub(crate) fn model_globals(builder: &mut GlobalsBuilder) {
    builder.type_symbol::<SpiceModelValue>();
}
