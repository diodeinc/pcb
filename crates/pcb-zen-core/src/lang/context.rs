#![allow(clippy::needless_lifetimes)]

use std::{cell::RefCell, fmt::Display, sync::Arc};

use allocative::Allocative;
use serde::Serialize;
use starlark::{
    any::ProvidesStaticType,
    codemap::{FileSpan, ResolvedSpan},
    collections::SmallMap,
    errors::EvalSeverity,
    eval::CallStack,
    values::{
        Freeze, FreezeResult, Freezer, StarlarkRepresentations, StarlarkType, StarlarkValue, Trace,
        Value, ValueTyped, starlark_value,
    },
};

use super::module::{LazyPositions, ModuleLoader, ModuleValue};
use super::net::NetId;
use crate::lang::eval::EvalContext;

/// The parts of a pending child that hold no Starlark values.
#[derive(Debug, Clone, Trace)]
pub(crate) struct PendingChildInfo {
    pub(crate) loader: ModuleLoader,
    pub(crate) final_name: String,
    pub(crate) provided_names: Vec<String>,
    pub(crate) call_site_path: String,
    pub(crate) call_site_span: ResolvedSpan,
    pub(crate) call_stack: CallStack,
}

#[derive(Debug, Trace, Freeze)]
pub(crate) struct PendingChild<'v> {
    #[freeze(identity)]
    pub(crate) info: PendingChildInfo,
    pub(crate) inputs: SmallMap<String, Value<'v>>,
    pub(crate) properties: Option<SmallMap<String, Value<'v>>>,
    pub(crate) component_modifiers: Vec<Value<'v>>,
}

pub(crate) type FrozenPendingChild<'v> = PendingChild<'v>;

#[derive(Debug, Trace, ProvidesStaticType, Allocative, Serialize)]
#[repr(C)]
pub struct ContextValue<'v> {
    module: RefCell<ModuleValue<'v>>,
    strict_io_config: bool,
    missing_inputs: RefCell<Vec<String>>,
    #[allocative(skip)]
    diagnostics: RefCell<Vec<crate::Diagnostic>>,
    #[allocative(skip)]
    #[serde(skip)]
    pending_children: RefCell<Vec<PendingChild<'v>>>,
}

#[derive(Debug, Trace, ProvidesStaticType, Allocative, Serialize)]
#[repr(C)]
pub struct FrozenContextValue<'v> {
    pub(crate) module: ModuleValue<'v>,
    pub(crate) strict_io_config: bool,
    #[allocative(skip)]
    pub(crate) diagnostics: Vec<crate::Diagnostic>,
    #[serde(skip)]
    #[allocative(skip)]
    pub(crate) pending_children: Vec<FrozenPendingChild<'v>>,
}

impl<'v> Freeze<'v> for ContextValue<'v> {
    type Frozen<'fv> = FrozenContextValue<'fv>;

    fn freeze<'fv>(self, freezer: &Freezer<'v, 'fv>) -> FreezeResult<FrozenContextValue<'fv>> {
        Ok(FrozenContextValue {
            module: self.module.freeze(freezer)?,
            strict_io_config: self.strict_io_config,
            diagnostics: self.diagnostics.into_inner(),
            pending_children: self.pending_children.into_inner().freeze(freezer)?,
        })
    }
}

impl Display for ContextValue<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ContextValue")
    }
}

impl Display for FrozenContextValue<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FrozenContextValue")
    }
}

#[derive(Debug, Clone, Copy, StarlarkRepresentations)]
pub enum ContextView<'v> {
    Mutable(ValueTyped<'v, ContextValue<'v>>),
    Frozen(ValueTyped<'v, FrozenContextValue<'v>>),
}

#[starlark_value(type = "ContextValue")]
impl<'v> StarlarkType<'v> for ContextView<'v> {}

#[starlark_value(alloc = complex)]
impl<'v> StarlarkValue<'v> for ContextValue<'v> {
    type Type = ContextView<'v>;
}

#[starlark_value(alloc = frozen)]
impl<'v> StarlarkValue<'v> for FrozenContextValue<'v> {
    type Type = ContextView<'v>;
}

impl FrozenContextValue<'_> {
    pub(crate) fn diagnostics(&self) -> &Vec<crate::Diagnostic> {
        &self.diagnostics
    }
}

impl<'v> ContextValue<'v> {
    pub fn from_context(context: &EvalContext) -> Self {
        let source_path = context
            .source_path()
            .expect("source_path not set on Context");
        let positions = if let Some(contents) = context.config().contents.as_deref() {
            LazyPositions::from_source(contents)
        } else {
            context
                .file_provider()
                .read_file(source_path)
                .ok()
                .map(|content| LazyPositions::from_source(&content))
                .unwrap_or_default()
        };
        Self::from_context_with_positions(context, Arc::new(positions))
    }

    pub(crate) fn from_context_with_positions(
        context: &EvalContext,
        positions: Arc<LazyPositions>,
    ) -> Self {
        let source_path = context
            .source_path()
            .expect("source_path not set on Context");
        Self {
            module: RefCell::new(ModuleValue::new(
                context.module_path().clone(),
                source_path,
                positions,
            )),
            strict_io_config: context.strict_io_config(),
            missing_inputs: RefCell::new(Vec::new()),
            diagnostics: RefCell::new(Vec::new()),
            pending_children: RefCell::new(Vec::new()),
        }
    }

    pub(crate) fn strict_io_config(&self) -> bool {
        self.strict_io_config
    }

    pub(crate) fn add_property(&self, name: String, value: Value<'v>) {
        self.module.borrow_mut().add_property(name, value);
    }

    pub(crate) fn add_moved_directive(
        &self,
        old_path: String,
        new_path: String,
        auto_generated: bool,
    ) {
        self.module
            .borrow_mut()
            .add_moved_directive(old_path, new_path, auto_generated);
    }

    pub(crate) fn add_missing_input(&self, name: String) {
        self.missing_inputs.borrow_mut().push(name);
    }

    pub(crate) fn add_diagnostic<D: Into<crate::Diagnostic>>(&self, diag: D) {
        self.diagnostics.borrow_mut().push(diag.into());
    }

    pub(crate) fn find_existing_child_name(&self, name: &str) -> Option<&'static str> {
        if self
            .pending_children
            .borrow()
            .iter()
            .any(|c| c.info.final_name == name)
        {
            Some("module")
        } else if self.module.borrow().has_component(name) {
            Some("component")
        } else {
            None
        }
    }

    pub(crate) fn error_duplicate_child_name(
        &self,
        name: &str,
        existing_type: &str,
        path: &str,
        span: Option<ResolvedSpan>,
        call_stack: Option<CallStack>,
    ) {
        let body = format!(
            "Duplicate child name '{name}': a {existing_type} with this name already exists."
        );
        self.add_diagnostic(
            crate::Diagnostic::categorized(
                path,
                &body,
                "module.duplicate_child_name",
                EvalSeverity::Error,
            )
            .with_span(span)
            .with_call_stack(call_stack),
        );
    }

    pub(crate) fn enqueue_child(&self, child: PendingChild<'v>) {
        if let Some(existing_type) = self.find_existing_child_name(&child.info.final_name) {
            self.error_duplicate_child_name(
                &child.info.final_name,
                existing_type,
                &child.info.call_site_path,
                Some(child.info.call_site_span),
                Some(child.info.call_stack.clone()),
            );
        }
        self.pending_children.borrow_mut().push(child);
    }

    pub(crate) fn add_child(
        &self,
        name: Option<&str>,
        child: Value<'v>,
        call_site: Option<&FileSpan>,
    ) {
        if let Some(child_name) = name
            && let Some(existing_type) = self.find_existing_child_name(child_name)
        {
            let (path, span) = match call_site {
                Some(site) => (site.filename().to_owned(), Some(site.resolve_span())),
                None => (self.source_path(), None),
            };
            self.error_duplicate_child_name(child_name, existing_type, &path, span, None);
        }
        self.module.borrow_mut().add_child(child);
    }

    pub(crate) fn pending_children_mut(&self) -> std::cell::RefMut<'_, Vec<PendingChild<'v>>> {
        self.pending_children.borrow_mut()
    }

    pub fn source_path(&self) -> String {
        self.module.borrow().source_path().to_owned()
    }

    pub(crate) fn module(&self) -> std::cell::Ref<'_, ModuleValue<'v>> {
        self.module.borrow()
    }

    pub(crate) fn module_mut(&self) -> std::cell::RefMut<'_, ModuleValue<'v>> {
        self.module.borrow_mut()
    }

    pub(crate) fn register_net(
        &self,
        id: NetId,
        local_name: &str,
        assignment_inferable: bool,
        kind: &str,
    ) -> anyhow::Result<String> {
        self.module.borrow_mut().register_net(
            id,
            local_name.to_string(),
            assignment_inferable,
            kind.to_string(),
        )
    }

    pub(crate) fn infer_net_name(&self, id: NetId, inferred_name: &str) -> anyhow::Result<String> {
        self.module
            .borrow_mut()
            .infer_net_name(id, inferred_name.to_string())
    }

    pub(crate) fn unregister_net(&self, id: NetId) {
        self.module.borrow_mut().unregister_net(id)
    }
}
