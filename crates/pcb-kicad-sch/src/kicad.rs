use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use crate::BTreeMap;
use anyhow::{Context, Result, anyhow, bail};
use pcb_eda::kicad::symbol_check::check_definition_blocking;
use pcb_sexpr::{
    PatchSet, Sexpr, SexprKind, Span,
    formatter::{FormatMode, format_tree},
    kicad::{OVERBAR_VERSION, overbar, symbol::private_offset},
    parse,
};

use crate::model::{
    FieldHorizontalJustify, FieldJustify, FieldVerticalJustify, Graphic, GraphicKind, GraphicText,
    Junction, Label, LabelKind, LabelShape, LabelSpin, MANDATORY_FIELDS, MirrorAxis, NoConnect,
    Paper, PinInstance, Point, Rotation, SchDocument, SchItem, SchPage, Sheet, SheetInstance,
    SheetPin, Symbol, SymbolDefinition, SymbolField, SymbolInstance, SymbolLibrary, TextEffects,
    TextSize, Wire,
};

pub const KICAD_SCH_VERSION: i64 = 20260306;
pub(crate) const KICAD_10_SYMBOL_LIB_VERSION: i32 = 20251024;
/// The format from which a lone `~` is text; it meant an empty value before.
const LITERAL_TILDE_VERSION: i32 = 20250318;
pub(crate) const GENERATOR: &str = "diode";
pub(crate) const GENERATOR_VERSION: &str = env!("CARGO_PKG_VERSION");

impl SchDocument {
    pub fn from_kicad_sch(content: &str) -> Result<Self> {
        let page = parse_kicad_sch_page(None, content)?;
        Ok(Self {
            root_page_ids: vec![page.id.clone()],
            pages: vec![page],
            ..Self::default()
        })
    }
}

impl SchPage {
    pub fn to_kicad_sch(&self) -> String {
        format_kicad_sch_page(self)
    }
}

impl SymbolDefinition {
    /// Parse a KiCad library symbol definition from either a raw `(symbol ...)`
    /// S-expression or a wrapper containing one.
    pub fn from_kicad_symbol_sexpr(content: &str) -> Result<Self> {
        let root = parse(content).map_err(|err| anyhow!("failed to parse KiCad symbol: {err}"))?;
        Self::from_sexpr(&root)
    }

    /// Read a raw `(symbol ...)` from a symbol library of format `version`, with
    /// the meaning KiCad 10 gives that format. Fails if KiCad cannot load it.
    pub(crate) fn from_symbol_library(content: &str, version: i32) -> Result<Self> {
        let mut root =
            parse(content).map_err(|err| anyhow!("failed to parse KiCad symbol: {err}"))?;
        // Normalizing would hide some malformed properties.
        if let Some(issue) = check_definition_blocking(&root).first() {
            bail!("KiCad cannot load symbol {}", issue.message);
        }
        if version < LITERAL_TILDE_VERSION {
            normalize_library_text(&mut root, i64::from(version) < OVERBAR_VERSION);
        }
        Self::from_sexpr(&root)
    }

    fn from_sexpr(root: &Sexpr) -> Result<Self> {
        symbol_definition_from_sexpr(root)
            .ok_or_else(|| anyhow!("expected KiCad symbol definition"))
    }

    /// Rename the library/cache key and unit-section prefixes, preserving all content.
    pub fn renamed(&self, name: &str) -> Result<Self> {
        let mut definition = self.clone();
        let items = Arc::make_mut(&mut definition.sexpr)
            .as_list_mut()
            .context("expected symbol list")?;
        items[1] = Sexpr::string(name);
        let stem = name.rsplit(':').next().unwrap_or(name);
        for child in &mut items[2..] {
            let Some(section) = child.as_list_mut() else {
                continue;
            };
            if section.first().and_then(Sexpr::as_sym) != Some("symbol") {
                continue;
            }
            let old = section
                .get(1)
                .and_then(Sexpr::as_atom)
                .context("missing section name")?;
            let mut suffix = old.rsplitn(3, '_');
            let style = suffix.next().context("missing section body style")?;
            let unit = suffix.next().context("missing section unit")?;
            section[1] = Sexpr::string(format!("{stem}_{unit}_{style}"));
        }
        definition.lib_id = name.to_owned();
        Ok(definition)
    }

    /// Library properties before symbol placement, in library coordinates.
    pub fn default_fields(&self) -> Result<BTreeMap<String, SymbolField>> {
        let items = SexprList::from_sexpr(&self.sexpr)
            .with_context(|| format!("symbol '{}' definition is not a list", self.lib_id))?;
        let mut fields = BTreeMap::new();
        for child in items.children_from(2) {
            let Some(property) = SexprList::from_sexpr(child) else {
                continue;
            };
            if property.tag() != Some("property") {
                continue;
            }
            let field = parse_property(property)?;
            if fields.insert(field.name.clone(), field).is_some() {
                bail!("symbol '{}' has duplicate property names", self.lib_id);
            }
        }
        Ok(fields)
    }
}

pub fn parse_kicad_sch_page(file_name: Option<&str>, content: &str) -> Result<SchPage> {
    let mut root =
        parse(content).map_err(|err| anyhow!("failed to parse KiCad schematic: {err}"))?;
    let items = SexprList::from_sexpr(&root).context("expected kicad_sch root list")?;
    if items.tag() != Some("kicad_sch") {
        bail!("expected kicad_sch root");
    }
    let version = items
        .children_from(1)
        .find_map(|child| {
            let list = SexprList::from_sexpr(child)?;
            (list.tag() == Some("version"))
                .then(|| list.i64(1))
                .flatten()
        })
        .context("kicad_sch missing version")?;
    match version {
        20250114 => normalize_kicad_9(&mut root, ""),
        KICAD_SCH_VERSION => {}
        // KiCad 6 keeps units and references in root `symbol_instances`, which `sch upgrade` drops.
        ..20230121 => bail!(
            "KiCad schematic version {version} is from KiCad 6 or older; open and save the project in KiCad 9 or newer to upgrade it"
        ),
        20230121..20250114 => bail!(
            "KiCad schematic version {version} is older than KiCad 9; upgrade it with `kicad-cli sch upgrade <file>` or save it in KiCad 9 or newer"
        ),
        _ if version > KICAD_SCH_VERSION => bail!(
            "KiCad schematic version {version} is newer than KiCad 10, as saved by a KiCad nightly; expected KiCad 9 version 20250114 or KiCad 10 version {KICAD_SCH_VERSION}"
        ),
        _ => bail!(
            "unsupported KiCad schematic version {version}; expected KiCad 9 version 20250114 or KiCad 10 version {KICAD_SCH_VERSION}"
        ),
    }
    make_ids_unique(&mut root);
    parse_kicad_sch_root(file_name, root)
}

/// `content` with duplicate UUIDs replaced as KiCad replaces them on load.
pub fn with_unique_ids(content: &str) -> Result<Cow<'_, str>> {
    let mut root =
        parse(content).map_err(|err| anyhow!("failed to parse KiCad schematic: {err}"))?;
    let changes = make_ids_unique(&mut root);
    if changes.is_empty() {
        return Ok(Cow::Borrowed(content));
    }
    let mut patches = PatchSet::new();
    for (span, id) in changes {
        patches.replace_string(span, &id);
    }
    let mut output = Vec::new();
    patches.write_to(content, &mut output)?;
    Ok(Cow::Owned(String::from_utf8(output)?))
}

/// KiCad's schematic parser increments each UUID already seen earlier in the
/// same file until it is unused (`KIID::Increment`), so copy-pasted items load,
/// netlist, and update the PCB with distinct, deterministic IDs. Applies the
/// same rule and returns the source span and new value of each changed UUID.
fn make_ids_unique(root: &mut Sexpr) -> Vec<(Span, String)> {
    fn visit(node: &mut Sexpr, seen: &mut HashSet<uuid::Uuid>, changes: &mut Vec<(Span, String)>) {
        let SexprKind::List(items) = &mut node.kind else {
            return;
        };
        let tag = list_tag(items);
        if matches!(
            tag,
            Some("lib_symbols" | "pts" | "effects" | "stroke" | "fill" | "property")
        ) {
            return;
        }
        if tag == Some("uuid") {
            if let Some(value) = items.get_mut(1)
                && let Some(original) = value
                    .as_atom()
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
            {
                let mut id = original;
                while !seen.insert(id) {
                    id = uuid::Uuid::from_u128(id.as_u128().wrapping_add(1));
                }
                if id != original {
                    changes.push((value.span, id.to_string()));
                    value.kind = SexprKind::String(id.to_string());
                }
            }
            return;
        }
        for child in items {
            visit(child, seen, changes);
        }
    }
    let mut changes = Vec::new();
    visit(root, &mut HashSet::new(), &mut changes);
    changes
}

/// KiCad changed exact `~` field values and library pin names/numbers from
/// empty to literal text in format 20250318. Normalize only those legacy
/// symbol/property contexts, not schematic text or labels.
fn normalize_kicad_9(node: &mut Sexpr, parent: &str) {
    let SexprKind::List(items) = &mut node.kind else {
        return;
    };
    let tag = list_tag(items).unwrap_or("").to_owned();
    let value_index = match tag.as_str() {
        "property" => Some(2 + private_offset(items)),
        "name" | "number" if parent == "pin" => Some(1),
        "value" | "footprint" if matches!(parent, "default_instance" | "path") => Some(1),
        _ => None,
    };
    if let Some(value) = value_index.and_then(|index| items.get_mut(index))
        && value.as_atom() == Some("~")
    {
        value.kind = SexprKind::String(String::new());
    }
    for child in items {
        normalize_kicad_9(child, &tag);
    }
}

/// Give the text of a library symbol from before [`LITERAL_TILDE_VERSION`] its
/// current spelling: a lone `~` is empty and, with `old_overbars`, `~X~` is
/// `~{X}`. Pin numbers stay as written, because the netlist and the footprint's
/// pads use that spelling.
fn normalize_library_text(node: &mut Sexpr, old_overbars: bool) {
    let SexprKind::List(items) = &mut node.kind else {
        return;
    };
    let tag = list_tag(items);
    let (index, has_overbars) = match tag {
        // KiCad converts no overbar in other properties, such as a URL.
        Some("property") => (
            2 + private_offset(items),
            items.get(1).and_then(Sexpr::as_atom) == Some("Value"),
        ),
        Some("name" | "text") => (1, true),
        _ => (0, false),
    };
    if index > 0
        && let Some(old) = items.get(index).and_then(Sexpr::as_atom)
    {
        let new = match old {
            "~" if tag != Some("text") => String::new(),
            _ if old_overbars && has_overbars => overbar(old),
            _ => old.to_owned(),
        };
        if new != old {
            items[index].kind = SexprKind::String(new);
        }
    }
    for child in items {
        normalize_library_text(child, old_overbars);
    }
}

/// Parse a `kicad_sch` root list whose tag the caller has checked.
fn parse_kicad_sch_root(file_name: Option<&str>, root: Sexpr) -> Result<SchPage> {
    let mut page_id = None;
    let mut paper = Paper::default();
    let mut items = Vec::new();
    let mut library = SymbolLibrary::default();

    let SexprKind::List(root_items) = root.kind else {
        bail!("expected kicad_sch root list");
    };
    for child in root_items.into_iter().skip(1) {
        let tag = match &child.kind {
            SexprKind::List(list) => list_tag(list),
            _ => None,
        };
        if tag == Some("lib_symbols") {
            library = parse_lib_symbols_owned(child)?;
            continue;
        }
        let Some(list) = SexprList::from_sexpr(&child) else {
            items.push(SchItem::Unsupported(child));
            continue;
        };

        match tag {
            Some("version") | Some("generator") | Some("generator_version") => {}
            Some("uuid") => {
                page_id = list.string(1);
            }
            Some("paper") => {
                paper = parse_paper(list)?;
            }
            Some("symbol") => {
                items.push(SchItem::Symbol(parse_symbol(list)?));
            }
            Some("wire") => {
                items.push(SchItem::Wire(parse_wire(list)?));
            }
            Some("junction") => {
                items.push(SchItem::Junction(parse_junction(list)?));
            }
            Some("no_connect") => {
                items.push(SchItem::NoConnect(parse_no_connect(list)?));
            }
            Some("label")
            | Some("global_label")
            | Some("hierarchical_label")
            | Some("netclass_flag")
            | Some("directive_label") => {
                items.push(SchItem::Label(parse_label(list)?));
            }
            Some("sheet") => {
                items.push(SchItem::Sheet(Box::new(parse_sheet(list)?)));
            }
            Some("rectangle" | "polyline" | "circle" | "arc" | "text" | "text_box") => {
                items.push(SchItem::Graphic(parse_graphic(list)?));
            }
            _ => items.push(SchItem::Unsupported(child)),
        }
    }

    let page_id = page_id.ok_or_else(|| anyhow!("kicad_sch missing uuid"))?;
    Ok(SchPage {
        id: page_id,
        file_name: file_name.map(str::to_string),
        library,
        paper,
        items,
    })
}

fn format_kicad_sch_page(page: &SchPage) -> String {
    let mut root = vec![
        Sexpr::symbol("kicad_sch"),
        Sexpr::list(vec![
            Sexpr::symbol("version"),
            Sexpr::int(KICAD_SCH_VERSION),
        ]),
        Sexpr::list(vec![Sexpr::symbol("generator"), Sexpr::string(GENERATOR)]),
        Sexpr::list(vec![
            Sexpr::symbol("generator_version"),
            Sexpr::string(GENERATOR_VERSION),
        ]),
        Sexpr::list(vec![Sexpr::symbol("uuid"), Sexpr::string(&page.id)]),
        paper_to_sexpr(&page.paper),
    ];

    let placed = || {
        page.items
            .iter()
            .filter(|item| !matches!(item, SchItem::Sheet(sheet) if !sheet.placed))
    };
    let tagged = |tag: &'static str| {
        placed()
            .filter(move |item| item_tag(item) == tag)
            .map(item_to_sexpr)
    };
    // KiCad writes the title block before the library, and KiCad 9 wrote a
    // page's bus aliases after it.
    root.extend(tagged("title_block"));
    root.push(library_to_sexpr(&page.library));
    root.extend(tagged("bus_alias"));

    // KiCad saves items ordered by item type, then UUID.
    let mut items = placed()
        .filter(|item| !matches!(item_tag(item), "title_block" | "bus_alias"))
        .collect::<Vec<_>>();
    items.sort_by_key(|item| {
        let id = match item {
            SchItem::Unsupported(sexpr) => sexpr
                .as_list()
                .and_then(|items| find_child(items, "uuid"))
                .and_then(|uuid| uuid.get(1))
                .and_then(Sexpr::as_atom),
            item => item.id(),
        };
        (item_save_rank(item), id)
    });
    root.extend(items.into_iter().map(item_to_sexpr));

    format!(
        "{}\n",
        format_tree(&Sexpr::list(root), FormatMode::Normal).trim_end()
    )
}

/// The item's save-order tag. An unfilled `polyline` is a line, not a shape.
fn item_tag(item: &SchItem) -> &str {
    match item {
        SchItem::Graphic(graphic) => match &graphic.kind {
            GraphicKind::Polyline { .. } if !has_tag(&graphic.unsupported, "fill") => "wire",
            kind => kind.kicad_tag(),
        },
        SchItem::Wire(_) => "wire",
        SchItem::Junction(_) => "junction",
        SchItem::NoConnect(_) => "no_connect",
        SchItem::Label(label) => label_kind_token(label.kind),
        SchItem::Symbol(_) => "symbol",
        SchItem::Sheet(_) => "sheet",
        SchItem::Unsupported(sexpr) => sexpr.as_list().and_then(list_tag).unwrap_or(""),
    }
}

/// KiCad's `KICAD_T` save order.
fn item_save_rank(item: &SchItem) -> u8 {
    match item_tag(item) {
        "rectangle" | "polyline" | "circle" | "arc" | "bezier" => 0,
        "text" => 1,
        "text_box" => 2,
        "junction" => 3,
        "no_connect" => 4,
        "bus_entry" => 5,
        "wire" | "bus" => 6,
        "image" => 7,
        "table" => 8,
        "label" => 9,
        "global_label" => 10,
        "hierarchical_label" => 11,
        "rule_area" => 12,
        "netclass_flag" | "directive_label" => 13,
        "symbol" => 14,
        "group" => 15,
        "sheet" => 16,
        "sheet_instances" => 17,
        "embedded_fonts" => 18,
        "embedded_files" => 19,
        _ => 20,
    }
}

fn parse_lib_symbols_owned(node: Sexpr) -> Result<SymbolLibrary> {
    let mut definitions = BTreeMap::new();
    let mut unsupported = Vec::new();

    let SexprKind::List(children) = node.kind else {
        return Ok(SymbolLibrary::default());
    };
    for mut child in children.into_iter().skip(1) {
        let lib_id = match SexprList::from_sexpr(&child) {
            Some(list) if list.tag() == Some("symbol") => list.string(1),
            _ => {
                unsupported.push(child);
                continue;
            }
        };
        let lib_id = lib_id.context("lib_symbols contains a symbol without a library id")?;
        normalize_symbol_definition(&mut child);
        let definition = SymbolDefinition {
            lib_id: lib_id.clone(),
            sexpr: Arc::new(child),
        };
        // As in KiCad, a later definition replaces an earlier one with the same id.
        definitions.insert(lib_id, definition);
    }

    Ok(SymbolLibrary {
        definitions,
        unsupported,
    })
}

fn symbol_definition_from_sexpr(root: &Sexpr) -> Option<SymbolDefinition> {
    let items = SexprList::from_sexpr(root)?;
    match items.tag() {
        Some("symbol") => symbol_definition_from_symbol_items(root, items),
        Some("lib_symbols") | Some("kicad_symbol_lib") => {
            items.children_from(1).find_map(|child| {
                let child_items = SexprList::from_sexpr(child)?;
                if child_items.tag() == Some("symbol") {
                    symbol_definition_from_symbol_items(child, child_items)
                } else {
                    None
                }
            })
        }
        _ => None,
    }
}

fn symbol_definition_from_symbol_items(
    root: &Sexpr,
    items: SexprList<'_>,
) -> Option<SymbolDefinition> {
    let lib_id = items.string(1)?;
    let mut sexpr = root.clone();
    normalize_symbol_definition(&mut sexpr);

    Some(SymbolDefinition {
        lib_id,
        sexpr: Arc::new(sexpr),
    })
}

fn parse_symbol(items: SexprList<'_>) -> Result<Symbol> {
    let mut id = None;
    let mut lib_id = None;
    let mut lib_name = None;
    let mut unit = None;
    let mut body_style = 1;
    let mut at = None;
    let mut mirror = None;
    let mut exclude_from_sim = false;
    let mut dnp = false;
    let mut in_bom = true;
    let mut on_board = true;
    let mut in_pos_files = true;
    let mut fields_autoplaced = false;
    let mut fields = BTreeMap::new();
    let mut pins = Vec::new();
    let mut unsupported = Vec::new();
    let mut instances = Vec::new();

    for child in items.children_from(1) {
        let Some(list) = SexprList::from_sexpr(child) else {
            unsupported.push(child.clone());
            continue;
        };

        match list.tag() {
            Some("lib_id") => {
                lib_id = list.string(1);
            }
            Some("instances") => {
                instances.extend(parse_symbol_instances(list)?);
            }
            Some("lib_name") => {
                lib_name = Some(list.string(1).context("symbol lib_name is not a string")?);
            }
            Some("at") => {
                at = Some(parse_at(list)?);
            }
            Some("unit") => {
                unit = Some(positive_u32(
                    "symbol unit",
                    list.i64(1).context("symbol unit is not an integer")?,
                )?);
            }
            Some("body_style") | Some("convert") => {
                body_style = positive_u32(
                    "symbol body_style",
                    list.i64(1).context("symbol body_style is not an integer")?,
                )?;
            }
            Some("mirror") => {
                mirror = Some(
                    list.get(1)
                        .and_then(parse_mirror_axis)
                        .context("symbol mirror must be x or y")?,
                );
            }
            Some("exclude_from_sim") => {
                exclude_from_sim = list.bool_or(1, true, "symbol exclude_from_sim")?;
            }
            Some("dnp") => {
                dnp = list.bool_or(1, true, "symbol dnp")?;
            }
            Some("in_bom") => {
                in_bom = list.bool_or(1, true, "symbol in_bom")?;
            }
            Some("on_board") => {
                on_board = list.bool_or(1, true, "symbol on_board")?;
            }
            Some("in_pos_files") => {
                in_pos_files = list.bool_or(1, true, "symbol in_pos_files")?;
            }
            Some("fields_autoplaced") => {
                fields_autoplaced = list.bool_or(1, true, "fields_autoplaced")?;
            }
            Some("uuid") => {
                id = list.string(1);
            }
            Some("property") => {
                let field = parse_property(list)?;
                // KiCad keeps the first and renames repeats on load; write repeats back verbatim.
                if fields.contains_key(&field.name) {
                    unsupported.push(child.clone());
                } else {
                    fields.insert(field.name.clone(), field);
                }
            }
            Some("pin") => {
                pins.push(parse_pin(list)?);
            }
            _ => unsupported.push(child.clone()),
        }
    }

    let lib_id = lib_id.context("symbol missing lib_id")?;
    let (at, rotation) = at.with_context(|| format!("symbol {lib_id} missing at"))?;
    Ok(Symbol {
        id: id.ok_or_else(|| anyhow!("symbol {lib_id} missing uuid"))?,
        lib_id,
        lib_name,
        unit: unit.context("symbol missing unit")?,
        body_style,
        at,
        rotation,
        mirror,
        exclude_from_sim,
        dnp,
        in_bom,
        on_board,
        in_pos_files,
        fields_autoplaced,
        fields,
        pins,
        unsupported,
        instances,
    })
}

fn parse_instance_paths(list: SexprList<'_>) -> Result<Vec<(String, SexprList<'_>)>> {
    let mut paths = Vec::new();
    for project in list.children_from(1) {
        let project = SexprList::from_sexpr(project)
            .filter(|project| project.tag() == Some("project"))
            .context("instances must contain projects")?;
        let name = project.string(1).context("instance project has no name")?;
        for path in project.children_from(2) {
            let path = SexprList::from_sexpr(path)
                .filter(|path| path.tag() == Some("path"))
                .context("instance project must contain paths")?;
            paths.push((name.clone(), path));
        }
    }
    Ok(paths)
}

fn parse_symbol_instances(list: SexprList<'_>) -> Result<Vec<SymbolInstance>> {
    let mut instances = Vec::new();
    for (project, path) in parse_instance_paths(list)? {
        let mut instance = SymbolInstance {
            project,
            path: path.string(1).context("instance path is not a string")?,
            reference: None,
            unit: None,
            unsupported: Vec::new(),
        };
        for child in path.children_from(2) {
            match SexprList::from_sexpr(child) {
                Some(item) if item.tag() == Some("reference") => {
                    instance.reference = item.string(1);
                }
                Some(item) if item.tag() == Some("unit") => {
                    let unit = item.i64(1).context("instance unit is not an integer")?;
                    instance.unit = Some(positive_u32("instance unit", unit)?);
                }
                _ => instance.unsupported.push(child.clone()),
            }
        }
        instances.push(instance);
    }
    Ok(instances)
}

fn positive_u32(field: &str, value: i64) -> Result<u32> {
    u32::try_from(value)
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| anyhow!("{field} must be a positive 32-bit integer, found {value}"))
}

fn parse_wire(items: SexprList<'_>) -> Result<Wire> {
    let mut id = None;
    let mut points = None;
    let mut unsupported = Vec::new();

    for child in items.children_from(1) {
        let Some(list) = SexprList::from_sexpr(child) else {
            unsupported.push(child.clone());
            continue;
        };

        match list.tag() {
            Some("pts") => {
                points = Some(parse_wire_points(list)?);
            }
            Some("uuid") => {
                id = list.string(1);
            }
            _ => unsupported.push(child.clone()),
        }
    }

    let (a, b) = points.context("wire missing pts")?;
    Ok(Wire {
        id: id.ok_or_else(|| anyhow!("wire missing uuid"))?,
        a,
        b,
        unsupported,
    })
}

fn parse_junction(items: SexprList<'_>) -> Result<Junction> {
    let mut id = None;
    let mut at = None;
    let mut unsupported = Vec::new();

    for child in items.children_from(1) {
        let Some(list) = SexprList::from_sexpr(child) else {
            unsupported.push(child.clone());
            continue;
        };

        match list.tag() {
            Some("at") => {
                at = Some(parse_at(list)?.0);
            }
            Some("uuid") => {
                id = list.string(1);
            }
            _ => unsupported.push(child.clone()),
        }
    }

    Ok(Junction {
        id: id.ok_or_else(|| anyhow!("junction missing uuid"))?,
        at: at.context("junction missing at")?,
        unsupported,
    })
}

fn parse_no_connect(items: SexprList<'_>) -> Result<NoConnect> {
    let mut id = None;
    let mut at = None;
    let mut unsupported = Vec::new();

    for child in items.children_from(1) {
        let Some(list) = SexprList::from_sexpr(child) else {
            unsupported.push(child.clone());
            continue;
        };
        match list.tag() {
            Some("at") => at = Some(parse_at(list)?.0),
            Some("uuid") => id = list.string(1),
            _ => unsupported.push(child.clone()),
        }
    }

    Ok(NoConnect {
        id: id.ok_or_else(|| anyhow!("no_connect missing uuid"))?,
        at: at.context("no_connect missing at")?,
        unsupported,
    })
}

pub(crate) fn parse_sheet_source(source: &str) -> Result<Sheet> {
    let root = parse(source)?;
    let list = SexprList::from_sexpr(&root).context("expected sheet expression")?;
    if list.tag() != Some("sheet") {
        bail!("expected sheet expression");
    }
    parse_sheet(list)
}

fn parse_sheet(items: SexprList<'_>) -> Result<Sheet> {
    let mut id = None;
    let mut at = None;
    let mut size = None;
    let mut name = None;
    let mut file = None;
    let mut pins = Vec::new();
    let mut unsupported = Vec::new();
    let mut instances = Vec::new();

    for child in items.children_from(1) {
        let Some(list) = SexprList::from_sexpr(child) else {
            unsupported.push(child.clone());
            continue;
        };
        match list.tag() {
            Some("at") => at = Some(parse_xy(list)?),
            Some("size") => size = Some(parse_xy(list)?),
            Some("uuid") => id = list.string(1),
            Some("property") if list.string(1).as_deref() == Some("Sheetname") => {
                name = Some(parse_property(list)?);
            }
            Some("property") if list.string(1).as_deref() == Some("Sheetfile") => {
                file = Some(parse_property(list)?);
            }
            Some("pin") => {
                pins.push(parse_sheet_pin(list)?);
            }
            Some("instances") => {
                for (project, path) in parse_instance_paths(list)? {
                    let mut instance = SheetInstance {
                        project,
                        path: path.string(1).context("instance path is not a string")?,
                        page: String::new(),
                        unsupported: Vec::new(),
                    };
                    for child in path.children_from(2) {
                        match SexprList::from_sexpr(child) {
                            Some(item) if item.tag() == Some("page") => {
                                instance.page = item.string(1).unwrap_or_default();
                            }
                            _ => instance.unsupported.push(child.clone()),
                        }
                    }
                    instances.push(instance);
                }
            }
            _ => unsupported.push(child.clone()),
        }
    }

    Ok(Sheet {
        id: id.context("sheet missing uuid")?,
        placed: true,
        at,
        size,
        name,
        file: file.context("sheet missing Sheetfile property")?,
        pins,
        unsupported,
        instances,
    })
}

fn parse_sheet_pin(items: SexprList<'_>) -> Result<SheetPin> {
    let name = items.string(1).context("sheet pin missing name")?;
    let shape = items
        .get(2)
        .and_then(parse_label_shape)
        .with_context(|| format!("sheet pin {name} missing or invalid shape"))?;
    let mut id = None;
    let mut at = None;
    let mut effects = TextEffects::default();
    let mut unsupported = Vec::new();
    for child in items.children_from(3) {
        let Some(list) = SexprList::from_sexpr(child) else {
            unsupported.push(child.clone());
            continue;
        };
        match list.tag() {
            Some("at") => at = Some(parse_at(list)?),
            Some("uuid") => id = list.string(1),
            // Justification is derived from the sheet side on write.
            Some("effects") => effects = parse_effects(list)?.effects,
            _ => unsupported.push(child.clone()),
        }
    }
    let (at, rotation) = at.with_context(|| format!("sheet pin {name} missing at"))?;
    Ok(SheetPin {
        id: id.ok_or_else(|| anyhow!("sheet pin {name} missing uuid"))?,
        name,
        at,
        rotation,
        shape,
        effects,
        unsupported,
    })
}

fn parse_label(items: SexprList<'_>) -> Result<Label> {
    let tag = items.tag().context("label missing type")?;
    let text = items.string(1).context("label missing text")?;

    let mut id = None;
    let mut at = None;
    let mut spin = LabelSpin::Right;
    let mut effects = TextEffects::default();
    let mut parsed_justify = None;
    let mut shape = default_label_shape_for_tag(tag);
    let mut fields_autoplaced = false;
    let mut fields = BTreeMap::new();
    let mut unsupported = Vec::new();

    for child in items.children_from(2) {
        let Some(list) = SexprList::from_sexpr(child) else {
            unsupported.push(child.clone());
            continue;
        };

        match list.tag() {
            Some("at") => {
                let (point, parsed_spin) = parse_label_at(list)?;
                at = Some(point);
                spin = parsed_spin;
            }
            Some("shape") => {
                shape = list
                    .get(1)
                    .and_then(parse_label_shape)
                    .with_context(|| format!("{tag} {text} has invalid shape"))?;
            }
            Some("fields_autoplaced") => {
                fields_autoplaced = list.bool_or(1, true, "fields_autoplaced")?;
            }
            Some("effects") => {
                let parsed = parse_effects(list)?;
                effects = parsed.effects;
                parsed_justify = merge_field_justify(parsed_justify, parsed.justify);
            }
            Some("uuid") => {
                id = list.string(1);
            }
            Some("property") => {
                let field = parse_property(list)?;
                // KiCad keeps repeats, such as several `Netclass` fields; write them back verbatim.
                if fields.contains_key(&field.name) {
                    unsupported.push(child.clone());
                } else {
                    fields.insert(field.name.clone(), field);
                }
            }
            _ => unsupported.push(child.clone()),
        }
    }

    if let Some(justify) = parsed_justify {
        spin = label_spin_from_justify(spin, justify);
    }

    let kind = match tag {
        "label" => LabelKind::Local,
        "global_label" => LabelKind::Global { shape },
        "hierarchical_label" => LabelKind::Hierarchical { shape },
        "netclass_flag" | "directive_label" => LabelKind::Directive { shape },
        _ => bail!("unsupported label type {tag}"),
    };
    let at = at.with_context(|| format!("{tag} {text} missing at"))?;

    let mut label = Label {
        id: id.ok_or_else(|| anyhow!("{tag} {text} missing uuid"))?,
        text,
        at,
        kind,
        spin,
        effects,
        fields_autoplaced,
        fields,
        unsupported,
    };
    // Derived on write so it follows the label.
    if label.fields.get(INTERSHEET_REFS) == Some(&intersheet_refs_field(&label)) {
        label.fields.remove(INTERSHEET_REFS);
    }
    Ok(label)
}

const INTERSHEET_REFS: &str = "Intersheetrefs";

fn intersheet_refs_field(label: &Label) -> SymbolField {
    let mut field = SymbolField::new(INTERSHEET_REFS, "${INTERSHEET_REFS}", label.at);
    field.hidden = true;
    field
}

fn parse_label_at(items: SexprList<'_>) -> Result<(Point, LabelSpin)> {
    let x = items.f64(1).context("label at missing or invalid x")?;
    let y = items.f64(2).context("label at missing or invalid y")?;

    let degrees = items.f64(3).unwrap_or(0.0);
    let spin = kicad_angle_to_label_spin(degrees)
        .ok_or_else(|| anyhow!("unsupported label rotation {degrees}; expected a finite angle"))?;
    Ok((Point::new(x, y), spin))
}

fn parse_at(items: SexprList<'_>) -> Result<(Point, Rotation)> {
    let x = items.f64(1).context("at missing or invalid x")?;
    let y = items.f64(2).context("at missing or invalid y")?;

    let degrees = items.i64(3).unwrap_or(0);
    let rotation = Rotation::from_degrees(degrees).ok_or_else(|| {
        anyhow!("unsupported symbol rotation {degrees}; expected 0, 90, 180, or 270")
    })?;
    Ok((Point::new(x, y), rotation))
}

fn parse_wire_points(items: SexprList<'_>) -> Result<(Point, Point)> {
    let mut points = Vec::new();

    for child in items.children_from(1) {
        let Some(list) = SexprList::from_sexpr(child) else {
            continue;
        };

        if list.tag() == Some("xy") {
            points.push(parse_xy(list)?);
        }
    }

    match points.as_slice() {
        [a, b] => Ok((*a, *b)),
        _ => bail!("wire must contain exactly two xy points"),
    }
}

fn parse_xy(items: SexprList<'_>) -> Result<Point> {
    Ok(Point::new(
        items.f64(1).context("xy missing or invalid x")?,
        items.f64(2).context("xy missing or invalid y")?,
    ))
}

fn parse_property(items: SexprList<'_>) -> Result<SymbolField> {
    let private = private_offset(items.items) == 1;
    let cursor = 1 + usize::from(private);

    let name = items.string(cursor).context("property missing name")?;
    let value = items
        .string(cursor + 1)
        .with_context(|| format!("property {name} missing value"))?;
    let mut field = SymbolField::new(name, value, Point::default());
    field.private = private;
    let mut at = None;

    for child in items.children_from(cursor + 2) {
        if child.as_atom() == Some("hide") {
            field.hidden = true;
            continue;
        }

        let Some(list) = SexprList::from_sexpr(child) else {
            field.unsupported.push(child.clone());
            continue;
        };

        match list.tag() {
            Some("at") => {
                at = Some(parse_field_at(list)?);
            }
            Some("hide") => {
                field.hidden = list.bool_or(1, true, "property hide")?;
            }
            Some("show_name") => {
                field.show_name = list.bool_or(1, true, "property show_name")?;
            }
            Some("do_not_autoplace") => {
                field.do_not_autoplace = list.bool_or(1, true, "property do_not_autoplace")?;
            }
            Some("effects") => {
                let parsed = parse_effects(list)?;
                field.effects = parsed.effects;
                field.justify = merge_field_justify(field.justify, parsed.justify);
                field.hidden |= parsed.hidden;
            }
            _ => field.unsupported.push(child.clone()),
        }
    }

    if is_internal_kicad_metadata_property(&field.name) {
        field.hidden = true;
    }
    let (point, rotation_deg) =
        at.with_context(|| format!("property {} missing at", field.name))?;
    field.at = point;
    field.rotation_deg = rotation_deg;

    Ok(field)
}

fn parse_field_at(items: SexprList<'_>) -> Result<(Point, f64)> {
    Ok((
        Point::new(
            items.f64(1).context("property at missing or invalid x")?,
            items.f64(2).context("property at missing or invalid y")?,
        ),
        items.f64(3).unwrap_or(0.0).rem_euclid(360.0),
    ))
}

#[derive(Debug, Clone, PartialEq)]
struct ParsedTextEffects {
    effects: TextEffects,
    justify: Option<FieldJustify>,
    hidden: bool,
}

fn parse_effects(items: SexprList<'_>) -> Result<ParsedTextEffects> {
    let mut effects = TextEffects::default();
    let mut justify = None;
    let mut hidden = false;

    for item in items.children_from(1) {
        let Some(list) = SexprList::from_sexpr(item) else {
            if item.as_atom() == Some("hide") {
                hidden = true;
            } else {
                effects.unsupported.push(item.clone());
            }
            continue;
        };

        match list.tag() {
            Some("font") => {
                effects = parse_font_effects(list, effects)?;
            }
            Some("justify") => {
                justify = merge_field_justify(justify, parse_field_justify(list)?);
            }
            Some("hide") => {
                hidden |= list.bool_or(1, true, "effects hide")?;
            }
            _ => effects.unsupported.push(item.clone()),
        }
    }

    Ok(ParsedTextEffects {
        effects,
        justify,
        hidden,
    })
}

fn parse_font_effects(items: SexprList<'_>, mut effects: TextEffects) -> Result<TextEffects> {
    for item in items.children_from(1) {
        let Some(list) = SexprList::from_sexpr(item) else {
            match item.as_atom() {
                Some("bold") => effects.bold = true,
                Some("italic") => effects.italic = true,
                _ => effects.font_unsupported.push(item.clone()),
            }
            continue;
        };

        match list.tag() {
            Some("size") => {
                effects.font_size = TextSize::new(
                    list.f64(1).context("font size missing or invalid x")?,
                    list.f64(2).context("font size missing or invalid y")?,
                );
            }
            Some("thickness") => {
                effects.thickness = Some(
                    list.f64(1)
                        .context("font thickness missing or invalid value")?,
                );
            }
            Some("bold") => {
                effects.bold = list.bool_or(1, true, "font bold")?;
            }
            Some("italic") => {
                effects.italic = list.bool_or(1, true, "font italic")?;
            }
            _ => effects.font_unsupported.push(item.clone()),
        }
    }

    Ok(effects)
}

fn parse_field_justify(items: SexprList<'_>) -> Result<Option<FieldJustify>> {
    let mut justify = FieldJustify::default();

    for value in items.children_from(1) {
        match value.as_atom() {
            Some("left") => justify.horizontal = Some(FieldHorizontalJustify::Left),
            Some("right") => justify.horizontal = Some(FieldHorizontalJustify::Right),
            Some("top") => justify.vertical = Some(FieldVerticalJustify::Top),
            Some("bottom") => justify.vertical = Some(FieldVerticalJustify::Bottom),
            Some("center") => {
                justify.horizontal = Some(FieldHorizontalJustify::Center);
                justify.vertical = Some(FieldVerticalJustify::Center);
            }
            // KiCad ignores `mirror` on schematic text and drops it on save.
            Some("mirror") => {}
            value => bail!("invalid effects justification {value:?}"),
        }
    }

    Ok((!justify.is_empty()).then_some(justify))
}

fn merge_field_justify(
    existing: Option<FieldJustify>,
    next: Option<FieldJustify>,
) -> Option<FieldJustify> {
    let mut merged = existing.unwrap_or_default();
    if let Some(next) = next {
        if next.horizontal.is_some() {
            merged.horizontal = next.horizontal;
        }
        if next.vertical.is_some() {
            merged.vertical = next.vertical;
        }
    }

    (!merged.is_empty()).then_some(merged)
}

fn parse_pin(items: SexprList<'_>) -> Result<PinInstance> {
    let number = items.string(1).context("pin missing number")?;

    let mut id = None;
    let mut alternate = None;
    let mut unsupported = Vec::new();
    for child in items.children_from(2) {
        let Some(list) = SexprList::from_sexpr(child) else {
            unsupported.push(child.clone());
            continue;
        };
        match list.tag() {
            Some("uuid") => id = list.string(1),
            Some("alternate") => alternate = list.string(1),
            _ => unsupported.push(child.clone()),
        }
    }

    Ok(PinInstance {
        number: number.clone(),
        id: id.ok_or_else(|| anyhow!("pin {number} missing uuid"))?,
        alternate,
        unsupported,
    })
}

fn parse_graphic(items: SexprList<'_>) -> Result<Graphic> {
    let tag = items.tag().context("graphic missing type")?;
    let child = |name: &str| {
        items
            .children_from(1)
            .filter_map(SexprList::from_sexpr)
            .find(|list| list.tag() == Some(name))
            .with_context(|| format!("{tag} missing {name}"))
    };
    let point = |name| parse_xy(child(name)?);
    let text = || -> Result<Box<GraphicText>> {
        let at = child("at")?;
        let parsed = items
            .children_from(2)
            .filter_map(SexprList::from_sexpr)
            .find(|list| list.tag() == Some("effects"))
            .map(parse_effects)
            .transpose()?;
        Ok(Box::new(GraphicText {
            text: items.string(1).context("graphic missing text")?,
            at: parse_xy(at)?,
            angle: match at.get(3) {
                Some(_) => at.f64(3).context("graphic text has invalid angle")?,
                None => 0.0,
            },
            effects: parsed
                .as_ref()
                .map(|parsed| parsed.effects.clone())
                .unwrap_or_default(),
            justify: parsed.as_ref().and_then(|parsed| parsed.justify),
            hidden: parsed.is_some_and(|parsed| parsed.hidden),
        }))
    };
    let (kind, fields): (GraphicKind, &[&str]) = match tag {
        "rectangle" => (
            GraphicKind::Rectangle {
                start: point("start")?,
                end: point("end")?,
            },
            &["start", "end"],
        ),
        "polyline" => {
            let points = child("pts")?
                .children_from(1)
                .map(|node| {
                    let xy =
                        SexprList::from_sexpr(node).context("polyline point must be an xy list")?;
                    if xy.tag() != Some("xy") {
                        bail!("polyline point must be an xy list");
                    }
                    parse_xy(xy)
                })
                .collect::<Result<Vec<_>>>()?;
            if points.len() < 2 {
                bail!("polyline must contain at least two xy points");
            }
            (GraphicKind::Polyline { points }, &["pts"])
        }
        "circle" => (
            GraphicKind::Circle {
                center: point("center")?,
                radius: child("radius")?
                    .f64(1)
                    .context("circle has invalid radius")?,
            },
            &["center", "radius"],
        ),
        "arc" => (
            GraphicKind::Arc {
                start: point("start")?,
                mid: point("mid")?,
                end: point("end")?,
            },
            &["start", "mid", "end"],
        ),
        "text" => (GraphicKind::Text(text()?), &["at", "effects"]),
        "text_box" => (
            GraphicKind::TextBox {
                text: text()?,
                size: point("size")?,
            },
            &["at", "size", "effects"],
        ),
        _ => bail!("unsupported graphic type {tag}"),
    };
    let first_child = if matches!(kind, GraphicKind::Text(_) | GraphicKind::TextBox { .. }) {
        2
    } else {
        1
    };
    let unsupported = items
        .children_from(first_child)
        .filter(|node| {
            let tag = SexprList::from_sexpr(node).and_then(|list| list.tag());
            !tag.is_some_and(|tag| tag == "uuid" || fields.contains(&tag))
        })
        .cloned()
        .collect();
    Ok(Graphic {
        id: child("uuid")?.string(1).context("graphic missing uuid")?,
        kind,
        unsupported,
    })
}

fn graphic_to_sexpr(graphic: &Graphic) -> Sexpr {
    let mut items = vec![Sexpr::symbol(graphic.kind.kicad_tag())];
    let xy = |tag: &str, point: Point| {
        Sexpr::list(vec![
            Sexpr::symbol(tag),
            Sexpr::float(point.x),
            Sexpr::float(point.y),
        ])
    };
    // KiCad writes a text item's `exclude_from_sim` right after its string,
    // and a text box's effects after its margins, stroke and fill.
    let leads_text = |item: &&Sexpr| {
        matches!(
            graphic.kind,
            GraphicKind::Text(_) | GraphicKind::TextBox { .. }
        ) && item.as_list().and_then(list_tag) == Some("exclude_from_sim")
    };
    let mut trailing = None;
    match &graphic.kind {
        GraphicKind::Rectangle { start, end } => {
            items.extend([xy("start", *start), xy("end", *end)])
        }
        GraphicKind::Polyline { points } => {
            let mut pts = vec![Sexpr::symbol("pts")];
            pts.extend(points.iter().copied().map(xy_to_sexpr));
            items.push(Sexpr::list(pts));
        }
        GraphicKind::Circle { center, radius } => items.extend([
            xy("center", *center),
            Sexpr::list(vec![Sexpr::symbol("radius"), Sexpr::float(*radius)]),
        ]),
        GraphicKind::Arc { start, mid, end } => {
            items.extend([xy("start", *start), xy("mid", *mid), xy("end", *end)])
        }
        GraphicKind::Text(text) | GraphicKind::TextBox { text, .. } => {
            items.push(Sexpr::string(&text.text));
            items.extend(graphic.unsupported.iter().filter(leads_text).cloned());
            items.push(Sexpr::list(vec![
                Sexpr::symbol("at"),
                Sexpr::float(text.at.x),
                Sexpr::float(text.at.y),
                Sexpr::float(text.angle),
            ]));
            if let GraphicKind::TextBox { size, .. } = &graphic.kind {
                items.push(xy("size", *size));
            }
            let mut effects = text_effects_to_sexpr(&text.effects, text.justify);
            if text.hidden {
                effects.as_list_mut().unwrap().push(Sexpr::symbol("hide"));
            }
            match graphic.kind {
                GraphicKind::TextBox { .. } => trailing = Some(effects),
                _ => items.push(effects),
            }
        }
    }
    items.extend(
        graphic
            .unsupported
            .iter()
            .filter(|item| !leads_text(item))
            .cloned(),
    );
    items.extend(trailing);
    items.push(Sexpr::list(vec![
        Sexpr::symbol("uuid"),
        Sexpr::string(&graphic.id),
    ]));
    Sexpr::list(items)
}

fn item_to_sexpr(item: &SchItem) -> Sexpr {
    match item {
        SchItem::Symbol(symbol) => symbol_to_sexpr(symbol),
        SchItem::Wire(wire) => wire_to_sexpr(wire),
        SchItem::Junction(junction) => junction_to_sexpr(junction),
        SchItem::NoConnect(no_connect) => no_connect_to_sexpr(no_connect),
        SchItem::Label(label) => label_to_sexpr(label),
        SchItem::Sheet(sheet) => sheet_to_sexpr(sheet),
        SchItem::Graphic(graphic) => graphic_to_sexpr(graphic),
        SchItem::Unsupported(sexpr) => sexpr.clone(),
    }
}

fn no_connect_to_sexpr(no_connect: &NoConnect) -> Sexpr {
    let mut items = vec![
        Sexpr::symbol("no_connect"),
        Sexpr::list(vec![
            Sexpr::symbol("at"),
            Sexpr::float(no_connect.at.x),
            Sexpr::float(no_connect.at.y),
        ]),
    ];
    items.extend(no_connect.unsupported.iter().cloned());
    items.push(Sexpr::list(vec![
        Sexpr::symbol("uuid"),
        Sexpr::string(&no_connect.id),
    ]));
    Sexpr::list(items)
}

/// Serialize one sheet relationship, including retained unplaced sheets.
pub fn sheet_to_sexpr(sheet: &Sheet) -> Sexpr {
    let mut items = vec![Sexpr::symbol("sheet")];
    if let Some(at) = sheet.at {
        items.push(Sexpr::list(vec![
            Sexpr::symbol("at"),
            Sexpr::float(at.x),
            Sexpr::float(at.y),
        ]));
    }
    if let Some(size) = sheet.size {
        items.push(Sexpr::list(vec![
            Sexpr::symbol("size"),
            Sexpr::float(size.x),
            Sexpr::float(size.y),
        ]));
    }
    items.extend(sheet.unsupported.iter().cloned());
    items.push(Sexpr::list(vec![
        Sexpr::symbol("uuid"),
        Sexpr::string(&sheet.id),
    ]));
    items.extend(sheet.name.iter().map(field_to_sexpr));
    items.push(field_to_sexpr(&sheet.file));
    items.extend(sheet.pins.iter().map(sheet_pin_to_sexpr));
    if !sheet.instances.is_empty() {
        items.push(instances_to_sexpr(sheet.instances.iter().map(|instance| {
            (
                instance.project.as_str(),
                instance.path.as_str(),
                std::iter::once(Sexpr::list(vec![
                    Sexpr::symbol("page"),
                    Sexpr::string(&instance.page),
                ]))
                .chain(instance.unsupported.iter().cloned())
                .collect(),
            )
        })));
    }
    Sexpr::list(items)
}

fn sheet_pin_to_sexpr(pin: &SheetPin) -> Sexpr {
    // KiCad justifies the pin label away from the sheet edge it sits on.
    let justify = match pin.rotation {
        Rotation::Deg180 | Rotation::Deg270 => FieldHorizontalJustify::Left,
        Rotation::Deg0 | Rotation::Deg90 => FieldHorizontalJustify::Right,
    };
    let mut items = vec![
        Sexpr::symbol("pin"),
        Sexpr::string(&pin.name),
        Sexpr::symbol(label_shape_token(pin.shape)),
        Sexpr::list(vec![
            Sexpr::symbol("at"),
            Sexpr::float(pin.at.x),
            Sexpr::float(pin.at.y),
            Sexpr::int(pin.rotation.degrees()),
        ]),
        Sexpr::list(vec![Sexpr::symbol("uuid"), Sexpr::string(&pin.id)]),
        text_effects_to_sexpr(
            &pin.effects,
            Some(FieldJustify {
                horizontal: Some(justify),
                vertical: None,
            }),
        ),
    ];
    items.extend(pin.unsupported.iter().cloned());
    Sexpr::list(items)
}

fn symbol_to_sexpr(symbol: &Symbol) -> Sexpr {
    let mut items = vec![Sexpr::symbol("symbol")];
    if let Some(lib_name) = &symbol.lib_name {
        items.push(Sexpr::list(vec![
            Sexpr::symbol("lib_name"),
            Sexpr::string(lib_name),
        ]));
    }
    items.extend([
        Sexpr::list(vec![Sexpr::symbol("lib_id"), Sexpr::string(&symbol.lib_id)]),
        Sexpr::list(vec![
            Sexpr::symbol("at"),
            Sexpr::float(symbol.at.x),
            Sexpr::float(symbol.at.y),
            Sexpr::int(symbol.rotation.degrees()),
        ]),
    ]);
    if let Some(axis) = symbol.mirror {
        items.push(Sexpr::list(vec![
            Sexpr::symbol("mirror"),
            Sexpr::symbol(match axis {
                MirrorAxis::X => "x",
                MirrorAxis::Y => "y",
            }),
        ]));
    }
    items.extend([
        Sexpr::list(vec![Sexpr::symbol("unit"), Sexpr::int(symbol.unit as i64)]),
        Sexpr::list(vec![
            Sexpr::symbol("body_style"),
            Sexpr::int(symbol.body_style as i64),
        ]),
        bool_property_to_sexpr("exclude_from_sim", symbol.exclude_from_sim),
        bool_property_to_sexpr("in_bom", symbol.in_bom),
        bool_property_to_sexpr("on_board", symbol.on_board),
        bool_property_to_sexpr("in_pos_files", symbol.in_pos_files),
        bool_property_to_sexpr("dnp", symbol.dnp),
    ]);

    if symbol.fields_autoplaced {
        items.push(Sexpr::list(vec![
            Sexpr::symbol("fields_autoplaced"),
            Sexpr::symbol("yes"),
        ]));
    }

    items.push(Sexpr::list(vec![
        Sexpr::symbol("uuid"),
        Sexpr::string(&symbol.id),
    ]));

    items.extend(sorted_fields(symbol.fields.values()).map(field_to_sexpr));
    items.extend(symbol.pins.iter().map(pin_to_sexpr));
    items.extend(symbol.unsupported.iter().cloned());
    if !symbol.instances.is_empty() {
        items.push(instances_to_sexpr(symbol.instances.iter().map(
            |instance| {
                let mut path = Vec::new();
                path.extend(instance.reference.iter().map(|reference| {
                    Sexpr::list(vec![Sexpr::symbol("reference"), Sexpr::string(reference)])
                }));
                path.extend(
                    instance.unit.map(|unit| {
                        Sexpr::list(vec![Sexpr::symbol("unit"), Sexpr::int(unit as i64)])
                    }),
                );
                path.extend(instance.unsupported.iter().cloned());
                (instance.project.as_str(), instance.path.as_str(), path)
            },
        )));
    }

    Sexpr::list(items)
}

fn instances_to_sexpr<'a>(
    instances: impl Iterator<Item = (&'a str, &'a str, Vec<Sexpr>)>,
) -> Sexpr {
    let mut projects: Vec<Vec<Sexpr>> = Vec::new();
    let mut previous_project = None;
    for (project, path, children) in instances {
        if previous_project != Some(project) {
            projects.push(vec![Sexpr::symbol("project"), Sexpr::string(project)]);
            previous_project = Some(project);
        }
        let mut path = vec![Sexpr::symbol("path"), Sexpr::string(path)];
        path.extend(children);
        projects
            .last_mut()
            .expect("project started above")
            .push(Sexpr::list(path));
    }
    Sexpr::list(
        std::iter::once(Sexpr::symbol("instances"))
            .chain(projects.into_iter().map(Sexpr::list))
            .collect(),
    )
}

/// Mandatory fields in field-id order, then the rest, then library metadata.
fn field_rank(name: &str) -> u8 {
    match name {
        INTERSHEET_REFS => 0,
        "ki_locked" => 6,
        "ki_keywords" => 7,
        "ki_fp_filters" => 8,
        _ => MANDATORY_FIELDS
            .iter()
            .position(|field| *field == name)
            .map_or(5, |rank| rank as u8),
    }
}

fn sorted_fields<'a>(
    fields: impl Iterator<Item = &'a SymbolField>,
) -> impl Iterator<Item = &'a SymbolField> {
    let mut fields = fields.collect::<Vec<_>>();
    fields.sort_by_key(|field| field_rank(&field.name));
    fields.into_iter()
}

fn bool_property_to_sexpr(name: &str, value: bool) -> Sexpr {
    Sexpr::list(vec![
        Sexpr::symbol(name),
        Sexpr::symbol(if value { "yes" } else { "no" }),
    ])
}

fn wire_to_sexpr(wire: &Wire) -> Sexpr {
    let mut items = vec![
        Sexpr::symbol("wire"),
        Sexpr::list(vec![
            Sexpr::symbol("pts"),
            xy_to_sexpr(wire.a),
            xy_to_sexpr(wire.b),
        ]),
    ];
    if !has_tag(&wire.unsupported, "stroke") {
        items.push(Sexpr::list(vec![
            Sexpr::symbol("stroke"),
            Sexpr::list(vec![Sexpr::symbol("width"), Sexpr::int(0)]),
            Sexpr::list(vec![Sexpr::symbol("type"), Sexpr::symbol("default")]),
        ]));
    }
    items.extend(wire.unsupported.iter().cloned());
    items.push(Sexpr::list(vec![
        Sexpr::symbol("uuid"),
        Sexpr::string(&wire.id),
    ]));
    Sexpr::list(items)
}

fn junction_to_sexpr(junction: &Junction) -> Sexpr {
    let mut items = vec![
        Sexpr::symbol("junction"),
        Sexpr::list(vec![
            Sexpr::symbol("at"),
            Sexpr::float(junction.at.x),
            Sexpr::float(junction.at.y),
        ]),
    ];
    items.extend(junction.unsupported.iter().cloned());
    items.push(Sexpr::list(vec![
        Sexpr::symbol("uuid"),
        Sexpr::string(&junction.id),
    ]));
    Sexpr::list(items)
}

fn label_to_sexpr(label: &Label) -> Sexpr {
    let mut items = vec![
        Sexpr::symbol(label_kind_token(label.kind)),
        Sexpr::string(&label.text),
    ];
    // KiCad writes a netclass flag's `length` right after its text.
    let leads = |item: &&Sexpr| item.as_list().and_then(list_tag) == Some("length");
    items.extend(label.unsupported.iter().filter(leads).cloned());

    if let Some(shape) = label_shape(label.kind) {
        items.push(Sexpr::list(vec![
            Sexpr::symbol("shape"),
            Sexpr::symbol(label_shape_token(shape)),
        ]));
    }

    items.push(Sexpr::list(vec![
        Sexpr::symbol("at"),
        Sexpr::float(label.at.x),
        Sexpr::float(label.at.y),
        Sexpr::int(label_spin_to_kicad_angle(label.spin)),
    ]));

    if label.fields_autoplaced {
        items.push(Sexpr::list(vec![
            Sexpr::symbol("fields_autoplaced"),
            Sexpr::symbol("yes"),
        ]));
    }

    items.push(text_effects_to_sexpr(
        &label.effects,
        Some(label_spin_justify(label.kind, label.spin)),
    ));
    items.push(Sexpr::list(vec![
        Sexpr::symbol("uuid"),
        Sexpr::string(&label.id),
    ]));
    let intersheet_refs = (matches!(label.kind, LabelKind::Global { .. })
        && !label.fields.contains_key(INTERSHEET_REFS))
    .then(|| intersheet_refs_field(label));
    items.extend(
        sorted_fields(intersheet_refs.iter().chain(label.fields.values())).map(field_to_sexpr),
    );
    items.extend(
        label
            .unsupported
            .iter()
            .filter(|item| !leads(item))
            .cloned(),
    );

    Sexpr::list(items)
}

fn field_to_sexpr(field: &SymbolField) -> Sexpr {
    let mut items = vec![Sexpr::symbol("property")];
    if field.private {
        items.push(Sexpr::symbol("private"));
    }
    items.extend([
        Sexpr::string(&field.name),
        Sexpr::string(&field.value),
        Sexpr::list(vec![
            Sexpr::symbol("at"),
            Sexpr::float(field.at.x),
            Sexpr::float(field.at.y),
            angle_to_sexpr(field.rotation_deg.rem_euclid(360.0)),
        ]),
    ]);
    if field.hidden || is_internal_kicad_metadata_property(&field.name) {
        items.push(bool_property_to_sexpr("hide", true));
    }
    items.extend([
        bool_property_to_sexpr("show_name", field.show_name),
        bool_property_to_sexpr("do_not_autoplace", field.do_not_autoplace),
    ]);
    items.push(text_effects_to_sexpr(&field.effects, field.justify));
    items.extend(field.unsupported.iter().cloned());
    Sexpr::list(items)
}

fn pin_to_sexpr(pin: &PinInstance) -> Sexpr {
    let mut items = vec![
        Sexpr::symbol("pin"),
        Sexpr::string(&pin.number),
        Sexpr::list(vec![Sexpr::symbol("uuid"), Sexpr::string(&pin.id)]),
    ];
    if let Some(alternate) = &pin.alternate {
        items.push(Sexpr::list(vec![
            Sexpr::symbol("alternate"),
            Sexpr::string(alternate),
        ]));
    }
    items.extend(pin.unsupported.iter().cloned());
    Sexpr::list(items)
}

fn library_to_sexpr(library: &SymbolLibrary) -> Sexpr {
    let mut items = vec![Sexpr::symbol("lib_symbols")];
    items.extend(
        library
            .definitions
            .values()
            .map(|definition| definition.sexpr.as_ref().clone()),
    );
    items.extend(library.unsupported.iter().cloned());
    Sexpr::list(items)
}

const DEFAULT_PIN_NAMES_OFFSET_IU: i64 = 5080; // 0.508 mm = 20 mil KiCad default

/// KiCad 10 symbol header tags in save order, with the defaults a root symbol gains.
const HEADER_TAGS: [(&str, Option<bool>); 11] = [
    ("extends", None),
    ("power", None),
    ("body_styles", None),
    ("pin_numbers", None),
    ("pin_names", None),
    ("exclude_from_sim", Some(false)),
    ("in_bom", Some(true)),
    ("on_board", Some(true)),
    ("in_pos_files", Some(true)),
    ("duplicate_pin_numbers_are_jumpers", Some(false)),
    ("jumper_pin_groups", None),
];

fn mm_to_iu(value: f64) -> i64 {
    (value * 10_000.0).round() as i64
}

fn normalize_symbol_definition(sexpr: &mut Sexpr) {
    if let SexprKind::List(items) = &mut sexpr.kind
        && list_tag(items) == Some("symbol")
    {
        canonicalize_symbol_children(items, true);
    }
}

fn iu_to_sexpr(iu: i64) -> Sexpr {
    if iu % 10_000 == 0 {
        Sexpr::int(iu / 10_000)
    } else {
        Sexpr::float(iu as f64 / 10_000.0)
    }
}

/// Children of library draw items and properties, and of the lists inside them,
/// in the order KiCad writes them.
const LIBRARY_ITEM_TAGS: [&str; 31] = [
    "exclude_from_sim",
    "start",
    "mid",
    "end",
    "center",
    "radius",
    "pts",
    "at",
    "show_name",
    "do_not_autoplace",
    "face",
    "size",
    "margins",
    "line_spacing",
    "length",
    "thickness",
    "bold",
    "italic",
    "font",
    "justify",
    "hide",
    "href",
    "width",
    "type",
    "color",
    "stroke",
    "fill",
    "name",
    "number",
    "effects",
    "alternate",
];

/// Write a library draw item or property, or a list inside one, the way KiCad
/// does: lengths rounded to IU, flags and defaults spelled out, in KiCad's order.
fn normalize_library_item(sexpr: &mut Sexpr) {
    let SexprKind::List(items) = &mut sexpr.kind else {
        return;
    };
    let Some(tag) = list_tag(items).map(str::to_owned) else {
        return;
    };
    let list = |tag, children: Vec<Sexpr>| {
        Sexpr::list(
            std::iter::once(Sexpr::symbol(tag))
                .chain(children)
                .collect(),
        )
    };
    let stroke = || {
        vec![
            list("width", vec![Sexpr::int(0)]),
            list("type", vec![Sexpr::symbol("default")]),
        ]
    };
    let defaults = match tag.as_str() {
        "alternate" => return,
        "arc" | "bezier" | "circle" | "polyline" | "rectangle" | "text_box" => vec![
            list("stroke", stroke()),
            list("fill", vec![list("type", vec![Sexpr::symbol("none")])]),
        ],
        "stroke" => stroke(),
        "name" | "number" => vec![text_effects_to_sexpr(&TextEffects::default(), None)],
        _ => Vec::new(),
    };
    for child in defaults {
        if !child
            .as_list()
            .and_then(list_tag)
            .is_some_and(|tag| has_tag(items, tag))
        {
            items.push(child);
        }
    }
    for item in &mut items[1..] {
        match &item.kind {
            SexprKind::F64(value) => *item = iu_to_sexpr(mm_to_iu(*value)),
            SexprKind::Symbol(sym) if matches!(sym.as_str(), "hide" | "bold" | "italic") => {
                *item = bool_property_to_sexpr(sym, true);
            }
            _ => normalize_library_item(item),
        }
    }
    items.retain(|item| {
        !item.as_list().is_some_and(|list| {
            list_tag(list) == Some("color")
                && list.len() == 5
                && list[1..].iter().all(|value| atom_f64(value) == Some(0.0))
        })
    });
    if tag == "arc" {
        make_arc_clockwise(items);
    }
    // Atoms, then known children in order, then the rest. A repeated child keeps
    // its place among the others, because KiCad reads them one after another.
    items.sort_by_cached_key(|item| {
        let tag = item
            .as_list()
            .map(|list| list_tag(list).unwrap_or_default());
        let known = LIBRARY_ITEM_TAGS
            .iter()
            .position(|known| tag == Some(*known));
        let alternate = child_atom(item).filter(|_| tag == Some("alternate"));
        (
            tag.is_some(),
            known.unwrap_or(LIBRARY_ITEM_TAGS.len()),
            alternate.map(str::to_owned),
        )
    });
    // Some libraries write a flag both ways, as in `hide (hide yes)`.
    items.dedup_by(|a, b| {
        a == b
            && matches!(
                a.as_list().and_then(list_tag),
                Some("hide" | "bold" | "italic")
            )
    });
}

/// KiCad writes every library arc clockwise.
fn make_arc_clockwise(arc: &mut [Sexpr]) {
    let point = |tag| {
        let at = find_child(arc, tag)?;
        Some([atom_f64(at.get(1)?)?, atom_f64(at.get(2)?)?])
    };
    let (Some(start), Some(mid), Some(end)) = (point("start"), point("mid"), point("end")) else {
        return;
    };
    let turn = (mid[0] - start[0]) * (end[1] - mid[1]) - (mid[1] - start[1]) * (end[0] - mid[0]);
    if turn > 0.0 {
        for child in arc.iter_mut().filter_map(Sexpr::as_list_mut) {
            match list_tag(child) {
                Some("start") => child[0] = Sexpr::symbol("end"),
                Some("end") => child[0] = Sexpr::symbol("start"),
                _ => {}
            }
        }
    }
}

/// Round-trip a library property through the field model so it compares and
/// serializes the way KiCad 10 writes it.
fn normalize_library_property(sexpr: Sexpr) -> Option<Sexpr> {
    let Some(mut field) = SexprList::from_sexpr(&sexpr).and_then(|list| parse_property(list).ok())
    else {
        return Some(sexpr);
    };
    field
        .unsupported
        .retain(|item| item.as_list().and_then(list_tag) != Some("id"));
    match field.name.as_str() {
        "ki_keywords" | "ki_fp_filters" => {
            let value = if field.name == "ki_fp_filters" {
                field
                    .value
                    .split([' ', '\t', '\r', '\n'])
                    .filter(|token| !token.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                field.value
            };
            if value.is_empty() {
                return None;
            }
            field = SymbolField::new(field.name, value, Point::default()).with_hidden(true);
        }
        "ki_locked" => field = SymbolField::new(field.name, "", Point::default()),
        _ => {}
    }
    Some(library_field_to_sexpr(&field))
}

fn library_field_to_sexpr(field: &SymbolField) -> Sexpr {
    let mut property = field_to_sexpr(field);
    normalize_library_item(&mut property);
    property
}

/// KiCad 10 omits `(pin_names ...)` / `(pin_numbers ...)` when they carry only
/// defaults (`offset 0.508` mm = 20 mil and `hide no`), and rounds custom
/// offsets to schematic internal units.
fn normalize_pin_visibility_attr(sexpr: &Sexpr, tag: &str, allow_offset: bool) -> Option<Sexpr> {
    let (mut offset_iu, mut hide, mut extra) = (None, false, Vec::new());
    for child in &sexpr.as_list()?[1..] {
        match child.as_list() {
            None if child.as_atom() == Some("hide") => hide = true,
            Some([t, v])
                if allow_offset && t.as_sym() == Some("offset") && atom_f64(v).is_some() =>
            {
                let iu = mm_to_iu(atom_f64(v).unwrap());
                offset_iu = (iu != DEFAULT_PIN_NAMES_OFFSET_IU).then_some(iu);
            }
            Some([t, v]) if t.as_sym() == Some("hide") && atom_bool(v).is_some() => {
                hide = atom_bool(v).unwrap();
            }
            _ => extra.push(child.clone()),
        }
    }
    let mut result = vec![Sexpr::symbol(tag)];
    if let Some(iu) = offset_iu {
        result.push(Sexpr::list(vec![Sexpr::symbol("offset"), iu_to_sexpr(iu)]));
    }
    if hide {
        result.push(bool_property_to_sexpr("hide", true));
    }
    result.extend(extra);
    (result.len() > 1).then(|| Sexpr::list(result))
}

/// The atom after a list's tag, such as a symbol's name.
fn child_atom(sexpr: &Sexpr) -> Option<&str> {
    sexpr.as_list()?.get(1)?.as_atom()
}

/// Unit names end in `_<unit>_<body_style>`, KiCad's unit sort key.
fn unit_sort_key(unit: &Sexpr) -> (Option<u32>, Option<u32>) {
    let mut suffix = child_atom(unit)
        .unwrap_or("")
        .rsplit('_')
        .map(|part| part.parse::<u32>().ok());
    let body_style = suffix.next().flatten();
    (suffix.next().flatten(), body_style)
}

/// KiCad writes a library symbol as its ordered header attributes, properties,
/// unit sub-symbols (with sorted draw items), then `embedded_fonts`. Normalize
/// KiCad 10 defaults and impose that order in one pass.
fn canonicalize_symbol_children(items: &mut Vec<Sexpr>, top_level: bool) {
    if items.len() <= 2 && !top_level {
        return;
    }
    let (mut header, mut properties) = (Vec::new(), Vec::new());
    let (mut graphics, mut pins) = (Vec::new(), Vec::new());
    let (mut units, mut embedded_fonts) = (Vec::new(), Vec::new());
    for mut child in items.split_off(2) {
        match child.as_list().and_then(list_tag) {
            Some("property") => properties.extend(normalize_library_property(child)),
            Some("symbol") => {
                if let SexprKind::List(sub_items) = &mut child.kind {
                    canonicalize_symbol_children(sub_items, false);
                }
                units.push(child);
            }
            Some("embedded_fonts") => embedded_fonts.push(child),
            Some("pin") => {
                normalize_library_item(&mut child);
                pins.push(child);
            }
            Some("arc" | "bezier" | "circle" | "polyline" | "rectangle" | "text" | "text_box") => {
                normalize_library_item(&mut child);
                graphics.push(child);
            }
            // KiCad ignores an empty parent.
            Some("extends") if top_level && child_atom(&child).is_none_or(str::is_empty) => {}
            Some("power") if top_level && child.as_list().is_some_and(|list| list.len() == 1) => {
                header.push(Sexpr::list(vec![
                    Sexpr::symbol("power"),
                    Sexpr::symbol("global"),
                ]));
            }
            Some(tag @ ("pin_numbers" | "pin_names")) if top_level => {
                header.extend(normalize_pin_visibility_attr(
                    &child,
                    tag,
                    tag == "pin_names",
                ));
            }
            _ => header.push(child),
        }
    }
    let has = |header: &[Sexpr], tag: &str| {
        header
            .iter()
            .any(|child| child.as_list().and_then(list_tag) == Some(tag))
    };
    if top_level && !has(&header, "extends") {
        for (name, default) in HEADER_TAGS {
            if let Some(default) = default
                && !has(&header, name)
            {
                header.push(bool_property_to_sexpr(name, default));
            }
        }
        // KiCad 10 deletes De Morgan drawings that the symbol does not declare.
        if !has(&header, "body_styles")
            && units
                .iter()
                .any(|u| u.as_list().is_some_and(|l| l.len() > 2) && unit_sort_key(u).1 == Some(2))
        {
            header.push(Sexpr::list(vec![
                Sexpr::symbol("body_styles"),
                Sexpr::symbol("demorgan"),
            ]));
        }
        let legacy_description = properties
            .iter()
            .position(|property| symbol_property_name(property) == "ki_description")
            .and_then(|index| {
                parse_property(SexprList::from_sexpr(&properties.remove(index))?).ok()
            })
            .map_or_else(String::new, |field| field.value.trim_ascii().to_owned());
        for (i, name) in MANDATORY_FIELDS.into_iter().enumerate() {
            if !properties.iter().any(|p| symbol_property_name(p) == name) {
                let value = if name == "Description" {
                    &legacy_description
                } else {
                    ""
                };
                properties.push(library_field_to_sexpr(
                    &SymbolField::new(name, value, Point::default()).with_hidden(i >= 2),
                ));
            }
        }
        if !graphics.is_empty() || !pins.is_empty() {
            let name = items.get(1).and_then(Sexpr::as_atom).unwrap_or("");
            let unit_name = format!("{}_1_1", name.rsplit(':').next().unwrap_or(name));
            let index = units
                .iter()
                .position(|unit| child_atom(unit) == Some(&unit_name))
                .unwrap_or_else(|| {
                    units.push(Sexpr::list(vec![
                        Sexpr::symbol("symbol"),
                        Sexpr::string(unit_name),
                    ]));
                    units.len() - 1
                });
            if let Some(unit) = units[index].as_list_mut() {
                unit.append(&mut graphics);
                unit.append(&mut pins);
                canonicalize_symbol_children(unit, false);
            }
        }
        if embedded_fonts.is_empty() {
            embedded_fonts.push(bool_property_to_sexpr("embedded_fonts", false));
        }
    }
    header.sort_by_key(|child| {
        let tag = child.as_list().and_then(list_tag);
        HEADER_TAGS
            .iter()
            .position(|(name, _)| Some(*name) == tag)
            .unwrap_or(HEADER_TAGS.len())
    });
    properties.sort_by_key(|property| field_rank(symbol_property_name(property)));
    graphics.sort_by_cached_key(|item| {
        let item = item.as_list().unwrap_or_default();
        (draw_item_rank(item), draw_item_sort_key(item))
    });
    pins.sort_by(|a, b| {
        let (a, b) = (
            a.as_list().unwrap_or_default(),
            b.as_list().unwrap_or_default(),
        );
        natord::compare(pin_number(a), pin_number(b))
            .then_with(|| draw_item_sort_key(a).cmp(&draw_item_sort_key(b)))
    });
    units.sort_by_cached_key(unit_sort_key);
    items.extend(header);
    items.extend(properties);
    items.extend(graphics);
    items.extend(pins);
    items.extend(units);
    items.extend(embedded_fonts);
}

/// `KICAD_T` order of the graphics a library unit can hold; pins follow them.
fn draw_item_rank(items: &[Sexpr]) -> u8 {
    match list_tag(items) {
        Some("text") => 1,
        Some("text_box") => 2,
        _ => 0,
    }
}

fn pin_number(items: &[Sexpr]) -> &str {
    find_child(items, "number")
        .and_then(|number| number.get(1)?.as_atom())
        .unwrap_or("")
}

const LINE_STYLES: [&str; 6] = [
    "default",
    "solid",
    "dash",
    "dot",
    "dash_dot",
    "dash_dot_dot",
];
const FILL_TYPES: [&str; 7] = [
    "none",
    "outline",
    "background",
    "color",
    "hatch",
    "reverse_hatch",
    "cross_hatch",
];

/// `SCH_SHAPE::compare` in library coordinates (internal units, y up):
/// private flag and position, then `EDA_SHAPE::Compare` (start, end, shape,
/// shape-specific points, vertices, stroke width, line style, fill).
fn draw_item_sort_key(items: &[Sexpr]) -> Vec<i64> {
    let point = |list: &[Sexpr]| -> Option<[i64; 2]> {
        Some([
            mm_to_iu(atom_f64(list.get(1)?)?),
            -mm_to_iu(atom_f64(list.get(2)?)?),
        ])
    };
    let named = |tag: &str| find_child(items, tag).and_then(point).unwrap_or_default();
    let scalar = |list: &[Sexpr], tag: &str| {
        find_child(list, tag)
            .and_then(|child| atom_f64(child.get(1)?))
            .map_or(0, mm_to_iu)
    };
    let token_index = |list: &[Sexpr], tag: &str, tokens: &[&str]| -> i64 {
        let token = find_child(list, tag).and_then(|child| child.get(1)?.as_atom());
        tokens
            .iter()
            .position(|t| Some(*t) == token)
            .map_or(-1, |i| i as i64)
    };
    let private = find_child(items, "private")
        .and_then(|p| p.get(1)?.as_atom())
        .is_some_and(|value| value == "yes");
    let pts = find_child(items, "pts").map_or(Vec::new(), |pts| {
        pts[1..]
            .iter()
            .filter_map(|xy| point(xy.as_list()?))
            .collect()
    });
    let first = pts.first().copied().unwrap_or_default();
    let (position, start, end, shape, rest) = match list_tag(items) {
        Some("rectangle") => {
            let (start, end) = (named("start"), named("end"));
            (start, start, end, 1, Vec::new())
        }
        Some("arc") => {
            let (start, mid, end) = (named("start"), named("mid"), named("end"));
            (circumcenter(start, mid, end), start, end, 2, mid.to_vec())
        }
        Some("circle") => {
            let center = named("center");
            let end = [center[0] + scalar(items, "radius"), center[1]];
            (center, center, end, 3, Vec::new())
        }
        Some("polyline") => {
            let mut rest = vec![pts.len() as i64];
            rest.extend(pts.iter().flatten());
            (first, [0, 0], [0, 0], 4, rest)
        }
        Some("bezier") => {
            let at = |i: usize| pts.get(i).copied().unwrap_or_default();
            (first, first, at(3), 5, [at(1), at(2)].concat())
        }
        _ => {
            return [i64::from(private)]
                .into_iter()
                .chain(named("at"))
                .collect();
        }
    };
    let stroke = find_child(items, "stroke").unwrap_or_default();
    let mut key = vec![i64::from(private)];
    key.extend([position, start, end].concat());
    key.push(shape);
    key.extend(rest);
    key.push(scalar(stroke, "width"));
    key.push(token_index(stroke, "type", &LINE_STYLES));
    key.push(token_index(
        find_child(items, "fill").unwrap_or_default(),
        "type",
        &FILL_TYPES,
    ));
    key
}

fn circumcenter(a: [i64; 2], b: [i64; 2], c: [i64; 2]) -> [i64; 2] {
    let [ax, ay, bx, by, cx, cy] = [a[0], a[1], b[0], b[1], c[0], c[1]].map(|v| v as f64);
    let d = 2.0 * (ax * (by - cy) + bx * (cy - ay) + cx * (ay - by));
    if d == 0.0 {
        return a;
    }
    let (a2, b2, c2) = (ax * ax + ay * ay, bx * bx + by * by, cx * cx + cy * cy);
    [
        ((a2 * (by - cy) + b2 * (cy - ay) + c2 * (ay - by)) / d).round() as i64,
        ((a2 * (cx - bx) + b2 * (ax - cx) + c2 * (bx - ax)) / d).round() as i64,
    ]
}

fn symbol_property_name(property: &Sexpr) -> &str {
    property.as_list().and_then(property_name).unwrap_or("")
}

fn property_name(items: &[Sexpr]) -> Option<&str> {
    items.get(1 + private_offset(items))?.as_atom()
}

fn is_internal_kicad_metadata_property(name: &str) -> bool {
    matches!(name, "ki_keywords" | "ki_fp_filters")
}

fn paper_to_sexpr(paper: &Paper) -> Sexpr {
    match paper {
        Paper::Named { name, portrait } => {
            let mut items = vec![Sexpr::symbol("paper"), Sexpr::string(name)];
            if *portrait {
                items.push(Sexpr::symbol("portrait"));
            }
            Sexpr::list(items)
        }
        Paper::Custom {
            width_mm,
            height_mm,
        } => Sexpr::list(vec![
            Sexpr::symbol("paper"),
            Sexpr::string("User"),
            Sexpr::float(*width_mm),
            Sexpr::float(*height_mm),
        ]),
    }
}

fn parse_paper(items: SexprList<'_>) -> Result<Paper> {
    let name = items.string(1).context("paper missing name")?;

    if name == "User" {
        return Ok(Paper::Custom {
            width_mm: items
                .f64(2)
                .context("custom paper missing or invalid width")?,
            height_mm: items
                .f64(3)
                .context("custom paper missing or invalid height")?,
        });
    }

    let mut portrait = false;
    for value in items.children_from(2) {
        match value.as_atom() {
            Some("portrait") => portrait = true,
            value => bail!("named paper {name} has invalid option {value:?}"),
        }
    }
    Ok(Paper::Named { name, portrait })
}

fn xy_to_sexpr(point: Point) -> Sexpr {
    Sexpr::list(vec![
        Sexpr::symbol("xy"),
        Sexpr::float(point.x),
        Sexpr::float(point.y),
    ])
}

fn angle_to_sexpr(degrees: f64) -> Sexpr {
    let rounded = degrees.round();
    if (degrees - rounded).abs() < 1e-9 {
        Sexpr::int(rounded as i64)
    } else {
        Sexpr::float(degrees)
    }
}

fn text_effects_to_sexpr(effects: &TextEffects, justify: Option<FieldJustify>) -> Sexpr {
    let mut font_items = vec![
        Sexpr::symbol("font"),
        Sexpr::list(vec![
            Sexpr::symbol("size"),
            Sexpr::float(effects.font_size.x),
            Sexpr::float(effects.font_size.y),
        ]),
    ];

    if let Some(thickness) = effects.thickness {
        font_items.push(Sexpr::list(vec![
            Sexpr::symbol("thickness"),
            Sexpr::float(thickness),
        ]));
    }
    if effects.bold {
        font_items.push(Sexpr::list(vec![
            Sexpr::symbol("bold"),
            Sexpr::symbol("yes"),
        ]));
    }
    if effects.italic {
        font_items.push(Sexpr::list(vec![
            Sexpr::symbol("italic"),
            Sexpr::symbol("yes"),
        ]));
    }
    font_items.extend(effects.font_unsupported.iter().cloned());

    let mut items = vec![Sexpr::symbol("effects"), Sexpr::list(font_items)];
    if let Some(justify) = justify {
        let atoms = field_justify_atoms(justify);
        if !atoms.is_empty() {
            let mut justify_items = vec![Sexpr::symbol("justify")];
            justify_items.extend(atoms.into_iter().map(Sexpr::symbol));
            items.push(Sexpr::list(justify_items));
        }
    }
    items.extend(effects.unsupported.iter().cloned());

    Sexpr::list(items)
}

pub(crate) fn label_kind_token(kind: LabelKind) -> &'static str {
    match kind {
        LabelKind::Local => "label",
        LabelKind::Global { .. } => "global_label",
        LabelKind::Hierarchical { .. } => "hierarchical_label",
        LabelKind::Directive { .. } => "netclass_flag",
    }
}

fn default_label_shape_for_tag(tag: &str) -> LabelShape {
    match tag {
        "global_label" => LabelShape::Bidirectional,
        "hierarchical_label" => LabelShape::Input,
        "netclass_flag" | "directive_label" => LabelShape::Round,
        _ => LabelShape::Input,
    }
}

fn parse_label_shape(value: &Sexpr) -> Option<LabelShape> {
    match value.as_atom()? {
        "input" => Some(LabelShape::Input),
        "output" => Some(LabelShape::Output),
        "bidirectional" => Some(LabelShape::Bidirectional),
        "tri_state" => Some(LabelShape::TriState),
        "passive" => Some(LabelShape::Passive),
        "dot" => Some(LabelShape::Dot),
        "round" => Some(LabelShape::Round),
        "diamond" => Some(LabelShape::Diamond),
        "rectangle" => Some(LabelShape::Rectangle),
        _ => None,
    }
}

fn label_shape_token(shape: LabelShape) -> &'static str {
    match shape {
        LabelShape::Input => "input",
        LabelShape::Output => "output",
        LabelShape::Bidirectional => "bidirectional",
        LabelShape::TriState => "tri_state",
        LabelShape::Passive => "passive",
        LabelShape::Dot => "dot",
        LabelShape::Round => "round",
        LabelShape::Diamond => "diamond",
        LabelShape::Rectangle => "rectangle",
    }
}

fn label_shape(kind: LabelKind) -> Option<LabelShape> {
    match kind {
        LabelKind::Local => None,
        LabelKind::Global { shape }
        | LabelKind::Hierarchical { shape }
        | LabelKind::Directive { shape } => Some(shape),
    }
}

fn kicad_angle_to_label_spin(degrees: f64) -> Option<LabelSpin> {
    if !degrees.is_finite() {
        return None;
    }

    let normalized = degrees.rem_euclid(360.0);

    // KiCad applies EDA_ANGLE::KeepUpright() before deriving label spin. The
    // later effects/justify block carries the LEFT/BOTTOM distinction.
    if normalized <= 45.0 || normalized >= 315.0 || (normalized > 135.0 && normalized <= 225.0) {
        Some(LabelSpin::Right)
    } else {
        Some(LabelSpin::Up)
    }
}

fn label_spin_to_kicad_angle(spin: LabelSpin) -> i64 {
    match spin {
        LabelSpin::Right => 0,
        LabelSpin::Up => 90,
        LabelSpin::Left => 180,
        LabelSpin::Bottom => 270,
    }
}

fn label_spin_from_justify(spin: LabelSpin, justify: FieldJustify) -> LabelSpin {
    match justify.horizontal {
        Some(FieldHorizontalJustify::Right) if spin.is_vertical() => LabelSpin::Bottom,
        Some(FieldHorizontalJustify::Right) => LabelSpin::Left,
        Some(FieldHorizontalJustify::Left) if spin.is_vertical() => LabelSpin::Up,
        Some(FieldHorizontalJustify::Left) => LabelSpin::Right,
        Some(FieldHorizontalJustify::Center) | None => spin,
    }
}

fn label_spin_justify(kind: LabelKind, spin: LabelSpin) -> FieldJustify {
    let vertical = match kind {
        LabelKind::Local => Some(FieldVerticalJustify::Bottom),
        LabelKind::Global { .. } | LabelKind::Hierarchical { .. } | LabelKind::Directive { .. } => {
            None
        }
    };
    FieldJustify::new(Some(spin.horizontal_justify()), vertical)
}

fn field_justify_atoms(justify: FieldJustify) -> Vec<&'static str> {
    let mut atoms = Vec::new();

    match justify.horizontal {
        Some(FieldHorizontalJustify::Left) => atoms.push("left"),
        Some(FieldHorizontalJustify::Right) => atoms.push("right"),
        Some(FieldHorizontalJustify::Center) | None => {}
    }
    match justify.vertical {
        Some(FieldVerticalJustify::Top) => atoms.push("top"),
        Some(FieldVerticalJustify::Bottom) => atoms.push("bottom"),
        Some(FieldVerticalJustify::Center) | None => {}
    }

    atoms
}

/// Read-only view over a parsed S-expression list.
///
/// KiCad parsers use this instead of repeatedly combining `as_list`, indexed
/// access, and atom conversion. The underlying expressions remain available so
/// unknown children can still be retained verbatim.
#[derive(Clone, Copy)]
struct SexprList<'a> {
    items: &'a [Sexpr],
}

impl<'a> SexprList<'a> {
    fn from_sexpr(value: &'a Sexpr) -> Option<Self> {
        Some(Self {
            items: value.as_list()?,
        })
    }

    fn tag(self) -> Option<&'a str> {
        self.items.first().and_then(Sexpr::as_sym)
    }

    fn get(self, index: usize) -> Option<&'a Sexpr> {
        self.items.get(index)
    }

    fn atom(self, index: usize) -> Option<&'a str> {
        self.get(index)?.as_atom()
    }

    fn string(self, index: usize) -> Option<String> {
        self.atom(index).map(str::to_string)
    }

    fn i64(self, index: usize) -> Option<i64> {
        atom_i64(self.get(index)?)
    }

    fn f64(self, index: usize) -> Option<f64> {
        atom_f64(self.get(index)?)
    }

    fn bool_or(self, index: usize, default: bool, field: &str) -> Result<bool> {
        let Some(value) = self.get(index) else {
            return Ok(default);
        };
        atom_bool(value).with_context(|| format!("{field} must be yes or no"))
    }

    fn children_from(self, index: usize) -> impl Iterator<Item = &'a Sexpr> {
        self.items.get(index..).unwrap_or_default().iter()
    }
}

pub(crate) fn find_child<'a>(items: &'a [Sexpr], tag: &str) -> Option<&'a [Sexpr]> {
    items.iter().find_map(|item| {
        let list = item.as_list()?;
        (list_tag(list) == Some(tag)).then_some(list)
    })
}

fn has_tag(items: &[Sexpr], tag: &str) -> bool {
    items.iter().any(|item| {
        item.as_list()
            .is_some_and(|items| list_tag(items) == Some(tag))
    })
}

fn list_tag(items: &[Sexpr]) -> Option<&str> {
    items.first().and_then(Sexpr::as_sym)
}

fn parse_mirror_axis(value: &Sexpr) -> Option<MirrorAxis> {
    match value.as_atom()? {
        "x" => Some(MirrorAxis::X),
        "y" => Some(MirrorAxis::Y),
        _ => None,
    }
}

fn atom_i64(value: &Sexpr) -> Option<i64> {
    match &value.kind {
        SexprKind::Int(value) => Some(*value),
        SexprKind::F64(value)
            if value.is_finite()
                && value.fract() == 0.0
                && *value >= i64::MIN as f64
                && *value <= i64::MAX as f64 =>
        {
            Some(*value as i64)
        }
        SexprKind::F64(_) => None,
        SexprKind::Symbol(value) | SexprKind::String(value) => value.parse().ok(),
        SexprKind::List(_) => None,
    }
}

fn atom_bool(value: &Sexpr) -> Option<bool> {
    match value.as_atom()? {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

fn atom_f64(value: &Sexpr) -> Option<f64> {
    let value = match &value.kind {
        SexprKind::F64(value) => Some(*value),
        SexprKind::Int(value) => Some(*value as f64),
        SexprKind::Symbol(value) | SexprKind::String(value) => value.parse().ok(),
        SexprKind::List(_) => None,
    }?;
    value.is_finite().then_some(value)
}

/// Decode the brace escapes KiCad applies before displaying text.
pub(crate) fn unescape_text(source: &str) -> String {
    let characters = source.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(source.len());
    let mut index = 0;
    while index < characters.len() {
        if characters[index] != '{' {
            output.push(characters[index]);
            index += 1;
            continue;
        }

        let previous = index.checked_sub(1).map(|index| characters[index]);
        let mut depth = 1;
        let mut end = index + 1;
        while end < characters.len() && depth > 0 {
            match characters[end] {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            end += 1;
        }
        let terminated = depth == 0;
        let token_end = if terminated {
            end - 1
        } else {
            characters.len()
        };
        let token = characters[index + 1..token_end].iter().collect::<String>();
        let token = unescape_text(&token);

        if !terminated {
            output.push('{');
            output.push_str(&token);
        } else if matches!(previous, Some('$' | '~' | '^' | '_')) {
            output.push('{');
            output.push_str(&token);
            output.push('}');
        } else if let Some(value) = unescaped_token(&token) {
            output.push_str(value);
        } else {
            output.push('{');
            output.push_str(&token);
            output.push('}');
        }
        index = end;
    }
    output
}

fn unescaped_token(token: &str) -> Option<&'static str> {
    match token {
        "dblquote" => Some("\""),
        "quote" => Some("'"),
        "lt" => Some("<"),
        "gt" => Some(">"),
        "backslash" => Some("\\"),
        "slash" => Some("/"),
        "bar" => Some("|"),
        "comma" => Some(","),
        "colon" => Some(":"),
        "space" => Some(" "),
        "dollar" => Some("$"),
        "tab" => Some("\t"),
        "return" => Some("\n"),
        "brace" => Some("{"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KICAD_10_SYMBOL_FIXTURE: &str = include_str!("../test-data/kicad-10/shared1.kicad_sch");
    const KICAD_10_ITEM_KINDS_FIXTURE: &str =
        include_str!("../test-data/kicad-10/item-kinds.kicad_sch");
    const KICAD_10_UNSUPPORTED_FIXTURE: &str =
        include_str!("../test-data/kicad-10/unsupported-items.kicad_sch");
    const KICAD_10_RESAVED_FIXTURE: &str =
        include_str!("../test-data/kicad-10/resaved-child-sheet.kicad_sch");

    const SAMPLE: &str = r#"
(kicad_sch
  (version 20260306)
  (generator "eeschema")
  (uuid "page-1")
  (paper "A4")
  (lib_symbols
    (symbol "Device:R"
      (property "Reference" "R")
      (symbol "R_1_1"
        (pin passive line (at 0 0 0) (length 2.54)
          (name "1")
          (number "1")
        )
      )
    )
  )
  (junction
    (at 20 20)
    (diameter 0)
    (color 0 0 0 0)
    (uuid "junction-1")
  )
  (wire
    (pts (xy 10 20) (xy 30 20))
    (stroke (width 0) (type solid) (color 0 0 0 0))
    (uuid "wire-1")
  )
  (symbol
    (lib_id "Device:R")
    (at 10 20 90)
    (unit 1)
    (body_style 1)
    (fields_autoplaced yes)
    (uuid "sym-1")
    (property "Reference" "R1" (at 10 17.46 0) (effects (font (size 1.27 1.27)) (justify left top)))
    (property "Value" "10k" (at 10 22.54 90) (hide yes) (do_not_autoplace))
    (property "Footprint" "Resistor_SMD:R_0402" (at 10 20 0) (hide yes))
    (pin "1" (uuid "pin-1"))
    (pin "2" (uuid "pin-2"))
  )
  (sheet_instances
    (path "/" (page "2"))
  )
)
"#;

    #[test]
    fn parses_supported_items() {
        let document = SchDocument::from_kicad_sch(SAMPLE).expect("parse schematic");

        assert_eq!(document.pages.len(), 1);
        assert_eq!(document.pages[0].id, "page-1");
        assert_eq!(document.pages[0].library.definitions.len(), 1);
        assert_eq!(document.pages[0].items.len(), 4);

        let SchItem::Symbol(symbol) = &document.pages[0].items[2] else {
            panic!("expected symbol");
        };
        assert_eq!(symbol.lib_id, "Device:R");
        assert_eq!(symbol.at, Point::new(10.0, 20.0));
        assert_eq!(symbol.rotation, Rotation::Deg90);
        assert!(symbol.fields_autoplaced);
        assert_eq!(symbol.field_value("Reference").unwrap(), "R1");
        assert_eq!(
            symbol.field("Reference").unwrap().at,
            Point::new(10.0, 17.46)
        );
        assert_eq!(
            symbol.field("Reference").unwrap().justify,
            Some(FieldJustify::new(
                Some(FieldHorizontalJustify::Left),
                Some(FieldVerticalJustify::Top),
            ))
        );
        assert_eq!(symbol.field("Value").unwrap().rotation_deg, 90.0);
        assert!(symbol.field("Value").unwrap().hidden);
        assert!(symbol.field("Value").unwrap().do_not_autoplace);
        assert_eq!(
            symbol.field_value("Footprint").unwrap(),
            "Resistor_SMD:R_0402"
        );
        assert!(symbol.field("Footprint").unwrap().hidden);
        assert_eq!(symbol.pins.len(), 2);

        let SchItem::Wire(wire) = &document.pages[0].items[1] else {
            panic!("expected wire");
        };
        assert_eq!(wire.a, Point::new(10.0, 20.0));
        assert_eq!(wire.b, Point::new(30.0, 20.0));

        let SchItem::Junction(junction) = &document.pages[0].items[0] else {
            panic!("expected junction");
        };
        assert_eq!(junction.id, "junction-1");
        assert_eq!(junction.at, Point::new(20.0, 20.0));
    }

    #[test]
    fn accepts_repeats_and_mirrored_text_like_kicad() {
        let library_symbol = &SAMPLE[SAMPLE.find("    (symbol \"Device:R\"").unwrap()
            ..SAMPLE.find("  )\n  (junction").unwrap()];
        let later_symbol = library_symbol.replace("(length 2.54)", "(length 5.08)");
        let source = SAMPLE
            .replacen(
                library_symbol,
                &format!("{library_symbol}{later_symbol}"),
                1,
            )
            .replace("(justify left top)", "(justify left mirror top)")
            .replace(
                "    (pin \"1\" (uuid",
                "    (property \"Value\" \"22k\" (at 1 2 0))\n    (pin \"1\" (uuid",
            )
            .replace(
                "  (sheet_instances",
                r#"  (netclass_flag "" (length 2.54) (shape round) (at 0 0 0) (uuid "flag-1")
    (property "Netclass" "HV" (at 0 0 0))
    (property "Netclass" "Power" (at 0 0 0)))
  (sheet_instances"#,
            );
        let page = parse_kicad_sch_page(None, &source).unwrap();

        let definition = page
            .library
            .definitions
            .get("Device:R")
            .unwrap()
            .sexpr
            .to_string();
        assert!(definition.contains("5.08") && !definition.contains("2.54"));
        let symbol = page.items.iter().find_map(|item| match item {
            SchItem::Symbol(symbol) => Some(symbol),
            _ => None,
        });
        let symbol = symbol.unwrap();
        assert_eq!(symbol.field_value("Value"), Some("10k"));
        assert_eq!(
            symbol.field("Reference").unwrap().justify,
            Some(FieldJustify::new(
                Some(FieldHorizontalJustify::Left),
                Some(FieldVerticalJustify::Top),
            ))
        );

        // KiCad keeps the first of each repeat, so their order must survive a save.
        let saved = page.to_kicad_sch();
        for [first, second] in [
            [r#""Value" "10k""#, r#""Value" "22k""#],
            [r#""Netclass" "HV""#, r#""Netclass" "Power""#],
        ] {
            assert!(saved.find(first).unwrap() < saved.find(second).unwrap());
        }
        let reopened = parse_kicad_sch_page(None, &saved).unwrap();
        assert_eq!(reopened.to_kicad_sch(), saved);
    }

    #[test]
    fn duplicate_ids_increment_like_kicad() {
        let symbol = &SAMPLE
            [SAMPLE.find("  (symbol\n").unwrap()..SAMPLE.find("  (sheet_instances").unwrap()];
        let rect = concat!(
            "  (rectangle (start 0 0) (end 10 10) (stroke (width 0) (type default)) ",
            "(fill (type none)) (uuid \"2a9674a1-79f5-440b-979f-7638894d2fb0\"))\n"
        );
        let source = SAMPLE
            .replacen(symbol, &format!("{symbol}{symbol}{rect}{rect}"), 1)
            .replace("sym-1", "2a9674a1-79f5-440b-979f-7638894d2fa2")
            .replace("wire-1", "2a9674a1-79f5-440b-979f-7638894d2fa3");
        let ids = |source: &str| {
            parse_kicad_sch_page(None, source)
                .unwrap()
                .items
                .iter()
                .filter_map(|item| match item {
                    SchItem::Symbol(symbol) => Some(symbol.id.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let expected = [
            "2a9674a1-79f5-440b-979f-7638894d2fa2",
            "2a9674a1-79f5-440b-979f-7638894d2fa4",
        ];
        assert_eq!(ids(&source), expected);
        let unique = with_unique_ids(&source).unwrap();
        assert_eq!(ids(&unique), expected);
        assert!(matches!(
            with_unique_ids(&unique).unwrap(),
            Cow::Borrowed(_)
        ));

        let mut page = parse_kicad_sch_page(None, &source).unwrap();
        let rect_ids: Vec<_> = page
            .items
            .iter()
            .filter_map(|item| match item {
                SchItem::Graphic(g) => Some(g.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            rect_ids,
            [
                "2a9674a1-79f5-440b-979f-7638894d2fb0",
                "2a9674a1-79f5-440b-979f-7638894d2fb1",
            ]
        );
        assert_eq!(crate::patch_page_source(&source, &page).unwrap(), None);
        page.items.retain(|item| !matches!(item, SchItem::Wire(_)));
        let patched = crate::patch_page_source(&source, &page).unwrap().unwrap();
        assert_eq!(parse_kicad_sch_page(None, &patched).unwrap(), page);
    }

    #[test]
    fn rejects_unsupported_schematic_versions() {
        for (version, expected) in [
            ("20211123", "open and save the project in KiCad 9"),
            ("20231120", "kicad-cli sch upgrade"),
            (
                "20260101",
                "unsupported KiCad schematic version 20260101; expected KiCad 9",
            ),
            ("20270101", "20270101 is newer than KiCad 10"),
        ] {
            let error =
                SchDocument::from_kicad_sch(&SAMPLE.replace("20260306", version)).unwrap_err();
            assert!(error.to_string().contains(expected));
        }
    }

    #[test]
    fn kicad_9_fixture_roundtrips_and_preserves_source_on_noop() {
        let source = include_str!("../../pcb-sch/test/kicad-bom/layout.kicad_sch");
        let document = SchDocument::from_kicad_sch(source).unwrap();
        assert!(!document.pages[0].library.definitions.is_empty());
        assert!(
            document.pages[0]
                .items
                .iter()
                .any(|item| matches!(item, SchItem::Symbol(_)))
        );
        assert_eq!(
            crate::patch_page_source(source, &document.pages[0]).unwrap(),
            None
        );
        let exported = document.pages[0].to_kicad_sch();
        assert!(exported.contains("(version 20260306)"));
        assert_eq!(SchDocument::from_kicad_sch(&exported).unwrap(), document);
    }

    #[test]
    fn kicad_9_normalizes_empty_values_but_preserves_literal_text() {
        let source = SAMPLE
            .replace("\"10k\"", "\"~\"")
            .replace("(name \"1\")", "(name \"~\")")
            .replace("(number \"1\")", "(number \"~\")")
            .replace(
                "(paper \"A4\")",
                "(paper \"A4\") (text \"~\" (at 10 10 0) (uuid \"text-1\"))",
            );
        let modern = SchDocument::from_kicad_sch(&source).unwrap();
        let legacy_source = source.replace("20260306", "20250114");
        let legacy = SchDocument::from_kicad_sch(&legacy_source).unwrap();
        let symbol = |doc: &SchDocument| {
            doc.pages[0]
                .items
                .iter()
                .find_map(|item| {
                    if let SchItem::Symbol(symbol) = item {
                        Some(symbol.field_value("Value").unwrap().to_owned())
                    } else {
                        None
                    }
                })
                .unwrap()
        };
        assert_eq!(symbol(&modern), "~");
        assert_eq!(symbol(&legacy), "");
        let exported = legacy.pages[0].to_kicad_sch();
        assert!(exported.contains("(name \"\""));
        assert!(exported.contains("(number \"\""));
        assert!(!exported.contains("(name \"~\")"));
        assert!(!exported.contains("(number \"~\")"));
        assert!(exported.contains("(text \"~\""));
        assert_eq!(SchDocument::from_kicad_sch(&exported).unwrap(), legacy);
        assert_eq!(
            crate::patch_page_source(&legacy_source, &legacy.pages[0]).unwrap(),
            None
        );
    }

    #[test]
    fn kicad_9_alternate_body_style_survives_migration() {
        let source = SAMPLE
            .replace("20260306", "20250114")
            .replace("(body_style 1)", "(convert 2)")
            .replace("R_1_1", "R_1_2");
        let document = SchDocument::from_kicad_sch(&source).unwrap();
        let SchItem::Symbol(symbol) = &document.pages[0].items[2] else {
            panic!("expected symbol");
        };
        assert_eq!(symbol.body_style, 2);
        let exported = document.pages[0].to_kicad_sch();
        assert!(exported.contains("(body_styles demorgan)"));
        assert!(exported.contains("(body_style 2)"));
        assert!(!exported.contains("(convert"));
        assert_eq!(SchDocument::from_kicad_sch(&exported).unwrap(), document);
        assert_eq!(
            crate::patch_page_source(&source, &document.pages[0]).unwrap(),
            None
        );
    }

    #[test]
    fn malformed_supported_electrical_item_is_an_error() {
        let content = SAMPLE.replace("(pts (xy 10 20) (xy 30 20))", "(pts (xy 10 20))");

        let error = SchDocument::from_kicad_sch(&content).unwrap_err();

        assert!(error.to_string().contains("wire must contain exactly two"));
    }

    #[test]
    fn parses_and_formats_label_items() {
        let content = SAMPLE.replace(
            r#"  (symbol
"#,
            r#"  (label "SDA"
    (at 40 20 180)
    (effects (font (size 1.5 1.5) (thickness 0.15) (bold yes) (italic yes)) (justify right bottom))
    (uuid "label-local")
  )
  (label "RAW_ANGLE"
    (at 70 20 181.5)
    (effects (font (size 1.27 1.27)))
    (uuid "label-raw-angle")
  )
  (global_label "RESET"
    (shape input)
    (at 50 20 90)
    (effects (font (size 1.27 1.27)) (justify left))
    (uuid "label-global")
  )
  (hierarchical_label "BUS"
    (shape output)
    (at 60 20 270)
    (effects (font (size 1.27 1.27)) (justify right))
    (uuid "label-hier")
  )
  (netclass_flag ""
    (length 2.54)
    (shape round)
    (at 80 20 0)
    (effects (font (size 1.27 1.27)))
    (uuid "directive")
    (property "Net Class" "Power" (at 80 20 0))
  )
  (symbol
"#,
        );
        let document = SchDocument::from_kicad_sch(&content).expect("parse schematic");

        let SchItem::Label(local) = &document.pages[0].items[2] else {
            panic!("expected local label");
        };
        assert_eq!(local.kind, LabelKind::Local);
        assert_eq!(local.text, "SDA");
        assert_eq!(local.at, Point::new(40.0, 20.0));
        assert_eq!(local.spin, LabelSpin::Left);
        assert_eq!(local.effects.font_size, TextSize::new(1.5, 1.5));
        assert_eq!(local.effects.thickness, Some(0.15));
        assert!(local.effects.bold);
        assert!(local.effects.italic);

        let SchItem::Label(raw_angle) = &document.pages[0].items[3] else {
            panic!("expected raw-angle label");
        };
        assert_eq!(raw_angle.spin, LabelSpin::Right);

        let SchItem::Label(global) = &document.pages[0].items[4] else {
            panic!("expected global label");
        };
        assert_eq!(
            global.kind,
            LabelKind::Global {
                shape: LabelShape::Input,
            }
        );
        assert_eq!(global.spin, LabelSpin::Up);

        let SchItem::Label(hierarchical) = &document.pages[0].items[5] else {
            panic!("expected hierarchical label");
        };
        assert_eq!(
            hierarchical.kind,
            LabelKind::Hierarchical {
                shape: LabelShape::Output,
            }
        );
        assert_eq!(hierarchical.spin, LabelSpin::Bottom);

        let SchItem::Label(directive) = &document.pages[0].items[6] else {
            panic!("expected directive label");
        };
        assert_eq!(
            directive.kind,
            LabelKind::Directive {
                shape: LabelShape::Round,
            }
        );
        assert_eq!(directive.at, Point::new(80.0, 20.0));
        assert!(directive.fields.contains_key("Net Class"));

        let formatted = document.pages[0].to_kicad_sch();
        let reparsed = SchDocument::from_kicad_sch(&formatted).expect("reparse schematic");

        assert_eq!(reparsed.pages[0].items, document.pages[0].items);
    }

    #[test]
    fn semantic_text_effect_edits_are_serialized() {
        let content = SAMPLE.replace(
            r#"  (symbol
"#,
            r#"  (label "EDIT" (at 40 20 0)
    (effects (font (size 1.27 1.27)) (justify left bottom))
    (uuid "label-edit"))
  (symbol
"#,
        );
        let mut document = SchDocument::from_kicad_sch(&content).unwrap();
        let label = document.pages[0]
            .items
            .iter_mut()
            .find_map(|item| match item {
                SchItem::Label(label) => Some(label),
                _ => None,
            })
            .unwrap();
        label.effects.font_size = TextSize::new(2.0, 2.0);
        label.effects.bold = true;

        let formatted = document.pages[0].to_kicad_sch();
        let reparsed = SchDocument::from_kicad_sch(&formatted).unwrap();
        let SchItem::Label(label) = &reparsed.pages[0].items[2] else {
            panic!("expected label");
        };
        assert_eq!(label.effects.font_size, TextSize::new(2.0, 2.0));
        assert!(label.effects.bold);
    }

    #[test]
    fn placed_pin_alternate_round_trips() {
        let content = SAMPLE.replace(
            r#"(pin "1" (uuid "pin-1"))"#,
            r#"(pin "1" (alternate "ALT") (uuid "pin-1"))"#,
        );
        let document = SchDocument::from_kicad_sch(&content).unwrap();
        let SchItem::Symbol(symbol) = &document.pages[0].items[2] else {
            panic!("expected symbol");
        };
        assert_eq!(symbol.pins[0].alternate.as_deref(), Some("ALT"));

        let reparsed = SchDocument::from_kicad_sch(&document.pages[0].to_kicad_sch()).unwrap();
        assert_eq!(reparsed, document);
    }

    #[test]
    fn parses_raw_symbol_definition() {
        let definition = SymbolDefinition::from_kicad_symbol_sexpr(
            r#"(symbol "Device:C" (property "Reference" "C"))"#,
        )
        .expect("parse symbol definition");

        assert_eq!(definition.lib_id, "Device:C");
    }

    #[test]
    fn parses_wrapped_symbol_definition() {
        let definition = SymbolDefinition::from_kicad_symbol_sexpr(
            r#"(kicad_symbol_lib (version 20240214) (symbol "Device:R"))"#,
        )
        .expect("parse wrapped symbol definition");

        assert_eq!(definition.lib_id, "Device:R");
    }

    #[test]
    fn symbol_definition_children_have_canonical_order() {
        let kicad_order = SymbolDefinition::from_kicad_symbol_sexpr(
            r#"(symbol "Device:L"
              (pin_numbers (hide yes))
              (in_bom yes)
              (property "Reference" "L")
              (property "Value" "10u")
              (symbol "L_1_1" (pin passive line (at 0 0 0) (length 2.54) (name "1") (number "1")))
              (embedded_fonts no))"#,
        )
        .unwrap();
        // A flattened derived symbol trails its properties after the units
        // and drops embedded_fonts wherever the merge happened to put it.
        let flattened_order = SymbolDefinition::from_kicad_symbol_sexpr(
            r#"(symbol "Device:L"
              (pin_numbers (hide yes))
              (in_bom yes)
              (symbol "L_1_1" (pin passive line (at 0 0 0) (length 2.54) (name "1") (number "1")))
              (property "Value" "10u")
              (embedded_fonts no)
              (property "Reference" "L"))"#,
        )
        .unwrap();

        assert_eq!(kicad_order, flattened_order);
        let tags = kicad_order
            .sexpr
            .as_list()
            .unwrap()
            .iter()
            .skip(2)
            .map(|child| child.as_list().and_then(|list| list_tag(list)).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            tags,
            [
                "pin_numbers",
                "exclude_from_sim",
                "in_bom",
                "on_board",
                "in_pos_files",
                "duplicate_pin_numbers_are_jumpers",
                "property",
                "property",
                "property",
                "property",
                "property",
                "symbol",
                "embedded_fonts"
            ]
        );
    }

    #[test]
    fn normalizes_symbol_definitions_like_kicad_10() {
        let parse = |body: &str| {
            let def = SymbolDefinition::from_kicad_symbol_sexpr(&format!(
                r#"(symbol "Device:J" {body})"#
            ))
            .unwrap();
            let mut again = (*def.sexpr).clone();
            normalize_symbol_definition(&mut again);
            assert_eq!(*def.sexpr, again, "not idempotent: {body}");
            def
        };
        for (input, expected) in [
            ("(pin_numbers (hide no)) (pin_names (offset 0.5080))", ""),
            (
                "(pin_numbers hide) (pin_names (offset 0.508) (hide yes))",
                "(pin_numbers (hide yes)) (pin_names (hide yes))",
            ),
            (
                "(pin_names (hide yes) (offset 0.25401))",
                "(pin_names (offset 0.254) (hide yes))",
            ),
            (
                "(pin_names (offset 0.0) (hide no))",
                "(pin_names (offset 0))",
            ),
            ("(power)", "(power global)"),
            (
                "(in_bom no) (pin_names (offset 1)) (pin_numbers hide) (body_styles demorgan) (power local)",
                "(power local) (body_styles demorgan) (pin_numbers (hide yes)) (pin_names (offset 1)) (in_bom no)",
            ),
            ("(on_board yes) (in_bom yes) (exclude_from_sim no)", ""),
            (
                r#"(extends "") (duplicate_pin_numbers_are_jumpers yes)"#,
                "(duplicate_pin_numbers_are_jumpers yes)",
            ),
            (
                r#"(property "Reference" "J" (id 0) (at 0 0 0) (effects (font (size 1.27 1.27) italic) hide))"#,
                r#"(property "Reference" "J" (at 0 0 0) (show_name no) (do_not_autoplace no) (hide yes) (effects (font (size 1.27 1.27) (italic yes))))"#,
            ),
            (
                r#"(property "ki_description" " legacy " (at 1 1 0))"#,
                r#"(property "Description" "legacy" (at 0 0 0) (hide yes))"#,
            ),
            (
                r#"(property "ki_description" "old" (at 1 1 0)) (property "Description" "new" (at 1 2 0))"#,
                r#"(property "Description" "new" (at 1 2 0))"#,
            ),
            (
                r#"(property "ki_keywords" "rf sma" (at 0 -19 90) (show_name yes))
                   (property "ki_fp_filters" "  SMA*\t\r\nBNC*\u{00A0}X  " (at 0 -22 0))
                   (property "ki_locked" "1" (at 1 2 90) (hide yes))"#,
                r#"(property "ki_locked" "" (at 0 0 0))
                   (property "ki_keywords" "rf sma" (at 0 0 0) (hide yes))
                   (property "ki_fp_filters" "SMA* BNC*\u{00A0}X" (at 0 0 0) (hide yes))"#,
            ),
            (
                r#"(property "ki_keywords" "" (at 0 0 0)) (property "ki_fp_filters" " \t\r\n " (at 0 0 0))"#,
                "",
            ),
            (
                r#"(pin passive line (at 1.00004 0.00 0) (length 2.54) hide (name "~") (number "1") (alternate "Z" input line) (alternate "A" output line))"#,
                r#"(symbol "J_1_1" (pin passive line (at 1 0 0) (length 2.54) (hide yes) (name "~" (effects (font (size 1.27 1.27)))) (number "1" (effects (font (size 1.27 1.27)))) (alternate "A" output line) (alternate "Z" input line)))"#,
            ),
            // A second save must find KiCad's form of these, not write the library's back.
            (
                r#"(pin passive line hide (hide yes) (at 0 0 0) (name "A") (length 2.54) (number "1"))"#,
                r#"(symbol "J_1_1" (pin passive line (at 0 0 0) (length 2.54) (hide yes) (name "A" (effects (font (size 1.27 1.27)))) (number "1" (effects (font (size 1.27 1.27))))))"#,
            ),
            (
                r#"(arc (start 2.54 2.54) (end 2.54 0) (mid 3.81 1.27) (stroke (width 0.1))) (arc (start 2.54 0) (mid 3.81 1.27) (end 2.54 2.54))"#,
                r#"(symbol "J_1_1" (arc (start 2.54 2.54) (mid 3.81 1.27) (end 2.54 0) (stroke (width 0) (type default)) (fill (type none))) (arc (start 2.54 2.54) (mid 3.81 1.27) (end 2.54 0) (stroke (width 0.1) (type default)) (fill (type none))))"#,
            ),
            (
                r#"(property "Reference" "J" (at -2.54383 5.080000000000001 0))"#,
                r#"(property "Reference" "J" (at -2.5438 5.08 0))"#,
            ),
            (
                r#"(property "Manufacturer" "Example") (property "Reference" "J") (property "Value" "1k")"#,
                r#"(property "Reference" "J") (property "Value" "1k") (property "Manufacturer" "Example")"#,
            ),
            (
                r#"(symbol "J_1_2" (circle (center 0 0) (radius 1) (stroke (width 0) (type default) (color 0 0 0 0)) (fill (type none) (color 0 0 0 0))))"#,
                r#"(body_styles demorgan) (symbol "J_1_2" (circle (center 0 0) (radius 1) (stroke (width 0) (type default)) (fill (type none))))"#,
            ),
        ] {
            assert_eq!(parse(input), parse(expected), "{input}");
        }
        for (a, b) in [
            ("(pin_names (offset 0.254))", ""),
            ("(in_pos_files no)", ""),
            ("(duplicate_pin_numbers_are_jumpers yes)", ""),
            ("(embedded_fonts yes)", ""),
            // The last flag wins.
            (
                "(pin power_in line (at 0 0 0) (hide no) hide)",
                "(pin power_in line (at 0 0 0) (hide no))",
            ),
            // KiCad joins both point lists.
            (
                "(polyline (pts (xy 0 0) (xy 1 0)) (pts (xy 1 1) (xy 0 1)))",
                "(polyline (pts (xy 1 1) (xy 0 1)))",
            ),
            (
                r#"(property "ki_keywords" "rf bnc" (at 0 0 0))"#,
                r#"(property "ki_keywords" "rf sma" (at 0 0 0))"#,
            ),
            (
                r#"(property "A" "1" (at 0 0 0)) (property "B" "2" (at 0 0 0))"#,
                r#"(property "B" "2" (at 0 0 0)) (property "A" "1" (at 0 0 0))"#,
            ),
        ] {
            assert_ne!(parse(a), parse(b), "{a} vs {b}");
        }
        // Empty lists, repeated nodes, and a derived symbol's description survive.
        for (input, kept) in [
            ("(future ())", "future"),
            ("(circle (center 0 0) (radius 1) ())", "()"),
            (
                r#"(jumper_pin_groups ("1" "2")) (jumper_pin_groups ("3" "4"))"#,
                "\"1\" \"2\"",
            ),
            (
                r#"(extends "Base") (property "ki_description" "old" (at 0 0 0))"#,
                "old",
            ),
        ] {
            let text = parse(input).sexpr.to_string();
            assert!(text.contains(kept), "{input}: {text}");
        }
        // Derived symbols (`extends`) preserve explicit flags without gaining root defaults.
        let derived = parse(r#"(extends "Base")"#);
        assert_eq!(derived.sexpr.as_list().unwrap().len(), 3);
        let derived_flags =
            parse(r#"(extends "Base") (duplicate_pin_numbers_are_jumpers yes) (in_bom no)"#);
        assert_eq!(
            derived_flags.sexpr.as_list().unwrap()[2..],
            [
                Sexpr::list(vec![Sexpr::symbol("extends"), Sexpr::string("Base")]),
                bool_property_to_sexpr("in_bom", false),
                bool_property_to_sexpr("duplicate_pin_numbers_are_jumpers", true),
            ]
        );
    }

    #[test]
    fn kicad_10_symbol_file_round_trips_semantically() {
        let document =
            SchDocument::from_kicad_sch(KICAD_10_SYMBOL_FIXTURE).expect("parse KiCad 10 fixture");
        let symbol = document.pages[0]
            .items
            .iter()
            .find_map(|item| match item {
                SchItem::Symbol(symbol) => Some(symbol),
                _ => None,
            })
            .expect("placed symbol");

        assert!(symbol.in_bom);
        assert!(symbol.on_board);
        assert!(symbol.in_pos_files);
        assert!(!symbol.dnp);
        assert!(!symbol.instances.is_empty());
        assert!(symbol.field("Reference").unwrap().unsupported.is_empty());

        let formatted = document.pages[0].to_kicad_sch();
        assert!(formatted.contains(&format!("(generator_version \"{GENERATOR_VERSION}\")")));
        let reparsed = SchDocument::from_kicad_sch(&formatted).expect("reparse KiCad 10 fixture");
        assert_eq!(reparsed, document);
    }

    #[test]
    fn kicad_10_saved_sheet_round_trips_byte_identically() {
        for fixture in [
            KICAD_10_RESAVED_FIXTURE,
            KICAD_10_UNSUPPORTED_FIXTURE,
            KICAD_10_ITEM_KINDS_FIXTURE,
        ] {
            // Git may check the fixture out with CRLF on Windows.
            let fixture = fixture.replace("\r\n", "\n");
            let document = SchDocument::from_kicad_sch(&fixture).unwrap();
            let expected = fixture
                .replace("(generator \"eeschema\")", "(generator \"diode\")")
                .replace(
                    "(generator_version \"10.0\")",
                    &format!("(generator_version \"{GENERATOR_VERSION}\")"),
                );
            assert_eq!(document.pages[0].to_kicad_sch(), expected);
        }
    }

    #[test]
    fn kicad_10_mixed_items_round_trip_semantically() {
        let document = SchDocument::from_kicad_sch(KICAD_10_UNSUPPORTED_FIXTURE)
            .expect("parse KiCad 10 fixture");
        let unsupported = document.pages[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SchItem::Unsupported(sexpr) => Some(sexpr),
                _ => None,
            })
            .collect::<Vec<_>>();
        let contains = |tag| {
            unsupported.iter().any(|sexpr| {
                sexpr
                    .as_list()
                    .is_some_and(|items| list_tag(items) == Some(tag))
            })
        };

        assert!(!contains("text"));
        assert!(document.pages[0].items.iter().any(|item| matches!(
            item,
            SchItem::Graphic(Graphic {
                kind: GraphicKind::Text(_),
                ..
            })
        )));
        assert_eq!(
            document.pages[0]
                .items
                .iter()
                .filter(|item| matches!(item, SchItem::NoConnect(_)))
                .count(),
            2
        );
        assert!(document.pages[0].items.iter().any(
            |item| matches!(item, SchItem::Sheet(sheet) if sheet.file_name() == "aSheet.kicad_sch" && sheet.pins.len() == 2)
        ));

        let formatted = document.pages[0].to_kicad_sch();
        let reparsed = SchDocument::from_kicad_sch(&formatted).expect("reparse KiCad 10 fixture");
        assert_eq!(reparsed, document);
    }

    #[test]
    fn parses_bare_fields_autoplaced_token() {
        let content = SAMPLE.replace("(fields_autoplaced yes)", "(fields_autoplaced)");
        let document = SchDocument::from_kicad_sch(&content).expect("parse schematic");
        let SchItem::Symbol(symbol) = &document.pages[0].items[2] else {
            panic!("expected symbol");
        };

        assert!(symbol.fields_autoplaced);
    }

    #[test]
    fn label_fields_autoplaced_round_trips_without_properties() {
        let content = SAMPLE.replace(
            "  (sheet_instances",
            r#"  (label "NET"
    (at 20 20 0)
    (fields_autoplaced yes)
    (effects (font (size 1.27 1.27)))
    (uuid "label-1")
  )
  (sheet_instances"#,
        );
        let document = SchDocument::from_kicad_sch(&content).expect("parse schematic");
        let label = document.pages[0]
            .items
            .iter()
            .find_map(|item| match item {
                SchItem::Label(label) if label.id == "label-1" => Some(label),
                _ => None,
            })
            .expect("parsed label");
        assert!(label.fields_autoplaced);
        assert!(label.fields.is_empty());

        let formatted = document.pages[0].to_kicad_sch();
        let reparsed = SchDocument::from_kicad_sch(&formatted).expect("reparse schematic");
        let label = reparsed.pages[0]
            .items
            .iter()
            .find_map(|item| match item {
                SchItem::Label(label) if label.id == "label-1" => Some(label),
                _ => None,
            })
            .expect("round-tripped label");

        assert!(label.fields_autoplaced);
        assert!(label.fields.is_empty());
    }

    #[test]
    fn hides_internal_metadata_in_placed_symbols() {
        let content = SAMPLE.replace(
            r#"    (pin "1" (uuid "pin-1"))"#,
            r#"    (property "ki_keywords" "R res resistor" (at 10 20 0)
      (effects (font (size 1.27 1.27))))
    (property "ki_fp_filters" "R_*" (at 10 20 0)
      (effects (font (size 1.27 1.27))))
    (pin "1" (uuid "pin-1"))"#,
        );
        let document = SchDocument::from_kicad_sch(&content).expect("parse schematic");

        let SchItem::Symbol(symbol) = &document.pages[0].items[2] else {
            panic!("expected symbol");
        };
        assert!(symbol.field("ki_keywords").unwrap().hidden);
        assert!(symbol.field("ki_fp_filters").unwrap().hidden);

        let formatted = document.pages[0].to_kicad_sch();
        let root = parse(&formatted).expect("parse formatted schematic");
        let items = root.as_list().expect("formatted schematic root");
        let symbol = items
            .iter()
            .filter_map(Sexpr::as_list)
            .find(|items| list_tag(items) == Some("symbol"))
            .expect("formatted symbol");
        assert!(find_child(find_property(symbol, "ki_keywords").unwrap(), "hide").is_some());
        assert!(find_child(find_property(symbol, "ki_fp_filters").unwrap(), "hide").is_some());
    }

    #[test]
    fn parses_and_formats_portrait_named_paper() {
        let content = SAMPLE.replace(r#"(paper "A4")"#, r#"(paper "A4" portrait)"#);
        let document = SchDocument::from_kicad_sch(&content).expect("parse schematic");

        assert_eq!(
            document.pages[0].paper,
            Paper::Named {
                name: "A4".to_string(),
                portrait: true,
            }
        );

        let formatted = document.pages[0].to_kicad_sch();
        let formatted_root = parse(&formatted).expect("parse formatted schematic");
        let formatted_items = formatted_root.as_list().expect("formatted schematic root");
        let paper = find_child(formatted_items, "paper").expect("formatted paper");
        assert_eq!(paper.get(1).and_then(Sexpr::as_atom), Some("A4"));
        assert_eq!(paper.get(2).and_then(Sexpr::as_atom), Some("portrait"));
    }

    #[test]
    fn exports_document_coordinates_as_kicad_page_coordinates() {
        let document = SchDocument::from_kicad_sch(SAMPLE).expect("parse schematic");
        let formatted = document.pages[0].to_kicad_sch();
        let root = parse(&formatted).expect("parse formatted schematic");
        let items = root.as_list().expect("formatted schematic root");

        let symbol = items
            .iter()
            .filter_map(Sexpr::as_list)
            .find(|items| list_tag(items) == Some("symbol"))
            .expect("formatted symbol");
        let at = find_child(symbol, "at").expect("formatted symbol at");
        assert_eq!(at.get(1).and_then(atom_f64), Some(10.0));
        assert_eq!(at.get(2).and_then(atom_f64), Some(20.0));
        assert_eq!(at.get(3).and_then(atom_i64), Some(90));

        let wire = items
            .iter()
            .filter_map(Sexpr::as_list)
            .find(|items| list_tag(items) == Some("wire"))
            .expect("formatted wire");
        let pts = find_child(wire, "pts").expect("formatted wire points");
        let xy = pts
            .iter()
            .filter_map(Sexpr::as_list)
            .find(|items| list_tag(items) == Some("xy"))
            .expect("formatted wire point");
        assert_eq!(xy.get(1).and_then(atom_f64), Some(10.0));
        assert_eq!(xy.get(2).and_then(atom_f64), Some(20.0));
    }

    fn find_property<'a>(items: &'a [Sexpr], name: &str) -> Option<&'a [Sexpr]> {
        items
            .iter()
            .filter_map(Sexpr::as_list)
            .find(|items| list_tag(items) == Some("property") && property_name(items) == Some(name))
    }
}
