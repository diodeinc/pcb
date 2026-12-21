//! Release readiness: what every consumer of a release's
//! `manufacturing/ipc2581.xml` relies on the file to state.
//!
//! Each requirement is judged from the file alone and never by layer name.
//! A value the file does not state is a failure, never a default: the
//! failure names the value a person has to state.

use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(feature = "cli")]
use std::path::Path;

use anyhow::Result;
use ipc2581::Ipc2581;
use ipc2581::types::{BomCategory, LayerFunction, Side};
use pcb_ir::dialects::ipc::{
    ArtworkScope, Design, LayerId, PlatingKind, TwoSidedSurfaceLayers, is_copper,
};
use pcb_ir::geom::{Polarity, Resolution};
use pcb_ir::import::ipc2581::{StepFiducial, extract_step_fiducials};
use serde::Serialize;

use crate::LayoutTarget;
use crate::accessors::{DESIGN_BOM_SOURCE, IpcAccessor, copper_weight_oz};
use crate::assembly::{self, report};

/// How far a pin's land may sit from where its component's placement puts
/// the package pin. Exporters round both to their own grids: a file in
/// thousandths of an inch puts a pin of a part turned 45° up to 0.036 mm
/// off. A wrong mirror or rotation moves a pin by its pitch, many times this.
const PIN_POSITION_TOLERANCE_MM: f64 = 0.05;
/// The factory pairs a fiducial with its mask opening by exact position.
const FIDUCIAL_POSITION_TOLERANCE_MM: f64 = 1e-6;
/// Examples kept per problem; the count is always exact.
const EXAMPLES: usize = 5;
/// Kinds of schema violation listed.
const SCHEMA_KINDS: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Requirement {
    Schema,
    CopperNets,
    Components,
    ComponentPlacement,
    DesignBom,
    BoardThickness,
    CopperWeights,
    SurfaceFinish,
    SoldermaskColor,
    HolePlating,
    SurfaceLayers,
    Fiducials,
}

impl Requirement {
    pub const ALL: [Self; 12] = [
        Self::Schema,
        Self::CopperNets,
        Self::Components,
        Self::ComponentPlacement,
        Self::DesignBom,
        Self::BoardThickness,
        Self::CopperWeights,
        Self::SurfaceFinish,
        Self::SoldermaskColor,
        Self::HolePlating,
        Self::SurfaceLayers,
        Self::Fiducials,
    ];

    /// What the file has to state, as one sentence a person can act on.
    pub fn title(self) -> &'static str {
        match self {
            Self::Schema => "The file validates against the IPC-2581C schema",
            Self::CopperNets => "Copper features name their nets",
            Self::Components => "Components have a package, pins, and pads linked to those pins",
            Self::ComponentPlacement => {
                "Component placements put every pin on its pad, bottom side included"
            }
            Self::DesignBom => "The BOM has a header and the Diode design BOM",
            Self::BoardThickness => "The stackup states the board thickness",
            Self::CopperWeights => "The stackup states every copper layer's weight",
            Self::SurfaceFinish => "The stackup states the surface finish",
            Self::SoldermaskColor => "The stackup states the solder mask color",
            Self::HolePlating => "Every hole states whether it is plated",
            Self::SurfaceLayers => {
                "Each outer side has exactly one copper and one solder mask layer"
            }
            Self::Fiducials => "Fiducials are typed and paired with their mask opening",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Problem {
    pub message: String,
    /// How many things the problem covers; `examples` names the first few.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<String>,
    /// When stating a value meets the problem: the key `pcb ipc import
    /// --set` takes that value under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set: Option<&'static str>,
}

impl Problem {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            count: None,
            examples: Vec::new(),
            set: None,
        }
    }

    fn stated_by(mut self, key: &'static str) -> Self {
        self.set = Some(key);
        self
    }

    /// One problem for every item of `items`, or none when it is empty.
    fn of(message: impl Into<String>, items: Vec<String>) -> Option<Self> {
        (!items.is_empty()).then(|| Self {
            message: message.into(),
            count: Some(items.len()),
            examples: items.into_iter().take(EXAMPLES).collect(),
            set: None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RequirementResult {
    pub id: Requirement,
    pub title: &'static str,
    pub ok: bool,
    pub problems: Vec<Problem>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    /// Whether every requirement holds.
    pub ready: bool,
    pub requirements: Vec<RequirementResult>,
}

impl Report {
    pub fn failed(&self) -> impl Iterator<Item = &RequirementResult> {
        self.requirements.iter().filter(|result| !result.ok)
    }
}

/// Judge `xml` against every release requirement.
pub fn check(xml: &str, resolution: Resolution) -> Result<Report> {
    let ipc = Ipc2581::parse(xml)?;
    let imported = pcb_ir::import::ipc2581::import_design(&ipc, resolution)?;
    let accessor = IpcAccessor::new(&ipc);
    let surfaces = ipc
        .ecad()
        .map(|ecad| crate::layers::two_sided_surface_layers(ecad).map_err(|e| e.to_string()));

    let mut problems = BTreeMap::<Requirement, Vec<Problem>>::new();
    let mut add = |requirement, found: Vec<Problem>| {
        problems.entry(requirement).or_default().extend(found);
    };
    add(Requirement::Schema, schema(xml));
    // A file the consumers' own derivations refuse is not ready; the refusal
    // is the problem to report, not a reason to stop checking.
    let refused =
        |what: &str, error: anyhow::Error| vec![Problem::new(format!("{what}: {error:#}"))];
    add(
        Requirement::CopperNets,
        copper_nets(&imported, resolution)
            .unwrap_or_else(|error| refused("copper cannot be attributed to nets", error)),
    );
    match components(&imported, resolution) {
        Ok((components, placement)) => {
            add(Requirement::Components, components);
            add(Requirement::ComponentPlacement, placement);
        }
        // Placement is read from the same report, so it is unjudged too.
        Err(error) => {
            let problems = refused("the assembly report cannot be built", error);
            add(Requirement::Components, problems.clone());
            add(Requirement::ComponentPlacement, problems);
        }
    }
    add(Requirement::DesignBom, design_bom(&imported));
    stackup(&accessor, &imported, &mut add);
    add(
        Requirement::HolePlating,
        hole_plating(&imported)
            .unwrap_or_else(|error| refused("the drill layers cannot be read", error)),
    );
    add(
        Requirement::SurfaceLayers,
        match &surfaces {
            None => vec![Problem::new("the file has no Ecad section")],
            Some(Err(error)) => vec![Problem::new(error.clone())],
            Some(Ok(_)) => Vec::new(),
        },
    );
    add(
        Requirement::Fiducials,
        match &surfaces {
            Some(Ok(surfaces)) => fiducials(&ipc, surfaces),
            // Unresolved surface layers are their own failure.
            _ => Vec::new(),
        },
    );

    let requirements = Requirement::ALL
        .into_iter()
        .map(|id| {
            let problems = problems.remove(&id).unwrap_or_default();
            RequirementResult {
                id,
                title: id.title(),
                ok: problems.is_empty(),
                problems,
            }
        })
        .collect::<Vec<_>>();
    Ok(Report {
        ready: requirements.iter().all(|result| result.ok),
        requirements,
    })
}

/// Schema violations by kind: an exporter repeats one deviation hundreds
/// of times, so each kind is listed once with its count and first place.
fn schema(xml: &str) -> Vec<Problem> {
    let Err(error) = ipc2581::validate(xml) else {
        return Vec::new();
    };
    let text = error.to_string();
    let violations = text
        .strip_prefix("IPC-2581 schema validation failed: ")
        .unwrap_or(&text)
        .split("; ");
    let mut kinds = Vec::<(&str, &str, usize)>::new();
    let mut total = 0usize;
    for violation in violations {
        total += 1;
        // `line:column: message`
        let (at, message) = violation
            .match_indices(": ")
            .find(|(index, _)| {
                violation[..*index]
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b':')
            })
            .map_or(("", violation), |(index, _)| {
                (&violation[..index], &violation[index + 2..])
            });
        match kinds.iter_mut().find(|(known, ..)| *known == message) {
            Some((.., count)) => *count += 1,
            None => kinds.push((message, at, 1)),
        }
    }
    kinds.sort_by_key(|(.., count)| std::cmp::Reverse(*count));
    vec![Problem {
        message: "the file violates the IPC-2581C schema".into(),
        count: Some(total),
        examples: kinds
            .into_iter()
            .take(SCHEMA_KINDS)
            .map(|(message, at, count)| format!("{count} × {message} (first at {at})"))
            .collect(),
        set: None,
    }]
}

/// Copper whose net cannot be told. DFM classifies conductors by net and
/// leaves its conductor checks out for copper it cannot attribute, so its
/// own judgment is the requirement: a netless pad, text, or an island that
/// touches at most one net passes, as it does there.
fn copper_nets(imported: &Design, resolution: Resolution) -> Result<Vec<Problem>> {
    let mut problems = Vec::new();
    let (mut copper, mut netted) = (0usize, 0usize);
    for (index, layer) in imported.layer_definitions.iter().enumerate() {
        if !is_copper(layer.layer_function) {
            continue;
        }
        let document = imported.materialize_layer(LayerId(index as u32), ArtworkScope::Board)?;
        let dark = || {
            let features = document.features.iter();
            features.filter(|feature| feature.polarity == Polarity::Dark)
        };
        copper += dark().count();
        netted += dark().filter(|feature| feature.net.is_some()).count();
    }
    if copper > 0 && netted == 0 {
        problems.push(Problem::new(
            "no copper feature names a net: the file carries artwork without a netlist",
        ));
    }
    problems.extend(Problem::of(
        "copper cannot be attributed to a net",
        crate::commands::dfm::unattributed_copper(imported, resolution)?,
    ));
    Ok(problems)
}

/// Component and placement problems, both read from the assembly report the
/// factory builds its footprints, paste and inspection targets from.
fn components(imported: &Design, resolution: Resolution) -> Result<(Vec<Problem>, Vec<Problem>)> {
    let report = assembly::build_report(imported, LayoutTarget::Board, resolution)?;
    let mut problems = Vec::new();
    if report.components.is_empty() {
        problems.push(Problem::new(
            "the file places no components: a release needs the assembly data, \
             not a fabrication-only export",
        ));
    }
    let mut by_code = BTreeMap::<_, Vec<String>>::new();
    for diagnostic in &report.diagnostics {
        if diagnostic.subject.kind == report::DiagnosticSubjectKind::Component {
            let subject = &diagnostic.subject;
            by_code.entry(diagnostic.code).or_default().push(
                subject
                    .reference_designator
                    .clone()
                    .unwrap_or(subject.id.clone()),
            );
        }
    }
    for (code, components) in by_code {
        let message = match code {
            report::DiagnosticCode::MissingPopulation => {
                "components have no BOM reference that states whether they are populated"
            }
            report::DiagnosticCode::ConflictingPopulation => {
                "components have conflicting population states"
            }
            report::DiagnosticCode::MissingReferenceDesignator => {
                "components have no reference designator"
            }
            report::DiagnosticCode::MissingPackage => {
                "populated components name no package the file defines"
            }
            report::DiagnosticCode::MissingPhysicalTerminations => {
                "populated components have no copper pad that names one of their pins \
                 (a <Pad> with a PinRef)"
            }
            _ => continue,
        };
        problems.extend(Problem::of(message, components));
    }

    let packages = report
        .packages
        .iter()
        .map(|package| (package.id.as_str(), package))
        .collect::<HashMap<_, _>>();
    let terminations = report
        .terminations
        .iter()
        .map(|termination| (termination.id.as_str(), termination))
        .collect::<HashMap<_, _>>();
    let (mut pinless, mut unplaced, mut misplaced) = (Vec::new(), Vec::new(), Vec::new());
    for component in &report.components {
        let label = component
            .reference_designator
            .as_deref()
            .unwrap_or(&component.id);
        let Some(package) = component
            .package_id
            .as_deref()
            .and_then(|id| packages.get(id))
        else {
            continue;
        };
        if package.pins.is_empty() && !component.termination_ids.is_empty() {
            pinless.push(format!("{label} ({})", package.name));
            continue;
        }
        // A pin drawn as several lands is in place when any of them is where
        // the placement puts the package pin of that number.
        let [a, b, c, d, tx, ty] = component.transform;
        let mut offsets = BTreeMap::<&str, Option<f64>>::new();
        for termination in component
            .termination_ids
            .iter()
            .filter_map(|id| terminations.get(id.as_str()))
        {
            let nearest = package
                .pins
                .iter()
                .filter(|pin| pin.number == termination.pin)
                .filter_map(|pin| Some((pin.location_mm?, pin.transform)))
                // A pin whose shape is offset from its origin, as Allegro
                // writes a dog-bone land, has its pad at either.
                .flat_map(|(at, shape)| {
                    let offset = shape.map_or((0.0, 0.0), |xf| (xf.x_offset_mm, xf.y_offset_mm));
                    [(at.x, at.y), (at.x + offset.0, at.y + offset.1)]
                })
                .map(|(x, y)| {
                    let (x, y) = (a * x + b * y + tx, c * x + d * y + ty);
                    (x - termination.location_mm.x).hypot(y - termination.location_mm.y)
                })
                .min_by(f64::total_cmp);
            let offset = offsets.entry(termination.pin.as_str()).or_insert(nearest);
            *offset = match (*offset, nearest) {
                (Some(known), Some(nearest)) => Some(known.min(nearest)),
                (known, nearest) => known.or(nearest),
            };
        }
        let side = match component.side {
            report::Side::Bottom => ", bottom side",
            _ => "",
        };
        if let Some((pin, _)) = offsets.iter().find(|(_, offset)| offset.is_none()) {
            unplaced.push(format!("{label} pin {pin}"));
        }
        let worst = offsets
            .iter()
            .filter_map(|(pin, offset)| {
                Some((offset.filter(|mm| *mm > PIN_POSITION_TOLERANCE_MM)?, pin))
            })
            .max_by(|left, right| left.0.total_cmp(&right.0));
        if let Some((distance, pin)) = worst {
            misplaced.push(format!("{label} pin {pin} is {distance:.3} mm off{side}"));
        }
    }
    problems.extend(Problem::of(
        "components have pads but their package defines no pins",
        pinless,
    ));
    let mut placement = Vec::new();
    placement.extend(Problem::of(
        "pads name a pin their package does not locate, so the placement cannot be verified",
        unplaced,
    ));
    placement.extend(Problem::of(
        "components are not where their pads are: the placement's rotation or mirror \
         does not follow IPC-2581C, which rotates a bottom-side part and then mirrors it",
        misplaced,
    ));
    Ok((problems, placement))
}

/// The BOM as the API's release creation reads it: a header, and on every
/// item either a `DesignEntry` per designator or the `LayoutOnly` mark.
fn design_bom(imported: &Design) -> Vec<Problem> {
    let Some(bom) = imported.bom() else {
        return vec![Problem::new("the file has no Bom section")];
    };
    let mut problems = Vec::new();
    if bom.header.is_none() {
        problems.push(Problem::new("the Bom has no BomHeader"));
    }
    let (mut layout_items, mut design_items) = (0usize, 0usize);
    let (mut incomplete, mut uncategorized, mut unpopulated, mut duplicates) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut seen = HashSet::new();
    for item in &bom.items {
        let number = imported.resolve(item.oem_design_number_ref);
        let design = item
            .characteristics
            .iter()
            .flat_map(|characteristics| &characteristics.textuals)
            .filter(|textual| {
                textual
                    .definition_source
                    .map(|source| imported.resolve(source))
                    == Some(DESIGN_BOM_SOURCE)
            })
            .filter_map(|textual| Some((imported.resolve(textual.name?), textual.value)))
            .collect::<Vec<_>>();
        let layout_only = design.iter().any(|(name, value)| {
            *name == "LayoutOnly" && value.map(|value| imported.resolve(value)) == Some("true")
        });
        let entries = design
            .iter()
            .filter_map(|(name, _)| name.strip_prefix("DesignEntry:"))
            .collect::<HashSet<_>>();
        let references = item.reference_designators().collect::<Vec<_>>();
        for reference in &references {
            let name = imported.resolve(reference.name);
            if !seen.insert(name) {
                duplicates.push(name.to_owned());
            }
            if layout_only
                && item.category != Some(BomCategory::Document)
                && reference.populate.is_none()
            {
                unpopulated.push(name.to_owned());
            }
        }
        if layout_only {
            layout_items += 1;
            if !entries.is_empty() {
                incomplete.push(number.to_owned());
            } else if !matches!(
                item.category,
                Some(
                    BomCategory::Electrical
                        | BomCategory::Programmable
                        | BomCategory::Mechanical
                        | BomCategory::Material
                        | BomCategory::Document
                )
            ) {
                uncategorized.push(number.to_owned());
            }
        } else if !references.is_empty()
            && references
                .iter()
                .all(|reference| entries.contains(imported.resolve(reference.name)))
            && entries.len() == references.len()
        {
            design_items += 1;
        } else {
            incomplete.push(number.to_owned());
        }
    }
    if layout_items > 0 && design_items > 0 {
        problems.push(Problem::new(
            "the BOM mixes LayoutOnly items with DesignEntry items; a release uses one form",
        ));
    }
    problems.extend(Problem::of(
        format!(
            "BOM items carry no Diode design BOM ({DESIGN_BOM_SOURCE}): each needs a \
             DesignEntry per designator, or LayoutOnly"
        ),
        incomplete,
    ));
    problems.extend(Problem::of(
        "LayoutOnly BOM items have no ELECTRICAL, PROGRAMMABLE, MECHANICAL, MATERIAL \
         or DOCUMENT category",
        uncategorized,
    ));
    problems.extend(Problem::of(
        "BOM designators do not state populate",
        unpopulated,
    ));
    problems.extend(Problem::of("BOM designators repeat", duplicates));
    problems
}

fn stackup(
    accessor: &IpcAccessor,
    imported: &Design,
    add: &mut impl FnMut(Requirement, Vec<Problem>),
) {
    let Some(details) = accessor.stackup_details() else {
        for requirement in [
            Requirement::BoardThickness,
            Requirement::CopperWeights,
            Requirement::SurfaceFinish,
            Requirement::SoldermaskColor,
        ] {
            add(requirement, vec![Problem::new("the file has no Stackup")]);
        }
        return;
    };
    if !details.overall_thickness_mm.is_some_and(|mm| mm > 0.0) {
        add(
            Requirement::BoardThickness,
            vec![
                Problem::new("the Stackup states no overallThickness").stated_by("board-thickness"),
            ],
        );
    }
    let layers = || imported.layer_definitions.iter();
    // Outer copper is on the top or the bottom side, inner anywhere else;
    // import states the weight of each under its own key.
    let unweighted = |outer: bool| {
        layers()
            .filter(|layer| is_copper(layer.layer_function))
            .filter(|layer| matches!(layer.side, Some(Side::Top | Side::Bottom)) == outer)
            .filter(|layer| !copper_weight_oz(imported, layer.name).is_some_and(|oz| oz > 0.0))
            .map(|layer| imported.resolve(layer.name).to_owned())
            .collect()
    };
    let outer = Problem::of(
        "outer copper layers state neither a copper weight nor a thickness in the Stackup",
        unweighted(true),
    )
    .map(|problem| problem.stated_by("outer-copper-weight"));
    let inner = Problem::of(
        "inner copper layers state neither a copper weight nor a thickness in the Stackup",
        unweighted(false),
    )
    .map(|problem| problem.stated_by("inner-copper-weight"));
    add(
        Requirement::CopperWeights,
        outer.into_iter().chain(inner).collect(),
    );
    if details.surface_finish.is_none() {
        add(
            Requirement::SurfaceFinish,
            vec![
                Problem::new(
                    "no coating layer of the Stackup references a Spec with a SurfaceFinish",
                )
                .stated_by("surface-finish"),
            ],
        );
    }
    let inks = accessor.stackup_inks();
    let uncolored = layers()
        .filter(|layer| {
            layer.layer_function == LayerFunction::Soldermask
                && matches!(layer.side, Some(Side::Top | Side::Bottom))
        })
        .filter(|layer| {
            !inks
                .iter()
                .any(|(inked, ink)| inked.name == layer.name && ink.is_stated())
        })
        .map(|layer| imported.resolve(layer.name).to_owned())
        .collect();
    add(
        Requirement::SoldermaskColor,
        Problem::of(
            "solder mask layers have no Stackup Spec that states a color",
            uncolored,
        )
        .map(|problem| problem.stated_by("soldermask-color"))
        .into_iter()
        .collect(),
    );
}

/// Everything a drill or rout layer makes must say whether it is plated;
/// quoting and fabrication classify holes by it.
fn hole_plating(imported: &Design) -> Result<Vec<Problem>> {
    let mut problems = Vec::new();
    for (index, layer) in imported.layer_definitions.iter().enumerate() {
        if !matches!(
            layer.layer_function,
            LayerFunction::Drill | LayerFunction::Rout
        ) {
            continue;
        }
        let document = imported.materialize_layer(LayerId(index as u32), ArtworkScope::Board)?;
        let unstated = document
            .features
            .iter()
            .filter(|feature| {
                matches!(
                    feature.intent.plating,
                    PlatingKind::Unknown | PlatingKind::None
                )
            })
            .count();
        if unstated > 0 {
            problems.push(Problem {
                message: format!(
                    "drill layer '{}' has features that are not holes or slots with a platingStatus",
                    imported.resolve(layer.name)
                ),
                count: Some(unstated),
                examples: Vec::new(),
                set: None,
            });
        }
    }
    Ok(problems)
}

/// The factory's pairing: every typed fiducial on outer copper has exactly
/// one fiducial of its kind at its position on that side's mask, at least
/// as wide, and no mask fiducial is left over.
fn fiducials(ipc: &Ipc2581, surfaces: &TwoSidedSurfaceLayers) -> Vec<Problem> {
    let Some(ecad) = ipc.ecad() else {
        return Vec::new();
    };
    let layer = |name| ecad.cad_data.layers.iter().find(|layer| layer.name == name);
    let mut unpaired = Vec::new();
    let mut problems = Vec::new();
    for step in &ecad.cad_data.steps {
        for (side, copper, mask) in [
            ("top", surfaces.top_copper, surfaces.top_soldermask),
            ("bottom", surfaces.bottom_copper, surfaces.bottom_soldermask),
        ] {
            let read = |name| -> Result<Vec<StepFiducial>> {
                match layer(name) {
                    Some(layer) => extract_step_fiducials(ipc, step, layer),
                    None => Ok(Vec::new()),
                }
            };
            let (copper, mut mask) = match (read(copper), read(mask)) {
                (Ok(copper), Ok(mask)) => (copper, mask),
                (Err(error), _) | (_, Err(error)) => {
                    problems.push(Problem::new(format!("{error:#}")));
                    continue;
                }
            };
            let at = |fiducial: &StepFiducial| {
                format!(
                    "{side} fiducial at ({:.3}, {:.3}) mm in Step '{}'",
                    fiducial.center.x,
                    fiducial.center.y,
                    ipc.resolve(step.name)
                )
            };
            for fiducial in &copper {
                let matches = mask
                    .iter()
                    .enumerate()
                    .filter(|(_, opening)| {
                        opening.kind == fiducial.kind
                            && (opening.center.x - fiducial.center.x).abs()
                                <= FIDUCIAL_POSITION_TOLERANCE_MM
                            && (opening.center.y - fiducial.center.y).abs()
                                <= FIDUCIAL_POSITION_TOLERANCE_MM
                    })
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>();
                match matches.as_slice() {
                    [index] => {
                        let opening = mask.remove(*index);
                        if opening.diameter + FIDUCIAL_POSITION_TOLERANCE_MM < fiducial.diameter {
                            unpaired.push(format!(
                                "{} has a mask opening narrower than its copper",
                                at(fiducial)
                            ));
                        }
                    }
                    found => unpaired.push(format!(
                        "{} has {} mask openings",
                        at(fiducial),
                        found.len()
                    )),
                }
            }
            unpaired.extend(
                mask.iter()
                    .map(|opening| format!("{} has no copper", at(opening))),
            );
        }
    }
    problems.extend(Problem::of(
        "typed fiducials are not paired one to one with a mask opening",
        unpaired,
    ));
    problems
}

/// Print the report and say whether the file is release-ready.
#[cfg(feature = "cli")]
pub fn execute(file: &Path, format: crate::OutputFormat, resolution: Resolution) -> Result<bool> {
    let xml = crate::utils::file::load_ipc_file(file)?;
    let report = check(&xml, resolution)?;
    match format {
        crate::OutputFormat::Json => {
            let json = serde_json::to_vec_pretty(&report)?;
            pcb_ui::write_stdout(|stdout| {
                stdout.write_all(&json)?;
                stdout.write_all(b"\n")
            })?;
        }
        crate::OutputFormat::Text => print_report(&report),
    }
    Ok(report.ready)
}

/// The report as text: every requirement, and under a failed one its
/// problems and the value to state when stating one meets it.
#[cfg(feature = "cli")]
pub(crate) fn print_report(report: &Report) {
    use colored::Colorize;

    for result in &report.requirements {
        let mark = if result.ok {
            "✓".green()
        } else {
            "✗".red()
        };
        println!("{mark} {}", result.title);
        for problem in &result.problems {
            match problem.count {
                Some(count) => println!("    {} ({count})", problem.message),
                None => println!("    {}", problem.message),
            }
            for example in &problem.examples {
                println!("      {example}");
            }
            if let Some(key) = problem.set {
                println!("    state it with: pcb ipc import --set {key}=<value>");
            }
        }
    }
    let failed = report.failed().count();
    if failed == 0 {
        println!("\n{}", "Release-ready".green().bold());
    } else {
        let total = report.requirements.len();
        let summary = format!("Not release-ready: {failed} of {total} requirements fail");
        println!("\n{}", summary.red().bold());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A KiCad export of one connector that states neither finish nor mask
    /// color and carries no design BOM.
    const EXPORT: &str = include_str!("dfm/fixtures/usb_micro_b.xml");

    const FINISH_SPEC: &str = r#"<Spec name="FINISH"><SurfaceFinish type="ENIG-N"/></Spec>"#;
    const LAYOUT_ONLY: &str = r#"<Textual definitionSource="urn:diode:ipc2581:design-bom:v1" textualCharacteristicName="LayoutOnly" textualCharacteristicValue="true"/>"#;

    /// The export with those three stated, as a release needs them.
    fn ready() -> String {
        let coating = |name: &str, side: &str| {
            format!(
                r#"<Layer name="{name}" layerFunction="COATINGCOND" polarity="POSITIVE" side="{side}"/>"#
            )
        };
        let coated = |name: &str| {
            format!(
                r#"<StackupLayer layerOrGroupRef="{name}" thickness="0.0" tolPlus="0.0" tolMinus="0.0" sequence="0"><SpecRef id="FINISH"/></StackupLayer>"#
            )
        };
        let edited = EXPORT
            .replace("Color : Not specified", "Color : Green")
            .replace("</CadHeader>", &format!("{FINISH_SPEC}</CadHeader>"))
            .replacen(
                "<Stackup ",
                &format!(
                    "{}{}<Stackup ",
                    coating("FINISH_TOP", "TOP"),
                    coating("FINISH_BOTTOM", "BOTTOM")
                ),
                1,
            )
            .replacen(
                "</StackupGroup>",
                &format!(
                    "{}{}</StackupGroup>",
                    coated("FINISH_TOP"),
                    coated("FINISH_BOTTOM")
                ),
                1,
            )
            .replacen(
                "</Characteristics>",
                &format!("{LAYOUT_ONLY}</Characteristics>"),
                1,
            );
        assert_ne!(edited, EXPORT);
        edited
    }

    fn failed(xml: &str) -> Vec<Requirement> {
        let report = check(xml, Resolution::default()).unwrap();
        assert_eq!(report.ready, report.failed().next().is_none());
        report.failed().map(|result| result.id).collect()
    }

    /// `xml` without every ` name="…"` attribute.
    fn without_attribute(xml: &str, name: &str) -> String {
        let open = format!(" {name}=\"");
        let mut out = String::new();
        let mut rest = xml;
        while let Some(at) = rest.find(&open) {
            out.push_str(&rest[..at]);
            let value = &rest[at + open.len()..];
            rest = &value[value.find('"').unwrap() + 1..];
        }
        out + rest
    }

    #[test]
    fn a_release_export_fails_only_for_what_it_leaves_unstated() {
        assert_eq!(
            failed(EXPORT),
            [
                Requirement::DesignBom,
                Requirement::SurfaceFinish,
                Requirement::SoldermaskColor
            ]
        );
        assert_eq!(failed(&ready()), []);
    }

    #[test]
    fn each_requirement_fails_when_its_fact_is_taken_away() {
        let ready = ready();
        let cases: [(&str, String, &[Requirement]); 12] = [
            (
                "copper without nets",
                without_attribute(&ready, "net"),
                &[Requirement::CopperNets],
            ),
            (
                "pads that name no pin",
                ready.replace(r#"<PinRef componentRef="J18""#, r#"<PinRef"#),
                &[Requirement::Components],
            ),
            (
                "a component turned away from its pads",
                ready.replacen(
                    r#"<Location x="20.0" y="-20.0"/>"#,
                    r#"<Xform rotation="90.0"/><Location x="20.0" y="-20.0"/>"#,
                    1,
                ),
                &[Requirement::ComponentPlacement],
            ),
            (
                "no design BOM",
                ready.replace(LAYOUT_ONLY, ""),
                &[Requirement::DesignBom],
            ),
            (
                "no board thickness",
                ready.replace(r#"overallThickness="1.60""#, r#"overallThickness="0.0""#),
                &[Requirement::BoardThickness],
            ),
            (
                "copper without a weight",
                ready.replace(r#"thickness="0.0350""#, r#"thickness="0.0""#),
                &[Requirement::CopperWeights],
            ),
            (
                "no finish",
                ready.replace(FINISH_SPEC, r#"<Spec name="FINISH"/>"#),
                &[Requirement::SurfaceFinish],
            ),
            (
                "one mask without a color",
                ready.replacen("Color : Green", "Color : Not specified", 2),
                &[Requirement::SoldermaskColor],
            ),
            (
                "a drill drawn as a pad",
                ready.replacen(
                    r#"<LayerFeature layerRef="F.Cu_B.Cu">"#,
                    r#"<LayerFeature layerRef="F.Cu_B.Cu"><Set><Pad><Location x="1.0" y="1.0"/><StandardPrimitiveRef id="OVAL_4"/></Pad></Set>"#,
                    1,
                ),
                &[Requirement::HolePlating],
            ),
            (
                "a mask layer without a side",
                ready.replace(
                    r#"<Layer name="B.Mask" layerFunction="SOLDERMASK" polarity="POSITIVE" side="BOTTOM"/>"#,
                    r#"<Layer name="B.Mask" layerFunction="SOLDERMASK" polarity="POSITIVE" side="NONE"/>"#,
                ),
                &[Requirement::SurfaceLayers],
            ),
            (
                "a fiducial without a mask opening",
                ready.replacen(
                    r#"<LayerFeature layerRef="F.Cu">"#,
                    r#"<LayerFeature layerRef="F.Cu"><Set><GlobalFiducial><Location x="1.0" y="1.0"/><Circle diameter="1.0"/></GlobalFiducial></Set>"#,
                    1,
                ),
                &[Requirement::Fiducials],
            ),
            (
                "elements out of schema order",
                // On one line: the fixture's line endings differ by platform.
                ready.replacen(
                    r#"<Location x="20.0" y="-20.0"/>"#,
                    r#"<Location x="20.0" y="-20.0"/><Xform rotation="0.0"/>"#,
                    1,
                ),
                &[Requirement::Schema],
            ),
        ];
        for (what, xml, expected) in cases {
            assert_ne!(xml, ready, "{what}");
            assert_eq!(failed(&xml), expected, "{what}");
        }
    }
}
