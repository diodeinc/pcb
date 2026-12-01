use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, bail};
use petgraph::unionfind::UnionFind;

use super::{
    ComponentIdentity, ComponentNode, ComponentOrigin, ConnectionGroup, ConnectionOrigin,
    ConnectivityGraph, IslandRef, SymbolLocation, Terminal,
};
use crate::{
    Label, LabelKind, Point, SchDocument, SchItem, SchPage, Sheet, Symbol, SymbolSlotKey,
    symbol::{self, PowerScope},
};

#[path = "bus.rs"]
mod bus;
pub(crate) use bus::{bus_aliases, is_bus_junction};

const SCH_IU_PER_MM: f64 = 10_000.0;

/// Controls whether invisible KiCad symbol pins participate in reduction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinVisibility {
    IncludeHidden,
    VisibleOnly,
}

impl PinVisibility {
    fn includes(self, hidden: bool) -> bool {
        self == Self::IncludeHidden || !hidden
    }
}

/// KiCad connectivity plus the physical items that formed each island.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalConnectivity {
    pub graph: ConnectivityGraph,
    pub islands: BTreeMap<IslandRef, PhysicalIsland>,
}

/// Physical provenance for one connected KiCad geometry island.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PhysicalIsland {
    pub items: BTreeSet<ConnectivityItemRef>,
    pub named_drivers: BTreeMap<String, BTreeSet<ConnectivityItemRef>>,
    /// Native hidden-power names and their owners, not removable schematic items.
    pub implicit_power_drivers: BTreeMap<String, BTreeSet<SymbolLocation>>,
    pub names: BTreeSet<String>,
    pub terminals: BTreeSet<Terminal>,
    pub(crate) pins: BTreeSet<PhysicalPinRef>,
    pub(crate) pin_terminals: BTreeMap<PhysicalPinRef, Terminal>,
}

/// Exact identity of one placed KiCad symbol pin.
///
/// This stays separate from [`Terminal`]: terminals describe semantic
/// equivalence, while reconciliation needs to distinguish physical pins that
/// share one logical name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PhysicalPinRef {
    page_id: String,
    symbol_id: String,
    number: String,
    point: GridPoint,
}

impl PhysicalPinRef {
    pub(crate) fn new(
        page_id: impl Into<String>,
        symbol_id: impl Into<String>,
        number: impl Into<String>,
        point: Point,
    ) -> Self {
        Self {
            page_id: page_id.into(),
            symbol_id: symbol_id.into(),
            number: number.into(),
            point: point.into(),
        }
    }

    pub(crate) fn is_on_symbol(&self, location: &SymbolLocation) -> bool {
        self.page_id == location.page_id && self.symbol_id == location.symbol_id
    }

    pub(crate) fn no_connect_target(&self) -> crate::analysis::NoConnectTarget {
        crate::analysis::NoConnectTarget {
            page_id: self.page_id.clone(),
            symbol_id: self.symbol_id.clone(),
            pin_number: self.number.clone(),
            at: Point::new(
                self.point.x as f64 / SCH_IU_PER_MM,
                self.point.y as f64 / SCH_IU_PER_MM,
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConnectivityItemRef {
    Symbol {
        page_id: String,
        id: String,
    },
    Wire {
        page_id: String,
        id: String,
    },
    Junction {
        page_id: String,
        id: String,
    },
    NoConnect {
        page_id: String,
        id: String,
    },
    Label {
        page_id: String,
        id: String,
    },
    SheetPin {
        page_id: String,
        sheet_id: String,
        pin_id: String,
    },
}

pub(crate) fn reduce_with_provenance(
    document: &SchDocument,
    pin_visibility: PinVisibility,
) -> Result<PhysicalConnectivity> {
    Ok(reduce_with_provenance_impl(document, pin_visibility, false)?.0)
}

pub(crate) fn reduce_with_provenance_and_pins(
    document: &SchDocument,
    pin_visibility: PinVisibility,
) -> Result<(PhysicalConnectivity, BTreeMap<PhysicalPinRef, Terminal>)> {
    reduce_with_provenance_impl(document, pin_visibility, true)
}

pub(crate) struct InspectionReduction {
    pub(crate) visible: PhysicalConnectivity,
    pub(crate) hidden: PhysicalConnectivity,
    pub(crate) pins: BTreeMap<PhysicalPinRef, Terminal>,
    pub(crate) visible_managed: Vec<Terminal>,
    pub(crate) hidden_managed: Vec<Terminal>,
}

pub(crate) fn reduce_with_provenance_both(
    document: &SchDocument,
    parallel: bool,
) -> Result<InspectionReduction> {
    let page_results = map_page_connectables(
        document,
        PinVisibility::IncludeHidden,
        parallel,
        |id, page_components, mut connectables| {
            let (mut page_pins, mut vis_managed, mut hid_managed) =
                (Vec::new(), Vec::new(), Vec::new());
            let mut has_hidden = false;
            for item in &connectables {
                has_hidden |= item.hidden;
                let Some(terminal) = &item.terminal else {
                    continue;
                };
                if let Some(pin) = &item.pin {
                    page_pins.push((pin.clone(), terminal.clone()));
                }
                if matches!(
                    terminal,
                    Terminal::ComponentPin {
                        component: ComponentIdentity::ManagedPath(_),
                        ..
                    }
                ) {
                    (if item.hidden {
                        &mut hid_managed
                    } else {
                        &mut vis_managed
                    })
                    .push(terminal.clone());
                }
            }
            let (visible_groups, hidden_groups) = if has_hidden {
                let mut vis: Vec<_> = connectables.iter().filter(|i| !i.hidden).cloned().collect();
                let (v, h) = if parallel {
                    rayon::join(
                        || reduce_page_groups(&id, &mut vis),
                        || reduce_page_groups(&id, &mut connectables),
                    )
                } else {
                    (
                        reduce_page_groups(&id, &mut vis),
                        reduce_page_groups(&id, &mut connectables),
                    )
                };
                (Some(v), h)
            } else {
                (None, reduce_page_groups(&id, &mut connectables))
            };
            (
                page_components,
                hidden_groups,
                visible_groups,
                page_pins,
                vis_managed,
                hid_managed,
            )
        },
    )?;

    let any_hidden = page_results.iter().any(|(_, _, v, ..)| v.is_some());
    let (mut components, mut hidden_groups, mut visible_groups) =
        (Vec::new(), Vec::new(), Vec::new());
    let (mut hidden_islands, mut visible_islands, mut pins) =
        (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    let (mut visible_managed, mut hidden_managed) = (Vec::new(), Vec::new());
    let collect_groups = |groups: &mut Vec<ScopedConnectionGroup>,
                          islands: &mut BTreeMap<_, _>,
                          mut incoming: Vec<ScopedConnectionGroup>| {
        for g in &mut incoming {
            islands.insert(g.island.clone(), std::mem::take(&mut g.provenance));
        }
        groups.extend(incoming);
    };
    for (page_components, h_groups, v_groups, page_pins, vis_m, hid_m) in page_results {
        components.extend(page_components);
        pins.extend(page_pins);
        visible_managed.extend(vis_m);
        hidden_managed.extend(hid_m);
        if any_hidden {
            let v = v_groups.unwrap_or_else(|| h_groups.clone());
            collect_groups(&mut visible_groups, &mut visible_islands, v);
        }
        collect_groups(&mut hidden_groups, &mut hidden_islands, h_groups);
    }
    components.sort();
    components.dedup();
    let make = |comps, groups, islands| PhysicalConnectivity {
        graph: ConnectivityGraph {
            components: comps,
            groups: merge_scoped_groups(groups),
        },
        islands,
    };
    let hidden = make(components.clone(), hidden_groups, hidden_islands);
    let visible = if any_hidden {
        make(components, visible_groups, visible_islands)
    } else {
        hidden.clone()
    };
    Ok(InspectionReduction {
        visible,
        hidden,
        pins,
        visible_managed,
        hidden_managed,
    })
}

fn reduce_page_groups(id: &str, connectables: &mut Vec<Connectable>) -> Vec<ScopedConnectionGroup> {
    let mut union_find = UnionFind::new(connectables.len());
    union_internal_connections(connectables, &mut union_find);
    union_touching(connectables, &mut union_find);
    resolve_legacy_power_drivers(connectables, &mut union_find);
    union_same_page_drivers(connectables, &mut union_find);
    connection_groups(id, std::mem::take(connectables), union_find)
}

fn reduce_with_provenance_impl(
    document: &SchDocument,
    pin_visibility: PinVisibility,
    collect_pins: bool,
) -> Result<(PhysicalConnectivity, BTreeMap<PhysicalPinRef, Terminal>)> {
    let page_results = map_page_connectables(
        document,
        pin_visibility,
        true,
        |id, page_components, mut connectables| {
            let page_pins: Vec<_> = if collect_pins {
                connectables
                    .iter()
                    .filter_map(|item| Some((item.pin.clone()?, item.terminal.clone()?)))
                    .collect()
            } else {
                Vec::new()
            };
            let page_groups = reduce_page_groups(&id, &mut connectables);
            (page_components, page_groups, page_pins)
        },
    )?;

    let (mut components, mut groups, mut islands, mut pins) =
        (Vec::new(), Vec::new(), BTreeMap::new(), BTreeMap::new());
    for (page_components, mut page_groups, page_pins) in page_results {
        components.extend(page_components);
        for group in &mut page_groups {
            islands.insert(group.island.clone(), std::mem::take(&mut group.provenance));
        }
        groups.extend(page_groups);
        pins.extend(page_pins);
    }
    components.sort();
    components.dedup();
    Ok((
        PhysicalConnectivity {
            graph: ConnectivityGraph {
                components,
                groups: merge_scoped_groups(groups),
            },
            islands,
        },
        pins,
    ))
}

pub(crate) struct PageInstance<'a> {
    pub(crate) page: &'a SchPage,
    pub(crate) id: String,
    pub(crate) child_ids: BTreeMap<String, String>,
}

pub(crate) fn page_instances(document: &SchDocument) -> Result<Vec<PageInstance<'_>>> {
    if document.root_page_ids.is_empty() {
        bail!("schematic document has no explicit root pages");
    }
    let mut by_file = BTreeMap::new();
    for page in &document.pages {
        let Some(file_name) = page.file_name.as_deref() else {
            continue;
        };
        let file_name = crate::sheet_file("", file_name)?;
        if by_file.insert(file_name.clone(), page).is_some() {
            bail!("multiple schematic pages use file name {file_name}");
        }
    }
    let mut by_id = BTreeMap::new();
    for page in &document.pages {
        if by_id.insert(page.id.as_str(), page).is_some() {
            bail!("multiple schematic pages use id {}", page.id);
        }
    }

    let mut instances = Vec::new();
    let mut root_ids = BTreeSet::new();
    for root_id in &document.root_page_ids {
        if !root_ids.insert(root_id) {
            bail!("root page {root_id} is listed more than once");
        }
        let root = by_id
            .get(root_id.as_str())
            .copied()
            .with_context(|| format!("root page {root_id} is not present in the document"))?;
        collect_page_instances(
            root,
            root.id.clone(),
            &by_file,
            &mut BTreeSet::new(),
            &mut instances,
        )?;
    }
    Ok(instances)
}

fn collect_page_instances<'a>(
    page: &'a SchPage,
    id: String,
    by_file: &BTreeMap<String, &'a SchPage>,
    active_files: &mut BTreeSet<String>,
    instances: &mut Vec<PageInstance<'a>>,
) -> Result<()> {
    let file_name = page
        .file_name
        .as_deref()
        .map(|name| crate::sheet_file("", name))
        .transpose()?;
    if let Some(file_name) = &file_name
        && !active_files.insert(file_name.clone())
    {
        bail!("recursive schematic hierarchy through {file_name}");
    }

    // KiCad's sheet list visits child sheets by position, then UUID.
    let mut sheets = page
        .items
        .iter()
        .filter_map(|item| match item {
            SchItem::Sheet(sheet) => Some(sheet),
            _ => None,
        })
        .collect::<Vec<_>>();
    sheets.sort_by(|a, b| {
        let position = |sheet: &Sheet| sheet.at.map(|at| (at.x, at.y)).unwrap_or_default();
        position(a)
            .partial_cmp(&position(b))
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut child_ids = BTreeMap::new();
    let children = sheets
        .into_iter()
        .map(|sheet| {
            let child_file = resolve_file_name(page, sheet.file_name())?;
            let child_page = by_file.get(&child_file).copied().ok_or_else(|| {
                anyhow!(
                    "sheet {} on page {} references missing page {child_file}",
                    sheet.id,
                    page.id
                )
            })?;
            let child_id = format!("{id}/{}", sheet.id);
            if child_ids
                .insert(sheet.id.clone(), child_id.clone())
                .is_some()
            {
                bail!("page {} contains duplicate sheet id {}", page.id, sheet.id);
            }
            Ok((child_page, child_id))
        })
        .collect::<Result<Vec<_>>>()?;
    instances.push(PageInstance {
        page,
        id,
        child_ids,
    });
    for (child, child_id) in children {
        collect_page_instances(child, child_id, by_file, active_files, instances)?;
    }
    if let Some(file_name) = file_name {
        active_files.remove(&file_name);
    }
    Ok(())
}

pub(crate) fn resolve_file_name(parent: &SchPage, child: &str) -> Result<String> {
    crate::sheet_file(parent.file_name.as_deref().unwrap_or_default(), child)
}

/// Page indices by project-relative file name, for best-effort hierarchy
/// walks. Pages without a valid file name are skipped; among pages sharing a
/// file name the last wins.
pub(crate) struct PagesByFile(BTreeMap<String, usize>);

impl PagesByFile {
    pub(crate) fn new(pages: &[SchPage]) -> Self {
        Self(
            pages
                .iter()
                .enumerate()
                .filter_map(|(index, page)| {
                    Some((
                        crate::sheet_file("", page.file_name.as_deref()?).ok()?,
                        index,
                    ))
                })
                .collect(),
        )
    }

    /// The index of the page a sheet on `parent` refers to, if loaded.
    pub(crate) fn child(&self, parent: &SchPage, sheet: &Sheet) -> Option<usize> {
        let file = resolve_file_name(parent, sheet.file_name()).ok()?;
        self.0.get(&file).copied()
    }
}

/// Traverse hierarchy and decode page connectables in parallel when multi-page.
fn map_page_connectables<T: Send>(
    document: &SchDocument,
    pin_visibility: PinVisibility,
    parallel: bool,
    f: impl Fn(String, Vec<ComponentNode>, Vec<Connectable>) -> T + Sync,
) -> Result<Vec<T>> {
    use rayon::prelude::*;

    let instances = page_instances(document)?;
    let buses = bus::collect(&instances, &document.bus_aliases)?;
    let mut instance_counts = BTreeMap::new();
    for instance in &instances {
        *instance_counts
            .entry(instance.page.id.as_str())
            .or_insert(0usize) += 1;
    }
    let pairs: Vec<_> = instances.into_iter().zip(buses).collect();
    let run = |(instance, page_buses): (PageInstance<'_>, bus::PageBuses)| -> Result<T> {
        let mut definitions = BTreeMap::new();
        let (components, connectables) = collect_page_connectables(
            &instance,
            instance_counts[instance.page.id.as_str()] > 1,
            &mut definitions,
            pin_visibility,
            &page_buses,
        )?;
        Ok(f(instance.id, components, connectables))
    };
    if parallel && pairs.len() > 1 {
        pairs.into_par_iter().map(run).collect()
    } else {
        pairs.into_iter().map(run).collect()
    }
}

/// Every connectable item of one page instance, before any union step.
fn collect_page_connectables(
    instance: &PageInstance<'_>,
    repeated_page: bool,
    symbol_definitions: &mut BTreeMap<String, symbol::ParsedSymbolDefinition>,
    pin_visibility: PinVisibility,
    buses: &bus::PageBuses,
) -> Result<(Vec<ComponentNode>, Vec<Connectable>)> {
    let page = instance.page;
    let mut components = Vec::new();
    let mut connectables = Vec::new();
    let mut symbol_ids = BTreeSet::new();
    for item in &page.items {
        match item {
            SchItem::Symbol(placed) => {
                if !symbol_ids.insert(&placed.id) {
                    bail!(
                        "page {} contains duplicate symbol id {}",
                        page.id,
                        placed.id
                    );
                }
                let definition =
                    cached_symbol_definition(page, &instance.id, placed, symbol_definitions)?;
                collect_symbol(
                    page,
                    &instance.id,
                    repeated_page,
                    placed,
                    definition,
                    pin_visibility,
                    &mut SymbolConnectivity {
                        components: &mut components,
                        connectables: &mut connectables,
                    },
                )?;
            }
            SchItem::Wire(wire) => connectables.push(Connectable {
                geometry: Geometry::Segment(Segment {
                    a: wire.a.into(),
                    b: wire.b.into(),
                }),
                driver: None,
                terminal: None,
                pin: None,
                hierarchy: None,
                internal_links: BTreeSet::new(),
                source: Some(ConnectivityItemRef::Wire {
                    page_id: page.id.clone(),
                    id: wire.id.clone(),
                }),
                hidden: false,
            }),
            SchItem::Label(label) => {
                if !buses.is_label(&label.id)
                    && !(matches!(label.kind, LabelKind::Directive { .. })
                        && buses.contains(label.at))
                {
                    collect_label(&page.id, label, instance.id == page.id, &mut connectables)?;
                }
            }
            SchItem::Junction(junction) if !buses.contains(junction.at) => {
                connectables.push(Connectable {
                    geometry: Geometry::Point {
                        at: junction.at.into(),
                        segment_interior_tolerance: Some(0),
                    },
                    driver: None,
                    terminal: None,
                    pin: None,
                    hierarchy: None,
                    internal_links: BTreeSet::new(),
                    source: Some(ConnectivityItemRef::Junction {
                        page_id: page.id.clone(),
                        id: junction.id.clone(),
                    }),
                    hidden: false,
                })
            }
            SchItem::NoConnect(no_connect) => connectables.push(Connectable {
                geometry: Geometry::Point {
                    at: no_connect.at.into(),
                    segment_interior_tolerance: None,
                },
                driver: None,
                terminal: None,
                pin: None,
                hierarchy: None,
                internal_links: BTreeSet::new(),
                source: Some(ConnectivityItemRef::NoConnect {
                    page_id: page.id.clone(),
                    id: no_connect.id.clone(),
                }),
                hidden: false,
            }),
            SchItem::Sheet(sheet) => {
                if !sheet.placed {
                    continue;
                }
                let child_id = instance.child_ids.get(&sheet.id).with_context(|| {
                    format!(
                        "sheet {} on page {} has no hierarchy instance",
                        sheet.id, page.id
                    )
                })?;
                for pin in &sheet.pins {
                    if buses.is_pin(&sheet.id, &pin.id) {
                        continue;
                    }
                    let name = static_net_text("sheet pin", &pin.name)?;
                    connectables.push(Connectable {
                        geometry: Geometry::Point {
                            at: pin.at.into(),
                            segment_interior_tolerance: None,
                        },
                        driver: Some(NameDriver {
                            name: name.clone(),
                            net_name: None,
                            kind: DriverKind::Local,
                            role: DriverNameRole::HierarchyAlias,
                            merge_by_name: false,
                        }),
                        terminal: None,
                        pin: None,
                        hierarchy: Some(HierarchyEndpoint::Child {
                            instance_id: child_id.clone(),
                            name,
                        }),
                        internal_links: BTreeSet::new(),
                        source: Some(ConnectivityItemRef::SheetPin {
                            page_id: page.id.clone(),
                            sheet_id: sheet.id.clone(),
                            pin_id: pin.id.clone(),
                        }),
                        hidden: false,
                    });
                }
            }
            SchItem::Graphic(_) | SchItem::Unsupported(_) | SchItem::Junction(_) => {}
        }
    }
    // Symbol-internal links are instance-local; bus-member links are shared
    // across the hierarchy. Both reducers and repair cuts use these same keys.
    for item in &mut connectables {
        item.internal_links = item
            .internal_links
            .iter()
            .map(|link| format!("symbol:{}:{link}", instance.id))
            .collect();
    }
    buses.connect(&mut connectables);
    Ok((components, connectables))
}

/// Physical adjacency for cut planning.
///
/// Every connectable item and every connection point is a node, and every
/// connection the reducer would union is an undirected edge. Removing an item
/// removes its node, so a node cut over wires and junctions is exactly a set of
/// items whose deletion separates two groups of terminals. Name and hierarchy
/// merges are edges too; they are never cut here, so a cut that relies on them
/// simply does not exist in this graph and the caller falls back.
pub(crate) struct CutGraph {
    pub(crate) nodes: Vec<CutNode>,
    pub(crate) edges: Vec<(usize, usize)>,
}

#[derive(Default)]
pub(crate) struct CutNode {
    pub(crate) item: Option<ConnectivityItemRef>,
    pub(crate) terminals: Vec<Terminal>,
    /// Net names this node drives by name (labels and power symbols).
    pub(crate) driver_names: Vec<String>,
}

pub(crate) fn cut_graph(document: &SchDocument, pin_visibility: PinVisibility) -> Result<CutGraph> {
    let mut graph = CutGraph {
        nodes: Vec::new(),
        edges: Vec::new(),
    };
    let mut shared_nodes = BTreeMap::<String, usize>::new();
    for (id, connectables) in
        map_page_connectables(document, pin_visibility, true, |id, _, c| (id, c))?
    {
        let base = graph.nodes.len();
        for item in &connectables {
            graph.nodes.push(CutNode {
                item: item.source.clone(),
                terminals: item.terminal.iter().cloned().collect(),
                driver_names: item
                    .driver
                    .iter()
                    .filter(|driver| driver.role == DriverNameRole::NetName)
                    .map(|driver| driver.net_name().to_string())
                    .collect(),
            });
        }

        let mut point_nodes = BTreeMap::<GridPoint, usize>::new();
        let mut point_node = |graph: &mut CutGraph, at: GridPoint| {
            *point_nodes.entry(at).or_insert_with(|| {
                graph.nodes.push(CutNode::default());
                graph.nodes.len() - 1
            })
        };
        let mut segments = Vec::new();
        for (index, item) in connectables.iter().enumerate() {
            match item.geometry {
                Geometry::Contacts(_) => {}
                Geometry::Point { at, .. } => {
                    let point = point_node(&mut graph, at);
                    graph.edges.push((base + index, point));
                }
                Geometry::Segment(segment) => {
                    let a = point_node(&mut graph, segment.a);
                    let b = point_node(&mut graph, segment.b);
                    graph.edges.push((base + index, a));
                    graph.edges.push((base + index, b));
                    segments.push((index, segment));
                }
            }
        }
        for (index, item) in connectables.iter().enumerate() {
            if let Geometry::Contacts(contacts) = item.geometry {
                for at in contacts.into_iter().flatten() {
                    if let Some(&point) = point_nodes.get(&at) {
                        graph.edges.push((base + index, point));
                    }
                }
            }
            let Geometry::Point {
                at,
                segment_interior_tolerance: Some(tolerance),
            } = item.geometry
            else {
                continue;
            };
            for (segment_index, segment) in &segments {
                if points_equal(at, segment.a) || points_equal(at, segment.b) {
                    continue;
                }
                if point_near_segment(at, *segment, tolerance) {
                    graph.edges.push((base + index, base + segment_index));
                }
            }
        }

        let mut shared_node = |graph: &mut CutGraph, key: String| {
            *shared_nodes.entry(key).or_insert_with(|| {
                graph.nodes.push(CutNode::default());
                graph.nodes.len() - 1
            })
        };
        for (index, item) in connectables.iter().enumerate() {
            for link in &item.internal_links {
                let shared = shared_node(&mut graph, format!("link:{link}"));
                graph.edges.push((base + index, shared));
            }
            if let Some(driver) = &item.driver {
                if driver.merge_by_name {
                    let shared = shared_node(&mut graph, format!("name:{id}:{}", driver.name));
                    graph.edges.push((base + index, shared));
                }
                // Legacy hidden power pins resolve to global drivers only when
                // isolated; the reducer's verification of any cut planned on
                // this graph covers the approximation.
                if matches!(driver.kind, DriverKind::Global | DriverKind::LegacyGlobal) {
                    let shared = shared_node(&mut graph, format!("global:{}", driver.name));
                    graph.edges.push((base + index, shared));
                }
            }
            match &item.hierarchy {
                Some(HierarchyEndpoint::Parent { name }) => {
                    let shared = shared_node(&mut graph, format!("hier:{id}:{name}"));
                    graph.edges.push((base + index, shared));
                }
                Some(HierarchyEndpoint::Child { instance_id, name }) => {
                    let shared = shared_node(&mut graph, format!("hier:{instance_id}:{name}"));
                    graph.edges.push((base + index, shared));
                }
                None => {}
            }
        }
    }
    Ok(graph)
}

fn cached_symbol_definition<'a>(
    page: &SchPage,
    page_instance_id: &str,
    placed: &Symbol,
    parsed: &'a mut BTreeMap<String, symbol::ParsedSymbolDefinition>,
) -> Result<&'a symbol::ParsedSymbolDefinition> {
    match parsed.entry(placed.library_key().to_owned()) {
        std::collections::btree_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
        std::collections::btree_map::Entry::Vacant(entry) => {
            let definition = page
                .library
                .definitions
                .get(placed.library_key())
                .with_context(|| {
                    format!(
                        "symbol {} on page instance {page_instance_id} has no cached definition {}",
                        placed.id,
                        placed.library_key()
                    )
                })?;
            Ok(entry.insert(symbol::ParsedSymbolDefinition::parse(definition)?))
        }
    }
}

fn collect_symbol(
    page: &SchPage,
    page_instance_id: &str,
    repeated_page: bool,
    placed: &Symbol,
    definition: &symbol::ParsedSymbolDefinition,
    pin_visibility: PinVisibility,
    output: &mut SymbolConnectivity<'_>,
) -> Result<()> {
    let pins = definition.placed_pins(placed).with_context(|| {
        format!(
            "failed to resolve symbol {} on page instance {page_instance_id}",
            placed.id
        )
    })?;
    if let Some(power_scope) = definition.power_scope() {
        let net_name = placed
            .field_value("Value")
            .filter(|value| !value.is_empty())
            .with_context(|| format!("power symbol {} has no Value", placed.id))?;
        let net_name = static_net_text("power symbol value", net_name)?;
        // A power symbol's electrical anchor remains active even when its library hides the pin.
        for pin in pins.into_iter().filter(|pin| pin.is_power_input()) {
            output.connectables.push(Connectable {
                geometry: Geometry::Point {
                    at: pin.point.into(),
                    segment_interior_tolerance: None,
                },
                driver: Some(NameDriver {
                    name: net_name.clone(),
                    net_name: placed.field_value("pcb:net").map(str::to_string),
                    kind: match power_scope {
                        PowerScope::Local => DriverKind::Local,
                        PowerScope::Global => DriverKind::Global,
                    },
                    role: DriverNameRole::NetName,
                    merge_by_name: true,
                }),
                terminal: None,
                pin: None,
                hierarchy: None,
                internal_links: BTreeSet::new(),
                source: Some(ConnectivityItemRef::Symbol {
                    page_id: page.id.clone(),
                    id: placed.id.clone(),
                }),
                hidden: false,
            });
        }
        return Ok(());
    }
    // Off-board symbols are outside KiCad's netlist, but their pins still join
    // wiring in KiCad's connection graph, so they remain terminal-less contacts.
    let native = definition.is_native_off_board(placed);

    let component_path = placed.field_value("Path").filter(|path| !path.is_empty());
    let slot = component_path.and_then(|path| SymbolSlotKey::new(path, placed.unit));
    if repeated_page && component_path.is_some() {
        bail!(
            "managed symbol {} on repeated page {} has one Path value for multiple sheet instances",
            placed.id,
            page.id
        );
    }
    // Locations address the symbol in the file, so they use the page's own id
    // like every other ConnectivityItemRef — never the page-instance id.
    // (An unmanaged symbol on a repeated page therefore shares one identity
    // across instances, matching how wires and labels are already keyed.)
    let location = SymbolLocation {
        page_id: page.id.clone(),
        symbol_id: placed.id.clone(),
    };
    if !native {
        output.components.push(ComponentNode {
            managed_slot: slot,
            origin: ComponentOrigin::KiCad(location.clone()),
        });
    }

    let component = component_path.map_or_else(
        || ComponentIdentity::KiCadSymbol(location),
        |path| ComponentIdentity::ManagedPath(path.to_string()),
    );
    let duplicate_numbers = definition.duplicate_pin_numbers_are_jumpers();
    let jumper_groups = definition.jumper_pin_groups();
    for pin in pins
        .into_iter()
        .filter(|pin| pin_visibility.includes(pin.hidden))
    {
        let pin_name = static_net_text("symbol pin name", &pin.name)?;
        let terminal = Terminal::ComponentPin {
            component: component.clone(),
            pin_name: pin_name.clone(),
            pin_numbers: pin.numbers.clone(),
        };
        // KiCad never propagates connections to or from `no_connect`-type pins
        // (SCH_PIN::ConnectionPropagatesTo), even when stacked or wired.
        let geometry = if pin.electrical_type == "no_connect" {
            Geometry::Contacts([None, None])
        } else {
            Geometry::Point {
                at: pin.point.into(),
                segment_interior_tolerance: None,
            }
        };
        output.connectables.push(Connectable {
            geometry,
            driver: pin.is_hidden_power_input().then(|| NameDriver {
                name: pin_name.clone(),
                net_name: placed
                    .field_value(&format!("pcb:net:{pin_name}"))
                    .map(str::to_string),
                kind: DriverKind::LegacyGlobal,
                role: DriverNameRole::NetName,
                merge_by_name: true,
            }),
            terminal: (!native).then_some(terminal),
            pin: Some(PhysicalPinRef::new(
                &page.id,
                &placed.id,
                &pin.number,
                pin.point,
            )),
            hierarchy: None,
            internal_links: internal_link_keys(
                placed,
                &pin.numbers,
                duplicate_numbers,
                jumper_groups,
            ),
            source: None,
            hidden: pin.hidden,
        });
    }
    Ok(())
}

struct SymbolConnectivity<'a> {
    components: &'a mut Vec<ComponentNode>,
    connectables: &'a mut Vec<Connectable>,
}

fn collect_label(
    page_id: &str,
    label: &Label,
    expose_hierarchical_terminal: bool,
    connectables: &mut Vec<Connectable>,
) -> Result<()> {
    if matches!(label.kind, LabelKind::Directive { .. }) {
        connectables.push(Connectable {
            geometry: Geometry::Point {
                at: label.at.into(),
                segment_interior_tolerance: Some(1),
            },
            driver: None,
            terminal: None,
            pin: None,
            hierarchy: None,
            internal_links: BTreeSet::new(),
            source: Some(ConnectivityItemRef::Label {
                page_id: page_id.to_string(),
                id: label.id.clone(),
            }),
            hidden: false,
        });
        return Ok(());
    }
    let name = static_net_text("label", &label.text)?;
    if name.is_empty() {
        return Ok(());
    }
    let (kind, role, terminal) = match label.kind {
        LabelKind::Local => (DriverKind::Local, DriverNameRole::NetName, None),
        LabelKind::Global { .. } => (DriverKind::Global, DriverNameRole::NetName, None),
        LabelKind::Hierarchical { .. } => (
            DriverKind::Local,
            DriverNameRole::HierarchyAlias,
            expose_hierarchical_terminal.then(|| Terminal::InterfacePort { name: name.clone() }),
        ),
        LabelKind::Directive { .. } => unreachable!(),
    };
    connectables.push(Connectable {
        geometry: Geometry::Point {
            at: label.at.into(),
            // KiCad's label dangling-state test uses TestSegmentHit with a
            // one-IU tolerance to account for coordinate rounding.
            segment_interior_tolerance: Some(1),
        },
        driver: Some(NameDriver {
            name: name.clone(),
            net_name: label.fields.get("pcb:net").map(|field| field.value.clone()),
            kind,
            role,
            merge_by_name: true,
        }),
        terminal,
        pin: None,
        hierarchy: matches!(label.kind, LabelKind::Hierarchical { .. })
            .then(|| HierarchyEndpoint::Parent { name }),
        internal_links: BTreeSet::new(),
        source: Some(ConnectivityItemRef::Label {
            page_id: page_id.to_string(),
            id: label.id.clone(),
        }),
        hidden: false,
    });
    Ok(())
}

fn static_net_text(field: &str, value: &str) -> Result<String> {
    let value = crate::kicad::unescape_text(value);
    let characters = value.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(value.len());
    let mut index = 0;
    while index < characters.len() {
        let is_expression =
            matches!(characters[index], '$' | '@') && characters.get(index + 1) == Some(&'{');
        let is_escaped_expression = characters[index] == '\\'
            && matches!(characters.get(index + 1), Some('$' | '@'))
            && characters.get(index + 2) == Some(&'{');
        if is_expression {
            bail!("{field} uses an unsupported KiCad text expression: {value}");
        }
        if is_escaped_expression {
            output.push(characters[index + 1]);
            output.push('{');
            index += 3;
            let mut depth = 1;
            while index < characters.len() && depth > 0 {
                match characters[index] {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                output.push(characters[index]);
                index += 1;
            }
            continue;
        }
        if !matches!(characters[index], '\n' | '\r') {
            output.push(characters[index]);
        }
        index += 1;
    }
    Ok(output)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Geometry {
    /// Bus entry endpoints that do not touch a bus; no conductive body.
    /// An empty set also represents a virtual root bus-member port or a
    /// `no_connect`-type pin.
    Contacts([Option<GridPoint>; 2]),
    Point {
        at: GridPoint,
        segment_interior_tolerance: Option<i64>,
    },
    Segment(Segment),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Segment {
    a: GridPoint,
    b: GridPoint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct GridPoint {
    x: i64,
    y: i64,
}

impl From<Point> for GridPoint {
    fn from(point: Point) -> Self {
        Self {
            x: (point.x * SCH_IU_PER_MM).round() as i64,
            y: (point.y * SCH_IU_PER_MM).round() as i64,
        }
    }
}

/// Match schematic anchors in KiCad's integer coordinate units, not floating-point millimetres.
pub fn points_connect(left: Point, right: Point) -> bool {
    GridPoint::from(left) == GridPoint::from(right)
}

#[derive(Debug, Clone)]
struct Connectable {
    geometry: Geometry,
    driver: Option<NameDriver>,
    terminal: Option<Terminal>,
    pin: Option<PhysicalPinRef>,
    hierarchy: Option<HierarchyEndpoint>,
    internal_links: BTreeSet<String>,
    source: Option<ConnectivityItemRef>,
    hidden: bool,
}

#[derive(Debug, Clone)]
enum HierarchyEndpoint {
    Parent { name: String },
    Child { instance_id: String, name: String },
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct NameDriver {
    /// Native KiCad name used for electrical merging. A logical binding must never change it.
    name: String,
    /// Hidden import binding: retain displayed KiCad text while comparing with a Zener net.
    net_name: Option<String>,
    kind: DriverKind,
    role: DriverNameRole,
    merge_by_name: bool,
}

impl NameDriver {
    fn net_name(&self) -> &str {
        self.net_name.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DriverNameRole {
    NetName,
    HierarchyAlias,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DriverKind {
    Local,
    Global,
    LegacyGlobal,
}

fn resolve_legacy_power_drivers(
    connectables: &mut [Connectable],
    union_find: &mut UnionFind<usize>,
) {
    // KiCad's generateGlobalPowerPinSubGraphs() suppresses the implicit global
    // connection for an invisible power-input pin on a non-power symbol when
    // ConnectedItems() is non-empty; ERC reports the wired legacy pin instead.
    // Modern power symbols take the separate PowerScope path above and always
    // retain their declared local or global drive.
    let mut group_sizes = vec![0usize; connectables.len()];
    for index in 0..connectables.len() {
        group_sizes[union_find.find_mut(index)] += 1;
    }
    for (index, item) in connectables.iter_mut().enumerate() {
        let Some(driver) = &mut item.driver else {
            continue;
        };
        if driver.kind != DriverKind::LegacyGlobal {
            continue;
        }
        if group_sizes[union_find.find_mut(index)] == 1 {
            driver.kind = DriverKind::Global;
        } else {
            item.driver = None;
        }
    }
}

fn union_same_page_drivers(connectables: &[Connectable], union_find: &mut UnionFind<usize>) {
    let mut first = BTreeMap::<&str, usize>::new();
    for (index, item) in connectables.iter().enumerate() {
        let Some(driver) = &item.driver else {
            continue;
        };
        if !driver.merge_by_name {
            continue;
        }
        if let Some(previous) = first.insert(&driver.name, index) {
            union_find.union(previous, index);
        }
    }
}

fn union_internal_connections(connectables: &[Connectable], union_find: &mut UnionFind<usize>) {
    let mut first = BTreeMap::<&str, usize>::new();
    for (index, item) in connectables.iter().enumerate() {
        for link in &item.internal_links {
            if let Some(previous) = first.insert(link, index) {
                union_find.union(previous, index);
            }
        }
    }
}

fn internal_link_keys(
    symbol: &Symbol,
    pin_numbers: &BTreeSet<String>,
    duplicate_numbers: bool,
    jumper_groups: &[BTreeSet<String>],
) -> BTreeSet<String> {
    let mut links = BTreeSet::new();
    if duplicate_numbers {
        links.extend(
            pin_numbers
                .iter()
                .map(|number| format!("{}:number:{number}", symbol.id)),
        );
    }
    for (index, group) in jumper_groups.iter().enumerate() {
        if !group.is_disjoint(pin_numbers) {
            links.insert(format!("{}:jumper:{index}", symbol.id));
        }
    }
    links
}

fn union_touching(connectables: &[Connectable], union_find: &mut UnionFind<usize>) {
    let mut at_point = BTreeMap::<GridPoint, Vec<usize>>::new();
    let mut segments = Vec::new();
    for (index, item) in connectables.iter().enumerate() {
        match item.geometry {
            Geometry::Contacts(contacts) => {
                for at in contacts.into_iter().flatten() {
                    at_point.entry(at).or_default().push(index);
                }
            }
            Geometry::Point { at, .. } => at_point.entry(at).or_default().push(index),
            Geometry::Segment(segment) => {
                at_point.entry(segment.a).or_default().push(index);
                at_point.entry(segment.b).or_default().push(index);
                segments.push((
                    index,
                    segment,
                    segment.a.x.min(segment.b.x),
                    segment.a.x.max(segment.b.x),
                    segment.a.y.min(segment.b.y),
                    segment.a.y.max(segment.b.y),
                ));
            }
        }
    }
    for indices in at_point.values() {
        // Entry-to-entry contact alone does not conduct. A wire/pin/label at
        // the same point can connect both, matching KiCad's propagation rules.
        if let Some(first) = indices
            .iter()
            .find(|&&index| !matches!(connectables[index].geometry, Geometry::Contacts(_)))
        {
            for index in indices {
                union_find.union(*first, *index);
            }
        }
    }

    for (point_index, item) in connectables.iter().enumerate() {
        let Geometry::Point {
            at,
            segment_interior_tolerance: Some(tolerance),
        } = item.geometry
        else {
            continue;
        };
        for &(segment_index, segment, min_x, max_x, min_y, max_y) in &segments {
            if at.x >= min_x - tolerance
                && at.x <= max_x + tolerance
                && at.y >= min_y - tolerance
                && at.y <= max_y + tolerance
                && point_near_segment(at, segment, tolerance)
            {
                union_find.union(point_index, segment_index);
            }
        }
    }
}

fn points_equal(a: GridPoint, b: GridPoint) -> bool {
    a == b
}

fn point_near_segment(point: GridPoint, segment: Segment, tolerance: i64) -> bool {
    let ab_x = i128::from(segment.b.x) - i128::from(segment.a.x);
    let ab_y = i128::from(segment.b.y) - i128::from(segment.a.y);
    let ap_x = i128::from(point.x) - i128::from(segment.a.x);
    let ap_y = i128::from(point.y) - i128::from(segment.a.y);
    if point.x < segment.a.x.min(segment.b.x) - tolerance
        || point.x > segment.a.x.max(segment.b.x) + tolerance
        || point.y < segment.a.y.min(segment.b.y) - tolerance
        || point.y > segment.a.y.max(segment.b.y) + tolerance
    {
        return false;
    }
    let length_squared = ab_x * ab_x + ab_y * ab_y;
    if length_squared == 0 {
        return points_equal(point, segment.a);
    }
    let projection = ap_x * ab_x + ap_y * ab_y;
    if projection < 0 || projection > length_squared {
        return false;
    }
    let cross = ab_x * ap_y - ab_y * ap_x;
    let threshold = i128::from(tolerance) + 1;
    cross * cross < threshold * threshold * length_squared
}

fn connection_groups(
    page_instance_id: &str,
    connectables: Vec<Connectable>,
    mut union_find: UnionFind<usize>,
) -> Vec<ScopedConnectionGroup> {
    let mut groups = BTreeMap::<usize, Vec<Connectable>>::new();
    for (index, item) in connectables.into_iter().enumerate() {
        groups
            .entry(union_find.find_mut(index))
            .or_default()
            .push(item);
    }
    groups
        .into_values()
        .enumerate()
        .filter_map(|(index, items)| {
            let mut names = BTreeSet::new();
            let mut global_names = BTreeSet::new();
            let mut terminals = BTreeSet::new();
            let mut hierarchical_ports = BTreeSet::new();
            let mut child_pins = BTreeSet::new();
            let mut internal_links = BTreeSet::new();
            let mut provenance = PhysicalIsland::default();
            for item in items {
                internal_links.extend(item.internal_links);
                if let Some(source) = &item.source {
                    provenance.items.insert(source.clone());
                }
                if let (Some(pin), Some(terminal)) = (&item.pin, &item.terminal) {
                    provenance
                        .pin_terminals
                        .insert(pin.clone(), terminal.clone());
                }
                if let Some(driver) = item.driver {
                    if driver.role == DriverNameRole::NetName {
                        names.insert(driver.net_name().to_string());
                        if let Some(source) = &item.source {
                            provenance
                                .named_drivers
                                .entry(driver.net_name().to_string())
                                .or_default()
                                .insert(source.clone());
                        }
                        if let Some(pin) = &item.pin {
                            provenance
                                .implicit_power_drivers
                                .entry(driver.name.clone())
                                .or_default()
                                .insert(SymbolLocation {
                                    page_id: pin.page_id.clone(),
                                    symbol_id: pin.symbol_id.clone(),
                                });
                        }
                    }
                    if driver.kind == DriverKind::Global {
                        global_names.insert(driver.name);
                    }
                }
                provenance.pins.extend(item.pin);
                terminals.extend(item.terminal);
                match item.hierarchy {
                    Some(HierarchyEndpoint::Parent { name }) => {
                        hierarchical_ports.insert(name);
                    }
                    Some(HierarchyEndpoint::Child { instance_id, name }) => {
                        child_pins.insert(SheetPinLink { instance_id, name });
                    }
                    None => {}
                }
            }
            if names.is_empty()
                && terminals.is_empty()
                && hierarchical_ports.is_empty()
                && child_pins.is_empty()
                && internal_links.is_empty()
            {
                return None;
            }
            provenance.names = names.clone();
            provenance.terminals = terminals.clone();
            let island = IslandRef {
                page_id: page_instance_id.to_string(),
                index,
            };
            Some(ScopedConnectionGroup {
                island: island.clone(),
                provenance,
                global_names,
                hierarchical_ports,
                child_pins,
                internal_links,
                group: ConnectionGroup {
                    names,
                    terminals,
                    origins: BTreeSet::from([ConnectionOrigin::KiCadIsland(island)]),
                },
            })
        })
        .collect()
}

#[derive(Clone)]
struct ScopedConnectionGroup {
    island: IslandRef,
    provenance: PhysicalIsland,
    group: ConnectionGroup,
    global_names: BTreeSet<String>,
    hierarchical_ports: BTreeSet<String>,
    child_pins: BTreeSet<SheetPinLink>,
    internal_links: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SheetPinLink {
    instance_id: String,
    name: String,
}

fn merge_scoped_groups(groups: Vec<ScopedConnectionGroup>) -> Vec<ConnectionGroup> {
    let mut union_find = UnionFind::new(groups.len());
    let mut first_by_link = BTreeMap::new();
    for (index, group) in groups.iter().enumerate() {
        for link in &group.internal_links {
            if let Some(previous) = first_by_link.insert(link, index) {
                union_find.union(previous, index);
            }
        }
    }
    let mut first_by_name = BTreeMap::<&str, usize>::new();
    for (index, group) in groups.iter().enumerate() {
        for name in &group.global_names {
            if let Some(previous) = first_by_name.insert(name, index) {
                union_find.union(previous, index);
            }
        }
    }
    let mut ports = BTreeMap::<(&str, &str), Vec<usize>>::new();
    for (index, group) in groups.iter().enumerate() {
        for name in &group.hierarchical_ports {
            ports
                .entry((group.island.page_id.as_str(), name))
                .or_default()
                .push(index);
        }
    }
    for (index, group) in groups.iter().enumerate() {
        for pin in &group.child_pins {
            if let Some(children) = ports.get(&(pin.instance_id.as_str(), pin.name.as_str())) {
                for child in children {
                    union_find.union(index, *child);
                }
            }
        }
    }
    let mut merged = BTreeMap::<usize, ConnectionGroup>::new();
    for (index, group) in groups.into_iter().enumerate() {
        let entry = merged.entry(union_find.find_mut(index)).or_default();
        entry.names.extend(group.group.names);
        entry.terminals.extend(group.group.terminals);
        entry.origins.extend(group.group.origins);
    }
    merged
        .into_values()
        .filter(|group| !group.names.is_empty() || !group.terminals.is_empty())
        .collect()
}
