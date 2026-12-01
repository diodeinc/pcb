//! Comparison of independently reduced Zener and KiCad connectivity graphs.

use std::collections::{BTreeMap, BTreeSet};

use pcb_sch::Schematic;

use crate::{
    SchDocument, SchItem, SymbolSlotKey,
    connectivity::{
        ComponentIdentity, ComponentOrigin, ConnectionGroup, ConnectionOrigin, ConnectivityGraph,
        ConnectivityItemRef, IslandRef, PhysicalConnectivity, PhysicalIsland, PhysicalPinRef,
        PinVisibility, SymbolLocation, Terminal, TerminalIndex, connected_terminals_for_components,
        not_connected_terminals, points_connect, reduce_with_provenance,
        reduce_with_provenance_and_pins, reduce_with_provenance_both,
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentPlacement {
    Missing,
    Placed(SymbolLocation),
    Duplicate(Vec<SymbolLocation>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentAnalysis {
    pub slot: SymbolSlotKey,
    pub placement: ComponentPlacement,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetAnalysis {
    pub name: String,
    pub expected_terminals: Vec<Terminal>,
    pub missing_terminals: Vec<Terminal>,
    pub islands: Vec<IslandRef>,
    pub connected_islands: Vec<Vec<IslandRef>>,
}

/// One physical component pin that needs a native KiCad no-connect marker.
#[derive(Debug, Clone, PartialEq)]
pub struct NoConnectTarget {
    pub page_id: String,
    pub symbol_id: String,
    pub pin_number: String,
    pub at: crate::Point,
}

impl NetAnalysis {
    pub fn is_disconnected(&self) -> bool {
        self.connected_islands.len() > 1 || !self.missing_terminals.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchematicIssue {
    MissingSheet {
        page_id: String,
        sheet_id: String,
    },
    MissingSymbol {
        slot: SymbolSlotKey,
    },
    DuplicateSymbol {
        slot: SymbolSlotKey,
        locations: Vec<SymbolLocation>,
    },
    MismatchedSymbolId {
        slot: SymbolSlotKey,
        location: SymbolLocation,
        expected_symbol_id: String,
    },
    UnexpectedSymbol {
        slot: SymbolSlotKey,
        locations: Vec<SymbolLocation>,
    },
    UnboundSymbol {
        location: SymbolLocation,
    },
    DisconnectedNet {
        net_name: String,
        islands: Vec<IslandRef>,
        missing_terminals: Vec<Terminal>,
    },
    /// The net's pins all connect, but the interface port(s) the netlist
    /// declares for it have no hierarchical label on a top-level page, so
    /// the module no longer exposes the net to a consuming design.
    MissingPort {
        net_name: String,
        islands: Vec<IslandRef>,
        ports: Vec<String>,
    },
    UnexpectedNet {
        net_name: String,
        islands: Vec<IslandRef>,
    },
    UnexpectedConnection {
        islands: Vec<IslandRef>,
        terminals: Vec<Terminal>,
    },
    MissingNoConnect {
        page_id: String,
        symbol_id: String,
        pin_number: String,
    },
    UnexpectedNoConnect {
        page_id: String,
        id: String,
    },
    Shorted {
        islands: Vec<IslandRef>,
        net_names: BTreeSet<String>,
    },
}

impl SchematicIssue {
    /// Stable machine-readable category slug, for diagnostic kinds and
    /// suppression patterns.
    pub fn kind(&self) -> &'static str {
        match self {
            SchematicIssue::MissingSheet { .. } => "missing_sheet",
            SchematicIssue::MissingSymbol { .. } => "missing_symbol",
            SchematicIssue::DuplicateSymbol { .. } => "duplicate_symbol",
            SchematicIssue::MismatchedSymbolId { .. } => "mismatched_symbol_id",
            SchematicIssue::UnexpectedSymbol { .. } => "unexpected_symbol",
            SchematicIssue::UnboundSymbol { .. } => "unbound_symbol",
            SchematicIssue::DisconnectedNet { .. } => "disconnected_net",
            SchematicIssue::MissingPort { .. } => "missing_port",
            SchematicIssue::UnexpectedNet { .. } => "unexpected_net",
            SchematicIssue::UnexpectedConnection { .. } => "unexpected_connection",
            SchematicIssue::MissingNoConnect { .. } => "missing_no_connect",
            SchematicIssue::UnexpectedNoConnect { .. } => "unexpected_no_connect",
            SchematicIssue::Shorted { .. } => "short",
        }
    }

    /// One-line human summary, for error messages and logs.
    pub fn summary(&self) -> String {
        match self {
            SchematicIssue::MissingSheet { page_id, sheet_id } => {
                format!("sheet '{sheet_id}' is not placed on page '{page_id}'")
            }
            SchematicIssue::MissingSymbol { slot } => {
                format!(
                    "component '{}' unit {} is not placed",
                    slot.component_path(),
                    slot.unit()
                )
            }
            SchematicIssue::DuplicateSymbol { slot, locations } => format!(
                "component '{}' unit {} is placed {} times",
                slot.component_path(),
                slot.unit(),
                locations.len()
            ),
            SchematicIssue::MismatchedSymbolId { slot, .. } => format!(
                "component '{}' unit {} uses the wrong symbol variant",
                slot.component_path(),
                slot.unit()
            ),
            SchematicIssue::UnexpectedSymbol { slot, .. } => format!(
                "component '{}' unit {} is not in the netlist",
                slot.component_path(),
                slot.unit()
            ),
            SchematicIssue::UnboundSymbol { location } => format!(
                "symbol '{}' is not bound to a component",
                location.symbol_id
            ),
            SchematicIssue::DisconnectedNet {
                net_name,
                islands,
                missing_terminals,
            } => {
                if missing_terminals.is_empty() {
                    format!(
                        "net '{net_name}' is wired in {} separate pieces",
                        islands.len()
                    )
                } else {
                    format!(
                        "net '{net_name}' is missing {} connection(s)",
                        missing_terminals.len()
                    )
                }
            }
            SchematicIssue::MissingPort {
                net_name, ports, ..
            } => format!(
                "net '{net_name}' does not expose interface port(s) {}",
                ports.join(", ")
            ),
            SchematicIssue::UnexpectedNet { net_name, .. } => {
                format!("net '{net_name}' is not in the netlist")
            }
            SchematicIssue::UnexpectedConnection { terminals, .. } => format!(
                "{} pins the netlist keeps apart are joined",
                terminals.len()
            ),
            SchematicIssue::MissingNoConnect {
                symbol_id,
                pin_number,
                ..
            } => format!(
                "component symbol '{symbol_id}' pin {pin_number} is missing a no-connect marker"
            ),
            SchematicIssue::UnexpectedNoConnect { id, .. } => {
                format!("no-connect marker '{id}' is attached to a connected pin")
            }
            SchematicIssue::Shorted { net_names, .. } => format!(
                "nets {} are shorted together",
                net_names
                    .iter()
                    .map(|name| format!("'{name}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// Stable semantic identity for one reported schematic discrepancy.
///
/// Physical issues include the UUID-addressed items that form their affected
/// islands instead of transient reduction indices, so the key is suitable for
/// retaining UI selection across repeated analysis.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SchematicIssueKey {
    MissingSheet {
        page_id: String,
        sheet_id: String,
    },
    MissingSymbol(SymbolSlotKey),
    DuplicateSymbol(SymbolSlotKey),
    MismatchedSymbolId {
        slot: SymbolSlotKey,
        symbol_id: String,
    },
    UnexpectedSymbol(SymbolSlotKey),
    UnboundSymbol(SymbolLocation),
    DisconnectedNet(String),
    MissingPort(String),
    UnexpectedNet {
        net_name: String,
        items: BTreeSet<ConnectivityItemRef>,
    },
    UnexpectedConnection {
        terminals: Vec<Terminal>,
        items: BTreeSet<ConnectivityItemRef>,
    },
    MissingNoConnect {
        page_id: String,
        symbol_id: String,
        pin_number: String,
    },
    UnexpectedNoConnect {
        page_id: String,
        id: String,
    },
    Shorted {
        net_names: BTreeSet<String>,
        items: BTreeSet<ConnectivityItemRef>,
    },
}

/// One issue together with its stable key and exact physical provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchematicIssueContext {
    pub key: SchematicIssueKey,
    pub issue: SchematicIssue,
    pub items: BTreeSet<ConnectivityItemRef>,
}

/// A single-pass schematic analysis for UI and repair clients.
///
/// The physical graph is the same reduction used to produce `analysis` and
/// `issues`; clients do not need to maintain or recompute an electrical model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectivityInspection {
    pub analysis: ConnectivityAnalysis,
    /// The netlist-side graph the analysis compared against.
    pub expected: ConnectivityGraph,
    pub physical: PhysicalConnectivity,
    pub issues: Vec<SchematicIssueContext>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectivityAnalysis {
    pub components: BTreeMap<SymbolSlotKey, ComponentAnalysis>,
    pub nets: BTreeMap<String, NetAnalysis>,
    issues: Vec<SchematicIssue>,
}

impl ConnectivityAnalysis {
    pub fn issues(&self) -> &[SchematicIssue] {
        &self.issues
    }

    pub fn is_equivalent(&self) -> bool {
        self.issues.is_empty()
    }
}

/// Analyze a typed in-memory document and retain the physical provenance used
/// to identify and repair each issue.
/// Precomputed document-only connectivity reduction for [`inspect_schematic_with_prepared`].
pub struct PreparedInspection {
    reduced: crate::connectivity::InspectionReduction,
    marked_nc: Vec<NoConnectTarget>,
}

/// Reduce a schematic's physical connectivity before a Zener netlist is available.
pub fn prepare_inspection(document: &SchDocument) -> anyhow::Result<PreparedInspection> {
    prepare_inspection_with_parallel(document, true)
}

/// Sequential variant of [`prepare_inspection`] for background OS threads that
/// should not push work into the global Rayon pool while Starlark eval runs.
pub fn prepare_inspection_sequential(document: &SchDocument) -> anyhow::Result<PreparedInspection> {
    prepare_inspection_with_parallel(document, false)
}

fn prepare_inspection_with_parallel(
    document: &SchDocument,
    parallel: bool,
) -> anyhow::Result<PreparedInspection> {
    let reduced = reduce_with_provenance_both(document, parallel)?;
    let markers_by_page = no_connect_positions_by_page(document);
    let marked_nc = marked_no_connect_targets_from(&reduced.hidden, &markers_by_page);
    Ok(PreparedInspection { reduced, marked_nc })
}

pub fn inspect_schematic(
    document: &SchDocument,
    netlist: &Schematic,
) -> anyhow::Result<ConnectivityInspection> {
    let prepared = prepare_inspection(document)?;
    inspect_schematic_with_prepared(document, netlist, prepared)
}

pub fn inspect_schematic_with_prepared(
    document: &SchDocument,
    netlist: &Schematic,
    prepared: PreparedInspection,
) -> anyhow::Result<ConnectivityInspection> {
    let PreparedInspection { reduced, marked_nc } = prepared;
    let (visible, hidden, pins, visible_managed, hidden_managed) = (
        reduced.visible,
        reduced.hidden,
        reduced.pins,
        reduced.visible_managed,
        reduced.hidden_managed,
    );
    let not_connected = not_connected_terminals(netlist);
    let nc_vec: Vec<&Terminal> = not_connected.iter().collect();
    let mut nc_index = TerminalIndex::new();
    for (id, terminal) in nc_vec.iter().enumerate() {
        nc_index.insert(terminal, id);
    }
    let (expected_res, physical) = rayon::join(
        || -> anyhow::Result<ConnectivityGraph> {
            let mut expected = expected_reconcilable_connectivity_from_terminals(
                &visible_managed,
                &hidden_managed,
                netlist,
            )?;
            apply_symbol_or_label_endpoint_requirements(document, netlist, &mut expected)?;
            Ok(expected)
        },
        || {
            finalize_observed_connectivity_with_nc(
                visible,
                Some(&hidden),
                netlist,
                &nc_vec,
                &nc_index,
            )
        },
    );
    let expected = expected_res?;
    let (mut analysis, (_, no_connect_issues)) = rayon::join(
        || analyze_connectivity(&expected, &physical.graph),
        || inspect_no_connects_fast(document, netlist, &pins, &nc_vec, &nc_index, marked_nc),
    );
    analysis.issues.extend(no_connect_issues);
    analysis.issues.splice(
        0..0,
        document.pages.iter().flat_map(|page| {
            page.items.iter().filter_map(|item| match item {
                SchItem::Sheet(sheet) if !sheet.placed => Some(SchematicIssue::MissingSheet {
                    page_id: page.id.clone(),
                    sheet_id: sheet.id.clone(),
                }),
                _ => None,
            })
        }),
    );
    let issues = analysis
        .issues()
        .iter()
        .cloned()
        .map(|issue| issue_context(issue, &physical.islands))
        .collect();
    Ok(ConnectivityInspection {
        analysis,
        expected,
        physical,
        issues,
    })
}

/// Physical pins covered by native markers on otherwise unconnected anchors.
/// Stacked pins must belong to the same symbol on the same page. Wires, labels,
/// implicit power connections, and touching unrelated symbols are not opens.
pub fn marked_no_connect_targets(document: &SchDocument) -> anyhow::Result<Vec<NoConnectTarget>> {
    let physical = reduce_with_provenance(document, PinVisibility::IncludeHidden)?;
    let markers = no_connect_positions_by_page(document);
    Ok(marked_no_connect_targets_from(&physical, &markers))
}

fn no_connect_positions_by_page(document: &SchDocument) -> BTreeMap<&str, Vec<crate::Point>> {
    document
        .pages
        .iter()
        .filter_map(|page| {
            let pts: Vec<_> = page
                .items
                .iter()
                .filter_map(|item| match item {
                    SchItem::NoConnect(marker) => Some(marker.at),
                    _ => None,
                })
                .collect();
            (!pts.is_empty()).then_some((page.id.as_str(), pts))
        })
        .collect()
}

fn has_no_connect_in(
    markers: &BTreeMap<&str, Vec<crate::Point>>,
    target: &NoConnectTarget,
) -> bool {
    markers
        .get(target.page_id.as_str())
        .is_some_and(|pts| pts.iter().any(|&at| points_connect(at, target.at)))
}

fn marked_no_connect_targets_from(
    physical: &PhysicalConnectivity,
    markers: &BTreeMap<&str, Vec<crate::Point>>,
) -> Vec<NoConnectTarget> {
    physical
        .islands
        .values()
        .filter(|island| is_open_pin_stack(island))
        .flat_map(|island| island.pins.iter().map(|pin| pin.no_connect_target()))
        // `no_connect`-type pins never join the marker's island.
        .filter(|target| has_no_connect_in(markers, target))
        .collect()
}

fn is_open_pin_stack(island: &PhysicalIsland) -> bool {
    let mut pins = island.pins.iter().map(|pin| pin.no_connect_target());
    let Some(first) = pins.next() else {
        return false;
    };
    island.names.is_empty()
        && island
            .items
            .iter()
            .all(|item| matches!(item, ConnectivityItemRef::NoConnect { .. }))
        && pins.all(|pin| {
            pin.page_id == first.page_id
                && pin.symbol_id == first.symbol_id
                && points_connect(pin.at, first.at)
        })
}

fn matches_physical_terminal(pin: &Terminal, expected: &Terminal) -> bool {
    if let (
        Terminal::ComponentPin {
            component,
            pin_numbers,
            ..
        },
        Terminal::ComponentPin {
            component: other,
            pin_numbers: other_numbers,
            ..
        },
    ) = (pin, expected)
        && !pin_numbers.is_empty()
        && !other_numbers.is_empty()
    {
        return component == other && !pin_numbers.is_disjoint(other_numbers);
    }
    pin.matches(expected)
}

pub(crate) fn inspect_no_connects(
    document: &SchDocument,
    netlist: &Schematic,
) -> anyhow::Result<(Vec<NoConnectTarget>, Vec<SchematicIssue>)> {
    let (hidden, pins) = reduce_with_provenance_and_pins(document, PinVisibility::IncludeHidden)?;
    let not_connected = not_connected_terminals(netlist);
    let nc_vec: Vec<&Terminal> = not_connected.iter().collect();
    let mut nc_index = TerminalIndex::new();
    for (id, terminal) in nc_vec.iter().enumerate() {
        nc_index.insert(terminal, id);
    }
    let markers_by_page = no_connect_positions_by_page(document);
    let marked = marked_no_connect_targets_from(&hidden, &markers_by_page);
    Ok(inspect_no_connects_fast(
        document, netlist, &pins, &nc_vec, &nc_index, marked,
    ))
}

fn inspect_no_connects_fast(
    document: &SchDocument,
    netlist: &Schematic,
    pins: &BTreeMap<PhysicalPinRef, Terminal>,
    nc_vec: &[&Terminal],
    nc_index: &TerminalIndex<'_>,
    marked: Vec<NoConnectTarget>,
) -> (Vec<NoConnectTarget>, Vec<SchematicIssue>) {
    let desired: Vec<NoConnectTarget> = if nc_vec.is_empty() {
        Vec::new()
    } else {
        pins.iter()
            .filter(|(_, pin_terminal)| {
                nc_index
                    .matching(pin_terminal)
                    .any(|id| matches_physical_terminal(pin_terminal, nc_vec[id]))
            })
            .map(|(pin, _)| pin.no_connect_target())
            .collect()
    };
    let markers_by_page = (!desired.is_empty()).then(|| no_connect_positions_by_page(document));
    // A marker on an already wired pin is inert (KiCad only warns in ERC), so
    // only markers that leave a connected pin open conflict with the netlist.
    fn nc_key(t: &NoConnectTarget) -> (&str, &str, &str) {
        (&t.page_id, &t.symbol_id, &t.pin_number)
    }
    let connected: Vec<NoConnectTarget> = if marked.is_empty() {
        Vec::new()
    } else {
        let mut marked_by_key: std::collections::HashMap<_, Vec<&NoConnectTarget>> =
            std::collections::HashMap::with_capacity(marked.len());
        for t in &marked {
            marked_by_key.entry(nc_key(t)).or_default().push(t);
        }
        let marked_pins: Vec<_> = pins
            .iter()
            .filter_map(|(pin, terminal)| {
                let target = pin.no_connect_target();
                marked_by_key
                    .get(&nc_key(&target))
                    .is_some_and(|v| v.contains(&&target))
                    .then_some((target, terminal))
            })
            .collect();
        let wanted_components: std::collections::HashSet<&str> = marked_pins
            .iter()
            .filter_map(|(_, terminal)| match terminal {
                Terminal::ComponentPin {
                    component: ComponentIdentity::ManagedPath(path),
                    ..
                } => Some(path.as_str()),
                _ => None,
            })
            .collect();
        let expected_connected = connected_terminals_for_components(netlist, &wanted_components);
        let conn_vec: Vec<&Terminal> = expected_connected.iter().collect();
        let mut conn_index = TerminalIndex::new();
        for (id, terminal) in conn_vec.iter().enumerate() {
            conn_index.insert(terminal, id);
        }
        marked_pins
            .into_iter()
            .filter(|(_, pin_terminal)| {
                conn_index
                    .matching(pin_terminal)
                    .any(|id| matches_physical_terminal(pin_terminal, conn_vec[id]))
            })
            .map(|(target, _)| target)
            .collect()
    };
    let markers = document.pages.iter().flat_map(|page| {
        page.items.iter().filter_map(|item| match item {
            SchItem::NoConnect(marker) => Some((&page.id, marker)),
            _ => None,
        })
    });
    let missing = desired
        .iter()
        .filter(|target| {
            markers_by_page
                .as_ref()
                .is_none_or(|m| !has_no_connect_in(m, target))
        })
        .map(|target| {
            (
                target.page_id.clone(),
                target.symbol_id.clone(),
                target.pin_number.clone(),
            )
        })
        .collect::<BTreeSet<_>>();
    let mut issues = missing
        .into_iter()
        .map(
            |(page_id, symbol_id, pin_number)| SchematicIssue::MissingNoConnect {
                page_id,
                symbol_id,
                pin_number,
            },
        )
        .collect::<Vec<_>>();
    issues.extend(markers.filter_map(|(page_id, marker)| {
        let at_connected = connected
            .iter()
            .any(|target| target.page_id == *page_id && points_connect(target.at, marker.at));
        at_connected.then(|| SchematicIssue::UnexpectedNoConnect {
            page_id: page_id.clone(),
            id: marker.id.clone(),
        })
    }));
    (desired, issues)
}

pub(crate) fn has_no_connect(document: &SchDocument, target: &NoConnectTarget) -> bool {
    document.pages.iter().any(|page| {
        page.id == target.page_id
            && page.items.iter().any(|item| {
                matches!(item, SchItem::NoConnect(marker) if points_connect(marker.at, target.at))
            })
    })
}

fn apply_symbol_or_label_endpoint_requirements(
    document: &SchDocument,
    netlist: &Schematic,
    expected: &mut ConnectivityGraph,
) -> anyhow::Result<()> {
    let Some(root) = &netlist.root_ref else {
        return Ok(());
    };
    let ports = crate::root_interface::symbol_ports_by_net(netlist, root)?;
    if ports.is_empty() {
        return Ok(());
    }
    let root_items: Vec<_> = document
        .pages
        .iter()
        .filter(|page| document.root_page_ids.contains(&page.id))
        .flat_map(|page| &page.items)
        .collect();
    for (net_name, interface_names) in ports {
        let Some(group) = expected
            .groups
            .iter_mut()
            .find(|group| logical_name(group) == Some(net_name.as_str()))
        else {
            continue;
        };
        let has_net_symbol = root_items.iter().any(|item| {
            matches!(item, SchItem::Symbol(symbol)
                if symbol.field_value("Path").is_none()
                    && symbol.field_value("Value") == Some(net_name.as_str()))
        });
        for name in interface_names {
            let has_hlabel = root_items.iter().any(|item| {
                matches!(item, SchItem::Label(label)
                    if matches!(label.kind, crate::LabelKind::Hierarchical { .. })
                        && label.text == name)
            });
            if !has_net_symbol || has_hlabel {
                group.terminals.insert(Terminal::InterfacePort { name });
            }
        }
    }
    Ok(())
}

pub(crate) fn issue_context(
    issue: SchematicIssue,
    islands: &BTreeMap<IslandRef, PhysicalIsland>,
) -> SchematicIssueContext {
    let island_items = |issue_islands: &[IslandRef]| {
        issue_islands
            .iter()
            .filter_map(|island| islands.get(island))
            .flat_map(|island| island.items.iter().cloned())
            .collect::<BTreeSet<_>>()
    };
    let (key, items) = match &issue {
        SchematicIssue::MissingSheet { page_id, sheet_id } => (
            SchematicIssueKey::MissingSheet {
                page_id: page_id.clone(),
                sheet_id: sheet_id.clone(),
            },
            BTreeSet::new(),
        ),
        SchematicIssue::MissingSymbol { slot } => (
            SchematicIssueKey::MissingSymbol(slot.clone()),
            BTreeSet::new(),
        ),
        SchematicIssue::DuplicateSymbol { slot, locations } => (
            SchematicIssueKey::DuplicateSymbol(slot.clone()),
            locations.iter().map(symbol_item).collect(),
        ),
        SchematicIssue::MismatchedSymbolId { slot, location, .. } => (
            SchematicIssueKey::MismatchedSymbolId {
                slot: slot.clone(),
                symbol_id: location.symbol_id.clone(),
            },
            BTreeSet::from([symbol_item(location)]),
        ),
        SchematicIssue::UnexpectedSymbol { slot, locations } => (
            SchematicIssueKey::UnexpectedSymbol(slot.clone()),
            locations.iter().map(symbol_item).collect(),
        ),
        SchematicIssue::UnboundSymbol { location } => (
            SchematicIssueKey::UnboundSymbol(location.clone()),
            BTreeSet::from([symbol_item(location)]),
        ),
        SchematicIssue::DisconnectedNet {
            net_name, islands, ..
        } => (
            SchematicIssueKey::DisconnectedNet(net_name.clone()),
            island_items(islands),
        ),
        SchematicIssue::MissingPort {
            net_name, islands, ..
        } => (
            SchematicIssueKey::MissingPort(net_name.clone()),
            island_items(islands),
        ),
        SchematicIssue::UnexpectedNet { net_name, islands } => {
            let items = island_items(islands);
            let key = SchematicIssueKey::UnexpectedNet {
                net_name: net_name.clone(),
                items: items.clone(),
            };
            (key, items)
        }
        SchematicIssue::UnexpectedConnection { terminals, islands } => {
            let items = island_items(islands);
            let key = SchematicIssueKey::UnexpectedConnection {
                terminals: terminals.clone(),
                items: items.clone(),
            };
            (key, items)
        }
        SchematicIssue::MissingNoConnect {
            page_id,
            symbol_id,
            pin_number,
        } => (
            SchematicIssueKey::MissingNoConnect {
                page_id: page_id.clone(),
                symbol_id: symbol_id.clone(),
                pin_number: pin_number.clone(),
            },
            BTreeSet::new(),
        ),
        SchematicIssue::UnexpectedNoConnect { page_id, id } => (
            SchematicIssueKey::UnexpectedNoConnect {
                page_id: page_id.clone(),
                id: id.clone(),
            },
            BTreeSet::from([ConnectivityItemRef::NoConnect {
                page_id: page_id.clone(),
                id: id.clone(),
            }]),
        ),
        SchematicIssue::Shorted { net_names, islands } => {
            let items = island_items(islands);
            let key = SchematicIssueKey::Shorted {
                net_names: net_names.clone(),
                items: items.clone(),
            };
            (key, items)
        }
    };
    SchematicIssueContext { key, issue, items }
}

/// The key with volatile item fingerprints stripped, for before/after
/// identity comparisons.
pub(crate) fn coarse_key(key: &SchematicIssueKey) -> SchematicIssueKey {
    let mut key = key.clone();
    if let SchematicIssueKey::UnexpectedNet { items, .. }
    | SchematicIssueKey::UnexpectedConnection { items, .. }
    | SchematicIssueKey::Shorted { items, .. } = &mut key
    {
        items.clear();
    }
    key
}

pub(crate) fn issue_summaries<'a>(issues: impl Iterator<Item = &'a SchematicIssue>) -> String {
    issues
        .map(|issue| issue.summary())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Reject a repair that left one of the issues it set out to resolve.
pub(crate) fn ensure_issues_resolved(
    after: &ConnectivityInspection,
    keys: &BTreeSet<SchematicIssueKey>,
    action: &str,
) -> anyhow::Result<()> {
    for key in keys {
        if let Some(remaining) = after
            .issues
            .iter()
            .find(|issue| coarse_key(&issue.key) == coarse_key(key))
        {
            anyhow::bail!(
                "{action} did not resolve schematic issue: {}",
                remaining.issue.summary()
            );
        }
    }
    Ok(())
}

/// Reject a document change that introduced an issue absent before it.
pub(crate) fn ensure_no_new_issues(
    before: &ConnectivityInspection,
    after: &ConnectivityInspection,
    action: &str,
) -> anyhow::Result<()> {
    // Compare without item fingerprints: a pre-existing issue whose affected
    // islands shifted is still the same issue, not a new one this action
    // introduced.
    let before_keys = before
        .issues
        .iter()
        .map(|issue| coarse_key(&issue.key))
        .collect::<BTreeSet<_>>();
    let new_issues = after
        .issues
        .iter()
        .filter(|issue| !before_keys.contains(&coarse_key(&issue.key)))
        .collect::<Vec<_>>();
    if !new_issues.is_empty() {
        anyhow::bail!(
            "{action} would introduce unrelated issues: {}",
            issue_summaries(new_issues.iter().map(|context| &context.issue))
        );
    }
    Ok(())
}

fn symbol_item(location: &SymbolLocation) -> ConnectivityItemRef {
    ConnectivityItemRef::Symbol {
        page_id: location.page_id.clone(),
        id: location.symbol_id.clone(),
    }
}

pub(crate) fn observed_reconcilable_connectivity(
    document: &SchDocument,
    netlist: &Schematic,
) -> anyhow::Result<PhysicalConnectivity> {
    let observed = reduce_with_provenance(document, PinVisibility::VisibleOnly)?;
    let pinless = |group: &ConnectionGroup| group.terminals.is_empty() && !group.names.is_empty();
    let hidden = if observed.graph.groups.iter().any(pinless) {
        Some(reduce_with_provenance(
            document,
            PinVisibility::IncludeHidden,
        )?)
    } else {
        None
    };
    Ok(finalize_observed_connectivity(
        observed,
        hidden.as_ref(),
        netlist,
    ))
}

fn finalize_observed_connectivity(
    observed: PhysicalConnectivity,
    hidden: Option<&PhysicalConnectivity>,
    netlist: &Schematic,
) -> PhysicalConnectivity {
    let not_connected = not_connected_terminals(netlist);
    let nc_vec: Vec<&Terminal> = not_connected.iter().collect();
    let mut nc_index = TerminalIndex::new();
    for (id, terminal) in nc_vec.iter().enumerate() {
        nc_index.insert(terminal, id);
    }
    finalize_observed_connectivity_with_nc(observed, hidden, netlist, &nc_vec, &nc_index)
}

fn finalize_observed_connectivity_with_nc(
    mut observed: PhysicalConnectivity,
    hidden: Option<&PhysicalConnectivity>,
    netlist: &Schematic,
    nc_vec: &[&Terminal],
    nc_index: &TerminalIndex<'_>,
) -> PhysicalConnectivity {
    if !nc_vec.is_empty() {
        let islands = &observed.islands;
        observed
            .graph
            .groups
            .retain(|group| !is_open_not_connected_group(group, islands, nc_vec, nc_index));
    }
    // Like KiCad's netlist, drop names that reach no pins (hidden ones
    // included) and no netlist net, e.g. leftover labels or power symbols.
    let pinless = |group: &ConnectionGroup| group.terminals.is_empty() && !group.names.is_empty();
    if observed.graph.groups.iter().any(pinless)
        && let Some(hidden) = hidden
    {
        let mut kept = hidden
            .graph
            .groups
            .iter()
            .filter(|group| !group.terminals.is_empty())
            .flat_map(|group| group.names.iter().cloned())
            .collect::<BTreeSet<_>>();
        kept.extend(netlist.nets.values().map(|net| net.name.clone()));
        observed.graph.groups.retain_mut(|group| {
            if !pinless(group) {
                return true;
            }
            group.names.retain(|name| kept.contains(name));
            !group.names.is_empty()
        });
    }
    observed
}

fn is_open_not_connected_group(
    group: &ConnectionGroup,
    islands: &BTreeMap<IslandRef, PhysicalIsland>,
    not_connected: &[&Terminal],
    nc_index: &TerminalIndex,
) -> bool {
    if !group.names.is_empty() || group.terminals.is_empty() {
        return false;
    }
    if !group.terminals.iter().all(|terminal| {
        nc_index
            .matching(terminal)
            .any(|id| matches_physical_terminal(terminal, not_connected[id]))
    }) {
        return false;
    }
    let mut origins = group.origins.iter();
    let Some(ConnectionOrigin::KiCadIsland(island)) = origins.next() else {
        return false;
    };
    if origins.next().is_some() {
        return false;
    }
    islands.get(island).is_some_and(is_open_pin_stack)
}

fn expected_reconcilable_connectivity_from_terminals(
    visible: &[Terminal],
    hidden: &[Terminal],
    netlist: &Schematic,
) -> anyhow::Result<ConnectivityGraph> {
    let ((visible_index, hidden_index), graph) = rayon::join(
        || {
            let mut visible_index = TerminalIndex::new();
            let mut hidden_index = TerminalIndex::new();
            for terminal in visible {
                visible_index.insert(terminal, 0);
            }
            for terminal in hidden {
                hidden_index.insert(terminal, 0);
            }
            (visible_index, hidden_index)
        },
        || ConnectivityGraph::from_zener(netlist),
    );
    let mut graph = graph?;
    graph.groups.retain_mut(|group| {
        let original_len = group.terminals.len();
        group.terminals.retain(|terminal| {
            visible_index.matching(terminal).next().is_some()
                || hidden_index.matching(terminal).next().is_none()
        });
        original_len == 0 || !group.terminals.is_empty()
    });
    Ok(graph)
}

#[cfg(test)]
fn managed_terminals_by_visibility(
    document: &SchDocument,
) -> anyhow::Result<(Vec<Terminal>, Vec<Terminal>)> {
    let reduced = reduce_with_provenance_both(document, false)?;
    Ok((reduced.visible_managed, reduced.hidden_managed))
}

/// Compare an expected logical graph with an observed physical graph.
pub fn analyze_connectivity(
    expected: &ConnectivityGraph,
    observed: &ConnectivityGraph,
) -> ConnectivityAnalysis {
    let matches = GroupMatches::new(expected, observed);
    let expected_slots = expected_component_slots(expected);
    let observed_locations = observed_component_locations(observed);
    let components = expected_slots
        .iter()
        .map(|slot| {
            let locations = observed_locations.get(slot).cloned().unwrap_or_default();
            let placement = match locations.as_slice() {
                [] => ComponentPlacement::Missing,
                [location] => ComponentPlacement::Placed(location.clone()),
                _ => ComponentPlacement::Duplicate(locations),
            };
            (
                slot.clone(),
                ComponentAnalysis {
                    slot: slot.clone(),
                    placement,
                },
            )
        })
        .collect();
    let nets = analyze_nets(expected, observed, &matches);
    let mut issues = Vec::new();
    collect_component_issues(
        &expected_slots,
        observed_locations,
        observed,
        &components,
        &mut issues,
    );
    collect_connection_issues(expected, observed, &nets, &matches, &mut issues);
    ConnectivityAnalysis {
        components,
        nets,
        issues,
    }
}

/// Compute the group relation once in both directions. Lists contain unique
/// group indices in source order, independent of terminal/key lookup order.
struct GroupMatches<'a> {
    observed_by_expected: Vec<Vec<usize>>,
    expected_by_observed: Vec<Vec<usize>>,
    expected_terminals: TerminalIndex<'a>,
    observed_terminals: TerminalIndex<'a>,
}

impl<'a> GroupMatches<'a> {
    fn new(expected: &'a ConnectivityGraph, observed: &'a ConnectivityGraph) -> Self {
        let mut matches = Self {
            observed_by_expected: Vec::with_capacity(expected.groups.len()),
            expected_by_observed: vec![Vec::new(); observed.groups.len()],
            expected_terminals: TerminalIndex::new(),
            observed_terminals: TerminalIndex::new(),
        };
        let mut observed_names = BTreeMap::<&str, Vec<usize>>::new();
        for (index, group) in observed.groups.iter().enumerate() {
            for name in &group.names {
                observed_names.entry(name).or_default().push(index);
            }
            for terminal in &group.terminals {
                matches.observed_terminals.insert(terminal, index);
            }
        }
        for (expected_index, group) in expected.groups.iter().enumerate() {
            let mut observed_indices = Vec::new();
            for name in &group.names {
                if let Some(indices) = observed_names.get(name.as_str()) {
                    observed_indices.extend_from_slice(indices);
                }
            }
            for terminal in &group.terminals {
                matches.expected_terminals.insert(terminal, expected_index);
                observed_indices.extend(matches.observed_terminals.matching(terminal));
            }
            observed_indices.sort_unstable();
            observed_indices.dedup();
            for &observed_index in &observed_indices {
                matches.expected_by_observed[observed_index].push(expected_index);
            }
            matches.observed_by_expected.push(observed_indices);
        }
        matches
    }
}

fn expected_component_slots(graph: &ConnectivityGraph) -> BTreeSet<SymbolSlotKey> {
    graph
        .components
        .iter()
        .filter(|component| component.origin == ComponentOrigin::Zener)
        .filter_map(|component| component.managed_slot.clone())
        .collect()
}

fn observed_component_locations(
    graph: &ConnectivityGraph,
) -> BTreeMap<SymbolSlotKey, Vec<SymbolLocation>> {
    let mut locations = BTreeMap::<SymbolSlotKey, Vec<SymbolLocation>>::new();
    for component in &graph.components {
        let ComponentOrigin::KiCad(location) = &component.origin else {
            continue;
        };
        let Some(slot) = &component.managed_slot else {
            continue;
        };
        locations
            .entry(slot.clone())
            .or_default()
            .push(location.clone());
    }
    for found in locations.values_mut() {
        found.sort();
    }
    locations
}

fn analyze_nets(
    expected: &ConnectivityGraph,
    observed: &ConnectivityGraph,
    matches: &GroupMatches<'_>,
) -> BTreeMap<String, NetAnalysis> {
    expected
        .groups
        .iter()
        .enumerate()
        .filter_map(|(expected_index, expected_group)| {
            let name = logical_name(expected_group)?;
            let matching_groups = matches.observed_by_expected[expected_index]
                .iter()
                .map(|&index| &observed.groups[index]);
            let missing_terminals = expected_group
                .terminals
                .iter()
                .filter(|expected_terminal| {
                    // A terminal match itself implies a group match, so no
                    // restriction to matching_groups is necessary here.
                    matches
                        .observed_terminals
                        .matching(expected_terminal)
                        .next()
                        .is_none()
                })
                .cloned()
                .collect::<Vec<_>>();
            let connected_islands = matching_groups
                .map(kicad_islands)
                .filter(|islands| !islands.is_empty())
                .collect::<Vec<_>>();
            let islands = connected_islands.iter().flatten().cloned().collect();
            Some((
                name.to_string(),
                NetAnalysis {
                    name: name.to_string(),
                    expected_terminals: expected_group.terminals.iter().cloned().collect(),
                    missing_terminals,
                    islands,
                    connected_islands,
                },
            ))
        })
        .collect()
}

fn collect_component_issues(
    expected_slots: &BTreeSet<SymbolSlotKey>,
    observed_locations: BTreeMap<SymbolSlotKey, Vec<SymbolLocation>>,
    observed: &ConnectivityGraph,
    components: &BTreeMap<SymbolSlotKey, ComponentAnalysis>,
    issues: &mut Vec<SchematicIssue>,
) {
    for component in components.values() {
        match &component.placement {
            ComponentPlacement::Missing => issues.push(SchematicIssue::MissingSymbol {
                slot: component.slot.clone(),
            }),
            ComponentPlacement::Duplicate(locations) => {
                issues.push(SchematicIssue::DuplicateSymbol {
                    slot: component.slot.clone(),
                    locations: locations.clone(),
                })
            }
            ComponentPlacement::Placed(_) => {}
        }
    }

    for (slot, locations) in observed_locations {
        if !expected_slots.contains(&slot) {
            issues.push(SchematicIssue::UnexpectedSymbol { slot, locations });
            continue;
        }
        let expected_symbol_id = slot.symbol_id();
        for location in locations {
            if location.symbol_id != expected_symbol_id {
                issues.push(SchematicIssue::MismatchedSymbolId {
                    slot: slot.clone(),
                    location,
                    expected_symbol_id: expected_symbol_id.clone(),
                });
            }
        }
    }

    for component in &observed.components {
        if component.managed_slot.is_none()
            && let ComponentOrigin::KiCad(location) = &component.origin
        {
            issues.push(SchematicIssue::UnboundSymbol {
                location: location.clone(),
            });
        }
    }
}

fn collect_connection_issues(
    expected: &ConnectivityGraph,
    observed: &ConnectivityGraph,
    nets: &BTreeMap<String, NetAnalysis>,
    matches: &GroupMatches<'_>,
    issues: &mut Vec<SchematicIssue>,
) {
    for (observed_index, observed_group) in observed.groups.iter().enumerate() {
        let matching_expected = matches.expected_by_observed[observed_index]
            .iter()
            .map(|&index| &expected.groups[index])
            .collect::<Vec<_>>();
        let matching_names = matching_expected
            .iter()
            .filter_map(|group| logical_name(group).map(str::to_string))
            .collect::<BTreeSet<_>>();
        if matching_names.len() > 1 {
            issues.push(SchematicIssue::Shorted {
                islands: kicad_islands(observed_group),
                net_names: matching_names,
            });
        }

        for name in &observed_group.names {
            let port = Terminal::InterfacePort { name: name.clone() };
            let accepted = matching_expected
                .iter()
                .any(|group| group.names.contains(name) || group.terminals.contains(&port));
            if !accepted {
                issues.push(SchematicIssue::UnexpectedNet {
                    net_name: name.clone(),
                    islands: kicad_islands(observed_group),
                });
            }
        }

        let mut unexpected_terminals = observed_group
            .terminals
            .iter()
            .filter(|observed_terminal| {
                // Any direct terminal match also matches its owning group.
                matches
                    .expected_terminals
                    .matching(observed_terminal)
                    .next()
                    .is_none()
            })
            .cloned()
            .collect::<Vec<_>>();
        // A lone unmatched terminal is a standalone unmanaged pin, already
        // represented by its component issue — it cannot form a connection.
        // Two or more joined terminals the netlist keeps apart (including
        // wires between NotConnected pins) are a real unexpected connection.
        if matching_expected.is_empty() && observed_group.terminals.len() < 2 {
            unexpected_terminals.clear();
        }
        if !unexpected_terminals.is_empty() {
            issues.push(SchematicIssue::UnexpectedConnection {
                islands: kicad_islands(observed_group),
                terminals: unexpected_terminals,
            });
        }
    }

    for net in nets.values() {
        // Missing interface ports are their own issue: the placed geometry
        // can be fully connected while the module's port is unrepresented.
        let (ports, missing_terminals): (Vec<_>, Vec<_>) = net
            .missing_terminals
            .iter()
            .cloned()
            .partition(|terminal| matches!(terminal, Terminal::InterfacePort { .. }));
        if net.connected_islands.len() > 1 || !missing_terminals.is_empty() {
            issues.push(SchematicIssue::DisconnectedNet {
                net_name: net.name.clone(),
                islands: net.islands.clone(),
                missing_terminals,
            });
        }
        if !ports.is_empty() {
            issues.push(SchematicIssue::MissingPort {
                net_name: net.name.clone(),
                islands: net.islands.clone(),
                ports: ports
                    .into_iter()
                    .map(|terminal| match terminal {
                        Terminal::InterfacePort { name } => name,
                        Terminal::ComponentPin { .. } => unreachable!("partitioned above"),
                    })
                    .collect(),
            });
        }
    }
}

fn kicad_islands(group: &ConnectionGroup) -> Vec<IslandRef> {
    group
        .origins
        .iter()
        .filter_map(|origin| match origin {
            ConnectionOrigin::KiCadIsland(island) => Some(island.clone()),
            ConnectionOrigin::ZenerNet { .. } => None,
        })
        .collect()
}

pub(crate) fn logical_name(group: &ConnectionGroup) -> Option<&str> {
    group.origins.iter().find_map(|origin| match origin {
        ConnectionOrigin::ZenerNet { name } => Some(name.as_str()),
        ConnectionOrigin::KiCadIsland(_) => None,
    })
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, path::Path};

    use pcb_sch::{AttributeValue, Instance, InstanceRef, ModuleRef, Net};

    use super::*;
    use crate::{
        Label, LabelKind, LabelShape, Point, Rotation, SchItem, SchPage, Symbol, SymbolDefinition,
        SymbolField,
    };

    #[test]
    fn no_connect_matching_uses_kicad_internal_coordinate_units() {
        assert!(points_connect(
            Point::new(10.00004, 20.00004),
            Point::new(10.0, 20.0)
        ));
        assert!(!points_connect(
            Point::new(10.00006, 20.0),
            Point::new(10.0, 20.0)
        ));
    }

    #[test]
    fn indexed_group_matching_preserves_analysis_and_source_order() {
        let pin = |name: &str, number: &str| Terminal::ComponentPin {
            component: ComponentIdentity::ManagedPath("U1".into()),
            pin_name: name.into(),
            pin_numbers: BTreeSet::from([number.into()]),
        };
        let a = pin("A", "1");
        let bridge = pin("A", "2");
        let c = pin("B", "2");
        let missing = pin("D", "4");
        let port = Terminal::InterfacePort { name: "P".into() };
        let expected_group = |name: &str, terminals: BTreeSet<Terminal>| ConnectionGroup {
            names: BTreeSet::from([name.into()]),
            terminals,
            origins: BTreeSet::from([ConnectionOrigin::ZenerNet { name: name.into() }]),
        };
        let island = |index| IslandRef {
            page_id: "page".into(),
            index,
        };
        let observed_group =
            |index, names: &[&str], terminals: BTreeSet<Terminal>| ConnectionGroup {
                names: names.iter().map(|name| (*name).into()).collect(),
                terminals,
                origins: BTreeSet::from([ConnectionOrigin::KiCadIsland(island(index))]),
            };
        let expected = ConnectivityGraph {
            components: Vec::new(),
            groups: vec![
                expected_group("N", BTreeSet::from([a.clone(), port.clone()])),
                expected_group("Z", BTreeSet::from([missing.clone()])),
                ConnectionGroup::default(),
            ],
        };
        let observed = ConnectivityGraph {
            components: Vec::new(),
            groups: vec![
                observed_group(9, &["Z"], BTreeSet::new()),
                // N matches by name, pin name, pin number and a second
                // terminal. Z matches by name alone. Neither is duplicated.
                observed_group(5, &["N", "Z"], BTreeSet::from([a, bridge, c.clone()])),
                observed_group(2, &["P"], BTreeSet::from([port])),
                // c matches bridge, but not a: no transitive group match.
                observed_group(1, &["EXTRA"], BTreeSet::from([c.clone()])),
                ConnectionGroup::default(),
            ],
        };
        let matches = GroupMatches::new(&expected, &observed);
        let brute_force = |left: &ConnectionGroup, right: &ConnectionGroup| {
            !left.names.is_disjoint(&right.names)
                || left
                    .terminals
                    .iter()
                    .any(|a| right.terminals.iter().any(|b| a.matches(b)))
        };
        for (index, group) in expected.groups.iter().enumerate() {
            assert_eq!(
                matches.observed_by_expected[index],
                observed
                    .groups
                    .iter()
                    .enumerate()
                    .filter_map(|(index, other)| brute_force(group, other).then_some(index))
                    .collect::<Vec<_>>()
            );
        }
        for (index, group) in observed.groups.iter().enumerate() {
            assert_eq!(
                matches.expected_by_observed[index],
                expected
                    .groups
                    .iter()
                    .enumerate()
                    .filter_map(|(index, other)| brute_force(other, group).then_some(index))
                    .collect::<Vec<_>>()
            );
        }

        let analysis = analyze_connectivity(&expected, &observed);
        let n_islands = vec![island(5), island(2)];
        let z_islands = vec![island(9), island(5)];
        assert_eq!(
            analysis,
            ConnectivityAnalysis {
                components: BTreeMap::new(),
                nets: BTreeMap::from([
                    (
                        "N".into(),
                        NetAnalysis {
                            name: "N".into(),
                            expected_terminals: expected.groups[0]
                                .terminals
                                .iter()
                                .cloned()
                                .collect(),
                            missing_terminals: Vec::new(),
                            islands: n_islands.clone(),
                            connected_islands: vec![vec![island(5)], vec![island(2)]],
                        }
                    ),
                    (
                        "Z".into(),
                        NetAnalysis {
                            name: "Z".into(),
                            expected_terminals: vec![missing.clone()],
                            missing_terminals: vec![missing.clone()],
                            islands: z_islands.clone(),
                            connected_islands: vec![vec![island(9)], vec![island(5)]],
                        }
                    ),
                ]),
                issues: vec![
                    SchematicIssue::Shorted {
                        islands: vec![island(5)],
                        net_names: BTreeSet::from(["N".into(), "Z".into()]),
                    },
                    SchematicIssue::UnexpectedConnection {
                        islands: vec![island(5)],
                        terminals: vec![c],
                    },
                    SchematicIssue::UnexpectedNet {
                        net_name: "EXTRA".into(),
                        islands: vec![island(1)],
                    },
                    SchematicIssue::DisconnectedNet {
                        net_name: "N".into(),
                        islands: n_islands,
                        missing_terminals: Vec::new(),
                    },
                    SchematicIssue::DisconnectedNet {
                        net_name: "Z".into(),
                        islands: z_islands,
                        missing_terminals: vec![missing],
                    },
                ],
            }
        );
    }

    #[test]
    fn reports_missing_component_slot() {
        let module = ModuleRef::from_path(Path::new("/tmp/root.zen"), "root");
        let mut netlist = Schematic::new();
        netlist.add_instance(
            InstanceRef::new(module.clone(), vec!["U1".to_string()]),
            Instance::component(module),
        );
        let document = document_with_pages(vec![SchPage::new("page")]);

        let analysis = inspect_schematic(&document, &netlist).unwrap().analysis;

        assert!(matches!(
            analysis.issues(),
            [SchematicIssue::MissingSymbol { slot }] if slot.component_path() == "U1"
        ));
    }

    #[test]
    fn distinguishes_local_and_global_cross_page_connectivity() {
        let netlist = netlist_with_nets(&["N1", "GND"]);
        let mut pages = Vec::new();
        for index in 0..2 {
            let mut page = SchPage::new(format!("page-{index}"));
            page.items.push(SchItem::Label(Label::new(
                format!("local-{index}"),
                "N1",
                Point::new(index as f64, 0.0),
            )));
            let mut global = Label::new(
                format!("global-{index}"),
                "GND",
                Point::new(index as f64, 10.0),
            );
            global.kind = LabelKind::Global {
                shape: LabelShape::Bidirectional,
            };
            page.items.push(SchItem::Label(global));
            pages.push(page);
        }

        let analysis = inspect_schematic(&document_with_pages(pages), &netlist)
            .unwrap()
            .analysis;

        assert!(analysis.nets["N1"].is_disconnected());
        assert!(!analysis.nets["GND"].is_disconnected());
    }

    #[test]
    fn reports_shorts_but_not_pinless_label_nets() {
        let netlist = netlist_with_nets(&["N1", "N2"]);
        let mut page = SchPage::new("page");
        page.items.extend([
            SchItem::Label(Label::new("a", "N1", Point::new(0.0, 0.0))),
            SchItem::Label(Label::new("b", "N2", Point::new(0.0, 0.0))),
            SchItem::Label(Label::new("c", "EXTRA", Point::new(10.0, 0.0))),
            // A netlist name on the same pinless island does not keep EXTRA.
            SchItem::Label(Label::new("d", "N1", Point::new(10.0, 0.0))),
        ]);

        let analysis = inspect_schematic(&document_with_pages(vec![page]), &netlist)
            .unwrap()
            .analysis;

        assert!(
            analysis
                .issues()
                .iter()
                .any(|issue| matches!(issue, SchematicIssue::Shorted { .. }))
        );
        // KiCad's netlist omits a net without pins, so a leftover label is not unexpected.
        assert!(!analysis.issues().iter().any(
            |issue| matches!(issue, SchematicIssue::UnexpectedNet { net_name, .. } if net_name == "EXTRA")
        ));
    }

    #[test]
    fn reports_an_extra_terminal_on_an_otherwise_matching_net() {
        let terminal = |path: &str| Terminal::ComponentPin {
            component: ComponentIdentity::ManagedPath(path.to_string()),
            pin_name: "1".to_string(),
            pin_numbers: BTreeSet::from(["1".to_string()]),
        };
        let expected = ConnectivityGraph {
            components: Vec::new(),
            groups: vec![ConnectionGroup {
                names: BTreeSet::from(["N".to_string()]),
                terminals: BTreeSet::from([terminal("U1")]),
                origins: BTreeSet::from([ConnectionOrigin::ZenerNet {
                    name: "N".to_string(),
                }]),
            }],
        };
        let extra = terminal("U2");
        let observed = ConnectivityGraph {
            components: Vec::new(),
            groups: vec![ConnectionGroup {
                names: BTreeSet::from(["N".to_string()]),
                terminals: BTreeSet::from([terminal("U1"), extra.clone()]),
                origins: BTreeSet::from([ConnectionOrigin::KiCadIsland(IslandRef {
                    page_id: "page".to_string(),
                    index: 0,
                })]),
            }],
        };

        let analysis = analyze_connectivity(&expected, &observed);

        assert!(matches!(
            analysis.issues(),
            [SchematicIssue::UnexpectedConnection { terminals, .. }] if terminals == &[extra]
        ));
    }

    #[test]
    fn component_pins_match_names_to_names_or_numbers_to_numbers() {
        let terminal = |name: &str, number: &str| Terminal::ComponentPin {
            component: ComponentIdentity::ManagedPath("U1".to_string()),
            pin_name: name.to_string(),
            pin_numbers: BTreeSet::from([number.to_string()]),
        };

        assert!(terminal("A", "1").matches(&terminal("A", "2")));
        assert!(terminal("A", "1").matches(&terminal("B", "1")));
        assert!(!terminal("A", "1").matches(&terminal("1", "2")));
    }

    #[test]
    fn not_connected_terminal_rejects_an_attached_wire() {
        use crate::connectivity::PhysicalPinRef;
        let terminal = Terminal::ComponentPin {
            component: ComponentIdentity::ManagedPath("U1".to_string()),
            pin_name: "NC".to_string(),
            pin_numbers: BTreeSet::from(["1".to_string(), "2".to_string()]),
        };
        let island = IslandRef {
            page_id: "page".to_string(),
            index: 0,
        };
        let mut group = ConnectionGroup {
            names: BTreeSet::new(),
            terminals: BTreeSet::from([terminal.clone()]),
            origins: BTreeSet::from([ConnectionOrigin::KiCadIsland(island.clone())]),
        };
        let mut islands = BTreeMap::from([(
            island,
            PhysicalIsland {
                pins: BTreeSet::from([
                    PhysicalPinRef::new("page", "U1", "1", Point::default()),
                    PhysicalPinRef::new("page", "U1", "2", Point::default()),
                ]),
                ..PhysicalIsland::default()
            },
        )]);
        let mut not_connected = BTreeSet::from([terminal]);
        let check_open = |group: &ConnectionGroup,
                          islands: &BTreeMap<IslandRef, PhysicalIsland>,
                          not_connected: &BTreeSet<Terminal>| {
            let nc_vec: Vec<&Terminal> = not_connected.iter().collect();
            let mut nc_index = TerminalIndex::new();
            for (id, terminal) in nc_vec.iter().enumerate() {
                nc_index.insert(terminal, id);
            }
            is_open_not_connected_group(group, islands, &nc_vec, &nc_index)
        };

        assert!(check_open(&group, &islands, &not_connected));
        let repeated_physical_pin = Terminal::ComponentPin {
            component: ComponentIdentity::ManagedPath("U1".to_string()),
            pin_name: "NC".to_string(),
            pin_numbers: BTreeSet::from(["2".to_string()]),
        };
        group.terminals.insert(repeated_physical_pin);
        assert!(check_open(&group, &islands, &not_connected));
        let other = Terminal::ComponentPin {
            component: ComponentIdentity::ManagedPath("U2".to_string()),
            pin_name: "NC2".to_string(),
            pin_numbers: BTreeSet::from(["2".to_string()]),
        };
        group.terminals.insert(other.clone());
        not_connected.insert(other);
        islands
            .values_mut()
            .next()
            .unwrap()
            .pins
            .insert(PhysicalPinRef::new("page", "U2", "2", Point::default()));
        assert!(!check_open(&group, &islands, &not_connected));
        islands
            .values_mut()
            .next()
            .unwrap()
            .items
            .insert(ConnectivityItemRef::Wire {
                page_id: "page".to_string(),
                id: "wire".to_string(),
            });
        assert!(!check_open(&group, &islands, &not_connected));
    }

    #[test]
    fn root_interface_ports_map_to_their_shared_realized_net() {
        let mut netlist = netlist_with_nets(&["REALIZED_SIG"]);
        netlist.nets.get_mut("REALIZED_SIG").unwrap().id = 42;
        add_root_signature_io(&mut netlist, "SIG", "REALIZED_SIG", 42);
        add_root_signature_io(&mut netlist, "ALIAS", "REALIZED_SIG", 42);
        let mut page = SchPage::new("page");
        for (id, name) in [("port", "SIG"), ("alias", "ALIAS")] {
            let mut label = Label::new(id, name, Point::new(0.0, 0.0));
            label.kind = LabelKind::Hierarchical {
                shape: LabelShape::Bidirectional,
            };
            page.items.push(SchItem::Label(label));
        }

        let analysis = inspect_schematic(&document_with_pages(vec![page]), &netlist)
            .unwrap()
            .analysis;

        assert!(analysis.is_equivalent(), "{:?}", analysis.issues());
    }

    #[test]
    fn invalid_root_signature_net_reference_is_an_error() {
        let mut netlist = netlist_with_nets(&["N"]);
        add_root_signature_io(&mut netlist, "SIG", "N", 42);

        let error = inspect_schematic(&document_with_pages(vec![SchPage::new("page")]), &netlist)
            .unwrap_err();

        assert!(error.to_string().contains("references unknown net id 42"));
    }

    #[test]
    fn power_symbols_connect_globally_across_pages() {
        let netlist = netlist_with_nets(&["GND"]);
        let definition = SymbolDefinition::from_kicad_symbol_sexpr(
            r#"(symbol "power:GND"
              (power global)
              (symbol "GND_1_1"
                (pin power_in line (at 0 0 0) (length 2.54)
                  (name "GND") (number "1"))))"#,
        )
        .unwrap();
        let mut document = document_with_pages(vec![SchPage::new("a"), SchPage::new("b")]);
        for (index, page) in document.pages.iter_mut().enumerate() {
            page.library
                .definitions
                .insert(definition.lib_id.clone(), definition.clone());
            page.items.push(SchItem::Symbol(power_symbol(
                format!("power-{index}"),
                Point::new(index as f64, 0.0),
            )));
        }

        let analysis = inspect_schematic(&document, &netlist).unwrap().analysis;

        assert!(analysis.is_equivalent(), "{:?}", analysis.issues());
        assert_eq!(analysis.nets["GND"].connected_islands.len(), 1);
    }

    #[test]
    fn visibility_reuses_definitions_but_keeps_page_and_placement_identity() {
        let mut document = document_with_pages(vec![SchPage::new("a"), SchPage::new("b")]);
        for (page, hides) in document.pages.iter_mut().zip([["", "hide"], ["hide", ""]]) {
            let definition = SymbolDefinition::from_kicad_symbol_sexpr(&format!(
                r#"(symbol "Test:Shared"
                  (symbol "Shared_1_1"
                    (pin passive line (at 0 0 0) (length 1) {}
                      (name "A") (number "1")))
                  (symbol "Shared_2_1"
                    (pin passive line (at 0 0 0) (length 1) {}
                      (name "B") (number "2"))))"#,
                hides[0], hides[1]
            ))
            .unwrap();
            page.library
                .definitions
                .insert(definition.lib_id.clone(), definition);
            for unit in [1, 2] {
                let path = format!("{}-{unit}", page.id);
                let mut placed = power_symbol(path.clone(), Point::default());
                placed.lib_id = "Test:Shared".into();
                placed.unit = unit;
                placed.fields.insert(
                    "Path".into(),
                    SymbolField::new("Path", path, Point::default()),
                );
                page.items.push(SchItem::Symbol(placed));
            }
        }
        let terminal = |path: &str, name: &str, number: &str| Terminal::ComponentPin {
            component: ComponentIdentity::ManagedPath(path.into()),
            pin_name: name.into(),
            pin_numbers: BTreeSet::from([number.into()]),
        };
        let (visible, hidden) = managed_terminals_by_visibility(&document).unwrap();
        assert_eq!(
            visible,
            vec![terminal("a-1", "A", "1"), terminal("b-2", "B", "2")]
        );
        assert_eq!(
            hidden,
            vec![terminal("a-2", "B", "2"), terminal("b-1", "A", "1")]
        );
    }

    fn document_with_pages(pages: Vec<SchPage>) -> SchDocument {
        let root_page_ids = pages.iter().map(|page| page.id.clone()).collect();
        SchDocument {
            pages,
            root_page_ids,
            ..Default::default()
        }
    }

    fn netlist_with_nets(names: &[&str]) -> Schematic {
        let mut netlist = Schematic::new();
        for (id, name) in names.iter().enumerate() {
            netlist.add_net(Net {
                kind: "Net".to_string(),
                id: id as u64,
                name: (*name).to_string(),
                ports: Vec::new(),
                properties: Default::default(),
            });
        }
        netlist
    }

    fn add_root_signature_io(netlist: &mut Schematic, io_name: &str, net_name: &str, id: u64) {
        let parameter = serde_json::json!({
            "name": io_name,
            "is_config": false,
            "value": { "Net": { "id": id, "name": net_name, "properties": {} } },
            "default_value": { "Net": { "id": id, "name": io_name, "properties": {} } }
        });
        if let Some(root_ref) = netlist.root_ref.clone() {
            let root = netlist.instances.get_mut(&root_ref).unwrap();
            let Some(AttributeValue::Json(signature)) = root.attributes.get_mut("__signature")
            else {
                panic!("root signature");
            };
            signature["parameters"]
                .as_array_mut()
                .unwrap()
                .push(parameter);
            return;
        }

        let module = ModuleRef::from_path(Path::new("/tmp/root.zen"), "root");
        let root_ref = InstanceRef::new(module.clone(), Vec::new());
        let mut root = Instance::module(module);
        root.attributes.insert(
            "__signature".to_string(),
            AttributeValue::Json(serde_json::json!({
                "parameters": [parameter]
            })),
        );
        netlist.root_ref = Some(root_ref.clone());
        netlist.add_instance(root_ref, root);
    }

    fn power_symbol(id: String, at: Point) -> Symbol {
        Symbol {
            exclude_from_sim: false,
            id,
            lib_id: "power:GND".to_string(),
            lib_name: None,
            unit: 1,
            body_style: 1,
            at,
            rotation: Rotation::Deg0,
            mirror: None,
            dnp: false,
            in_bom: true,
            on_board: true,
            in_pos_files: true,
            fields_autoplaced: false,
            fields: BTreeMap::from([
                (
                    "Reference".to_string(),
                    SymbolField::new("Reference", "#PWR", at),
                ),
                ("Value".to_string(), SymbolField::new("Value", "GND", at)),
            ]),
            pins: Vec::new(),
            unsupported: Vec::new(),
            instances: Vec::new(),
        }
    }
}
