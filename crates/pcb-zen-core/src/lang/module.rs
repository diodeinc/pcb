#![allow(clippy::needless_lifetimes)]

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
};

use allocative::Allocative;
use anyhow::anyhow;
use pcb_sch::physical::PhysicalValueType;
use regex::Regex;
use serde::Serialize;
use starlark::{
    any::ProvidesStaticType,
    codemap::{CodeMap, Pos, ResolvedSpan, Span},
    collections::SmallMap,
    environment::{FrozenModule, GlobalsBuilder, MethodsBuilder},
    errors::{EvalMessage, EvalSeverity},
    eval::{Arguments, CallStack, Evaluator},
    starlark_complex_value, starlark_module, starlark_simple_value,
    values::{
        Freeze, Heap, NoSerialize, StarlarkValue, Trace, UnpackValue, Value, ValueTyped,
        dict::{AllocDict, StarlarkDict},
        float::StarlarkFloat,
        list::{AllocList, StarlarkList},
        starlark_value,
        tuple::StarlarkTuple,
        typing::{TypeCompiled, TypeType},
    },
};
use thiserror::Error;

use crate::{
    Diagnostic,
    graph::{CircuitGraph, PortPath, starlark::ModuleGraphValue},
    lang::{
        component::{ComponentValue, FrozenComponentValue},
        context::PendingChild,
        context::PendingChildInfo,
        electrical_check::ElectricalCheck,
        r#enum::{EnumType, EnumValue},
        eval::{EvalCaches, EvalContext, EvalContextConfig, frozen_context},
        evaluator_ext::EvaluatorExt,
        interface::{InstancePrefix, InterfaceFactory, InterfaceValue, instantiate_interface},
        io_direction::IoDirection,
        net::{
            NetId, NetType, NetValue, generate_net_id, instantiate_generated_net,
            net_kind_requires_name, net_matches_type_name, net_type_name_from_value,
        },
        param_decl::invoke_config,
        test_bench::TestBenchValue,
        type_conversion::try_implicit_type_conversion,
        validation::validate_identifier_name,
    },
};

#[macro_export]
macro_rules! downcast_frozen_module {
    ($module:expr) => {
        $module
            .to_value()
            .downcast_ref::<$crate::lang::module::ModuleValue<'_>>()
            .ok_or_else(|| {
                starlark::Error::new_other(anyhow::anyhow!(
                    "Module methods only work on frozen modules"
                ))
            })?
    };
}

fn err(msg: impl fmt::Display) -> starlark::Error {
    starlark::Error::new_other(anyhow!("{msg}"))
}

#[derive(Clone, Debug, Trace, Allocative, Freeze)]
pub struct IntroducedNet {
    pub name: IntroducedNetName,
    pub kind: String,
}

#[derive(Clone, Debug, Trace, Allocative, Freeze)]
pub enum IntroducedNetName {
    Named(String),
    PendingInference(String),
    Unnamed,
}

impl IntroducedNetName {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Named(n) | Self::PendingInference(n) => n,
            Self::Unnamed => "",
        }
    }
    pub fn is_pending_inference(&self) -> bool {
        matches!(self, Self::PendingInference(_))
    }
    pub fn named(&self) -> Option<&str> {
        match self {
            Self::Named(n) => Some(n),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Allocative, Freeze, Serialize)]
pub struct ModulePath {
    pub segments: Vec<String>,
}

impl ModulePath {
    pub fn name(&self) -> String {
        self.segments
            .last()
            .cloned()
            .unwrap_or_else(|| "<root>".to_string())
    }
    pub fn root() -> Self {
        Self { segments: vec![] }
    }
    pub fn is_root(&self) -> bool {
        self.segments.is_empty()
    }
    pub fn push<S: Into<String>>(&mut self, segment: S) {
        self.segments.push(segment.into());
    }
    pub fn parent(&self) -> Option<ModulePath> {
        (!self.segments.is_empty()).then(|| Self {
            segments: self.segments[..self.segments.len() - 1].to_vec(),
        })
    }
    pub fn starts_with(&self, base: &ModulePath) -> bool {
        self.segments.starts_with(&base.segments)
    }
    pub fn strip_prefix(&self, base: &ModulePath) -> Option<ModulePath> {
        self.starts_with(base).then(|| Self {
            segments: self.segments[base.segments.len()..].to_vec(),
        })
    }
    pub fn to_rel_string(&self, base: &ModulePath) -> Option<String> {
        self.strip_prefix(base).map(|p| p.segments.join("."))
    }
}

impl fmt::Display for ModulePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.segments.join("."))
    }
}
impl fmt::Debug for ModulePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.segments.is_empty() {
            f.write_str("<root>")
        } else {
            write!(f, "{}", self.segments.join("."))
        }
    }
}
impl From<&str> for ModulePath {
    fn from(s: &str) -> Self {
        Self {
            segments: s.split('.').map(str::to_string).collect(),
        }
    }
}
impl From<String> for ModulePath {
    fn from(s: String) -> Self {
        Self::from(s.as_str())
    }
}

#[derive(Clone, Debug, ProvidesStaticType, NoSerialize, Allocative, Freeze)]
pub struct Position {
    #[freeze(identity)]
    pub x: f64,
    #[freeze(identity)]
    pub y: f64,
    #[freeze(identity)]
    pub rotation: f64,
    pub mirror: Option<String>,
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.mirror {
            Some(m) => write!(
                f,
                "Position({:.1}, {:.1}, {:.0}, mirror={m})",
                self.x, self.y, self.rotation
            ),
            None => write!(
                f,
                "Position({:.1}, {:.1}, {:.0})",
                self.x, self.y, self.rotation
            ),
        }
    }
}

starlark_simple_value!(Position);
#[starlark_value(type = "Position")]
impl<'v> StarlarkValue<'v> for Position {}

pub type PositionMap = SmallMap<String, Position>;

#[derive(Default)]
pub struct LazyPositions {
    raw: Option<String>,
    parsed: std::sync::OnceLock<PositionMap>,
}

impl LazyPositions {
    pub fn from_source(content: &str) -> Self {
        Self {
            raw: content.contains("# pcb:sch").then(|| content.to_owned()),
            parsed: std::sync::OnceLock::new(),
        }
    }

    pub fn from_map(map: PositionMap) -> Self {
        let parsed = std::sync::OnceLock::new();
        let _ = parsed.set(map);
        Self { raw: None, parsed }
    }

    pub fn get(&self) -> &PositionMap {
        self.parsed
            .get_or_init(|| self.raw.as_deref().map(parse_positions).unwrap_or_default())
    }
}

pub fn parse_positions(content: &str) -> PositionMap {
    if !content.contains("# pcb:sch") {
        return PositionMap::new();
    }
    pcb_sch::position::parse_position_comments(content)
        .0
        .into_iter()
        .map(|(k, v)| {
            (
                k.to_string(),
                Position {
                    x: v.x,
                    y: v.y,
                    rotation: v.rotation,
                    mirror: v.mirror.map(|a| a.to_string()),
                },
            )
        })
        .collect()
}

#[derive(Debug, Error)]
#[error("Input '{name}' is required but was not provided")]
pub struct MissingInputError {
    pub(crate) name: String,
}

impl From<MissingInputError> for starlark::Error {
    fn from(err: MissingInputError) -> Self {
        starlark::Error::new_other(err)
    }
}

#[derive(Clone, Debug, Trace, Allocative, Freeze)]
pub struct ParameterMetadata<'v> {
    pub name: String,
    pub type_value: Value<'v>,
    pub optional: bool,
    pub default_value: Option<Value<'v>>,
    pub allowed_values: Option<Vec<Value<'v>>>,
    pub is_config: bool,
    pub help: Option<String>,
    pub direction: Option<IoDirection>,
    pub actual_value: Option<Value<'v>>,
    #[freeze(identity)]
    #[allocative(skip)]
    pub declaration_span: Option<ResolvedSpan>,
    #[freeze(identity)]
    #[allocative(skip)]
    pub declaration_call_stack: CallStack,
}

impl<'v> ParameterMetadata<'v> {
    pub fn default_display(&self) -> Option<String> {
        self.default_value.map(Value::to_repr)
    }
    pub fn allowed_display(&self) -> Option<Vec<String>> {
        self.allowed_values
            .as_ref()
            .map(|vs| vs.iter().copied().map(Value::to_repr).collect())
    }
}

fn is_io_wrapper_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    normalized == "stdlib/io.zen" || normalized.ends_with("/stdlib/io.zen")
}

#[derive(Debug, Clone, Trace, Allocative)]
pub(crate) struct DeclarationSite {
    pub(crate) path: String,
    #[allocative(skip)]
    pub(crate) span: Option<ResolvedSpan>,
    #[allocative(skip)]
    pub(crate) call_stack: CallStack,
}

pub(crate) struct ParameterMetadataInput<'v> {
    pub(crate) typ: Value<'v>,
    pub(crate) optional: bool,
    pub(crate) default: Option<Value<'v>>,
    pub(crate) allowed_values: Option<Vec<Value<'v>>>,
    pub(crate) is_config: bool,
    pub(crate) help: Option<String>,
    pub(crate) direction: Option<IoDirection>,
    pub(crate) actual_value: Value<'v>,
}

pub(crate) fn current_declaration_site(eval: &Evaluator<'_, '_, '_>) -> DeclarationSite {
    let (path, span) = eval
        .call_stack_top_location()
        .map(|loc| (loc.file.filename().to_string(), Some(loc.resolve_span())))
        .unwrap_or_else(|| (eval.source_path().unwrap_or_default(), None));
    DeclarationSite {
        path,
        span,
        call_stack: CallStack::default(),
    }
}

pub(crate) fn record_parameter_metadata<'v>(
    name: &str,
    m: ParameterMetadataInput<'v>,
    site: &DeclarationSite,
    eval: &mut Evaluator<'v, '_, '_>,
) {
    if let Some(ctx) = eval.context_value() {
        let mut module = ctx.module_mut();
        if !module.signature.iter().any(|p| p.name == name) {
            module.signature.push(ParameterMetadata {
                name: name.to_owned(),
                type_value: m.typ,
                optional: m.optional,
                default_value: m.default,
                allowed_values: m.allowed_values,
                is_config: m.is_config,
                help: m.help,
                direction: m.direction,
                actual_value: Some(m.actual_value),
                declaration_span: site.span,
                declaration_call_stack: site.call_stack.clone(),
            });
        }
    }
}

pub(crate) fn io_declaration_site(eval: &Evaluator<'_, '_, '_>) -> DeclarationSite {
    if eval.call_stack_count() <= 2
        && let Some(loc) = eval.call_stack_top_location()
        && !is_io_wrapper_path(loc.file.filename())
    {
        return DeclarationSite {
            path: loc.file.filename().to_string(),
            span: Some(loc.resolve_span()),
            call_stack: CallStack::default(),
        };
    }
    let mut call_stack = eval.call_stack();
    call_stack.frames.retain(|f| {
        f.location
            .as_ref()
            .is_none_or(|loc| !is_io_wrapper_path(loc.file.filename()))
    });
    let loc = call_stack
        .frames
        .iter()
        .find_map(|f| f.location.clone())
        .or_else(|| {
            eval.call_stack_top_location()
                .filter(|l| !is_io_wrapper_path(l.file.filename()))
        });
    let path = loc
        .as_ref()
        .map(|l| l.file.filename().to_string())
        .unwrap_or_else(|| eval.source_path().unwrap_or_default());
    DeclarationSite {
        path,
        span: loc.map(|l| l.resolve_span()),
        call_stack,
    }
}

#[derive(Clone, Trace, ProvidesStaticType, NoSerialize, Allocative, Freeze)]
pub struct ModuleValue<'v> {
    path: ModulePath,
    source_path: String,
    inputs: SmallMap<String, Value<'v>>,
    properties: SmallMap<String, Value<'v>>,
    signature: Vec<ParameterMetadata<'v>>,
    introduced_nets: SmallMap<NetId, IntroducedNet>,
    net_name_to_id: SmallMap<String, NetId>,
    #[freeze(identity)]
    #[trace(unsafe_ignore)]
    #[allocative(skip)]
    positions: Arc<LazyPositions>,
    moved_directives: SmallMap<String, (String, bool)>,
    children: Vec<Value<'v>>,
    component_modifiers: Vec<Value<'v>>,
    parent_component_modifiers: Vec<Value<'v>>,
    #[freeze(identity)]
    #[allocative(skip)]
    pub(crate) call_site: Option<(String, ResolvedSpan)>,
}

starlark_complex_value!(pub ModuleValue);

#[starlark_value(type = "Module", methods = module_methods)]
impl<'v> StarlarkValue<'v> for ModuleValue<'v> {
    #[allow(non_snake_case)]
    #[starlark(constructor)]
    fn Module(
        #[starlark(require = pos)] path: Value<'v>,
        #[starlark(kwargs)] _kwargs: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<ModuleLoader> {
        let path = path
            .unpack_str()
            .ok_or_else(|| err("Module path must be a string"))?;
        let parent = eval.eval_context().expect("expected eval context");
        let current_file = parent.get_source_path().ok_or_else(|| {
            err(format!(
                "Cannot resolve module path '{path}' without a current file context"
            ))
        })?;
        let canonical = parent.resolve_path_cached(path, current_file)?;
        if parent.config().load_chain.contains(&canonical) || canonical == current_file {
            return Err(err(format!(
                "cyclic load detected while loading `{}`",
                canonical.display()
            )));
        }
        if parent.file_provider().is_directory(&canonical) {
            return Err(err("Directory load syntax is no longer supported"));
        }

        let name = canonical
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let mut child_path = parent.module_path().clone();
        child_path.push(&name);
        let lazy_config = parent
            .config()
            .child_for_load(child_path, canonical.clone());
        let caller_span = eval.call_stack_top_location().map(|loc| loc.resolve_span());
        Ok(ModuleLoader::new(
            name,
            canonical.to_string_lossy().into_owned(),
            lazy_config,
            parent.caches_weak(),
            path.to_owned(),
            current_file.to_path_buf(),
            caller_span,
            parent.introspection_warnings_weak(),
        ))
    }
}

#[starlark_module]
fn module_methods(methods: &mut MethodsBuilder) {
    fn nets<'v>(
        this: &ModuleValue<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let heap = eval.heap();
        let mut net_to_ports: HashMap<String, Vec<Value<'v>>> = HashMap::new();
        for (comp_path, comp_val) in eval.collect_components(this.path()) {
            if let Some(comp) = comp_val.downcast_ref::<FrozenComponentValue>() {
                for (pin, net_val) in comp.connections().iter() {
                    if let Some(net) = net_val.downcast_ref::<NetValue<'_>>() {
                        let pair = heap
                            .alloc((heap.alloc(comp_path.to_string()), heap.alloc(pin.as_str())));
                        net_to_ports
                            .entry(net.name().to_string())
                            .or_default()
                            .push(pair.to_value());
                    }
                }
            }
        }
        Ok(heap
            .alloc(AllocDict(
                net_to_ports
                    .into_iter()
                    .map(|(n, ps)| {
                        (
                            heap.alloc(n).to_value(),
                            heap.alloc(AllocList(ps)).to_value(),
                        )
                    })
                    .collect::<Vec<_>>(),
            ))
            .to_value())
    }

    fn components<'v>(
        this: &ModuleValue<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let heap = eval.heap();
        let base = this.path();
        Ok(heap
            .alloc(AllocDict(
                eval.collect_components(base)
                    .into_iter()
                    .map(|(p, v)| {
                        (
                            heap.alloc(p.to_rel_string(base).unwrap_or_default())
                                .to_value(),
                            v,
                        )
                    })
                    .collect::<Vec<_>>(),
            ))
            .to_value())
    }

    fn graph<'v>(
        this: ValueTyped<'v, ModuleValue<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let mut net_to_ports: HashMap<String, Vec<PortPath>> = HashMap::new();
        let mut component_pins: HashMap<ModulePath, Vec<String>> = HashMap::new();
        for (comp_path, comp_val) in eval.collect_components(this.path()) {
            if let Some(comp) = comp_val.downcast_ref::<FrozenComponentValue>() {
                let mut pins = Vec::new();
                for (pin, net_val) in comp.connections().iter() {
                    if let Some(net) = net_val.downcast_ref::<NetValue<'_>>() {
                        pins.push(pin.clone());
                        net_to_ports
                            .entry(net.name().to_string())
                            .or_default()
                            .push(PortPath::new(comp_path.clone(), pin.clone()));
                    }
                }
                if !pins.is_empty() {
                    component_pins.insert(comp_path, pins);
                }
            }
        }
        let mut public_nets = HashSet::new();
        for param in this.signature().iter().filter(|p| !p.is_config) {
            if let Some(actual) = param.actual_value {
                public_nets.extend(ModuleValue::extract_nets_from_value(actual));
            }
        }
        let graph = CircuitGraph::new(net_to_ports, component_pins, public_nets)
            .map_err(|e| err(format!("Failed to create circuit graph: {e}")))?;
        Ok(eval
            .heap()
            .alloc(ModuleGraphValue {
                module: this.to_value(),
                graph: Arc::new(graph),
            })
            .to_value())
    }
}

impl<'v> fmt::Display for ModuleValue<'v> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Module({})", self.path)
    }
}

impl<'v> fmt::Debug for ModuleValue<'v> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("Module");
        debug
            .field("path", &self.path)
            .field("source", &self.source_path);
        if !self.properties.is_empty() {
            let props: BTreeMap<_, _> = self
                .properties
                .iter()
                .map(|(k, v)| (k.as_str(), format!("{v:?}")))
                .collect();
            debug.field("properties", &props);
        }
        if !self.children.is_empty() {
            debug.field("children", &self.children);
        }
        debug.finish()
    }
}

impl<'v> ModuleValue<'v> {
    pub fn new(path: ModulePath, source_path: &Path, positions: Arc<LazyPositions>) -> Self {
        Self {
            path,
            source_path: source_path.to_string_lossy().into_owned(),
            inputs: SmallMap::new(),
            properties: SmallMap::new(),
            signature: Vec::new(),
            introduced_nets: SmallMap::new(),
            net_name_to_id: SmallMap::new(),
            positions,
            moved_directives: SmallMap::new(),
            children: Vec::new(),
            component_modifiers: Vec::new(),
            parent_component_modifiers: Vec::new(),
            call_site: None,
        }
    }

    pub(crate) fn add_property(&mut self, name: String, value: Value<'v>) {
        self.properties.insert(name, value);
    }
    pub(crate) fn add_input(&mut self, name: String, value: Value<'v>) {
        self.inputs.insert(name, value);
    }
    pub fn source_path(&self) -> &str {
        &self.source_path
    }
    pub fn positions(&self) -> &PositionMap {
        self.positions.get()
    }
    pub fn path(&self) -> &ModulePath {
        &self.path
    }
    pub fn inputs(&self) -> &SmallMap<String, Value<'v>> {
        &self.inputs
    }
    pub fn properties(&self) -> &SmallMap<String, Value<'v>> {
        &self.properties
    }
    pub fn component_modifiers(&self) -> &Vec<Value<'v>> {
        &self.component_modifiers
    }
    pub fn parent_component_modifiers(&self) -> &Vec<Value<'v>> {
        &self.parent_component_modifiers
    }
    pub fn set_parent_component_modifiers(&mut self, modifiers: Vec<Value<'v>>) {
        self.parent_component_modifiers = modifiers;
    }
    pub fn signature(&self) -> &Vec<ParameterMetadata<'v>> {
        &self.signature
    }
    pub fn add_child(&mut self, child: Value<'v>) {
        self.children.push(child);
    }
    pub fn children(&self) -> &Vec<Value<'v>> {
        &self.children
    }
    pub fn introduced_nets(&self) -> &SmallMap<NetId, IntroducedNet> {
        &self.introduced_nets
    }
    pub fn add_moved_directive(&mut self, old: String, new: String, auto_generated: bool) {
        self.moved_directives.insert(old, (new, auto_generated));
    }
    pub fn moved_directives(&self) -> &SmallMap<String, (String, bool)> {
        &self.moved_directives
    }

    pub fn add_component_modifier(&mut self, modifier_fn: Value<'v>) {
        if !self
            .component_modifiers
            .iter()
            .any(|e| e.ptr_eq(modifier_fn))
        {
            self.component_modifiers.push(modifier_fn);
        }
    }

    pub fn collect_all_component_modifiers_as_values(&self) -> Vec<Value<'v>> {
        self.component_modifiers
            .iter()
            .chain(&self.parent_component_modifiers)
            .copied()
            .collect()
    }

    pub fn has_component(&self, name: &str) -> bool {
        self.children.iter().any(|c| {
            c.downcast_ref::<ComponentValue>()
                .is_some_and(|comp| comp.name() == name)
        })
    }

    pub fn electrical_checks(&self) -> impl Iterator<Item = &'v ElectricalCheck<'v>> + '_ {
        self.children
            .iter()
            .filter_map(|c| c.downcast_ref::<ElectricalCheck<'v>>())
    }
    pub fn components(&self) -> impl Iterator<Item = &'v FrozenComponentValue<'v>> + '_ {
        self.children
            .iter()
            .filter_map(|c| c.downcast_ref::<FrozenComponentValue<'v>>())
    }
    pub fn testbenches(&self) -> impl Iterator<Item = &'v TestBenchValue<'v>> + '_ {
        self.children
            .iter()
            .filter_map(|c| c.downcast_ref::<TestBenchValue<'v>>())
    }

    fn record_net_name(
        &mut self,
        id: NetId,
        base_name: &str,
        assignment_inferable: bool,
        kind: &str,
    ) -> anyhow::Result<()> {
        if !net_kind_requires_name(kind) || assignment_inferable {
            return Ok(());
        }
        if base_name.trim().is_empty() {
            anyhow::bail!("Net is unnamed");
        }
        if let Some(&existing_id) = self.net_name_to_id.get(base_name)
            && existing_id != id
        {
            anyhow::bail!("Duplicate net name: {base_name}");
        }
        self.net_name_to_id.insert(base_name.to_string(), id);
        Ok(())
    }

    fn registration_name(base_name: &str, assignment_inferable: bool) -> IntroducedNetName {
        if assignment_inferable {
            IntroducedNetName::PendingInference(base_name.to_string())
        } else if base_name.trim().is_empty() {
            IntroducedNetName::Unnamed
        } else {
            IntroducedNetName::Named(base_name.to_string())
        }
    }

    pub fn register_net(
        &mut self,
        id: NetId,
        local_name: String,
        assignment_inferable: bool,
        kind: String,
    ) -> anyhow::Result<String> {
        let kind = if let Some(existing) = self.introduced_nets.get(&id) {
            if !assignment_inferable && local_name.trim().is_empty() {
                return Ok(existing.name.as_str().to_string());
            }
            existing.kind.clone()
        } else {
            kind
        };
        self.record_net_name(id, &local_name, assignment_inferable, &kind)?;
        let name = Self::registration_name(&local_name, assignment_inferable);
        self.introduced_nets
            .insert(id, IntroducedNet { name, kind });
        Ok(local_name)
    }

    pub fn infer_net_name(&mut self, id: NetId, inferred_name: String) -> anyhow::Result<String> {
        let Some(existing) = self.introduced_nets.get(&id).cloned() else {
            return Ok(inferred_name);
        };
        if !existing.name.is_pending_inference() {
            return Ok(existing.name.as_str().to_string());
        }
        self.record_net_name(id, &inferred_name, false, &existing.kind)?;
        self.introduced_nets.insert(
            id,
            IntroducedNet {
                name: IntroducedNetName::Named(inferred_name.clone()),
                kind: existing.kind,
            },
        );
        Ok(inferred_name)
    }

    pub fn extract_nets_from_value(value: Value<'_>) -> HashSet<String> {
        let mut nets = HashSet::new();
        if let Some(net) = value.downcast_ref::<NetValue>() {
            nets.insert(net.name().to_string());
        } else if let Some(iface) = value.downcast_ref::<InterfaceValue>() {
            for v in iface.fields().values() {
                nets.extend(Self::extract_nets_from_value(*v));
            }
        }
        nets
    }

    pub fn unregister_net(&mut self, id: NetId) {
        if let Some(info) = self.introduced_nets.shift_remove(&id)
            && let Some(name) = info.name.named()
        {
            self.net_name_to_id.shift_remove(name);
        }
    }
}

struct LazyModuleState {
    config: EvalContextConfig,
    caches: Weak<EvalCaches>,
    load_spec: String,
    caller_path: PathBuf,
    caller_span: Option<ResolvedSpan>,
    parent_warnings: Weak<Mutex<Vec<Diagnostic>>>,
    frozen: OnceLock<Option<FrozenModule>>,
}

#[derive(Clone, Trace, ProvidesStaticType, NoSerialize, Allocative, Freeze)]
pub struct ModuleLoader {
    pub name: String,
    pub source_path: String,
    #[freeze(identity)]
    #[trace(unsafe_ignore)]
    #[allocative(skip)]
    lazy: Arc<LazyModuleState>,
}

impl fmt::Debug for ModuleLoader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModuleLoader")
            .field("name", &self.name)
            .field("source_path", &self.source_path)
            .finish()
    }
}

impl ModuleLoader {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        name: String,
        source_path: String,
        config: EvalContextConfig,
        caches: Weak<EvalCaches>,
        load_spec: String,
        caller_path: PathBuf,
        caller_span: Option<ResolvedSpan>,
        parent_warnings: Weak<Mutex<Vec<Diagnostic>>>,
    ) -> Self {
        Self {
            name,
            source_path,
            lazy: Arc::new(LazyModuleState {
                config,
                caches,
                load_spec,
                caller_path,
                caller_span,
                parent_warnings,
                frozen: OnceLock::new(),
            }),
        }
    }

    pub fn frozen_module(&self) -> Option<&FrozenModule> {
        self.lazy
            .frozen
            .get_or_init(|| {
                let caches = self.lazy.caches.upgrade().unwrap_or_default();
                let ctx = EvalContext::from_caches_and_config(caches, self.lazy.config.clone());
                let (module, warnings) =
                    ctx.eval_for_introspection(self.lazy.config.source_path.as_deref()?)?;
                if !warnings.is_empty()
                    && let Some(sink) = self.lazy.parent_warnings.upgrade()
                    && let Ok(mut out) = sink.lock()
                {
                    for diag in warnings {
                        out.push(
                            Diagnostic::new(
                                format!("Warning from `{}`", self.lazy.load_spec),
                                diag.severity,
                                &self.lazy.caller_path,
                            )
                            .with_span(self.lazy.caller_span)
                            .with_child(Some(Box::new(diag))),
                        );
                    }
                }
                Some(module)
            })
            .as_ref()
    }

    pub fn params(&self) -> Vec<String> {
        let mut params = vec!["name".to_string(), "properties".to_string()];
        if let Some(frozen) = self.frozen_module() {
            params.extend(
                frozen_context(frozen)
                    .module
                    .signature()
                    .iter()
                    .map(|p| p.name.clone()),
            );
        }
        params
    }
}

starlark_simple_value!(ModuleLoader);

impl fmt::Display for ModuleLoader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<ModuleLoader {}>", self.name)
    }
}

#[starlark_value(type = "ModuleLoader")]
impl<'v> StarlarkValue<'v> for ModuleLoader {
    fn invoke(
        this: &Self,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let _span = tracing::info_span!("module_instantiate", module = %this.name).entered();
        let heap = eval.heap();
        if args.positions(heap)?.next().is_some() {
            return Err(err("ModuleLoader only supports named arguments"));
        }

        let mut parent_values = SmallMap::new();
        let mut provided_names = HashSet::new();
        let mut override_name = None;
        let mut properties_override: Option<SmallMap<String, Value<'v>>> = None;
        let mut dnp = None;
        let mut schematic = None;

        for (arg_name, value) in args.names_map()? {
            match arg_name.as_str() {
                "name" => {
                    let s = value
                        .unpack_str()
                        .ok_or_else(|| err("name parameter must be a string"))?
                        .to_string();
                    validate_identifier_name(&s, "Module name")?;
                    override_name = Some(s);
                }
                "properties" => {
                    let dict = StarlarkDict::from_value(value)
                        .ok_or_else(|| err("properties parameter must be a dict"))?;
                    let mut map = SmallMap::new();
                    for (k, v) in dict.entries() {
                        let ks = k
                            .unpack_str()
                            .ok_or_else(|| err("property keys must be strings"))?;
                        map.insert(ks.to_string(), v);
                    }
                    properties_override = Some(map);
                }
                "dnp" => {
                    dnp = Some(
                        value
                            .unpack_bool()
                            .ok_or_else(|| err("dnp parameter must be a bool"))?,
                    );
                }
                "schematic" => {
                    let s = value.unpack_str().ok_or_else(|| {
                        err("schematic parameter must be a string (\"collapse\" or \"embed\")")
                    })?;
                    if !matches!(s, "collapse" | "embed") {
                        return Err(err(format!(
                            "schematic parameter must be \"collapse\" or \"embed\", got {s:?}"
                        )));
                    }
                    schematic = Some(s);
                }
                other => {
                    provided_names.insert(other.to_string());
                    parent_values.insert(other.to_string(), value);
                }
            }
        }

        if let Some(dnp) = dnp {
            properties_override
                .get_or_insert_with(SmallMap::new)
                .insert("dnp".to_string(), heap.alloc(dnp).to_value());
        }
        if let Some(mode) = schematic {
            let props = properties_override.get_or_insert_with(SmallMap::new);
            props.shift_remove("collapse");
            props.shift_remove("embed");
            props.insert(mode.to_string(), heap.alloc(true).to_value());
        }

        let final_name = override_name.unwrap_or_else(|| {
            let msg = format!(
                "Missing required argument `name` when instantiating module {}",
                this.name
            );
            let mut diag = match eval.call_stack_top_location() {
                Some(loc) => {
                    let mut d = EvalMessage::from_any_error(Path::new(loc.filename()), &msg);
                    d.span = Some(loc.resolve_span());
                    d
                }
                None => EvalMessage::from_any_error(Path::new(&this.source_path), &msg),
            };
            let _ = &mut diag;
            eval.add_diagnostic(diag);
            this.name.clone()
        });

        let context = eval
            .context_value()
            .ok_or_else(|| err("unexpected context - ContextValue not found"))?;
        let call_site = eval
            .call_stack_top_location()
            .expect("Module instantiation requires a call site");

        let parent_module = context.module();
        let parent_dnp = parent_module
            .properties()
            .get("dnp")
            .and_then(|v| v.unpack_bool())
            .unwrap_or(false);
        let child_dnp = properties_override
            .as_ref()
            .and_then(|m| m.get("dnp"))
            .and_then(|v| v.unpack_bool())
            .unwrap_or(false);
        if parent_dnp || child_dnp {
            properties_override
                .get_or_insert_with(SmallMap::new)
                .insert("dnp".to_string(), heap.alloc(true).to_value());
        }
        let component_modifiers = parent_module.collect_all_component_modifiers_as_values();
        drop(parent_module);

        context.enqueue_child(PendingChild {
            info: PendingChildInfo {
                loader: this.clone(),
                final_name,
                provided_names: provided_names.into_iter().collect(),
                call_site_path: call_site.filename().to_string(),
                call_site_span: call_site.resolve_span(),
                call_stack: eval.call_stack(),
            },
            inputs: parent_values,
            properties: properties_override,
            component_modifiers,
        });
        Ok(Value::new_none())
    }

    fn eval_type(_this: &Self) -> Option<starlark::typing::Ty> {
        Some(<ModuleLoader as StarlarkValue>::get_type_starlark_repr())
    }

    fn get_attr(this: &Self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        if attr.starts_with("__") {
            return None;
        }
        this.frozen_module()?
            .get_option(attr)
            .ok()
            .flatten()
            .map(|owned| owned.add_to_heap(heap))
    }
}

pub(crate) fn default_for_type<'v>(
    eval: &mut Evaluator<'v, '_, '_>,
    typ: Value<'v>,
) -> anyhow::Result<Value<'v>> {
    let heap = eval.heap();
    if typ.downcast_ref::<EnumType>().is_some() {
        return typ
            .at(heap.alloc(0i32).to_value(), heap)
            .map_err(|_| anyhow!("EnumType provided to config/io() has no variants"));
    }
    if TypeType::unpack_value_opt(typ).is_some() {
        match typ.to_string().as_str() {
            "str" => return Ok(heap.alloc("").to_value()),
            "int" => return Ok(heap.alloc(0i32).to_value()),
            "float" => return Ok(heap.alloc(StarlarkFloat(0.0)).to_value()),
            _ => {}
        }
    }
    if typ.downcast_ref::<PhysicalValueType>().is_some() {
        return eval
            .eval_function(typ, &[heap.alloc(0i32).to_value()], &[])
            .map_err(|e| anyhow!("{e}"));
    }
    if typ
        .check_callable_with([], [], None, None, &starlark::typing::Ty::any())
        .is_ok()
    {
        return typ
            .invoke(&Arguments::default(), eval)
            .map_err(|e| anyhow!("{e}"));
    }
    match typ.get_type() {
        "NetType" => Ok(heap
            .alloc(NetValue::new(
                generate_net_id(),
                String::new(),
                SmallMap::new(),
            ))
            .to_value()),
        "InterfaceFactory" => typ
            .invoke(&Arguments::default(), eval)
            .map_err(|e| anyhow!("{e}")),
        other => Err(anyhow!(
            "config/io() only accepts Net, Interface, Enum, str, int, or float types, got {other}"
        )),
    }
}

pub(crate) fn find_moved_span(
    source_path: &str,
    target_old_path: &str,
    target_new_path: &str,
    highlight_new_path: bool,
) -> Option<ResolvedSpan> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let content = fs::read_to_string(source_path).ok()?;
    let re = RE
        .get_or_init(|| Regex::new(r#"(?s)moved\s*\(\s*"([^"]+)"\s*,\s*"([^"]+)"\s*\)"#).unwrap());
    let span_range = re.captures_iter(&content).find_map(|caps| {
        (&caps[1] == target_old_path && &caps[2] == target_new_path).then(|| {
            let m = caps.get(if highlight_new_path { 2 } else { 1 }).unwrap();
            Span::new(
                Pos::new((m.start() - 1) as u32),
                Pos::new((m.end() + 1) as u32),
            )
        })
    })?;
    Some(
        CodeMap::new(source_path.to_string(), content)
            .file_span(span_range)
            .resolve_span(),
    )
}

fn validate_type<'v>(
    name: &str,
    value: Value<'v>,
    typ: Value<'v>,
    heap: Heap<'v>,
) -> anyhow::Result<()> {
    if typ.downcast_ref::<EnumType>().is_some() && value.downcast_ref::<EnumValue>().is_some() {
        return Ok(());
    }
    if let Some(expected) = typ.downcast_ref::<NetType>().map(|nt| &nt.type_name)
        && let Some(matches) = net_matches_type_name(value, expected)
    {
        if matches {
            return Ok(());
        }
        let actual = net_type_name_from_value(value).expect("net match implies a net value");
        anyhow::bail!("Input '{name}' has wrong net type: expected {expected}, got {actual}");
    }
    if typ.downcast_ref::<InterfaceFactory>().is_some()
        && value.downcast_ref::<InterfaceValue>().is_some()
    {
        return Ok(());
    }
    if TypeType::unpack_value_opt(typ).is_some() {
        if TypeCompiled::new(typ, heap)?.matches(value) {
            return Ok(());
        }
        let rendered = format!("{value}").replace("FrozenValue(", "Value(");
        anyhow::bail!(
            "Input '{name}' (type) has wrong type for this placeholder: expected {typ}, got {rendered}"
        );
    }
    match typ.get_type() {
        "str" | "string" | "String" if value.unpack_str().is_some() => return Ok(()),
        "int" | "Int" if value.unpack_i32().is_some() => return Ok(()),
        "float" | "Float" if value.downcast_ref::<StarlarkFloat>().is_some() => return Ok(()),
        _ => {}
    }
    let rendered = format!("{value}").replace("FrozenValue(", "Value(");
    anyhow::bail!(
        "Input '{name}' has wrong type for this placeholder: expected {typ}, got {rendered}"
    )
}

pub(crate) fn validate_or_convert<'v>(
    name: &str,
    value: Value<'v>,
    typ: Value<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Value<'v>> {
    if validate_type(name, value, typ, eval.heap()).is_ok() {
        return Ok(value);
    }
    if let Some(converted) = try_implicit_type_conversion(value, typ, eval)? {
        validate_type(name, converted, typ, eval.heap())?;
        return Ok(converted);
    }
    validate_type(name, value, typ, eval.heap())?;
    unreachable!()
}

pub(crate) fn normalize_allowed_values<'v>(
    name: &str,
    typ: Value<'v>,
    allowed: Option<Value<'v>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Option<Vec<Value<'v>>>> {
    let Some(allowed) = allowed else {
        return Ok(None);
    };
    let supported = typ.downcast_ref::<EnumType>().is_some()
        || typ.downcast_ref::<PhysicalValueType>().is_some()
        || matches!(
            typ.to_string().as_str(),
            "str" | "string" | "String" | "int" | "Int" | "float" | "Float" | "bool" | "Bool"
        );
    if !supported {
        anyhow::bail!(
            "config `{name}` uses unsupported type for `allowed`: expected str, int, float, bool, enum, or physical value type"
        );
    }

    let candidates: Vec<Value<'v>> = if let Some(list) = StarlarkList::from_value(allowed) {
        list.values().collect()
    } else if let Some(tuple) = StarlarkTuple::from_value(allowed) {
        tuple.values().collect()
    } else if let Some(dict) = StarlarkDict::from_value(allowed) {
        dict.entries().map(|(k, _)| k).collect()
    } else {
        anyhow::bail!("config `{name}` expects `allowed` to be a list, tuple, or dict");
    };

    let mut normalized = Vec::with_capacity(candidates.len());
    let mut seen = HashSet::new();
    for candidate in candidates {
        let value = validate_or_convert(name, candidate, typ, eval)?;
        let key = value.to_repr();
        if !seen.insert(key.clone()) {
            anyhow::bail!("duplicate allowed value for config `{name}`: {key}");
        }
        normalized.push(value);
    }
    if normalized.is_empty() {
        anyhow::bail!("config `{name}` expects `allowed` to be non-empty");
    }
    Ok(Some(normalized))
}

pub(crate) fn validate_allowed_config_value<'v>(
    name: &str,
    value: Value<'v>,
    allowed_values: Option<&[Value<'v>]>,
) -> anyhow::Result<()> {
    let Some(allowed_values) = allowed_values else {
        return Ok(());
    };
    let got = value.to_repr();
    let expected: Vec<_> = allowed_values.iter().copied().map(Value::to_repr).collect();
    if expected.iter().any(|a| a == &got) {
        return Ok(());
    }
    anyhow::bail!(
        "invalid value for config `{name}`: got {got}; expected one of {}",
        expected.join(", ")
    )
}

pub(crate) fn normalize_config_default<'v>(
    name: &str,
    default: Option<Value<'v>>,
    typ: Value<'v>,
    allowed_values: Option<&[Value<'v>]>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Option<Value<'v>>> {
    let Some(default) = default else {
        return Ok(None);
    };
    let default = validate_or_convert(name, default, typ, eval)?;
    validate_allowed_config_value(name, default, allowed_values)?;
    Ok(Some(default))
}

pub(crate) fn io_generated_default<'v>(
    eval: &mut Evaluator<'v, '_, '_>,
    typ: Value<'v>,
    name: &str,
    for_metadata_only: bool,
) -> starlark::Result<Value<'v>> {
    match typ.get_type() {
        "NetType" => {
            instantiate_generated_net(typ, name.to_owned(), !for_metadata_only, false, eval)
        }
        "InterfaceFactory" => instantiate_interface(
            typ,
            &InstancePrefix::from_root(name),
            !for_metadata_only,
            eval.heap(),
            eval,
        ),
        _ => default_for_type(eval, typ).map_err(starlark::Error::from),
    }
}

pub(crate) fn run_checks<'v>(
    eval: &mut Evaluator<'v, '_, '_>,
    checks: Option<Value<'v>>,
    value: Value<'v>,
) -> starlark::Result<()> {
    let Some(checks) = checks else {
        return Ok(());
    };
    if let Some(list) = StarlarkList::from_value(checks) {
        for check_fn in list.values() {
            eval.eval_function(check_fn, &[value], &[])?;
        }
    } else {
        eval.eval_function(checks, &[value], &[])?;
    }
    Ok(())
}

pub(crate) const LEGACY_MODULE_DNP_KEYS: &[&str] =
    &["do_not_populate", "Do_not_populate", "DNP", "dnp"];

fn warn_deprecated(eval: &Evaluator<'_, '_, '_>, kind: &str, message: &str) {
    let site = current_declaration_site(eval);
    eval.add_diagnostic(
        Diagnostic::categorized(&site.path, message, kind, EvalSeverity::Warning)
            .with_span(site.span)
            .with_call_stack(Some(eval.call_stack())),
    );
}

pub(crate) fn warn_legacy_module_dnp_add_property(eval: &Evaluator<'_, '_, '_>, key: &str) {
    if LEGACY_MODULE_DNP_KEYS.contains(&key) {
        warn_deprecated(
            eval,
            "deprecated.module_property",
            &format!(
                "`add_property(\"{key}\", ...)` is deprecated; pass `dnp=True` to Module() instead"
            ),
        );
    }
}

pub fn module_globals(builder: &mut GlobalsBuilder) {
    builder.type_symbol::<ModuleValue>();
    module_global_fns(builder);
}

#[starlark_module]
fn module_global_fns(builder: &mut GlobalsBuilder) {
    fn config<'v>(
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        invoke_config(args, eval)
    }

    fn moved<'v>(
        #[starlark(require = pos)] old_path: &str,
        #[starlark(require = pos)] new_path: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        warn_deprecated(
            eval,
            "deprecated.moved",
            "`moved()` is deprecated and will be removed in a future release",
        );
        if let Some(ctx) = eval.context_value() {
            ctx.add_moved_directive(old_path.to_owned(), new_path.to_owned(), false);
        }
        Ok(Value::new_none())
    }
}
