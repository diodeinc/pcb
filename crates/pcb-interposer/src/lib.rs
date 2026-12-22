//! Pogo-pin test-fixture interposer generation.
//!
//! An interposer is a PCB the same size as an assembly panel that sits
//! between the panel and the test fixture: pogo pins on its top face reach
//! the panel's ICT test points, and a fixed land constellation on its
//! bottom face mates the fixture's A7-sized connector plate.
//!
//! This crate generates the deterministic part of that board from a
//! generated assembly-panel IPC-2581 file (`pcbc ipc2581 board-array
//! create` output): the panel's exact outline, tooling holes, and global
//! fiducials — inherited, so they cannot drift from the panel — plus the
//! folded-A7 tile's corner tooling, the fixture bed's mate lands on the
//! bottom copper (the S13 constellation by default, see [`bed`]; its
//! mate-detect pairs pre-shorted), and full-sheet GND pours. Pogo
//! placement and routing are later, panel-specific passes. A single
//! singulated board can stand in for the panel ([`single`]): the
//! generator places it on the bed and the upper shroud nests it. On
//! Switchyard's bench the fixture's printed upper shroud, the lower
//! shroud's relief map and the hardware list come from [`shroud`].
//!
//! A panel that is not the bed's zone is laid over it ([`sheet`]), and a
//! panel with more boards than the bed has cells can share them
//! ([`mux`]). The interposer can also be written as a Zener project
//! ([`zen`]) whose source takes parts added by hand ([`place`]).

// Use pipe-safe replacements for standard printing macros in CLI output paths.
#[macro_use(eprintln)]
extern crate anstream;

pub mod bed;
pub mod check;
pub mod contacts;
pub mod dsn;
pub mod emit;
mod geom;
pub mod guard;
pub mod mux;
pub mod panel;
pub mod parts;
pub mod pattern;
pub mod place;
pub mod plan;
pub mod pogo;
pub mod repair;
pub mod sheet;
pub mod shroud;
pub mod single;
pub mod stitch;
pub mod tolerance;
pub mod zen;

use std::path::Path;

use anyhow::{Context, Result, bail};
use pcb_ir::dialects::ipc::step_graph::root_step;
use pcb_ir::geom::Resolution;
use pcb_ir::import::ipc2581::import_design;

pub use bed::Bed;
pub use contacts::Footprints;
pub use emit::Layers;
pub use mux::Share;
pub use plan::CellUse;

/// What the interposer tests: a board-array panel, or one singulated
/// board in a nest ([`single`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Panel,
    SingleBoard,
}

/// What to build an interposer for, and how.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Options {
    pub mode: Mode,
    /// Which role-tagged test points get a pogo.
    pub footprints: Footprints,
    pub layers: Layers,
    pub bed: Bed,
    pub cell_use: CellUse,
    /// The number the bed's ID straps encode, for beds that read one.
    pub interposer_id: Option<u16>,
    /// How boards share the bed's cells, to test more boards than it
    /// has cells ([`mux`]).
    pub share: Share,
    /// Feed test points marked as the target supply from the bed's logic
    /// supply: for boards whose one rail is their I/O rail, which the
    /// bed's digital lines follow.
    pub supply_from_logic: bool,
    /// Extra board along the front of a panel laid over the bed's zone
    /// ([`sheet`]), in mm, for parts added by hand.
    pub front_strip: f64,
    /// Name nets as the Zener project does ([`zen::rename`]), so a
    /// fixture map agrees with the project's source.
    pub project: bool,
}

/// Generate the interposer board for a panel file, returning the
/// `.kicad_pcb` and `.kicad_pro` sources, and the `.kicad_dru` source on
/// a bed with high voltage whose stackup holds per-item clearances. When the panel carries ICT
/// contacts, the board is populated from the fixture plan: pogo pads on
/// the top face for every tested contact, and nets bound on both ends —
/// the unrouted airwires are the routing pass's specification.
pub fn generate(panel_xml: &Path, options: &Options) -> Result<(String, String, Option<String>)> {
    let built = build_and_report(panel_xml, options)?;
    let Options {
        bed,
        layers,
        interposer_id,
        ..
    } = *options;
    let straps = bed.id_straps(&built.lands, interposer_id)?;
    let plan = built.plan.as_ref();
    Ok((
        emit::board(&built.panel, &built.lands, bed, plan, &straps, layers, None),
        emit::project(bed, plan, layers),
        emit::rules(bed, layers),
    ))
}

/// Generate the interposer as a Zener project named `name` ([`zen`]):
/// its files, as (path inside the project, contents).
pub fn project(panel_xml: &Path, options: &Options, name: &str) -> Result<Vec<(String, String)>> {
    let options = Options {
        project: true,
        ..*options
    };
    let built = build_and_report(panel_xml, &options)?;
    let straps = options.bed.id_straps(&built.lands, options.interposer_id)?;
    let input = panel_xml
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok(zen::project(&zen::Source {
        name,
        input: &input,
        panel: &built.panel,
        lands: &built.lands,
        bed: options.bed,
        plan: built.plan.as_ref(),
        straps: &straps,
        layers: options.layers,
    }))
}

/// Where an interposer's parts may go on its top face, in the board's
/// frame: the board itself, and the DUT's sheet over it, which is as
/// near as the pogos' working height. On a bed whose fixture has an upper
/// shroud, `shroud` is that print's footprint: solid but for the spring
/// pins' holes and the pockets over the DUT's own parts, so a part added
/// to the interposer cannot sit under it unless somebody cuts it to suit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Regions {
    pub board: [f64; 4],
    pub dut: [f64; 4],
    pub shroud: Option<[f64; 4]>,
    /// The largest part, along either axis, that may sit under the DUT:
    /// [`place::UNDER_DUT_MM`] where the DUT's sheet covers the whole
    /// board, nothing where a strip beside it takes the parts.
    pub under_dut: f64,
}

/// The regions of the interposer for a panel file ([`place`]).
pub fn regions(panel_xml: &Path, options: &Options) -> Result<Regions> {
    let built = build(panel_xml, options, &mut Vec::new())?;
    let panel = &built.panel;
    let board = panel
        .envelope
        .unwrap_or([0.0, 0.0, panel.width, panel.height]);
    let dut = match (&built.lay, &built.placement) {
        (Some(lay), _) => lay.rect(),
        (None, Some(_)) => built.boards[0],
        (None, None) => [0.0, 0.0, panel.width, panel.height],
    };
    let shroud = built.fixture.as_ref().map(|fixture| {
        let nest = (fixture.locating == shroud::Locating::Nest)
            .then(|| built.boards.first().copied())
            .flatten();
        shroud::footprint(panel, options.bed, nest)
    });
    let under_dut = if board == dut {
        place::UNDER_DUT_MM
    } else {
        0.0
    };
    Ok(Regions {
        board,
        dut,
        shroud,
        under_dut,
    })
}

/// What a panel file's ICT test points get wrong for the bed and fixture
/// `options` name ([`mod@check`]): everything building its interposer
/// would warn of or refuse, with nothing built.
pub fn check(panel_xml: &Path, options: &Options) -> check::Report {
    let mut findings = Vec::new();
    let built = build(panel_xml, options, &mut findings);
    if let Ok(built) = &built {
        note_left_out(built);
    }
    // A number given is one a build would strap, and refuses when the bed
    // cannot. None given is no fault of the test points.
    if let (Ok(built), Some(_)) = (&built, options.interposer_id)
        && let Err(error) = options.bed.id_straps(&built.lands, options.interposer_id)
    {
        findings.push(check::Finding::new(
            check::Code::Unbuildable,
            format!("{error:#}"),
        ));
    }
    let tested = match built {
        Ok(Built {
            panel,
            plan: Some(plan),
            ..
        }) => Some(check::Tested {
            probed_face: if panel.face_down { "top" } else { "bottom" },
            boards_total: plan.boards_total,
            boards: plan.tested,
            contacts: plan.bindings.len(),
        }),
        Ok(_) => {
            // An interposer with no pogos is still a board, so the
            // generator builds it; nobody checking test points wants it.
            // Points that are marked and left out each have a finding.
            use check::Code::{Footprint, Pitch, Role};
            let marked = findings
                .iter()
                .any(|finding| matches!(finding.code, Footprint | Pitch | Role));
            findings.push(check::Finding::new(
                check::Code::Untested,
                if marked {
                    "no test point is probed: every one marked is left out, each for the reason \
                     its own finding gives"
                } else {
                    "no test point is probed; mark test points with the TestPoint `ict` config"
                },
            ));
            None
        }
        Err(error) => {
            match error.downcast::<check::Refused>() {
                Ok(refused) => findings.extend(refused.findings),
                Err(error) => findings.push(check::Finding::new(
                    check::Code::Unbuildable,
                    format!("{error:#}"),
                )),
            }
            None
        }
    };
    check::Report { findings, tested }
}

/// Build, and tell whoever runs it what the build found: each finding as
/// a warning, also ahead of the error that stops it, then the notes.
fn build_and_report(panel_xml: &Path, options: &Options) -> Result<Built> {
    let mut findings = Vec::new();
    let built = build(panel_xml, options, &mut findings);
    for finding in &findings {
        eprintln!("\x1b[1;31mWARNING:\x1b[0m {}", finding.message);
    }
    let built = built?;
    report(&built);
    Ok(built)
}

/// A single-board fixture made from a panel file is for one of its
/// boards: whoever passed the panel may have meant them all.
fn note_left_out(built: &Built) {
    if built.left_out > 0 {
        eprintln!(
            "note: the input is a panel of {} boards; a single-board fixture is for one of them \
             alone",
            built.left_out + 1
        );
    }
}

/// What the build did that whoever runs it should know.
fn report(built: &Built) {
    note_left_out(built);
    let Built {
        panel,
        plan,
        placement,
        lay,
        ..
    } = built;
    if placement.is_none() && panel.face_down {
        eprintln!(
            "note: the panel's test points are on its top face: it goes on the fixture face \
             down, turned over left to right"
        );
    }
    if let Some(placement) = placement {
        eprintln!(
            "note: board placed {} {}° at ({:.2}, {:.2}); interposer spans x {:.1}–{:.1} mm",
            if placement.mirrored {
                "face down (top probed),"
            } else {
                "bottom probed,"
            },
            u32::from(placement.quarter_turns) * 90,
            placement.offset[0],
            placement.offset[1],
            panel.envelope.map_or(0.0, |e| e[0]),
            panel.envelope.map_or(panel.width, |e| e[2]),
        );
    }
    if let (Some(lay), Some([x0, y0, x1, y1])) = (lay, panel.envelope) {
        eprintln!(
            "note: panel laid over the bed's zone turned {}° at ({:.1}, {:.1}); the interposer \
             is {:.1} × {:.1} mm, and what overhangs the bed needs a support of its own",
            u32::from(lay.quarter_turns) * 90,
            lay.offset[0],
            lay.offset[1],
            x1 - x0,
            y1 - y0,
        );
    }
    if let Some(plan) = plan
        && let Some(own) = plan.cells.first()
        && own.len() > 1
    {
        eprintln!("note: each board needs {} bed cells", own.len());
    }
    if let Some(mux) = plan.as_ref().and_then(|plan| plan.mux.as_ref()) {
        let boards = mux.buses.iter().map(|bus| bus.boards.len()).sum::<usize>();
        if mux.buses.iter().any(|bus| bus.cell.is_none()) {
            eprintln!(
                "note: {boards} boards on {} probe buses, a reset line each, fed from {} cells; \
                 each bus's probe nets reach no land and want a connector: {}",
                mux.buses.len(),
                mux.supplies.len(),
                mux.buses
                    .iter()
                    .flat_map(|bus| bus.probed.iter().map(String::as_str))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        } else {
            eprintln!(
                "note: {boards} boards share {} cells as buses, picked by {} reset lines",
                mux.buses.len(),
                mux.resets.len()
            );
        }
    }
}

/// What a plan leaves out: the boards one press does not test, and the
/// contacts of tested boards the bed has no land for.
fn shortfalls(plan: &plan::Plan) -> Vec<check::Finding> {
    let mut findings = Vec::new();
    if (plan.tested.len() as u32) < plan.boards_total {
        let untested: Vec<String> = (0..plan.boards_total)
            .filter(|board| !plan.tested.contains(board))
            .map(|board| board.to_string())
            .collect();
        findings.push(check::Finding::new(
            check::Code::Untested,
            format!(
                "one press of the fixture tests {} of {} boards; it leaves out board{} {}",
                plan.tested.len(),
                plan.boards_total,
                if untested.len() == 1 { "" } else { "s" },
                untested.join(", ")
            ),
        ));
    }
    if !plan.dropped.is_empty() {
        let dropped = || plan.dropped.iter().map(|&contact| &plan.contacts[contact]);
        let names: Vec<String> = dropped()
            .map(|contact| format!("B{}.{} ({})", contact.board, contact.refdes, contact.ict))
            .collect();
        let mut refdes: Vec<&str> = dropped().map(|contact| contact.refdes.as_str()).collect();
        refdes.sort_unstable();
        refdes.dedup();
        findings.push(
            check::Finding::new(
                check::Code::NoLand,
                format!(
                    "{} contacts have no free land of their role and are not wired: {}",
                    names.len(),
                    names.join(", ")
                ),
            )
            .on(refdes),
        );
    }
    findings
}

/// Compute the fixture map for a panel file: which boards one insertion
/// tests and which mate land carries which contact, as JSON.
pub fn fixture_map(panel_xml: &Path, options: &Options) -> Result<String> {
    let Built {
        panel,
        lands,
        plan,
        placement,
        lay,
        ..
    } = build(panel_xml, options, &mut Vec::new())?;
    let plan = plan.context("panel has no ICT contacts to plan")?;
    Ok(plan::to_json(
        &plan,
        &panel,
        &lands,
        placement.as_ref(),
        lay.as_ref(),
    ))
}

/// The bench fixture's printed and bought parts for a panel file, on a
/// bed with stack dowels ([`shroud`]).
pub struct FixtureFiles {
    /// The upper shroud, as OpenSCAD source.
    pub shroud: String,
    /// The lower shroud's relief map, as JSON.
    pub relief: String,
    /// The fixture BOM and stack report, as Markdown.
    pub bom: String,
}

/// Generate the bench fixture's upper shroud, lower-shroud relief map and
/// BOM for a panel file.
pub fn fixture(panel_xml: &Path, options: &Options) -> Result<FixtureFiles> {
    let Built {
        panel,
        plan,
        boards,
        fixture,
        ..
    } = build(panel_xml, options, &mut Vec::new())?;
    let plan = plan.context("panel has no ICT contacts to plan")?;
    let bed = options.bed;
    let fixture = fixture.with_context(|| {
        format!(
            "no fixture parts: the {bed:?} bed has no stack dowels, or the panel is not its zone's \
             sheet"
        )
    })?;
    let shroud = shroud::scad(&shroud::Shroud {
        panel: &panel,
        bed,
        plan: &plan,
        boards: &boards,
        parts: &fixture.parts,
        locating: &fixture.locating,
        stack: &fixture.stack,
        dut: fixture.dut,
    })?;
    Ok(FixtureFiles {
        shroud,
        relief: shroud::relief_map(&fixture.stack, &fixture.locating),
        bom: shroud::bom(
            &fixture.stack,
            &fixture.locating,
            plan.bindings.len(),
            &fixture.issues,
        ),
    })
}

/// Fixed-feature disks a pogo pad must stay out of: tooling holes (the
/// A7 tile's corners can sit under the board field on large sheets) and
/// top-face fiducial mask openings, each grown by the pogo pad radius
/// plus clearance. A board with a contact in one is left untested; a
/// contact in the bed's alignment or screw keep-outs fails the plan
/// instead ([`plan::plan`]).
fn pogo_keepouts(panel: &panel::Panel) -> Vec<([f64; 2], f64)> {
    let pogo = pogo::COURTYARD_RADIUS_MM;
    let clear = 0.5;
    panel
        .holes
        .iter()
        .map(|(at, dia)| (*at, dia / 2.0 + pogo + clear))
        .chain(panel.fids_top.iter().map(|at| (*at, 1.0 + pogo + clear)))
        .collect()
}

struct Built {
    panel: panel::Panel,
    lands: Vec<pattern::Land>,
    plan: Option<plan::Plan>,
    /// Board bounding boxes in the sheet frame.
    boards: Vec<[f64; 4]>,
    placement: Option<single::Placement>,
    /// How a panel that is not the bed's zone lies over it.
    lay: Option<sheet::Lay>,
    fixture: Option<Fixture>,
    /// The boards of the input file a single-board fixture leaves out.
    left_out: usize,
}

/// The bench fixture around the interposer, on a bed with stack dowels.
struct Fixture {
    stack: shroud::Stack,
    parts: Vec<parts::Part>,
    locating: shroud::Locating,
    /// The DUT's thickness.
    dut: f64,
    issues: Vec<String>,
}

/// The DUT's finished thickness, from its stackup.
fn dut_thickness(ipc: &ipc2581::Ipc2581) -> f64 {
    ipc.ecad()
        .and_then(|ecad| ecad.cad_data.stackups.first())
        .and_then(|stackup| stackup.overall_thickness)
        .unwrap_or(1.6)
}

/// Everything an interposer for a panel file is generated from. What the
/// panel's test points get wrong on the way goes to `findings`
/// ([`mod@check`]), also when the build fails after finding it.
fn build(panel_xml: &Path, options: &Options, findings: &mut Vec<check::Finding>) -> Result<Built> {
    let Options {
        mode,
        footprints,
        layers,
        bed,
        cell_use,
        front_strip,
        share,
        supply_from_logic,
        ..
    } = *options;
    let content = std::fs::read_to_string(panel_xml)
        .with_context(|| format!("read panel {}", panel_xml.display()))?;
    let ipc = ipc2581::Ipc2581::parse(&content).context("parse IPC-2581 panel")?;
    let design = import_design(&ipc, Resolution::default()).context("import IPC-2581 panel")?;
    let (mut panel, contacts, boards, placement, lay, tooling, parts) = match mode {
        Mode::Panel => {
            let (board_step, _) = contacts::board_instances(&ipc, &design)?;
            findings.extend(contacts::audit(&ipc, board_step, footprints));
            // A panel probed on its top face lies face down: everything
            // of it turns over, left to right.
            let face = contacts::probed_face(&ipc, &design, footprints)?;
            let face_down = face == ipc2581::types::Side::Top;
            let raw = panel::extract_facing(&design, face_down)?;
            let height = raw.height;
            let mut contacts = contacts::extract_contacts(&ipc, &design, height, footprints)?;
            let mut boards = contacts::board_outlines(&ipc, &design, height)?;
            let width = raw.width;
            let over = move |[x, y]: [f64; 2]| {
                if face_down { [width - x, y] } else { [x, y] }
            };
            for contact in &mut contacts {
                contact.xy = over(contact.xy);
            }
            for [x0, _, x1, _] in &mut boards {
                let (a, b) = (over([*x0, 0.0])[0], over([*x1, 0.0])[0]);
                (*x0, *x1) = (a.min(b), a.max(b));
            }
            if sheet::needed(&raw, bed) {
                // Another sheet than the bed's zone: laid over it.
                let lay = sheet::lay(&raw, &contacts, bed)?;
                for contact in &mut contacts {
                    contact.xy = lay.apply(contact.xy);
                }
                for board in &mut boards {
                    *board = lay.apply_box(*board);
                }
                let tooling: Vec<([f64; 2], f64)> = raw
                    .tooling()
                    .into_iter()
                    .map(|(at, dia)| (lay.apply(at), dia))
                    .collect();
                let (step, transforms) = contacts::board_instances(&ipc, &design)?;
                let mut parts = Vec::new();
                for (board, transform) in transforms.into_iter().enumerate() {
                    let place = move |p: [f64; 2]| {
                        lay.apply(over(contacts::to_sheet(&transform, height, p)))
                    };
                    parts.extend(parts::probed_parts(
                        &design,
                        ipc.resolve(step.name),
                        face,
                        &[(board as u32, &place)],
                    )?);
                }
                let panel = sheet::fit(raw, &lay, bed, front_strip);
                (panel, contacts, boards, None, Some(lay), tooling, parts)
            } else {
                if front_strip > 0.0 {
                    bail!(
                        "a front strip is for a panel laid over the bed's zone; this panel is \
                         the zone's own sheet"
                    );
                }
                let tooling = raw.tooling();
                let panel = bed.fit(raw);
                let (step, transforms) = contacts::board_instances(&ipc, &design)?;
                let mut parts = Vec::new();
                for (board, transform) in transforms.into_iter().enumerate() {
                    let place = move |p: [f64; 2]| over(contacts::to_sheet(&transform, height, p));
                    parts.extend(parts::probed_parts(
                        &design,
                        ipc.resolve(step.name),
                        face,
                        &[(board as u32, &place)],
                    )?);
                }
                (panel, contacts, boards, None, None, tooling, parts)
            }
        }
        Mode::SingleBoard => {
            if front_strip > 0.0 {
                bail!("a front strip is for a panel laid over the bed's zone, not a single board");
            }
            let board_step = contacts::ipc_step(&ipc, &design, root_step(&design, true)?.name)?;
            findings.extend(contacts::audit(&ipc, board_step, footprints));
            let placed = single::place(&ipc, &design, bed, footprints)?;
            let placement = placed.placement;
            let place = move |p: [f64; 2]| placement.apply(p);
            let side = if placement.mirrored {
                ipc2581::types::Side::Top
            } else {
                ipc2581::types::Side::Bottom
            };
            let step = design.resolve(root_step(&design, true)?.name);
            let parts = parts::probed_parts(&design, step, side, &[(0, &place)])?;
            (
                placed.panel,
                placed.contacts,
                vec![placed.board],
                Some(placed.placement),
                None,
                Vec::new(),
                parts,
            )
        }
    };
    let left_out = match mode {
        Mode::SingleBoard => contacts::board_instances(&ipc, &design)
            .map_or(0, |(_, instances)| instances.len().saturating_sub(1)),
        Mode::Panel => 0,
    };
    let mut contacts = contacts;
    if supply_from_logic {
        for contact in &mut contacts {
            if contact.role == pattern::Role::Vtarget {
                contact.role = pattern::Role::Vusb;
            }
        }
    }
    let lands = bed.lands(panel.width, panel.height)?;
    let keepouts = pogo_keepouts(&panel);
    findings.extend(plan::obstructed(&contacts, &keepouts, panel.envelope));
    let mut plan = if contacts.is_empty() {
        None
    } else {
        let plan = plan::plan(
            contacts,
            &lands,
            &keepouts,
            panel.envelope,
            bed,
            cell_use,
            share,
        )?;
        findings.extend(shortfalls(&plan));
        findings.extend(plan::crowded(&plan));
        Some(plan)
    };
    if let (true, Some(plan)) = (options.project, &mut plan) {
        zen::rename(plan);
    }
    let fixture = match (&plan, bed.alignment().is_empty()) {
        (Some(plan), false) => {
            let dut = dut_thickness(&ipc);
            let stack = shroud::stack(emit::thickness(layers), dut)?;
            let pogos: Vec<[f64; 2]> = plan
                .bindings
                .iter()
                .map(|binding| plan.contacts[binding.contact].xy)
                .collect();
            let footprint = shroud::footprint(&panel, bed, None);
            let locating = match mode {
                Mode::SingleBoard => shroud::Locating::Nest,
                Mode::Panel => {
                    shroud::choose_pins(&tooling, footprint, bed, &pogos, &parts, &lands)
                }
            };
            let mut issues = shroud::part_conflicts(bed, &parts);
            match &locating {
                shroud::Locating::Pins(pins) => {
                    if stack.pin.is_none() {
                        issues.push(
                            "no stock DUT pin reaches the DUT before the pogos do".to_string(),
                        );
                    }
                    // The pins reach down into the interposer.
                    for pin in pins {
                        panel.holes.push((pin.at, shroud::PIN_RELIEF_MM));
                    }
                }
                shroud::Locating::Missing(why) => {
                    issues.push(format!(
                        "no pair of the panel's tooling holes can take the DUT's Ø2 locating \
                         pins; choose tooling positions by hand:\n    {}",
                        why.join("\n    ")
                    ));
                }
                shroud::Locating::Nest => {
                    let [_, y0, _, y1] = shroud::footprint(&panel, bed, boards.first().copied());
                    let [_, by0, _, by1] = boards[0];
                    let short =
                        (y0 + shroud::nest_reach() - by0).max(by1 - (y1 - shroud::nest_reach()));
                    if short > 1e-6 {
                        issues.push(format!(
                            "the board reaches {short:.2} mm past what the shroud can rim across \
                             the pogo rows: the nest's rim is cut there and may not locate it"
                        ));
                    }
                }
            }
            findings.extend(
                issues
                    .iter()
                    .map(|issue| check::Finding::new(check::Code::Fixture, issue)),
            );
            Some(Fixture {
                stack,
                parts,
                locating,
                dut,
                issues,
            })
        }
        _ => None,
    };
    Ok(Built {
        panel,
        lands,
        plan,
        boards,
        placement,
        lay,
        fixture,
        left_out,
    })
}
