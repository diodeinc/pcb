//! Sheets that place several Zener module instances.
//!
//! A sheet with a `Path` field places the module that path names, and the
//! child page's managed paths and local net names are relative to it. When
//! one page is placed for several modules, reconciliation expands it into one
//! virtual page per instance with absolute paths, runs the ordinary flat
//! reconciliation, and folds the result back: instances whose pages are
//! still equal share one file, and an instance that diverged moves to a page
//! of its own until it matches again. See ../DESIGN.md.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};

use crate::{
    LabelKind, SchDocument, SchItem, SchPage, SymbolField, SymbolInstance, SymbolSlotKey,
    analysis::SchematicIssueKey,
    connectivity::{
        ConnectivityItemRef, SymbolLocation,
        kicad::{PageInstance, join_module_path, page_instances},
    },
    deterministic_uuid, hierarchy,
    kicad::item_to_sexpr,
    model::{Paper, SheetInstance, SymbolLibrary},
};

const NET_FIELD: &str = "pcb:net";

/// The page UUID of an instance split from a shared page. It is the only
/// evidence that a page may merge back into the page it was split from.
pub(crate) fn split_page_id(shared_page_id: &str, module_path: &str) -> String {
    deterministic_uuid(format!("pcb:split-page:{shared_page_id}:{module_path}"))
}

/// One instance of a module page, flattened to its own page.
#[derive(Debug, Clone)]
struct VirtualPage {
    id: String,
    /// Normalized project-relative file name; never written to disk.
    file_name: String,
    /// The file page this instance comes from in the original document.
    real_page: String,
    /// The sheet instance path, `<root>/<sheet>/...`.
    instance: String,
    module_path: String,
    /// The module of the page instance containing this instance's sheet.
    parent_module_path: String,
}

/// How [`expand`] flattened a document, to translate and fold its result.
pub(crate) struct Expansion {
    original: SchDocument,
    pages: Vec<VirtualPage>,
    /// Managed symbol UUIDs on virtual pages, keyed by (virtual page, virtual
    /// symbol), mapped to the symbol's UUID in the original document.
    symbol_ids: BTreeMap<(String, String), String>,
}

impl Expansion {
    /// The page to place new symbols on for `page_id`: on a shared page, the
    /// instance whose module contains every component path.
    pub(crate) fn placement_page(&self, page_id: &str, component_paths: &[&str]) -> Result<String> {
        let mut instances = self
            .pages
            .iter()
            .filter(|page| page.real_page == page_id)
            .peekable();
        if instances.peek().is_none() {
            return Ok(page_id.to_string());
        }
        instances
            .find(|page| {
                component_paths
                    .iter()
                    .all(|path| relative_to(&page.module_path, path).is_some())
            })
            .map(|page| page.id.clone())
            .with_context(|| {
                format!(
                    "placement page '{page_id}' is shared by modules that do not contain every selected symbol"
                )
            })
    }

    fn real_page_id<'a>(&'a self, page_id: &'a str) -> &'a str {
        self.pages
            .iter()
            .find(|page| page.id == page_id)
            .map_or(page_id, |page| page.real_page.as_str())
    }

    fn real_item_id<'a>(&'a self, page_id: &str, id: &'a str) -> &'a str {
        self.symbol_ids
            .get(&(page_id.to_string(), id.to_string()))
            .map_or(id, String::as_str)
    }

    fn real_location(&self, location: &SymbolLocation) -> SymbolLocation {
        SymbolLocation {
            page_id: self.real_page_id(&location.page_id).to_string(),
            symbol_id: self
                .real_item_id(&location.page_id, &location.symbol_id)
                .to_string(),
        }
    }

    fn real_item(&self, item: &ConnectivityItemRef) -> ConnectivityItemRef {
        let page = |page_id: &String| self.real_page_id(page_id).to_string();
        match item {
            ConnectivityItemRef::Symbol { page_id, id } => ConnectivityItemRef::Symbol {
                page_id: page(page_id),
                id: self.real_item_id(page_id, id).to_string(),
            },
            ConnectivityItemRef::Wire { page_id, id } => ConnectivityItemRef::Wire {
                page_id: page(page_id),
                id: id.clone(),
            },
            ConnectivityItemRef::Junction { page_id, id } => ConnectivityItemRef::Junction {
                page_id: page(page_id),
                id: id.clone(),
            },
            ConnectivityItemRef::NoConnect { page_id, id } => ConnectivityItemRef::NoConnect {
                page_id: page(page_id),
                id: id.clone(),
            },
            ConnectivityItemRef::Label { page_id, id } => ConnectivityItemRef::Label {
                page_id: page(page_id),
                id: id.clone(),
            },
            ConnectivityItemRef::SheetPin {
                page_id,
                sheet_id,
                pin_id,
            } => ConnectivityItemRef::SheetPin {
                page_id: page(page_id),
                sheet_id: sheet_id.clone(),
                pin_id: pin_id.clone(),
            },
        }
    }

    /// The key an issue of the expanded document has in the original one.
    /// Issues on every instance of a shared item map to that one item.
    pub(crate) fn real_issue_key(&self, key: &SchematicIssueKey) -> SchematicIssueKey {
        let items = |items: &BTreeSet<ConnectivityItemRef>| {
            items
                .iter()
                .map(|item| self.real_item(item))
                .collect::<BTreeSet<_>>()
        };
        match key {
            SchematicIssueKey::MissingSheet { page_id, sheet_id } => {
                SchematicIssueKey::MissingSheet {
                    page_id: self.real_page_id(page_id).to_string(),
                    sheet_id: sheet_id.clone(),
                }
            }
            SchematicIssueKey::UnboundSymbol(location) => {
                SchematicIssueKey::UnboundSymbol(self.real_location(location))
            }
            SchematicIssueKey::UnexpectedNet { net_name, items: i } => {
                SchematicIssueKey::UnexpectedNet {
                    net_name: net_name.clone(),
                    items: items(i),
                }
            }
            SchematicIssueKey::UnexpectedConnection {
                terminals,
                items: i,
            } => SchematicIssueKey::UnexpectedConnection {
                terminals: terminals.clone(),
                items: items(i),
            },
            SchematicIssueKey::Shorted {
                net_names,
                items: i,
            } => SchematicIssueKey::Shorted {
                net_names: net_names.clone(),
                items: items(i),
            },
            SchematicIssueKey::MissingNoConnect {
                page_id,
                symbol_id,
                pin_number,
            } => SchematicIssueKey::MissingNoConnect {
                page_id: self.real_page_id(page_id).to_string(),
                symbol_id: self.real_item_id(page_id, symbol_id).to_string(),
                pin_number: pin_number.clone(),
            },
            SchematicIssueKey::UnexpectedNoConnect { page_id, id } => {
                SchematicIssueKey::UnexpectedNoConnect {
                    page_id: self.real_page_id(page_id).to_string(),
                    id: id.clone(),
                }
            }
            SchematicIssueKey::MismatchedSymbolId { slot, symbol_id } => {
                SchematicIssueKey::MismatchedSymbolId {
                    slot: slot.clone(),
                    symbol_id: symbol_id.clone(),
                }
            }
            SchematicIssueKey::MissingSymbol(_)
            | SchematicIssueKey::DuplicateSymbol(_)
            | SchematicIssueKey::UnexpectedSymbol(_)
            | SchematicIssueKey::DisconnectedNet(_)
            | SchematicIssueKey::MissingPort(_) => key.clone(),
        }
    }
}

/// `dir/stem.kicad_sch` → `dir/stem<suffix>.kicad_sch`.
fn sibling_file_name(file_name: &str, suffix: &str) -> String {
    let (dir, name) = file_name
        .rsplit_once('/')
        .map_or(("", file_name), |(dir, name)| (dir, name));
    let stem = name.strip_suffix(".kicad_sch").unwrap_or(name);
    let name = format!("{stem}{suffix}.kicad_sch");
    if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    }
}

/// Point a sheet at `file_name`, which lives in the directory of the file
/// the sheet references now, keeping the reference's directory as written.
fn retarget_sheet(sheet: &mut crate::Sheet, file_name: &str) {
    let reference = &sheet.file.value;
    let directory = reference
        .rfind(['/', '\\'])
        .map_or("", |index| &reference[..=index]);
    let name = file_name.rsplit('/').next().unwrap_or(file_name);
    sheet.file.value = format!("{directory}{name}");
}

fn set_sheet_path(sheet: &mut crate::Sheet, module_path: &str) {
    if module_path.is_empty() {
        sheet.path = None;
        return;
    }
    match &mut sheet.path {
        Some(field) => field.value = module_path.to_string(),
        None => {
            let at = sheet.file.at;
            sheet.path = Some(SymbolField::new("Path", module_path, at).with_hidden(true));
        }
    }
}

/// `full` relative to `module_path`, or `None` when it lies outside it.
fn relative_to<'a>(module_path: &str, full: &'a str) -> Option<&'a str> {
    if module_path.is_empty() {
        return Some(full);
    }
    full.strip_prefix(module_path)?.strip_prefix('.')
}

/// Flatten every page placed under a module into one page per instance with
/// absolute paths. Returns `None` when no sheet places a module.
pub(crate) fn expand(document: &SchDocument) -> Result<Option<(SchDocument, Expansion)>> {
    let instances = page_instances(document)?;
    let shared = instances
        .iter()
        .filter(|instance| !instance.module_path.is_empty())
        .map(|instance| instance.page.id.as_str())
        .collect::<BTreeSet<_>>();
    if shared.is_empty() {
        return Ok(None);
    }
    if let Some(root) = document
        .root_page_ids
        .iter()
        .find(|id| shared.contains(id.as_str()))
    {
        bail!("top-level page {root} is also placed by a sheet with a module Path");
    }
    let by_instance = instances
        .iter()
        .map(|instance| (instance.id.as_str(), instance))
        .collect::<BTreeMap<_, _>>();
    let parent_module = |instance: &PageInstance<'_>| {
        instance
            .id
            .rsplit_once('/')
            .and_then(|(parent, _)| by_instance.get(parent))
            .map(|parent| parent.module_path.clone())
            .unwrap_or_default()
    };

    let unavailable = document
        .pages
        .iter()
        .filter(|page| !shared.contains(page.id.as_str()))
        .map(|page| page.id.clone())
        .collect::<BTreeSet<_>>();
    let mut assigned = BTreeSet::new();
    let mut ordinals = BTreeMap::<&str, usize>::new();
    let mut pages = Vec::new();
    for instance in instances
        .iter()
        .filter(|instance| shared.contains(instance.page.id.as_str()))
    {
        let ordinal = ordinals.entry(instance.page.id.as_str()).or_default();
        let file_name = instance
            .page
            .file_name
            .as_deref()
            .with_context(|| format!("page {} has no file name", instance.page.id))?;
        let file_name = sibling_file_name(
            &crate::sheet_file("", file_name)?,
            &format!(".pcb-instance-{ordinal}"),
        );
        *ordinal += 1;
        // A virtual page of a linked module takes that module's generated
        // page identity, so reconciliation sees the module interface.
        let mut id = hierarchy::page_id(&instance.module_path);
        if instance.module_path.is_empty() || unavailable.contains(&id) || assigned.contains(&id) {
            id = deterministic_uuid(format!("pcb:page-instance:{}", instance.id));
        }
        assigned.insert(id.clone());
        pages.push(VirtualPage {
            id,
            file_name,
            real_page: instance.page.id.clone(),
            instance: instance.id.clone(),
            module_path: instance.module_path.clone(),
            parent_module_path: parent_module(instance),
        });
    }
    let virtual_by_instance = pages
        .iter()
        .map(|page| (page.instance.as_str(), page))
        .collect::<BTreeMap<_, _>>();

    // A sheet item exists once per parent page, so on an ordinary page every
    // instance must lead it to the same virtual page.
    let mut retargets = BTreeMap::<(String, String), &VirtualPage>::new();
    for instance in instances
        .iter()
        .filter(|instance| !shared.contains(instance.page.id.as_str()))
    {
        for (sheet_id, child) in &instance.child_ids {
            let Some(target) = virtual_by_instance.get(child.as_str()) else {
                continue;
            };
            let key = (instance.page.id.clone(), sheet_id.clone());
            if let Some(previous) = retargets.insert(key, target)
                && previous.id != target.id
            {
                bail!(
                    "page {} is placed several times without a module Path but its sheet {sheet_id} places a module; give its own sheets distinct Path fields",
                    instance.page.id
                );
            }
        }
    }

    let mut expansion = Expansion {
        original: document.clone(),
        pages: pages.clone(),
        symbol_ids: BTreeMap::new(),
    };
    let mut expanded = SchDocument {
        pages: Vec::new(),
        ..document.clone()
    };
    for page in &document.pages {
        if shared.contains(page.id.as_str()) {
            continue;
        }
        let mut page = page.clone();
        for item in &mut page.items {
            if let SchItem::Sheet(sheet) = item
                && let Some(target) = retargets.get(&(page.id.clone(), sheet.id.clone()))
            {
                retarget_sheet(sheet, &target.file_name);
                sheet.path = None;
            }
        }
        expanded.pages.push(page);
    }
    for target in &pages {
        let instance = by_instance[target.instance.as_str()];
        let mut page = instance.page.clone();
        page.id = target.id.clone();
        page.file_name = Some(target.file_name.clone());
        let own_path = format!("/{}", instance.id);
        for item in &mut page.items {
            match item {
                SchItem::Symbol(symbol) => {
                    if let Some(reference) = symbol
                        .instances
                        .iter()
                        .find(|entry| entry.path == own_path)
                        .and_then(|entry| entry.reference.clone())
                        && let Some(field) = symbol.fields.get_mut("Reference")
                    {
                        field.value = reference;
                    }
                    let Some(path) = symbol
                        .field_value("Path")
                        .filter(|path| !path.is_empty() && !target.module_path.is_empty())
                    else {
                        continue;
                    };
                    let path = join_module_path(&target.module_path, path);
                    let Some(slot) = SymbolSlotKey::new(path.clone(), symbol.unit) else {
                        continue;
                    };
                    if let Some(field) = symbol.fields.get_mut("Path") {
                        field.value = path;
                    }
                    let real = std::mem::replace(&mut symbol.id, slot.symbol_id());
                    expansion
                        .symbol_ids
                        .insert((target.id.clone(), symbol.id.clone()), real);
                }
                // KiCad scopes a local label to its sheet instance; flattened,
                // it names the module's net. A label bound to a net name
                // keeps its text and qualifies the binding instead.
                SchItem::Label(label)
                    if matches!(label.kind, LabelKind::Local)
                        && !target.module_path.is_empty()
                        && !label.text.is_empty() =>
                {
                    match label.fields.get_mut(NET_FIELD) {
                        Some(field) => {
                            field.value = join_module_path(&target.module_path, &field.value)
                        }
                        None => label.text = join_module_path(&target.module_path, &label.text),
                    }
                }
                SchItem::Sheet(sheet) => {
                    if let Some(child) = instance
                        .child_ids
                        .get(&sheet.id)
                        .and_then(|child| virtual_by_instance.get(child.as_str()))
                    {
                        retarget_sheet(sheet, &child.file_name);
                    }
                    sheet.path = None;
                }
                _ => {}
            }
        }
        expanded.pages.push(page);
    }
    Ok(Some((expanded, expansion)))
}

/// Where one virtual page landed in the folded document.
#[derive(Debug, Clone)]
struct Placement {
    file_name: String,
    /// The module its paths are written relative to: its own module on a
    /// shared page, its parent's when it had to leave the module.
    module_path: String,
}

/// A virtual page rewritten relative to a module, ready to share a file.
struct Normalized {
    page: SchPage,
    module_path: String,
    /// What two instances must agree on to share one page.
    form: SharedForm,
    /// Item indices ordered by their identity-free form, pairing the items
    /// of equal instances.
    order: Vec<usize>,
    /// Per item: this instance's own `(instances)` entry and reference.
    symbol_entries: BTreeMap<usize, SymbolInstance>,
    sheet_entries: BTreeMap<usize, SheetInstance>,
}

#[derive(PartialEq)]
struct SharedForm {
    paper: Paper,
    library: SymbolLibrary,
    items: Vec<String>,
}

/// The item with everything an instance may own by itself removed: KiCad
/// UUIDs (reconciliation derives new ones from absolute keys), references
/// and instance annotations.
fn shared_item_form(item: &SchItem) -> String {
    let mut item = item.clone();
    match &mut item {
        SchItem::Symbol(symbol) => {
            symbol.id.clear();
            symbol.instances.clear();
            if let Some(field) = symbol.fields.get_mut("Reference") {
                field.value.clear();
            }
            for pin in &mut symbol.pins {
                pin.id.clear();
            }
        }
        SchItem::Sheet(sheet) => {
            sheet.id.clear();
            sheet.instances.clear();
            for pin in &mut sheet.pins {
                pin.id.clear();
            }
        }
        SchItem::Wire(item) => item.id.clear(),
        SchItem::Junction(item) => item.id.clear(),
        SchItem::NoConnect(item) => item.id.clear(),
        SchItem::Label(item) => item.id.clear(),
        SchItem::Graphic(item) => item.id.clear(),
        SchItem::Unsupported(_) => {}
    }
    item_to_sexpr(&item).to_string()
}

struct Folder<'a> {
    expansion: &'a Expansion,
    composed: BTreeMap<&'a str, &'a SchPage>,
    /// Virtual pages by their normalized file name.
    by_file: BTreeMap<String, usize>,
    placements: BTreeMap<usize, Placement>,
}

impl Folder<'_> {
    /// The virtual page a sheet on `page` references, if any.
    fn sheet_target(&self, page: &SchPage, sheet: &crate::Sheet) -> Option<usize> {
        let file = crate::connectivity::kicad::resolve_file_name(page, sheet.file_name()).ok()?;
        self.by_file.get(&file).copied()
    }

    /// Point a sheet on a page written relative to `module_path` at the
    /// folded page of the virtual page it references. Returns false when
    /// that page's module lies outside `module_path`.
    fn place_sheet(
        &self,
        page: &SchPage,
        sheet: &mut crate::Sheet,
        module_path: &str,
    ) -> Result<bool> {
        let Some(target) = self.sheet_target(page, sheet) else {
            return Ok(true);
        };
        let placement = self
            .placements
            .get(&target)
            .context("a child page instance was folded after its parent")?;
        let Some(relative) = relative_to(module_path, &placement.module_path) else {
            return Ok(false);
        };
        retarget_sheet(sheet, &placement.file_name);
        set_sheet_path(sheet, relative);
        Ok(true)
    }

    /// Rewrite virtual page `index` relative to `module_path`, or `None`
    /// when some path or local net name lies outside that module.
    fn normalize(&self, index: usize, module_path: &str) -> Result<Option<Normalized>> {
        let target = &self.expansion.pages[index];
        let composed = self.composed[target.id.as_str()];
        let own_path = format!("/{}", target.instance);
        let mut page = composed.clone();
        let mut symbol_entries = BTreeMap::new();
        let mut sheet_entries = BTreeMap::new();
        for (item_index, item) in page.items.iter_mut().enumerate() {
            match item {
                SchItem::Symbol(symbol) => {
                    let reference = symbol.reference().map(str::to_string);
                    let mut entry = symbol
                        .instances
                        .iter()
                        .find(|entry| entry.path == own_path)
                        .cloned()
                        .unwrap_or_else(|| SymbolInstance {
                            project: self.expansion.original.project_name.clone(),
                            path: own_path.clone(),
                            reference: None,
                            unit: Some(symbol.unit),
                            unsupported: Vec::new(),
                        });
                    if reference.is_some() {
                        entry.reference = reference;
                    }
                    symbol_entries.insert(item_index, entry);
                    let Some(path) = symbol.field_value("Path").filter(|path| !path.is_empty())
                    else {
                        continue;
                    };
                    let Some(relative) = relative_to(module_path, path).map(str::to_string) else {
                        return Ok(None);
                    };
                    let Some(slot) = SymbolSlotKey::new(relative.clone(), symbol.unit) else {
                        return Ok(None);
                    };
                    if let Some(field) = symbol.fields.get_mut("Path") {
                        field.value = relative;
                    }
                    symbol.id = slot.symbol_id();
                }
                SchItem::Label(label) if matches!(label.kind, LabelKind::Local) => {
                    // Expansion leaves labels without text alone.
                    if label.text.is_empty() {
                        continue;
                    }
                    let name = match label.fields.get_mut(NET_FIELD) {
                        Some(field) => &mut field.value,
                        None => &mut label.text,
                    };
                    let Some(relative) = relative_to(module_path, name).map(str::to_string) else {
                        return Ok(None);
                    };
                    *name = relative;
                }
                SchItem::Sheet(sheet) => {
                    if let Some(entry) = sheet.instances.iter().find(|entry| entry.path == own_path)
                    {
                        sheet_entries.insert(item_index, entry.clone());
                    }
                    if !self.place_sheet(composed, sheet, module_path)? {
                        return Ok(None);
                    }
                }
                _ => {}
            }
        }
        let forms = page.items.iter().map(shared_item_form).collect::<Vec<_>>();
        let mut order = (0..forms.len()).collect::<Vec<_>>();
        order.sort_by(|left, right| forms[*left].cmp(&forms[*right]));
        let form = SharedForm {
            paper: page.paper.clone(),
            library: page.library.clone(),
            items: order.iter().map(|index| forms[*index].clone()).collect(),
        };
        Ok(Some(Normalized {
            page,
            module_path: module_path.to_string(),
            form,
            order,
            symbol_entries,
            sheet_entries,
        }))
    }
}

/// Fold a reconciled expanded document back onto shared pages.
///
/// Instances of one page, together with the instances previously split from
/// it, form a family. Equal instances share one page: the largest group keeps
/// the original file and every other group gets a split page.
pub(crate) fn fold(
    expansion: &Expansion,
    expanded: &SchDocument,
    composed: &SchDocument,
) -> Result<SchDocument> {
    let original = &expansion.original;
    let virtual_ids = expansion
        .pages
        .iter()
        .map(|page| page.id.as_str())
        .collect::<BTreeSet<_>>();
    let mut folder = Folder {
        expansion,
        composed: composed
            .pages
            .iter()
            .filter(|page| virtual_ids.contains(page.id.as_str()))
            .map(|page| (page.id.as_str(), page))
            .collect(),
        by_file: expansion
            .pages
            .iter()
            .enumerate()
            .map(|(index, page)| (page.file_name.clone(), index))
            .collect(),
        placements: BTreeMap::new(),
    };
    let live = |index: &usize| {
        folder
            .composed
            .contains_key(expansion.pages[*index].id.as_str())
    };

    // Families: each shared page with the pages split from it.
    let shared_pages = original
        .pages
        .iter()
        .filter(|page| expansion.pages.iter().any(|v| v.real_page == page.id))
        .map(|page| page.id.as_str())
        .collect::<Vec<_>>();
    let instances_of = |page_id: &str| {
        (0..expansion.pages.len())
            .filter(|index| expansion.pages[*index].real_page == page_id)
            .collect::<Vec<_>>()
    };
    // A split page's UUID derives from its shared page and one of its modules.
    let split_from = |page_id: &str| -> Option<&str> {
        let modules = instances_of(page_id)
            .into_iter()
            .map(|index| expansion.pages[index].module_path.as_str())
            .collect::<Vec<_>>();
        shared_pages.iter().copied().find(|root| {
            *root != page_id
                && modules
                    .iter()
                    .any(|module| split_page_id(root, module) == page_id)
        })
    };
    let mut families = Vec::<(&str, Vec<&str>)>::new();
    for page_id in &shared_pages {
        if split_from(page_id).is_none() {
            families.push((page_id, vec![page_id]));
        }
    }
    for page_id in &shared_pages {
        if let Some(root) = split_from(page_id)
            && let Some((_, members)) = families.iter_mut().find(|(id, _)| *id == root)
        {
            members.push(page_id);
        }
    }

    let mut used_files = original
        .pages
        .iter()
        .chain(&composed.pages)
        .filter_map(|page| crate::sheet_file("", page.file_name.as_deref()?).ok())
        .collect::<BTreeSet<_>>();
    let mut output = BTreeMap::<String, SchPage>::new();
    let mut new_pages = Vec::<SchPage>::new();

    // Children fold before their parents, whose sheets name the child's page.
    let mut pending = families;
    while !pending.is_empty() {
        let ready = pending.iter().position(|(_, members)| {
            members
                .iter()
                .flat_map(|member| instances_of(member))
                .filter(live)
                .all(|index| {
                    let page = folder.composed[expansion.pages[index].id.as_str()];
                    page.items.iter().all(|item| match item {
                        SchItem::Sheet(sheet) => {
                            folder.sheet_target(page, sheet).is_none_or(|child| {
                                folder.placements.contains_key(&child) || !live(&child)
                            })
                        }
                        _ => true,
                    })
                })
        });
        let Some(ready) = ready else {
            bail!("shared schematic pages reference each other recursively");
        };
        let (root, members) = pending.remove(ready);
        let indices = members
            .iter()
            .flat_map(|member| instances_of(member))
            .filter(live)
            .collect::<Vec<_>>();
        if indices.is_empty() {
            continue;
        }
        // Group equal instances; an instance that cannot be written relative
        // to its module is written relative to its parent's, on its own.
        let mut groups = Vec::<Vec<(usize, Normalized)>>::new();
        for index in &indices {
            let target = &expansion.pages[*index];
            let normalized = match folder.normalize(*index, &target.module_path)? {
                Some(normalized) => normalized,
                None => folder
                    .normalize(*index, &target.parent_module_path)?
                    .with_context(|| {
                        format!(
                            "page instance {} of module '{}' has a path or local net name outside module '{}'",
                            target.instance, target.module_path, target.parent_module_path
                        )
                    })?,
            };
            let shareable = |(index, normalized): &(usize, Normalized)| {
                normalized.module_path == expansion.pages[*index].module_path
            };
            let candidate = (*index, normalized);
            let group = shareable(&candidate)
                .then(|| {
                    groups.iter().position(|group| {
                        shareable(&group[0]) && group[0].1.form == candidate.1.form
                    })
                })
                .flatten();
            match group {
                Some(group) => groups[group].push(candidate),
                None => groups.push(vec![candidate]),
            }
        }
        // The largest group keeps the shared file. On a tie, the group with
        // more instances reconciliation left untouched on it keeps it.
        let untouched = |group: &[(usize, Normalized)]| {
            group
                .iter()
                .filter(|(index, _)| {
                    let target = &expansion.pages[*index];
                    target.real_page == root
                        && expanded.pages.iter().find(|page| page.id == target.id)
                            == folder.composed.get(target.id.as_str()).copied()
                })
                .count()
        };
        let main = (0..groups.len())
            .max_by_key(|group| {
                let members = &groups[*group];
                (members.len(), untouched(members), std::cmp::Reverse(*group))
            })
            .expect("a family with live instances has a group");
        let family_page = |page_id: &str| {
            members
                .contains(&page_id)
                .then(|| original.pages.iter().find(|page| page.id == page_id))
                .flatten()
        };
        let root_file = crate::sheet_file(
            "",
            family_page(root)
                .and_then(|page| page.file_name.as_deref())
                .unwrap_or_default(),
        )?;
        for (group_index, group) in groups.into_iter().enumerate() {
            let (page_id, file_name) = if group_index == main {
                (root.to_string(), root_file.clone())
            } else {
                // A group keeps the page split for its first module earlier.
                let module_path = &expansion.pages[group[0].0].module_path;
                let page_id = split_page_id(root, module_path);
                let file_name = match family_page(&page_id) {
                    Some(page) => {
                        crate::sheet_file("", page.file_name.as_deref().unwrap_or_default())?
                    }
                    None => {
                        let file_name = (1..)
                            .map(|attempt| {
                                let suffix = match attempt {
                                    1 => format!("_{module_path}"),
                                    n => format!("_{module_path}_{n}"),
                                };
                                sibling_file_name(&root_file, &suffix)
                            })
                            .find(|file_name| !used_files.contains(file_name))
                            .expect("unbounded candidates");
                        used_files.insert(file_name.clone());
                        file_name
                    }
                };
                (page_id, file_name)
            };
            for (index, normalized) in &group {
                folder.placements.insert(
                    *index,
                    Placement {
                        file_name: file_name.clone(),
                        module_path: normalized.module_path.clone(),
                    },
                );
            }
            let page = shared_page(expansion, &group, page_id.clone(), file_name)?;
            if original.pages.iter().any(|page| page.id == page_id) {
                output.insert(page_id, page);
            } else {
                new_pages.push(page);
            }
        }
    }

    // Ordinary pages: their sheets name the folded pages.
    let mut ordinary = BTreeMap::<String, SchPage>::new();
    let mut created = Vec::new();
    for page in &composed.pages {
        if virtual_ids.contains(page.id.as_str()) {
            continue;
        }
        let mut folded = page.clone();
        for item in &mut folded.items {
            if let SchItem::Sheet(sheet) = item {
                folder.place_sheet(page, sheet, "")?;
            }
        }
        if original.pages.iter().any(|existing| existing.id == page.id) {
            ordinary.insert(page.id.clone(), folded);
        } else {
            created.push(folded);
        }
    }
    let mut pages = Vec::new();
    for page in &original.pages {
        if let Some(page) = ordinary
            .remove(&page.id)
            .or_else(|| output.remove(&page.id))
        {
            pages.push(page);
        }
    }
    pages.extend(created);
    pages.extend(new_pages);
    Ok(SchDocument {
        pages,
        ..composed.clone()
    })
}

/// The page a group of equal instances shares: the first instance's items
/// and UUIDs, with every instance's own reference and page number.
fn shared_page(
    expansion: &Expansion,
    group: &[(usize, Normalized)],
    page_id: String,
    file_name: String,
) -> Result<SchPage> {
    // Entries for these paths are rederived from the instances themselves.
    let instance_paths = expansion
        .pages
        .iter()
        .map(|page| format!("/{}", page.instance))
        .collect::<BTreeSet<_>>();
    let (first_index, first) = &group[0];
    let shown_references = expansion
        .original
        .pages
        .iter()
        .filter(|page| page.id == expansion.pages[*first_index].real_page)
        .flat_map(|page| &page.items)
        .filter_map(|item| match item {
            SchItem::Symbol(symbol) => Some((shown_key(symbol), symbol.reference()?)),
            _ => None,
        })
        .collect::<BTreeMap<_, _>>();
    let mut page = first.page.clone();
    page.id = page_id;
    page.file_name = Some(file_name);
    for (rank, item_index) in first.order.iter().enumerate() {
        let members = group
            .iter()
            .map(|(_, normalized)| (normalized, normalized.order[rank]))
            .collect::<Vec<_>>();
        match &mut page.items[*item_index] {
            SchItem::Symbol(symbol) => {
                let entries = members
                    .iter()
                    .filter_map(|(normalized, index)| normalized.symbol_entries.get(index).cloned())
                    .collect::<Vec<_>>();
                // Keep the reference KiCad last showed when it is still one of
                // this page's instances; otherwise show the first instance's.
                let shown = shown_references
                    .get(&shown_key(symbol))
                    .map(|shown| shown.to_string())
                    .filter(|shown| {
                        entries
                            .iter()
                            .any(|entry| entry.reference.as_deref() == Some(shown))
                    })
                    .or_else(|| entries.first().and_then(|entry| entry.reference.clone()));
                if let (Some(shown), Some(field)) = (shown, symbol.fields.get_mut("Reference")) {
                    field.value = shown;
                }
                symbol
                    .instances
                    .retain(|entry| !instance_paths.contains(&entry.path));
                symbol.instances.extend(entries);
                symbol.instances.sort_by(|a, b| a.path.cmp(&b.path));
            }
            SchItem::Sheet(sheet) => {
                // KiCad keeps sheet instances in list order, so replace the
                // entries in place and append only new ones.
                let mut own = members
                    .iter()
                    .filter_map(|(normalized, index)| normalized.sheet_entries.get(index).cloned())
                    .map(|entry| (entry.path.clone(), entry))
                    .collect::<BTreeMap<_, _>>();
                let mut entries = Vec::new();
                for entry in std::mem::take(&mut sheet.instances) {
                    if !instance_paths.contains(&entry.path) {
                        entries.push(entry);
                    } else if let Some(own) = own.remove(&entry.path) {
                        entries.push(own);
                    }
                }
                entries.extend(own.into_values());
                sheet.instances = entries;
            }
            _ => {}
        }
    }
    Ok(page)
}

/// A symbol's identity across its instances' pages: its managed slot, whose
/// UUID may have been repaired, or else its UUID.
fn shown_key(symbol: &crate::Symbol) -> (String, u32) {
    match symbol.field_value("Path") {
        Some(path) => (path.to_string(), symbol.unit),
        None => (symbol.id.clone(), 0),
    }
}
