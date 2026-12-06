use std::path::Path;
use std::sync::Arc;

use allocative::Allocative;
use anyhow::anyhow;
use starlark::{
    Error,
    environment::MethodsBuilder,
    errors::EvalSeverity,
    eval::Evaluator,
    starlark_complex_value, starlark_module,
    values::{
        Freeze, Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Trace, Value, ValueOf,
        ValueTyped,
        list::AllocList,
        none::{NoneOr, NoneType},
        starlark_value,
        tuple::StarlarkTuple,
    },
};

use crate::diagnostics::Diagnostic;
use crate::downcast_frozen_module;
use crate::graph::CircuitGraph;
use crate::lang::evaluator_ext::EvaluatorExt;

#[derive(Clone, Debug, Trace, ProvidesStaticType, NoSerialize, Allocative, Freeze)]
#[repr(C)]
pub struct ModuleGraphValue<'v> {
    pub module: Value<'v>,
    #[freeze(identity)]
    pub graph: Arc<CircuitGraph>,
}

starlark_complex_value!(pub ModuleGraphValue);

#[derive(Clone, Debug, Trace, ProvidesStaticType, NoSerialize, Allocative, Freeze)]
#[repr(C)]
pub struct PathValue<'v> {
    pub ports: Vec<Value<'v>>,
    pub components: Vec<Value<'v>>,
    pub nets: Vec<Value<'v>>,
}

starlark_complex_value!(pub PathValue);

impl<'v> PathValue<'v> {
    pub fn description(&self) -> String {
        let ports: Vec<String> = self.ports.iter().map(ToString::to_string).collect();
        format!("Path [{}]", ports.join(", "))
    }

    fn wrap_matcher_error(&self, original_error: Error, eval: &mut Evaluator<'v, '_, '_>) -> Error {
        let Some(cs) = eval.call_stack_top_location() else {
            return original_error;
        };
        Diagnostic::new(
            format!("{} failed to match sequence", self.description()),
            EvalSeverity::Error,
            Path::new(cs.file.filename()),
        )
        .with_span(Some(cs.resolve_span()))
        .with_child(Some(Diagnostic::from(original_error).boxed()))
        .into()
    }
}

impl<'v> std::fmt::Display for ModuleGraphValue<'v> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ModuleGraph")
    }
}

#[starlark_value(type = "ModuleGraph", methods = module_graph_methods)]
impl<'v> StarlarkValue<'v> for ModuleGraphValue<'v> {}

#[starlark_module]
fn module_graph_methods(methods: &mut MethodsBuilder) {
    fn paths<'v>(
        this: &ModuleGraphValue<'v>,
        #[starlark(require = named)] start: Value<'v>,
        #[starlark(require = named)] end: Value<'v>,
        #[starlark(require = named, default = NoneType)] max_depth: NoneOr<i32>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let heap = eval.heap();
        let start_port = this.graph.resolve_label_to_port(start, heap)?;
        let end_port = this.graph.resolve_label_to_port(end, heap)?;
        let mut paths_with_factors = Vec::new();
        this.graph.all_simple_paths_with_factors(
            start_port,
            end_port,
            max_depth.into_option().map(|d| d as usize),
            |path, factors| paths_with_factors.push((path.to_vec(), factors.to_vec())),
        );
        let module_ref = downcast_frozen_module!(this.module);
        let components = eval.collect_components(module_ref.path());
        let path_objects = paths_with_factors
            .into_iter()
            .map(|(p, f)| this.graph.create_path_value(&p, &f, &components, heap))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(heap.alloc(AllocList(path_objects)).to_value())
    }
}

impl<'v> std::fmt::Display for PathValue<'v> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Path({} components)", self.components.len())
    }
}

#[starlark_value(type = "Path", methods = path_methods)]
impl<'v> StarlarkValue<'v> for PathValue<'v> {}

#[starlark_module]
fn path_methods(methods: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn ports<'v>(this: &PathValue<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        Ok(heap.alloc(AllocList(this.ports.clone())).to_value())
    }

    #[starlark(attribute)]
    fn components<'v>(this: &PathValue<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        Ok(heap.alloc(AllocList(this.components.clone())).to_value())
    }

    #[starlark(attribute)]
    fn nets<'v>(this: &PathValue<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        Ok(heap.alloc(AllocList(this.nets.clone())).to_value())
    }

    fn count<'v>(
        this: &PathValue<'v>,
        #[starlark(require = pos)] matcher: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<i32> {
        Ok(this
            .components
            .iter()
            .filter(|&&c| eval.eval_function(matcher, &[c], &[]).is_ok())
            .count() as i32)
    }

    fn any<'v>(
        this: &PathValue<'v>,
        #[starlark(require = pos)] matcher: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        if this
            .components
            .iter()
            .any(|&c| eval.eval_function(matcher, &[c], &[]).is_ok())
        {
            Ok(NoneType)
        } else {
            Err(Error::new_other(anyhow!(
                "No components matched the condition"
            )))
        }
    }

    fn all<'v>(
        this: &PathValue<'v>,
        #[starlark(require = pos)] matcher: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        for &c in &this.components {
            eval.eval_function(matcher, &[c], &[])?;
        }
        Ok(NoneType)
    }

    fn none<'v>(
        this: &PathValue<'v>,
        #[starlark(require = pos)] matcher: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        if this
            .components
            .iter()
            .any(|&c| eval.eval_function(matcher, &[c], &[]).is_ok())
        {
            Err(Error::new_other(anyhow!(
                "Found component that matched the condition (expected none)"
            )))
        } else {
            Ok(NoneType)
        }
    }

    fn matches<'v>(
        this: ValueTyped<'v, PathValue<'v>>,
        #[starlark(args)] matchers: ValueOf<'v, StarlarkTuple<'v>>,
        #[starlark(require = named, default = false)] suppress_errors: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<bool> {
        let heap = eval.heap();
        if matchers.is_empty() {
            return Err(Error::new_other(anyhow!(
                "matches() requires at least one matcher function"
            )));
        }

        let len = this.components.len();
        let mut cursor = 0usize;
        for (i, matcher) in matchers.values().enumerate() {
            let consumed_val = match eval.eval_function(
                matcher,
                &[this.to_value(), heap.alloc(cursor as i32).to_value()],
                &[],
            ) {
                Ok(v) => v,
                Err(_) if suppress_errors => return Ok(false),
                Err(e) => return Err(this.wrap_matcher_error(e, eval)),
            };
            let consumed = consumed_val.unpack_i32().ok_or_else(|| {
                Error::new_other(anyhow!("Matcher {} did not return an int", i + 1))
            })?;
            if consumed < 0 {
                return Err(Error::new_other(anyhow!(
                    "Matcher {} returned negative consumption: {consumed}",
                    i + 1
                )));
            }
            cursor = cursor.checked_add(consumed as usize).ok_or_else(|| {
                Error::new_other(anyhow!("Integer overflow in cursor advancement"))
            })?;
            if cursor > len {
                return if suppress_errors {
                    Ok(false)
                } else {
                    Err(Error::new_other(anyhow!(
                        "Matcher {} consumed past end of path (cursor {cursor} > path length {len})",
                        i + 1
                    )))
                };
            }
        }
        if cursor != len {
            return if suppress_errors {
                Ok(false)
            } else {
                Err(Error::new_other(anyhow!(
                    "Unconsumed components remaining ({} left)",
                    len - cursor
                )))
            };
        }
        Ok(true)
    }
}
