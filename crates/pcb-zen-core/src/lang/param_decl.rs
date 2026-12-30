use std::fmt::Display;
use std::path::Path;
use std::sync::Arc;

use allocative::Allocative;
use anyhow::anyhow;
use pcb_sch::physical::PhysicalValue;
use starlark::{
    any::ProvidesStaticType,
    collections::SmallMap,
    errors::{EvalMessage, EvalSeverity},
    eval::{Arguments, Evaluator},
    values::record::{FrozenRecordType, RecordType},
    values::{Freeze, Heap, NoSerialize, StarlarkValue, Trace, Value, starlark_value},
};

use crate::diagnostics::format_location;
use crate::lang::{
    error::CategorizedDiagnostic, evaluator_ext::EvaluatorExt, io_direction::IoDirection,
};

use super::interface::{
    InstancePrefix, InterfaceValue, instantiate_interface, unregister_template_owned_nets,
};
use super::module::{
    DeclarationSite, MissingInputError, ParameterMetadataInput, current_declaration_site,
    default_for_type, io_declaration_site, io_generated_default, normalize_allowed_values,
    normalize_config_default, record_parameter_metadata, run_checks, validate_allowed_config_value,
    validate_or_convert,
};
use super::net::{NetInstantiateIntent, NetInstantiateOptions, NetType, NetValue};

#[derive(Debug, Clone, Trace, Allocative)]
struct DeclArgs<'v> {
    typ: Value<'v>,
    checks: Option<Value<'v>>,
    default: Option<Value<'v>>,
    allowed: Option<Value<'v>>,
    optional: Option<bool>,
    help: Option<String>,
    direction: Option<IoDirection>,
}

#[derive(Debug, Clone, Copy)]
enum IoTemplate<'v> {
    Net(Value<'v>),
    Interface(Value<'v>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Trace, Allocative)]
enum ParamKind {
    Config,
    Io,
}

impl ParamKind {
    fn name(self) -> &'static str {
        match self {
            ParamKind::Config => "config",
            ParamKind::Io => "io",
        }
    }

    fn resolve<'v>(
        self,
        variable_name: &str,
        args: &DeclArgs<'v>,
        site: &DeclarationSite,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        match self {
            ParamKind::Config => resolve_config(variable_name, args, site, eval),
            ParamKind::Io => resolve_io(variable_name, args, site, eval),
        }
    }
}

#[derive(Debug, Clone, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[repr(C)]
struct DeferredParam<'v> {
    kind: ParamKind,
    args: DeclArgs<'v>,
    declaration_site: DeclarationSite,
}

impl<'v> Freeze<'v> for DeferredParam<'v> {
    type Frozen<'fv> = DeferredParam<'fv>;

    fn freeze<'fv>(
        self,
        _freezer: &starlark::values::Freezer<'v, 'fv>,
    ) -> starlark::values::FreezeResult<DeferredParam<'fv>> {
        // An io() site's span is its outermost call; its stack ends at the io() itself.
        let site = &self.declaration_site;
        let location = site
            .call_stack
            .frames
            .iter()
            .rev()
            .find_map(|f| f.location.as_ref())
            .map_or_else(
                || format_location(&site.path, site.span),
                ToString::to_string,
            );
        Err(starlark::values::FreezeError::new(format!(
            "{}() without an explicit name must be assigned to a top-level variable (declared at {location})",
            self.kind.name()
        )))
    }
}

impl<'v> Display for DeferredParam<'v> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}(...)", self.kind.name())
    }
}

#[starlark_value(type = "DeferredParameter", alloc = complex)]
impl<'v> StarlarkValue<'v> for DeferredParam<'v> {
    fn export_as(
        this: &Self,
        variable_name: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<()> {
        let value = this
            .kind
            .resolve(variable_name, &this.args, &this.declaration_site, eval)?;
        eval.set_export_as_replacement(value)?;
        Ok(())
    }

    fn collect_repr(this: &Self, collector: &mut String) {
        collector.push_str(this.kind.name());
        collector.push_str("(...)");
    }
}

fn non_none(value: Value<'_>) -> Option<Value<'_>> {
    (!value.is_none()).then_some(value)
}

fn unpack_opt_str(value: Value<'_>, func: &str, param: &str) -> starlark::Result<Option<String>> {
    if value.is_none() {
        Ok(None)
    } else {
        value
            .unpack_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| {
                starlark::Error::new_other(anyhow!("{func}() `{param}` must be a string"))
            })
    }
}

fn parse_decl_args<'v>(
    kind: ParamKind,
    args: &Arguments<'v, '_>,
    heap: Heap<'v>,
) -> starlark::Result<(Option<String>, DeclArgs<'v>)> {
    let f = kind.name();
    let pos: Vec<Value<'v>> = args.positions(heap)?.collect();
    if pos.is_empty() || pos.len() > 3 {
        return Err(starlark::Error::new_other(anyhow!(
            "{f}() accepts `{f}(name, typ, checks?)` or `{f}(typ, checks?)`"
        )));
    }

    let (mut default, mut checks, mut allowed, mut optional, mut help, mut direction) =
        (None, None, None, None, None, None);

    for (arg_name, value) in args.names_map()? {
        match arg_name.as_str() {
            "checks" => checks = non_none(value),
            "default" => default = non_none(value),
            "allowed" if kind == ParamKind::Config => allowed = non_none(value),
            "optional" => {
                optional = Some(value.unpack_bool().ok_or_else(|| {
                    starlark::Error::new_other(anyhow!("{f}() `optional` must be a bool"))
                })?)
            }
            "help" => help = unpack_opt_str(value, f, "help")?,
            "direction" if kind == ParamKind::Io => {
                direction =
                    IoDirection::parse_optional(unpack_opt_str(value, f, "direction")?.as_deref())?
            }
            other => {
                return Err(starlark::Error::new_other(anyhow!(
                    "{f}() got unexpected named argument `{other}`"
                )));
            }
        }
    }

    let (name, typ, positional_checks) = match pos.as_slice() {
        [first] => {
            if first.unpack_str().is_some() {
                return Err(starlark::Error::new_other(anyhow!(
                    "{f}(name, ...) requires a type as the second positional argument"
                )));
            }
            (None, *first, None)
        }
        [first, second] => match first.unpack_str() {
            Some(name) => (Some(name.to_owned()), *second, None),
            None => (None, *first, Some(*second)),
        },
        [first, typ, checks] => {
            let name = first.unpack_str().ok_or_else(|| {
                starlark::Error::new_other(anyhow!(
                    "{f}(typ, checks) accepts at most two positional arguments"
                ))
            })?;
            (Some(name.to_owned()), *typ, Some(*checks))
        }
        _ => unreachable!(),
    };
    let positional_checks = positional_checks.and_then(non_none);
    if checks.is_some() && positional_checks.is_some() {
        return Err(starlark::Error::new_other(anyhow!(
            "{f}() got `checks` both positionally and by name"
        )));
    }

    Ok((
        name,
        DeclArgs {
            typ,
            checks: checks.or(positional_checks),
            default,
            allowed,
            optional,
            help,
            direction,
        },
    ))
}

fn finish_resolution<'v>(
    name: &str,
    args: &DeclArgs<'v>,
    metadata: ParameterMetadataInput<'v>,
    site: &DeclarationSite,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let actual_value = metadata.actual_value;
    run_checks(eval, args.checks, actual_value)?;
    record_parameter_metadata(name, metadata, site, eval);
    Ok(actual_value)
}

fn resolve_config<'v>(
    name: &str,
    args: &DeclArgs<'v>,
    site: &DeclarationSite,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    if args.typ.downcast_ref::<RecordType>().is_some()
        || args.typ.downcast_ref::<FrozenRecordType>().is_some()
    {
        return Err(anyhow!(
            "config() does not support record types; use primitive, enum, or physical-value config parameters"
        )
        .into());
    }

    let allowed_values = normalize_allowed_values(name, args.typ, args.allowed, eval)?;
    let default_value = normalize_config_default(
        name,
        args.default,
        args.typ,
        allowed_values.as_deref(),
        eval,
    )?;
    let is_optional = args.optional.unwrap_or(default_value.is_some());

    let value = if let Some(provided) = eval.request_input(name)? {
        validate_or_convert(name, provided, args.typ, eval)?
    } else if is_optional {
        default_value.unwrap_or_else(Value::new_none)
    } else {
        if eval.context_value().is_some_and(|c| c.strict_io_config()) {
            if let Some(ctx) = eval.context_value() {
                ctx.add_missing_input(name.to_owned());
            }
            let msg = MissingInputError {
                name: name.to_owned(),
            }
            .to_string();
            let mut diag = EvalMessage::from_any_error(Path::new(&site.path), &msg);
            diag.span = site.span;
            eval.add_diagnostic(diag);
        }

        if let Some(default) = default_value {
            default
        } else if let Some(&first_allowed) = allowed_values.as_deref().and_then(|v| v.first()) {
            first_allowed
        } else {
            let generated = default_for_type(eval, args.typ)?;
            validate_or_convert(name, generated, args.typ, eval)?
        }
    };

    if !value.is_none() {
        validate_allowed_config_value(name, value, allowed_values.as_deref())?;
    }

    finish_resolution(
        name,
        args,
        ParameterMetadataInput {
            typ: args.typ,
            optional: is_optional,
            default: default_value,
            allowed_values,
            is_config: true,
            help: args.help.clone(),
            direction: None,
            actual_value: value,
        },
        site,
        eval,
    )
}

fn resolve_io<'v>(
    name: &str,
    args: &DeclArgs<'v>,
    site: &DeclarationSite,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let template = if args.typ.downcast_ref::<NetValue<'v>>().is_some() {
        Some(IoTemplate::Net(args.typ))
    } else if args.typ.downcast_ref::<InterfaceValue<'v>>().is_some() {
        Some(IoTemplate::Interface(args.typ))
    } else {
        None
    };

    if template.is_some() && args.default.is_some() {
        return Err(anyhow!(
            "io() cannot accept both a template positional argument and `default=`; remove `default=`"
        )
        .into());
    }
    if let Some(tmpl) = template
        && let Some(ctx) = eval.context_value()
    {
        unregister_template_owned_nets(tmpl.value(), ctx);
    }

    let typ = match template {
        Some(IoTemplate::Net(v)) => {
            let net = v.downcast_ref::<NetValue<'v>>().unwrap();
            let net_type = NetType::new(net.net_type_name().to_owned(), SmallMap::new(), eval)?;
            eval.heap().alloc(net_type).to_value()
        }
        Some(IoTemplate::Interface(v)) => v
            .downcast_ref::<InterfaceValue<'v>>()
            .unwrap()
            .factory()
            .to_value(),
        None => args.typ,
    };

    let type_name = typ.get_type();
    if !matches!(type_name, "NetType" | "InterfaceFactory") {
        return Err(
            anyhow!("builtin.io() requires a Net or interface type, got {type_name}.").into(),
        );
    }

    let is_optional = args.optional.unwrap_or(false);
    let compute_default = |eval: &mut Evaluator<'v, '_, '_>, for_metadata_only: bool| {
        let val = if let Some(tmpl) = template {
            tmpl.instantiate(name, !for_metadata_only, eval)?
        } else if let Some(default) = args.default {
            return validate_or_convert(name, default, typ, eval).map_err(starlark::Error::from);
        } else {
            io_generated_default(eval, typ, name, for_metadata_only)?
        };
        Ok(match val.downcast_ref::<NetValue<'v>>() {
            Some(net) => net.with_declaration_site(&site.path, site.span, eval.heap()),
            None => val,
        })
    };

    let (value, metadata_default) = if let Some(provided) = eval.request_input(name)? {
        let converted = validate_or_convert(name, provided, typ, eval)?;
        let converted = register_provided_io_net(name, converted, typ, eval)?;
        if let Some(IoTemplate::Net(tmpl_val)) = template {
            check_template_voltage(name, tmpl_val, converted, site, eval);
        }
        (converted, Some(compute_default(eval, true)?))
    } else if is_optional {
        let default = compute_default(eval, false)?;
        (default, Some(compute_default(eval, true)?))
    } else if eval.context_value().is_some_and(|c| c.strict_io_config()) {
        if let Some(ctx) = eval.context_value() {
            ctx.add_missing_input(name.to_owned());
        }
        return Err(MissingInputError {
            name: name.to_owned(),
        }
        .into());
    } else {
        let default = compute_default(eval, false)?;
        (default, Some(default))
    };

    finish_resolution(
        name,
        args,
        ParameterMetadataInput {
            typ,
            optional: is_optional,
            default: metadata_default,
            allowed_values: None,
            is_config: false,
            help: args.help.clone(),
            direction: args.direction,
            actual_value: value,
        },
        site,
        eval,
    )
}

fn invoke_decl<'v>(
    kind: ParamKind,
    args: &Arguments<'v, '_>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let declaration_site = match kind {
        ParamKind::Config => current_declaration_site(eval),
        ParamKind::Io => io_declaration_site(eval),
    };
    let (explicit_name, args) = parse_decl_args(kind, args, eval.heap())?;
    if let Some(name) = explicit_name {
        return kind.resolve(&name, &args, &declaration_site, eval);
    }
    Ok(eval
        .heap()
        .alloc(DeferredParam {
            kind,
            args,
            declaration_site,
        })
        .to_value())
}

pub(crate) fn invoke_config<'v>(
    args: &Arguments<'v, '_>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    invoke_decl(ParamKind::Config, args, eval)
}

pub(crate) fn invoke_builtin_io<'v>(
    args: &Arguments<'v, '_>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    invoke_decl(ParamKind::Io, args, eval)
}

impl<'v> IoTemplate<'v> {
    fn value(self) -> Value<'v> {
        match self {
            Self::Net(v) | Self::Interface(v) => v,
        }
    }

    fn instantiate(
        self,
        name: &str,
        should_register: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        match self {
            Self::Net(value) => {
                let net = value.downcast_ref::<NetValue<'v>>().unwrap();
                let net_type = NetType::new(net.net_type_name().to_owned(), SmallMap::new(), eval)?;
                net_type.instantiate(
                    Some(net),
                    // An open net has no source name; instantiate would warn it ignores one.
                    (!net.is_open() && net.template_name_opt().is_none()).then(|| name.to_owned()),
                    SmallMap::new(),
                    NetInstantiateOptions {
                        should_register,
                        assignment_inferable: false,
                        intent: NetInstantiateIntent::PreserveBase,
                    },
                    eval,
                )
            }
            Self::Interface(value) => instantiate_interface(
                value,
                &InstancePrefix::from_root(name),
                should_register,
                eval.heap(),
                eval,
            ),
        }
    }
}

fn register_provided_io_net<'v>(
    name: &str,
    value: Value<'v>,
    typ: Value<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let Some(net_type) = typ.downcast_ref::<NetType>() else {
        return Ok(value);
    };
    let Some(net) = value.downcast_ref::<NetValue<'v>>() else {
        return Ok(value);
    };
    if net.is_open() {
        return Ok(if value.is_frozen() {
            net.to_current_heap(eval.heap())
        } else {
            value
        });
    }
    let value = if value.is_frozen() {
        net.with_net_type(&net_type.type_name, eval.heap())
    } else {
        value
    };
    let net = value.downcast_ref::<NetValue<'v>>().unwrap();
    if !net.name().is_empty() {
        return Ok(value);
    }
    net_type.instantiate(
        Some(net),
        Some(name.to_owned()),
        SmallMap::new(),
        NetInstantiateOptions {
            should_register: true,
            assignment_inferable: false,
            intent: NetInstantiateIntent::PreserveBase,
        },
        eval,
    )
}

fn check_template_voltage<'v>(
    name: &str,
    template: Value<'v>,
    actual: Value<'v>,
    site: &DeclarationSite,
    eval: &mut Evaluator<'v, '_, '_>,
) {
    let Some(tmpl_net) = template.downcast_ref::<NetValue<'v>>() else {
        return;
    };
    if tmpl_net.skips_implicit_checks() {
        return;
    }
    let Some(tmpl_val) = tmpl_net.properties().get("voltage").copied() else {
        return;
    };
    let Some(tmpl_v) = tmpl_val.downcast_ref::<PhysicalValue>() else {
        return;
    };

    let failure = match actual
        .downcast_ref::<NetValue<'v>>()
        .and_then(|n| n.properties().get("voltage").copied())
        .and_then(|v| v.downcast_ref::<PhysicalValue>())
    {
        None => Some(format!(
            "Input '{name}' is missing voltage required by template voltage {}",
            tmpl_val.to_repr()
        )),
        Some(actual_v) if !actual_v.fits_within_default(tmpl_v) => Some(format!(
            "Input '{name}' voltage {actual_v} is not within template voltage {}",
            tmpl_val.to_repr()
        )),
        Some(_) => None,
    };

    if let Some(message) = failure {
        let mut diag = crate::Diagnostic::new(
            message.clone(),
            EvalSeverity::Warning,
            Path::new(&site.path),
        );
        diag.span = site.span;
        diag.source_error = CategorizedDiagnostic::new(message, "io.implicit_check".to_string())
            .ok()
            .map(|d| Arc::new(anyhow::Error::new(d)));
        eval.add_diagnostic(diag);
    }
}
