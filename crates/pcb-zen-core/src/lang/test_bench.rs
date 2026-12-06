#![allow(clippy::needless_lifetimes)]

use std::path::Path;

use allocative::Allocative;
use starlark::{
    any::ProvidesStaticType,
    codemap::ResolvedSpan,
    collections::SmallMap,
    environment::GlobalsBuilder,
    errors::EvalSeverity,
    eval::{CallStack, Evaluator},
    starlark_complex_value, starlark_module,
    values::{
        Absent, Freeze, NoSerialize, StarlarkValue, Trace, Value, dict::StarlarkDict,
        list::StarlarkList, starlark_value, tuple::StarlarkTuple,
    },
};

use crate::Diagnostic;
use crate::lang::context::{PendingChild, PendingChildInfo};
use crate::lang::evaluator_ext::EvaluatorExt;
use crate::lang::module::ModuleLoader;

#[derive(Clone, Trace, ProvidesStaticType, NoSerialize, Allocative, Freeze)]
#[repr(C)]
pub struct DeferredCheck<'v> {
    pub check_func: Value<'v>,
    pub custom_name: Option<String>,
}

#[derive(Clone, Trace, ProvidesStaticType, NoSerialize, Allocative, Freeze)]
#[repr(C)]
pub struct DeferredTestCase<'v> {
    pub case_name: String,
    pub case_final_name: String,
    pub params: SmallMap<String, Value<'v>>,
    pub checks: Vec<DeferredCheck<'v>>,
}

#[derive(Clone, Trace, ProvidesStaticType, NoSerialize, Allocative, Freeze)]
#[repr(C)]
pub struct TestBenchValue<'v> {
    pub(crate) name: String,
    #[freeze(identity)]
    module_loader: ModuleLoader,
    pub(crate) deferred_cases: Vec<DeferredTestCase<'v>>,
    source_path: String,
    #[freeze(identity)]
    #[allocative(skip)]
    call_span: Option<ResolvedSpan>,
    #[freeze(identity)]
    #[allocative(skip)]
    call_stack: CallStack,
}

starlark_complex_value!(pub TestBenchValue);

#[starlark_value(type = "TestBench")]
impl<'v> StarlarkValue<'v> for TestBenchValue<'v> where Self: ProvidesStaticType<'v> {}

impl<'v> std::fmt::Display for TestBenchValue<'v> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TestBench({})", self.name)
    }
}

impl<'v> std::fmt::Debug for TestBenchValue<'v> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestBench")
            .field("name", &self.name)
            .field("module", &self.module_loader.name)
            .field("deferred_cases", &self.deferred_cases.len())
            .finish()
    }
}

impl<'v> TestBenchValue<'v> {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn module_loader(&self) -> &ModuleLoader {
        &self.module_loader
    }

    pub fn deferred_cases(&self) -> &Vec<DeferredTestCase<'v>> {
        &self.deferred_cases
    }

    pub fn case_count(&self) -> usize {
        self.deferred_cases.len()
    }

    pub fn source_path(&self) -> &str {
        &self.source_path
    }

    pub fn call_span(&self) -> Option<&ResolvedSpan> {
        self.call_span.as_ref()
    }
}

#[starlark_module]
pub fn test_bench_globals(builder: &mut GlobalsBuilder) {
    fn TestBench<'v>(
        #[starlark(require = named)] name: &str,
        #[starlark(require = named)] module: Value<'v>,
        #[starlark(require = named)] test_cases: Value<'v>,
        #[starlark(require = named, default = Absent)] checks: Option<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let loader = module.downcast_ref::<ModuleLoader>().ok_or_else(|| {
            anyhow::anyhow!("'module' parameter must be a ModuleLoader (created with Module())")
        })?;
        let test_cases_dict = StarlarkDict::from_value(test_cases)
            .ok_or_else(|| anyhow::anyhow!("'test_cases' parameter must be a dictionary"))?;
        if test_cases_dict.is_empty() {
            anyhow::bail!("'test_cases' cannot be empty");
        }

        let call_site = eval.call_stack_top_location();
        let source_path = call_site
            .as_ref()
            .map(|cs| cs.filename().to_string())
            .unwrap_or_default();
        let call_span = call_site.map(|cs| cs.resolve_span());
        let call_stack = eval.call_stack().clone();

        let deferred_checks = checks
            .map(|v| {
                StarlarkList::from_value(v).ok_or_else(|| {
                    anyhow::anyhow!("'checks' parameter must be a list of functions")
                })
            })
            .transpose()?
            .map(|list| {
                list.values()
                    .map(|item| {
                        let Some(tuple) = StarlarkTuple::from_value(item) else {
                            return Ok(DeferredCheck {
                                check_func: item,
                                custom_name: None,
                            });
                        };
                        let items: Vec<_> = tuple.values().collect();
                        if items.len() != 2 {
                            anyhow::bail!(
                                "Check tuple must have exactly 2 elements: (name, function)"
                            );
                        }
                        let custom = items[0].unpack_str().ok_or_else(|| {
                            anyhow::anyhow!("First element of check tuple must be a string name")
                        })?;
                        Ok(DeferredCheck {
                            check_func: items[1],
                            custom_name: Some(custom.to_string()),
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()
            })
            .transpose()?
            .unwrap_or_default();

        let ctx = eval
            .context_value()
            .ok_or_else(|| anyhow::anyhow!("TestBench requires a ContextValue"))?;
        let combined_modifiers = ctx.module().collect_all_component_modifiers_as_values();
        let mut deferred_cases = Vec::new();

        for (case_name, case_value) in test_cases_dict.entries() {
            let case_name_str = case_name.unpack_str().ok_or_else(|| {
                anyhow::anyhow!("test case names must be strings, got: {case_name}")
            })?;
            let case_dict = StarlarkDict::from_value(case_value).ok_or_else(|| {
                anyhow::anyhow!("test case '{case_name_str}' must be a dictionary")
            })?;

            let mut inputs = SmallMap::with_capacity(case_dict.len());
            for (k, v) in case_dict.entries() {
                let k_str = k
                    .unpack_str()
                    .ok_or_else(|| anyhow::anyhow!("test case keys must be strings, got: {k}"))?;
                inputs.insert(k_str.to_string(), v);
            }

            let case_final_name = format!("{name}__{case_name_str}");
            ctx.enqueue_child(PendingChild {
                info: PendingChildInfo {
                    loader: loader.clone(),
                    final_name: case_final_name.clone(),
                    provided_names: Vec::new(),
                    call_site_path: source_path.clone(),
                    call_site_span: call_span.unwrap_or_default(),
                    call_stack: call_stack.clone(),
                },
                inputs: inputs.clone(),
                properties: None,
                component_modifiers: combined_modifiers.clone(),
            });

            deferred_cases.push(DeferredTestCase {
                case_name: case_name_str.to_string(),
                case_final_name,
                params: inputs,
                checks: deferred_checks.clone(),
            });
        }

        log::info!(
            "TestBench '{name}': {} cases enqueued for freeze-time evaluation",
            deferred_cases.len()
        );

        let testbench_value = eval
            .heap()
            .alloc(TestBenchValue {
                name: name.to_owned(),
                module_loader: loader.clone(),
                deferred_cases,
                source_path,
                call_span,
                call_stack,
            })
            .to_value();
        ctx.add_child(None, testbench_value, None);
        Ok(testbench_value)
    }
}

pub struct CheckContext<'a> {
    pub test_bench_name: &'a str,
    pub case_name: &'a str,
    pub source_path: &'a str,
    pub call_span: Option<&'a ResolvedSpan>,
}

pub fn execute_deferred_check<'v>(
    eval: &mut Evaluator<'v, '_, '_>,
    check: &DeferredCheck<'v>,
    module_value: Value<'v>,
    inputs_dict: Value<'v>,
    ctx: &CheckContext,
) -> (bool, Vec<Diagnostic>) {
    let check_name = check.custom_name.clone().unwrap_or_else(|| {
        check
            .check_func
            .to_string()
            .rsplit('.')
            .next()
            .unwrap_or("check")
            .to_string()
    });
    let result = eval.eval_function(check.check_func, &[module_value, inputs_dict], &[]);
    let passed = result.is_ok();
    let severity = if passed {
        EvalSeverity::Advice
    } else {
        EvalSeverity::Error
    };
    let status = if passed { "passed" } else { "failed" };
    let diagnostic = Diagnostic::new(
        format!(
            "TestBench '{}' case '{}' check '{check_name}' {status}",
            ctx.test_bench_name, ctx.case_name
        ),
        severity,
        Path::new(ctx.source_path),
    )
    .with_span(ctx.call_span.cloned())
    .with_child(result.err().map(|e| Diagnostic::from(e).boxed()))
    .with_source_error(Some(crate::lang::error::BenchTestResult {
        test_bench_name: ctx.test_bench_name.to_string(),
        case_name: Some(ctx.case_name.to_string()),
        check_name,
        file_path: ctx.source_path.to_string(),
        passed,
    }));
    (passed, vec![diagnostic])
}
