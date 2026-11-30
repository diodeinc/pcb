use std::{
    collections::BTreeMap,
    fmt,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use allocative::Allocative;
use anyhow::anyhow;
use mini_map::MiniFixedSortedMap as SortedMap;
use pcb_sch::physical::PcbTypeIdDomain;
use starlark::{
    any::ProvidesStaticType,
    codemap::ResolvedSpan,
    collections::SmallMap,
    environment::MethodsBuilder,
    errors::EvalSeverity,
    eval::{Arguments, Evaluator, ParametersSpec, ParametersSpecParam},
    starlark_complex_value, starlark_module,
    typing::{
        ParamIsRequired, ParamSpec, Ty, TyCallable, TyStarlarkValue, TyUser, TyUserFields,
        TyUserParams,
    },
    util::ArcStr,
    values::{
        Freeze, Heap, NoSerialize, StarlarkValue, Trace, Value,
        none::NoneType,
        record::Field,
        starlark_value,
        typing::{TypeCompiled, TypeInstanceId, TypeMatcher, TypeMatcherDyn, TypeMatcherFactory},
    },
};

use crate::{
    Diagnostic,
    lang::{
        context::ContextValue,
        evaluator_ext::EvaluatorExt,
        symbol::SymbolValue,
        type_conversion::{
            try_implicit_type_conversion, try_physical_conversion_from_compiled_type,
            try_physical_conversion_from_default,
        },
        validation::validate_identifier_name,
    },
};

pub type NetId = u64;

static NEXT_NET_ID: AtomicU64 = AtomicU64::new(1);

pub fn generate_net_id() -> NetId {
    NEXT_NET_ID.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn compatible_net_type_view<'a>(actual: &str, expected: &'a str) -> Option<&'a str> {
    (actual != expected && expected == "Net").then_some(expected)
}

pub(crate) fn net_type_name_from_value<'v>(value: Value<'v>) -> Option<&'v str> {
    value
        .downcast_ref::<NetValue<'v>>()
        .map(NetValue::net_type_name)
}

pub(crate) fn net_matches_type_name(value: Value<'_>, expected: &str) -> Option<bool> {
    value
        .downcast_ref::<NetValue<'_>>()
        .map(|net| net.is_open() || net.net_type_name() == expected)
}

pub(crate) fn net_kind_requires_name(kind: &str) -> bool {
    kind != "NotConnected"
}

fn builtin_optional_net_fields(type_name: &str) -> &'static [&'static str] {
    match type_name {
        "Net" => &["voltage", "impedance"],
        "Power" => &["voltage"],
        _ => &[],
    }
}

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    ProvidesStaticType,
    Allocative,
    Trace,
    Freeze,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConnectionIntent {
    #[default]
    Connected,
    Open,
}

impl ConnectionIntent {
    fn is_connected(&self) -> bool {
        *self == Self::Connected
    }
    fn is_open(&self) -> bool {
        *self == Self::Open
    }
}

#[derive(Clone, PartialEq, Eq, ProvidesStaticType, Allocative, Trace, Freeze, serde::Serialize)]
#[repr(C)]
pub struct NetValue<'v> {
    pub(crate) net_id: NetId,
    pub(crate) name: String,
    #[serde(skip, default)]
    pub(crate) template_name: Option<String>,
    pub original_name: Option<String>,
    #[serde(skip, default)]
    pub(crate) assignment_inferable: bool,
    #[serde(skip, default)]
    #[freeze(identity)]
    #[trace(unsafe_ignore)]
    #[allocative(skip)]
    pub(crate) was_bound: OnceLock<()>,
    #[serde(skip, default)]
    #[freeze(identity)]
    #[trace(unsafe_ignore)]
    #[allocative(skip)]
    pub(crate) inferred_name: OnceLock<String>,
    #[serde(skip, default)]
    pub(crate) declaration_path: String,
    #[serde(skip, default)]
    #[freeze(identity)]
    #[trace(unsafe_ignore)]
    #[allocative(skip)]
    pub(crate) declaration_span: Option<ResolvedSpan>,
    pub(crate) type_name: String,
    #[serde(default, skip_serializing_if = "ConnectionIntent::is_connected")]
    pub(crate) connection_intent: ConnectionIntent,
    pub(crate) properties: SmallMap<String, Value<'v>>,
}

starlark_complex_value!(pub NetValue);

impl<'v> fmt::Debug for NetValue<'v> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("Net");
        debug.field("name", &self.name()).field("id", &"<ID>");
        if !self.properties.is_empty() {
            let props: BTreeMap<_, _> = self
                .properties
                .iter()
                .map(|(k, v)| (k.as_str(), v))
                .collect();
            debug.field("properties", &props);
        }
        debug.finish()
    }
}

impl<'v> fmt::Display for NetValue<'v> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[starlark_value(type = "Net", methods = builtin_net_methods)]
impl<'v> StarlarkValue<'v> for NetValue<'v> {
    fn get_attr(this: &Self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        if attr == "NET" {
            return Some(this.with_net_type("Net", heap));
        }
        this.properties.get(attr).copied().or_else(|| {
            builtin_optional_net_fields(&this.type_name)
                .contains(&attr)
                .then(|| heap.alloc(NoneType).to_value())
        })
    }

    fn has_attr(this: &Self, attr: &str, _heap: Heap<'v>) -> bool {
        attr == "NET"
            || this.properties.contains_key(attr)
            || builtin_optional_net_fields(&this.type_name).contains(&attr)
    }

    fn dir_attr(this: &Self) -> Vec<String> {
        let mut attrs: Vec<String> = this.properties.keys().cloned().collect();
        for attr in std::iter::once("NET")
            .chain(builtin_optional_net_fields(&this.type_name).iter().copied())
        {
            if !attrs.iter().any(|a| a == attr) {
                attrs.push(attr.to_string());
            }
        }
        attrs.extend(["name", "net_id", "original_name", "type"].map(str::to_string));
        attrs
    }

    fn export_as(
        this: &Self,
        variable_name: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<()> {
        this.mark_bound();
        this.infer_assignment_name(variable_name, eval)
    }
}

impl<'v> NetValue<'v> {
    pub fn new(net_id: NetId, name: String, properties: SmallMap<String, Value<'v>>) -> Self {
        Self {
            net_id,
            name,
            template_name: None,
            original_name: None,
            assignment_inferable: false,
            was_bound: OnceLock::new(),
            inferred_name: OnceLock::new(),
            declaration_path: String::new(),
            declaration_span: None,
            type_name: "Net".to_string(),
            connection_intent: ConnectionIntent::Connected,
            properties,
        }
    }

    fn clone_with(&self, heap: Heap<'v>, edit: impl FnOnce(&mut NetValue<'v>)) -> Value<'v> {
        let mut net = self.clone();
        net.name = self.name().to_owned();
        edit(&mut net);
        heap.alloc(net).to_value()
    }

    pub(crate) fn mark_bound(&self) {
        let _ = self.was_bound.set(());
    }
    pub(crate) fn cloned_bound_marker(&self) -> OnceLock<()> {
        self.was_bound.clone()
    }
    pub fn name(&self) -> &str {
        self.inferred_name.get().map_or(&self.name, String::as_str)
    }
    pub fn id(&self) -> NetId {
        self.net_id
    }
    pub fn net_id(&self) -> NetId {
        self.net_id
    }
    pub fn original_name(&self) -> &str {
        self.original_name.as_deref().unwrap_or_else(|| self.name())
    }
    pub fn original_name_opt(&self) -> Option<&str> {
        self.original_name.as_deref()
    }
    pub fn net_type_name(&self) -> &str {
        &self.type_name
    }
    pub fn net_kind_name(&self) -> &str {
        if self.connection_intent.is_open() {
            "NotConnected"
        } else {
            &self.type_name
        }
    }
    pub(crate) fn is_open(&self) -> bool {
        self.connection_intent.is_open()
    }
    pub fn properties(&self) -> &SmallMap<String, Value<'v>> {
        &self.properties
    }
    pub fn declaration_path(&self) -> Option<&str> {
        (!self.declaration_path.is_empty()).then_some(self.declaration_path.as_str())
    }
    pub fn declaration_span(&self) -> Option<ResolvedSpan> {
        self.declaration_span
    }
    pub(crate) fn template_name_opt(&self) -> Option<&str> {
        self.template_name.as_deref()
    }
    pub(crate) fn was_bound(&self) -> bool {
        self.was_bound.get().is_some()
    }
    pub(crate) fn is_template_owned(&self) -> bool {
        !self.was_bound()
    }
    pub(crate) fn skips_implicit_checks(&self) -> bool {
        self.was_bound()
    }

    pub fn infer_assignment_name(
        &self,
        inferred_name: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<()> {
        if !self.assignment_inferable {
            return Ok(());
        }
        let final_name = match eval.context_value() {
            Some(ctx) => ctx.infer_net_name(self.net_id, inferred_name)?,
            None => inferred_name.to_owned(),
        };
        let _ = self.inferred_name.set(final_name);
        Ok(())
    }

    pub fn with_new_id(&self, heap: Heap<'v>) -> Value<'v> {
        self.clone_with(heap, |n| n.net_id = generate_net_id())
    }
    pub fn with_net_type(&self, new_type_name: &str, heap: Heap<'v>) -> Value<'v> {
        self.clone_with(heap, |n| n.type_name = new_type_name.to_string())
    }
    pub(crate) fn with_property(&self, key: &str, value: Value<'v>, heap: Heap<'v>) -> Value<'v> {
        self.clone_with(heap, |n| {
            n.properties.insert(key.to_owned(), value);
        })
    }
    pub fn to_current_heap(&self, heap: Heap<'v>) -> Value<'v> {
        self.clone_with(heap, |_| {})
    }
    pub fn with_declaration_site(
        &self,
        declaration_path: impl Into<String>,
        declaration_span: Option<ResolvedSpan>,
        heap: Heap<'v>,
    ) -> Value<'v> {
        self.clone_with(heap, |n| {
            n.declaration_path = declaration_path.into();
            n.declaration_span = declaration_span;
        })
    }
}

#[starlark_module]
fn builtin_net_methods(methods: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn name<'v>(this: &NetValue<'v>) -> starlark::Result<String> {
        Ok(this.name().to_string())
    }
    #[starlark(attribute)]
    fn net_id<'v>(this: &NetValue<'v>) -> starlark::Result<i64> {
        Ok(this.net_id() as i64)
    }
    #[starlark(attribute)]
    fn original_name<'v>(this: &NetValue<'v>) -> starlark::Result<String> {
        Ok(this.original_name().to_string())
    }
    #[starlark(attribute)]
    fn r#type<'v>(this: &NetValue<'v>) -> starlark::Result<String> {
        Ok(this.net_type_name().to_string())
    }
}

fn warn_not_connected_name_ignored(
    eval: &Evaluator<'_, '_, '_>,
    path: &str,
    span: Option<ResolvedSpan>,
) {
    eval.add_diagnostic(
        Diagnostic::categorized(
            path,
            "NotConnected does not support names; name ignored",
            "net.not_connected_name_ignored",
            EvalSeverity::Warning,
        )
        .with_span(span),
    );
}

pub(crate) fn instantiate_not_connected<'v>(
    args: &Arguments<'v, '_>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let mut ignored_name = false;
    let pos: Vec<Value<'v>> = args.positions(eval.heap())?.collect();
    match pos.as_slice() {
        [] => {}
        [v] => {
            v.unpack_str().ok_or_else(|| {
                anyhow!(
                    "NotConnected() expects an optional name string, got {}",
                    v.get_type()
                )
            })?;
            ignored_name = true;
        }
        _ => return Err(anyhow!("NotConnected() accepts at most one positional argument").into()),
    }
    for (k, v) in args.names_map()? {
        match k.as_str() {
            "name" => {
                v.unpack_str().ok_or_else(|| {
                    anyhow!("NotConnected() `name` must be string, got {}", v.get_type())
                })?;
                ignored_name = true;
            }
            other => {
                return Err(
                    anyhow!("NotConnected() got unexpected named argument `{other}`").into(),
                );
            }
        }
    }

    let (declaration_path, declaration_span) = eval
        .call_stack_top_location()
        .map(|l| (l.file.filename().to_string(), Some(l.resolve_span())))
        .unwrap_or_else(|| (eval.source_path().unwrap_or_default(), None));
    if ignored_name {
        warn_not_connected_name_ignored(eval, &declaration_path, declaration_span);
    }

    let mut net = NetValue::new(generate_net_id(), String::new(), SmallMap::new());
    net.declaration_path = declaration_path;
    net.declaration_span = declaration_span;
    net.connection_intent = ConnectionIntent::Open;
    Ok(eval.heap().alloc(net).to_value())
}

#[derive(Clone, Debug, Trace, Freeze, ProvidesStaticType, Allocative, NoSerialize)]
#[repr(C)]
pub struct NetType<'v> {
    pub(crate) type_name: String,
    pub(crate) fields: SmallMap<String, Value<'v>>,
    param_spec: ParametersSpec<Value<'v>>,
}

starlark_complex_value!(pub NetType);

impl<'v> fmt::Display for NetType<'v> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.type_name)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum NetInstantiateIntent {
    Connected,
    PreserveBase,
}

#[derive(Clone, Copy)]
pub(crate) struct NetInstantiateOptions {
    pub(crate) should_register: bool,
    pub(crate) assignment_inferable: bool,
    pub(crate) intent: NetInstantiateIntent,
}

impl<'v> NetType<'v> {
    pub fn new(
        type_name: String,
        kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NetType<'v>> {
        let mut fields = SmallMap::new();
        for (field_name, field_value) in kwargs {
            if field_name == "name" {
                return Err(anyhow!(
                    "Field name 'name' is reserved (conflicts with implicit name parameter)"
                )
                .into());
            }
            compile_field_type(field_value, eval.heap())
                .map_err(|e| anyhow!("Invalid type spec for field '{field_name}': {e}"))?;
            fields.insert(field_name, field_value);
        }

        let mut named = Vec::with_capacity(2 + fields.len());
        named.push(("name", ParametersSpecParam::Optional));
        named.push(("__register", ParametersSpecParam::Optional));
        named.extend(
            fields
                .keys()
                .map(|k| (k.as_str(), ParametersSpecParam::Optional)),
        );
        let param_spec = ParametersSpec::new_parts(
            &type_name,
            [("value", ParametersSpecParam::Optional)],
            [],
            false,
            named,
            false,
        );
        Ok(NetType {
            type_name,
            fields,
            param_spec,
        })
    }

    fn ty_name(&self) -> String {
        format!("{}Type", self.type_name)
    }

    fn type_instance_id(&self, domain: PcbTypeIdDomain) -> TypeInstanceId {
        let mut field_names: Vec<&str> = self.fields.keys().map(String::as_str).collect();
        field_names.sort();
        TypeInstanceId::from_identity(domain, &(self.type_name.as_str(), field_names))
    }

    fn eval_type_ty(&self) -> Option<Ty> {
        let known: SortedMap<String, Ty> =
            self.fields.keys().map(|k| (k.clone(), Ty::any())).collect();
        Some(Ty::custom(
            TyUser::new(
                self.type_name.clone(),
                TyStarlarkValue::new::<NetValue>(),
                self.type_instance_id(PcbTypeIdDomain::Net),
                TyUserParams {
                    matcher: Some(TypeMatcherFactory::new(NetTypeMatcher {
                        type_name: self.type_name.clone(),
                    })),
                    fields: TyUserFields {
                        known,
                        unknown: false,
                    },
                    ..TyUserParams::default()
                },
            )
            .ok()?,
        ))
    }

    fn param_spec(&self) -> ParamSpec {
        let mut named = vec![
            (ArcStr::from("NET"), ParamIsRequired::No, Ty::any()),
            (ArcStr::from("name"), ParamIsRequired::No, Ty::string()),
        ];
        named.extend(
            self.fields
                .keys()
                .map(|k| (ArcStr::from(k.as_str()), ParamIsRequired::No, Ty::any())),
        );
        ParamSpec::new_parts([(ParamIsRequired::No, Ty::any())], [], None, named, None)
            .expect("ParamSpec creation should not fail")
    }

    pub(crate) fn instantiate(
        &self,
        base_net: Option<&NetValue<'v>>,
        mut explicit_name: Option<String>,
        field_values: SmallMap<String, Value<'v>>,
        options: NetInstantiateOptions,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let heap = eval.heap();
        let (declaration_path, declaration_span) = eval
            .call_stack_top_location()
            .map(|l| (l.file.filename().to_string(), Some(l.resolve_span())))
            .unwrap_or_else(|| (eval.source_path().unwrap_or_default(), None));

        let connection_intent = match options.intent {
            NetInstantiateIntent::Connected => ConnectionIntent::Connected,
            NetInstantiateIntent::PreserveBase => {
                base_net.map_or(ConnectionIntent::Connected, |n| n.connection_intent)
            }
        };
        let source_names_enabled = !connection_intent.is_open();
        if !source_names_enabled && explicit_name.is_some() {
            warn_not_connected_name_ignored(eval, &declaration_path, declaration_span);
            explicit_name = None;
        }

        let named_base = source_names_enabled.then_some(base_net).flatten();
        let requested_name = explicit_name
            .clone()
            .or_else(|| named_base.and_then(|n| n.original_name_opt().map(str::to_owned)));
        let runtime_name = requested_name
            .clone()
            .or_else(|| named_base.map(|n| n.name().to_owned()));
        let assignment_inferable = options.assignment_inferable && source_names_enabled;
        if let Some(ref n) = requested_name {
            validate_identifier_name(n, "Net name")?;
        }

        let (template_name, mut properties, net_id) = match base_net {
            Some(base) => (
                named_base.and_then(|n| n.template_name_opt().map(str::to_owned)),
                base.properties.clone(),
                base.net_id,
            ),
            None => (
                (!assignment_inferable).then_some(explicit_name).flatten(),
                SmallMap::new(),
                generate_net_id(),
            ),
        };

        for (field_name, &field_spec) in &self.fields {
            let provided = field_values.get(field_name).copied();
            if let Some(val) = validate_field(field_name, field_spec, provided, eval)? {
                let unset_builtin = val.is_none()
                    && builtin_optional_net_fields(&self.type_name).contains(&field_name.as_str());
                if unset_builtin && provided.is_some() {
                    properties.shift_remove(field_name.as_str());
                } else if !unset_builtin {
                    properties.insert(field_name.clone(), val);
                }
            }
        }

        if let Some(sym) = properties
            .get("symbol")
            .and_then(|v| v.downcast_ref::<SymbolValue>())
        {
            for (k, v) in [
                ("symbol_name", sym.name()),
                ("symbol_path", sym.source_uri()),
                ("__symbol_value", sym.raw_sexp()),
            ] {
                if let Some(v) = v {
                    properties.insert(k.to_string(), heap.alloc(v).to_value());
                }
            }
            if let Some(ver) = sym.source_format_version() {
                properties.insert(
                    pcb_sch::ATTR_SYMBOL_FORMAT_VERSION.to_string(),
                    heap.alloc(ver).to_value(),
                );
            }
        }

        let net_name = runtime_name.unwrap_or_default();
        let final_name = if options.should_register {
            eval.module()
                .extra_value()
                .and_then(|e| e.downcast_ref::<ContextValue>())
                .map(|ctx| {
                    let kind = if connection_intent.is_open() {
                        "NotConnected"
                    } else {
                        &self.type_name
                    };
                    ctx.register_net(net_id, &net_name, assignment_inferable, kind)
                })
                .transpose()
                .map_err(|e| anyhow!("{e}"))?
                .unwrap_or_else(|| net_name.clone())
        } else {
            net_name
        };

        Ok(heap
            .alloc(NetValue {
                net_id,
                name: final_name,
                template_name,
                original_name: requested_name,
                assignment_inferable,
                was_bound: base_net
                    .map(NetValue::cloned_bound_marker)
                    .unwrap_or_default(),
                inferred_name: OnceLock::new(),
                declaration_path,
                declaration_span,
                type_name: self.type_name.clone(),
                connection_intent,
                properties,
            })
            .to_value())
    }
}

fn compile_field_type<'v>(
    field_spec: Value<'v>,
    heap: Heap<'v>,
) -> anyhow::Result<TypeCompiled<'v>> {
    match field_spec.downcast_ref::<Field<'v>>() {
        Some(fg) => Ok(fg.typ),
        None => TypeCompiled::new(field_spec, heap),
    }
}

pub(crate) fn validate_field<'v>(
    field_name: &str,
    field_spec: Value<'v>,
    provided_value: Option<Value<'v>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Option<Value<'v>>> {
    let default = field_spec
        .downcast_ref::<Field<'v>>()
        .and_then(|fg| fg.default);
    let Some(val) = provided_value else {
        return Ok(default);
    };
    let Ok(tc) = compile_field_type(field_spec, eval.heap()) else {
        return Ok(Some(val));
    };
    if tc.matches(val) {
        return Ok(Some(val));
    }
    let converted = match try_implicit_type_conversion(val, field_spec, eval)? {
        Some(c) => Some(c),
        None => match try_physical_conversion_from_compiled_type(val, &tc, eval)? {
            Some(c) => Some(c),
            None => try_physical_conversion_from_default(val, default, eval)?,
        },
    };
    match converted {
        Some(c) if tc.matches(c) => Ok(Some(c)),
        _ => Err(anyhow!(
            "Field `{field_name}` has wrong type: expected `{tc}`, got value `{}` of type `{}`",
            val.to_repr(),
            val.get_type()
        )
        .into()),
    }
}

pub(crate) fn instantiate_generated_net<'v>(
    spec: Value<'v>,
    generated_name: String,
    should_register: bool,
    assignment_inferable: bool,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let net_type = spec.downcast_ref::<NetType<'v>>().ok_or_else(|| {
        anyhow!(
            "internal error: expected NetType when instantiating generated net, got {}",
            spec.get_type()
        )
    })?;
    net_type.instantiate(
        None,
        Some(generated_name),
        SmallMap::new(),
        NetInstantiateOptions {
            should_register,
            assignment_inferable,
            intent: NetInstantiateIntent::Connected,
        },
        eval,
    )
}

#[starlark_value(type = "NetType", methods = net_type_methods)]
impl<'v> StarlarkValue<'v> for NetType<'v> {
    fn invoke(
        this: &Self,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        this.param_spec.parser(args, eval, |parser, eval| {
            let positional: Option<Value> = parser.next_opt()?;
            let name_kw: Option<Value> = parser.next_opt()?;
            let should_register: bool = parser.next_opt()?.unwrap_or(true);
            let mut field_values = SmallMap::new();
            for field_name in this.fields.keys() {
                if let Some(v) = parser.next_opt::<Value>()? {
                    field_values.insert(field_name.clone(), v);
                }
            }

            let name_from_kw = name_kw
                .map(|v| {
                    v.unpack_str().map(str::to_owned).ok_or_else(|| {
                        anyhow!(
                            "{}() 'name' must be string, got {}",
                            this.type_name,
                            v.get_type()
                        )
                    })
                })
                .transpose()?;

            let (base_net, name_from_pos) = match positional {
                Some(v) => match (v.unpack_str(), NetValue::from_value(v)) {
                    (Some(s), _) => (None, Some(s.to_owned())),
                    (_, Some(nv)) => (Some(nv), None),
                    _ => {
                        return Err(anyhow!(
                            "{}() expects string or Net value as positional, got {}",
                            this.type_name,
                            v.get_type()
                        )
                        .into());
                    }
                },
                None => (None, None),
            };

            let explicit_name = name_from_kw.or(name_from_pos);
            let assignment_inferable =
                explicit_name.is_none() && base_net.is_none_or(NetValue::is_open);
            this.instantiate(
                base_net,
                explicit_name,
                field_values,
                NetInstantiateOptions {
                    should_register,
                    assignment_inferable,
                    intent: NetInstantiateIntent::Connected,
                },
                eval,
            )
        })
    }

    fn eval_type(this: &Self) -> Option<Ty> {
        this.eval_type_ty()
    }

    fn typechecker_ty(this: &Self) -> Option<Ty> {
        Some(Ty::custom(
            TyUser::new(
                this.ty_name(),
                TyStarlarkValue::new::<Self>(),
                this.type_instance_id(PcbTypeIdDomain::NetType),
                TyUserParams {
                    callable: Some(TyCallable::new(this.param_spec(), this.eval_type_ty()?)),
                    ..TyUserParams::default()
                },
            )
            .ok()?,
        ))
    }
}

#[starlark_module]
fn net_type_methods(methods: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn r#type(this: &NetType) -> starlark::Result<String> {
        Ok(this.ty_name())
    }
    #[starlark(attribute)]
    fn type_name(this: &NetType) -> starlark::Result<String> {
        Ok(this.type_name.clone())
    }
}

#[derive(Hash, Debug, PartialEq, Clone, Allocative, pagable::Pagable)]
#[pagable::pagable_typetag(TypeMatcherDyn)]
struct NetTypeMatcher {
    type_name: String,
}

#[starlark::type_matcher]
impl TypeMatcher for NetTypeMatcher {
    fn matches(&self, value: Value) -> bool {
        net_matches_type_name(value, &self.type_name).unwrap_or(false)
    }
    fn is_stable(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod net_type_view_tests {
    use super::compatible_net_type_view;

    #[test]
    fn compatible_net_type_view_is_not_canonical_promotion() {
        for (actual, expected, view) in [
            ("Power", "Net", Some("Net")),
            ("Ground", "Net", Some("Net")),
            ("Power", "Power", None),
            ("Net", "Power", None),
            ("Ground", "Power", None),
        ] {
            assert_eq!(compatible_net_type_view(actual, expected), view);
        }
    }
}
