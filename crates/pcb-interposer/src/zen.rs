//! The interposer as a Zener project: source that owns the netlist, and
//! the generated board as its layout.
//!
//! The project is one flat `.zen` file. It states every net, one spring
//! pin per probed test point, one land per bed position, the bed's
//! alignment holes and the fiducials, and it ends with a marked place
//! for parts added by hand. Three small modules in `src/` hold the pin,
//! the land and the hole, with their footprints beside them.
//!
//! The layout is the board [`crate::emit`] draws, with every footprint
//! carrying the path of its component ([`Names`]). A layout sync takes
//! each for that component and swaps in the library's footprint where it
//! stands, so the netlist's parts start where the generator put them. A
//! part added to the source later has no place yet; [`crate::place`]
//! finds it one.
//!
//! Net names here are identifiers ([`rename`]), not the DUT paths a bare
//! board carries, since each is also a variable in the source.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use pcb_ir::dialects::kicad::UuidGen;

use crate::bed::{Alignment, Bed};
use crate::contacts::PanelContact;
use crate::emit::{self, Layers};
use crate::panel::Panel;
use crate::pattern::{Land, Role};
use crate::plan::Plan;

/// The marker the source ends its generated part with.
pub const HAND_MARKER: &str = "# Parts added by hand go below this line.";

/// What each generated footprint's component is called in the source.
#[derive(Debug, Default)]
pub struct Names {
    /// Per land, its `Land` instance.
    lands: Vec<String>,
    /// Per contact (an index into the plan's contacts), its `Pogo`
    /// instance.
    pogos: BTreeMap<usize, String>,
}

impl Names {
    /// Name the lands of `bed` and the pogos of `plan`.
    pub fn new(bed: Bed, lands: &[Land], plan: Option<&Plan>) -> Self {
        let mut count: BTreeMap<String, usize> = BTreeMap::new();
        let stems: Vec<String> = lands
            .iter()
            .map(|land| format!("{}_{}", group(bed, land), word(land.label)))
            .collect();
        for stem in &stems {
            *count.entry(stem.clone()).or_default() += 1;
        }
        let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
        let lands = stems
            .iter()
            .map(|stem| {
                if count[stem] == 1 {
                    return stem.clone();
                }
                let nth = seen.entry(stem).or_default();
                *nth += 1;
                format!("{stem}_{}", letter(*nth - 1))
            })
            .collect();

        let mut pogos = BTreeMap::new();
        let mut taken = BTreeSet::new();
        for binding in plan.iter().flat_map(|plan| &plan.bindings) {
            let contact = &plan.expect("a binding's plan").contacts[binding.contact];
            let mut name = format!("B{}_{}", contact.board, pin(contact));
            if !taken.insert(name.clone()) {
                name = format!("{name}_{}", word(&contact.refdes));
                taken.insert(name.clone());
            }
            pogos.insert(binding.contact, name);
        }
        Self { lands, pogos }
    }

    pub fn land_path(&self, land: usize) -> String {
        format!("{}.TP", self.lands[land])
    }

    pub fn pogo_path(&self, contact: usize) -> String {
        format!("{}.J", self.pogos[&contact])
    }

    pub fn alignment_path(&self, name: &str) -> String {
        format!("{name}.H")
    }

    pub fn hole_path(&self, index: usize) -> String {
        format!("H{}.H", index + 1)
    }

    pub fn fiducial_path(&self, index: usize) -> String {
        format!("FID{}.FID", index + 1)
    }
}

/// The source's name for a land's group: a Switchyard cell is the DUT
/// port it mates.
fn group(bed: Bed, land: &Land) -> String {
    match bed {
        Bed::SwitchyardRev1 if land.role == Role::Detect || land.role == Role::Id => "SENSE".into(),
        Bed::SwitchyardRev1 if land.block < 8 => format!("DUT{}", land.block),
        Bed::SwitchyardRev1 => "SENSE".into(),
        Bed::S13 => format!("X{}", land.block),
    }
}

fn letter(nth: usize) -> String {
    if nth < 26 {
        char::from(b'A' + nth as u8).to_string()
    } else {
        nth.to_string()
    }
}

/// `text` with anything that cannot be in an identifier underscored.
fn word(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// `text` as an identifier.
fn identifier(text: &str) -> String {
    let mut out = word(text);
    if out.chars().next().is_none_or(|c| c.is_ascii_digit()) {
        out.insert(0, 'N');
    }
    out
}

/// A dotted path as a short identifier: the component's own name inside
/// its module goes (`TP_UART_TX.TP` is `TP_UART_TX`), then a leading
/// `TP_`.
fn short(path: &str) -> String {
    let mut parts: Vec<&str> = path.split('.').collect();
    if parts.len() > 1 {
        parts.pop();
    }
    let parts: Vec<&str> = parts
        .into_iter()
        .map(|part| part.strip_prefix("TP_").unwrap_or(part))
        .collect();
    word(&parts.join("_"))
}

/// A contact's pin name on its board.
fn pin(contact: &PanelContact) -> String {
    if contact.path.is_empty() {
        word(&contact.refdes)
    } else {
        short(&contact.path)
    }
}

/// Rename the plan's nets to identifiers: `BUS6.TP_SWCLK.TP` becomes
/// `BUS6_SWCLK`. Two nets that would share a short name keep their full
/// paths, underscored.
pub fn rename(plan: &mut Plan) {
    let names: BTreeSet<String> = plan
        .bindings
        .iter()
        .map(|binding| binding.net.clone())
        .chain(plan.paralleled.iter().map(|(_, net)| net.clone()))
        .collect();
    let brief = |net: &str| match net.split_once('.') {
        Some((head, rest)) => identifier(&format!("{head}_{}", short(rest))),
        None => identifier(net),
    };
    let mut users: BTreeMap<String, usize> = BTreeMap::new();
    for net in &names {
        *users.entry(brief(net)).or_default() += 1;
    }
    let renamed: BTreeMap<String, String> = names
        .into_iter()
        .map(|net| {
            let name = brief(&net);
            let name = if users[&name] == 1 {
                name
            } else {
                identifier(&net)
            };
            (net, name)
        })
        .collect();
    for binding in &mut plan.bindings {
        binding.net = renamed[&binding.net].clone();
    }
    for (_, net) in &mut plan.paralleled {
        *net = renamed[net].clone();
    }
    if let Some(mux) = &mut plan.mux {
        for reset in &mut mux.resets {
            if let Some(name) = renamed.get(&reset.net) {
                reset.net = name.clone();
            }
        }
        for net in mux.buses.iter_mut().flat_map(|bus| &mut bus.probed) {
            if let Some(name) = renamed.get(net) {
                *net = name.clone();
            }
        }
    }
}

/// Each land's net, as [`emit::board`] binds it: the plan's, a strap's,
/// GND on a ground land, or a detect loop's.
fn land_nets(lands: &[Land], plan: Option<&Plan>, straps: &[(usize, &str)]) -> Vec<Option<String>> {
    let mut nets: Vec<Option<String>> = vec![None; lands.len()];
    if let Some(plan) = plan {
        for binding in &plan.bindings {
            if let Some(land) = binding.land {
                nets[land] = Some(binding.net.clone());
            }
        }
        for (land, net) in &plan.paralleled {
            nets[*land] = Some(net.clone());
        }
    }
    for &(land, net) in straps {
        nets[land] = Some(net.to_string());
    }
    let mut loops: Vec<u32> = Vec::new();
    for (land, net) in lands.iter().zip(&mut nets) {
        if net.is_some() {
            continue;
        }
        *net = match land.role {
            Role::Gnd => Some("GND".into()),
            Role::Detect => {
                if !loops.contains(&land.block) {
                    loops.push(land.block);
                }
                let nth = loops.iter().position(|&block| block == land.block);
                Some(format!("DETECT_{}", nth.expect("pushed") + 1))
            }
            _ => None,
        };
    }
    nets
}

/// What the project is generated from.
pub struct Source<'a> {
    /// The project's and its board's name.
    pub name: &'a str,
    /// The panel file's name, for the record.
    pub input: &'a str,
    pub panel: &'a Panel,
    pub lands: &'a [Land],
    pub bed: Bed,
    pub plan: Option<&'a Plan>,
    pub straps: &'a [(usize, &'a str)],
    pub layers: Layers,
}

/// The project's files, as (path inside the project, contents). The
/// layout board is at `layout/{name}.kicad_pcb`.
pub fn project(source: &Source) -> Vec<(String, String)> {
    let Source {
        name,
        panel,
        lands,
        bed,
        plan,
        straps,
        layers,
        ..
    } = *source;
    let names = Names::new(bed, lands, plan);
    let land_dia = bed.land_dia();
    let mut files = vec![
        (
            "pcb.toml".to_string(),
            format!(
                "[workspace]\npcb-version = \"0.4\"\n\n[board]\nname = \"{name}\"\npath = \"{name}.zen\"\n"
            ),
        ),
        (".gitignore".to_string(), GITIGNORE.to_string()),
        (format!("{name}.zen"), top(source, &names)),
        ("src/Pogo.zen".to_string(), POGO_ZEN.to_string()),
        ("src/Land.zen".to_string(), land_zen(land_dia)),
        ("src/Hole.zen".to_string(), HOLE_ZEN.to_string()),
        (
            format!("src/footprints/{POGO_FOOTPRINT}.kicad_mod"),
            crate::pogo::TEMPLATE.to_string(),
        ),
        (
            format!("src/footprints/{}.kicad_mod", land_footprint(land_dia)),
            land_mod(land_dia),
        ),
    ];
    for alignment in bed.alignment() {
        files.push((
            format!("src/footprints/Alignment_{}.kicad_mod", alignment.name),
            alignment_mod(&alignment),
        ));
    }
    let mut hole_sizes: Vec<f64> = panel.holes.iter().map(|&(_, dia)| dia).collect();
    hole_sizes.sort_by(f64::total_cmp);
    hole_sizes.dedup();
    for dia in hole_sizes {
        files.push((
            format!("src/footprints/{}.kicad_mod", hole_footprint(dia)),
            hole_mod(dia),
        ));
    }
    files.push((
        format!("layout/{name}.kicad_pcb"),
        emit::board(panel, lands, bed, plan, straps, layers, Some(&names)),
    ));
    files.push((
        format!("layout/{name}.kicad_pro"),
        emit::project(bed, plan, layers),
    ));
    if let Some(rules) = emit::rules(bed, layers) {
        files.push((format!("layout/{name}.kicad_dru"), rules));
    }
    files
}

const GITIGNORE: &str = "\
.pcb/
*-backups
*.kicad_prl
*.kicad_pcb-bak
*.lck
fp-info-cache
*.log
*.dsn
*.ses
";

const POGO_FOOTPRINT: &str = "806-22-001-30-0xx191";

const POGO_ZEN: &str = r#""""A spring pin that reaches one of the DUT's test points.

Mill-Max 806-22-001-30-012191: surface mount on a round 2.08 mm land,
6.48 mm free height, 1.40 mm stroke.
"""

CONTACT = io(Net)

Component(
    name="J",
    prefix="J",
    symbol=Symbol("@stdlib/kicad-symbols/Connector.kicad_symdir/TestPoint_Small.kicad_sym"),
    footprint=File("footprints/806-22-001-30-0xx191.kicad_mod"),
    pins={"1": CONTACT},
    mpn="806-22-001-30-012191",
    manufacturer="Mill-Max",
    properties={"value": "806-22-001-30-012191"},
)
"#;

const HOLE_ZEN: &str = r#""""A hole the fixture's dowels, screws or the DUT's locating pins pass through."""

footprint = config(str, help="The hole's footprint in footprints/, without .kicad_mod")

Component(
    name="H",
    prefix="H",
    symbol=Symbol("@stdlib/kicad-symbols/Mechanical.kicad_symdir/MountingHole.kicad_sym"),
    footprint=File("footprints/" + footprint + ".kicad_mod"),
    pins={},
    properties={"value": footprint},
    skip_bom=True,
    skip_pos=True,
)
"#;

fn land_footprint(dia: f64) -> String {
    format!("Mate_Pad_D{dia}mm")
}

fn hole_footprint(dia: f64) -> String {
    format!("ToolingHole_D{dia}mm")
}

fn land_zen(dia: f64) -> String {
    format!(
        r#""""One bare land a spring pin of the fixture's bed presses on: a {dia} mm pad on the bottom face."""

P1 = io(Net)

role = config(str, default="", optional=True, help="What the bed offers on this land")

Component(
    name="TP",
    prefix="TP",
    symbol=Symbol("@stdlib/kicad-symbols/Connector.kicad_symdir/TestPoint_Small.kicad_sym"),
    footprint=File("footprints/{footprint}.kicad_mod"),
    pins={{"1": P1}},
    properties={{"value": "{footprint}", "Ict": role}},
    skip_bom=True,
    skip_pos=True,
)
"#,
        footprint = land_footprint(dia),
    )
}

/// A library footprint file: `body` between KiCad's header and the two
/// fields every footprint has.
fn library_mod(name: &str, descr: &str, attr: &str, body: &str) -> String {
    let mut uuids = UuidGen::new();
    let mut out = format!(
        "(footprint \"{name}\"\n\t(version 20260206)\n\t(generator \"pcbnew\")\n\t(generator_version \"10.0\")\n\t(layer \"F.Cu\")\n\t(descr \"{descr}\")\n"
    );
    for (key, value, y, layer, hide) in [
        ("Reference", "REF**", -3.0, "F.SilkS", true),
        ("Value", name, 3.0, "F.Fab", true),
        ("Datasheet", "", 0.0, "F.Fab", true),
        ("Description", descr, 0.0, "F.Fab", true),
    ] {
        let _ = write!(
            out,
            "\t(property \"{key}\" \"{value}\"\n\t\t(at 0 {y} 0)\n\t\t(layer \"{layer}\")\n{}\t\t(uuid \"{}\")\n\t\t(effects (font (size 1 1) (thickness 0.15)))\n\t)\n",
            if hide { "\t\t(hide yes)\n" } else { "" },
            uuids.next_uuid(),
        );
    }
    let _ = writeln!(out, "\t(attr {attr})");
    for line in body.lines() {
        let _ = writeln!(out, "\t{}", line.replace("UUID", &uuids.next_uuid()));
    }
    out.push_str(")\n");
    out
}

fn courtyard(radius: f64) -> String {
    ["F.CrtYd", "B.CrtYd"]
        .map(|layer| {
            format!(
                "(fp_circle (center 0 0) (end {radius} 0) (stroke (width 0.05) (type solid)) (fill no) (layer \"{layer}\") (uuid \"UUID\"))\n"
            )
        })
        .concat()
}

fn land_mod(dia: f64) -> String {
    library_mod(
        &land_footprint(dia),
        &format!("Bare {dia} mm land for a spring pin of the fixture's bed"),
        "smd exclude_from_pos_files exclude_from_bom",
        &format!(
            "(fp_circle (center 0 0) (end {} 0) (stroke (width 0.05) (type solid)) (fill no) (layer \"F.CrtYd\") (uuid \"UUID\"))\n\
             (pad \"1\" smd circle (at 0 0) (size {dia} {dia}) (layers \"F.Cu\" \"F.Mask\") (property pad_prop_testpoint) (uuid \"UUID\"))\n",
            dia / 2.0 + 0.25
        ),
    )
}

fn hole_mod(dia: f64) -> String {
    library_mod(
        &hole_footprint(dia),
        &format!("NPTH {dia} mm hole for a locating pin"),
        "exclude_from_pos_files exclude_from_bom",
        &format!(
            "{}(pad \"\" np_thru_hole circle (at 0 0) (size {dia} {dia}) (drill {dia}) (layers \"*.Cu\" \"*.Mask\") (uuid \"UUID\"))\n",
            courtyard(dia / 2.0 + 0.25)
        ),
    )
}

/// As [`emit`] draws an alignment feature: the pad-local clearance holds
/// copper out of the keep-out on every face.
fn alignment_mod(alignment: &Alignment) -> String {
    let [w, h] = alignment.drill;
    let (shape, drill) = if (w - h).abs() < 1e-9 {
        ("circle", format!("(drill {w})"))
    } else {
        ("oval", format!("(drill oval {w} {h})"))
    };
    let clearance = (alignment.keepout_dia - w.min(h)) / 2.0;
    library_mod(
        &format!("Alignment_{}", alignment.name),
        &format!(
            "Fixture {} {}: NPTH {w} x {h} mm, copper kept out of {} mm",
            if alignment.clamps { "screw" } else { "dowel" },
            alignment.name,
            alignment.keepout_dia
        ),
        "exclude_from_pos_files exclude_from_bom",
        &format!(
            "{}(pad \"\" np_thru_hole {shape} (at 0 0) (size {w} {h}) {drill} (layers \"*.Cu\" \"*.Mask\") (clearance {clearance}) (uuid \"UUID\"))\n",
            courtyard(alignment.keepout_dia / 2.0)
        ),
    )
}

/// The project's one source file.
fn top(source: &Source, names: &Names) -> String {
    let Source {
        name,
        input,
        panel,
        lands,
        bed,
        plan,
        straps,
        layers,
    } = *source;
    let land_nets = land_nets(lands, plan, straps);
    let mut w = String::new();

    // What the board is, for whoever opens the file.
    let _ = writeln!(w, "\"\"\"{name}: test-fixture interposer for {input}.\n");
    let _ = writeln!(
        w,
        "Generated by `pcb ipc2581 interposer --project`: spring pins on the top face\n\
         reach the panel's test points, and bare lands on the bottom face mate the\n\
         {} bed.",
        match bed {
            Bed::S13 => "S13",
            Bed::SwitchyardRev1 => "Switchyard rev-1",
        }
    );
    if let Some(plan) = plan {
        let _ = writeln!(
            w,
            "One insertion tests {} of the panel's {} boards.",
            plan.tested.len(),
            plan.boards_total
        );
        if let Some(mux) = &plan.mux {
            let probed = mux.buses.iter().any(|bus| bus.cell.is_none());
            if probed {
                let _ = writeln!(
                    w,
                    "\nProbes plugged into this board program the panel, one a bus. A bus's SWCLK\n\
                     and SWDIO reach none of the bed's lands: connect each bus's two nets to a\n\
                     probe connector below the marked line. Every board has a reset line of its\n\
                     own from the bed, which holds all but one board of a bus in reset."
                );
            } else {
                let _ = writeln!(
                    w,
                    "\nBoards share the bed's cells. The boards of a bus share every line but reset;\n\
                     one board of each bus is on each reset line, so holding all reset lines but\n\
                     one low leaves one board awake on every bus."
                );
            }
            for bus in &mux.buses {
                let on = match bus.cell {
                    Some(cell) => format!(" (cell {cell})"),
                    None => format!(" ({})", bus.probed.join(", ")),
                };
                let _ = writeln!(w, "  {}{on}: boards {}", bus.name, list(&bus.boards));
            }
            for supply in &mux.supplies {
                let _ = writeln!(
                    w,
                    "  Cell {} supplies boards {}",
                    supply.cell,
                    list(&supply.boards)
                );
            }
            for reset in &mux.resets {
                let _ = writeln!(
                    w,
                    "  {} ({}): {} {}",
                    reset.net,
                    names.lands[reset.land],
                    if reset.boards.len() == 1 {
                        "board"
                    } else {
                        "boards"
                    },
                    list(&reset.boards)
                );
            }
        }
    }
    let _ = writeln!(
        w,
        "\nThe layout in `layout/` places every part here. To add parts, write them below\n\
         the marked line and run the generator again with the same arguments: it\n\
         syncs the layout and puts each new part on the board as a first guess. Move\n\
         them in KiCad to where they belong, then run it again with --route. A part on\n\
         the board stays where it is put, and routing replaces every track that is not\n\
         locked.\n\n\
         A fixture's upper shroud lies on the top face and has holes for the spring\n\
         pins only. Where a front strip leaves board beside it, its area is drawn on\n\
         Dwgs.User and new parts go outside that; otherwise it covers the whole board.\n\
         A part that must sit under it is placed by hand, the shroud is cut to clear\n\
         it, and routing then takes --allow-under-shroud.\n\"\"\"\n"
    );

    let _ = writeln!(
        w,
        "load(\n    \"@stdlib/board_config.zen\",\n    \"BoardConfig\",\n    \"Constraints\",\n    \"Copper\",\n    \"DesignRules\",\n    \"Holes\",\n    \"NetClass\",\n)\n"
    );
    let _ = writeln!(w, "Pogo = Module(\"src/Pogo.zen\")");
    let _ = writeln!(w, "Land = Module(\"src/Land.zen\")");
    let has_holes = !bed.alignment().is_empty() || !panel.holes.is_empty();
    if has_holes {
        let _ = writeln!(w, "Hole = Module(\"src/Hole.zen\")");
    }
    let fiducials = panel.fids_top.len() + panel.fids_bottom.len();
    if fiducials > 0 {
        let _ = writeln!(w, "Fiducial = Module(\"@stdlib/generics/Fiducial.zen\")");
    }

    // Nets, in the order the board meets them.
    let mut nets: Vec<&str> = Vec::new();
    let pogo_nets = plan
        .iter()
        .flat_map(|plan| &plan.bindings)
        .map(|binding| binding.net.as_str());
    for net in pogo_nets.chain(land_nets.iter().flatten().map(String::as_str)) {
        if net != "GND" && !nets.contains(&net) {
            nets.push(net);
        }
    }
    let _ = writeln!(w, "\nGND = Ground(\"GND\")");
    for net in &nets {
        let _ = writeln!(w, "{net} = Net(\"{net}\")");
    }

    if let Some(plan) = plan {
        let _ = writeln!(w, "\n# Spring pins: one per probed test point, by board.");
        let mut board = None;
        for binding in &plan.bindings {
            let contact = &plan.contacts[binding.contact];
            if board != Some(contact.board) {
                board = Some(contact.board);
                let shares = plan.mux.as_ref().and_then(|mux| {
                    let bus = mux
                        .buses
                        .iter()
                        .find(|b| b.boards.contains(&contact.board))?;
                    let reset = mux
                        .resets
                        .iter()
                        .find(|r| r.boards.contains(&contact.board))?;
                    Some(format!(": {}, {}", bus.name, reset.net))
                });
                let _ = writeln!(
                    w,
                    "\n# Board {}{}.",
                    contact.board,
                    shares.unwrap_or_default()
                );
            }
            let _ = writeln!(
                w,
                "Pogo(name=\"{}\", CONTACT={})",
                names.pogos[&binding.contact], binding.net
            );
        }
    }

    let _ = writeln!(
        w,
        "\n# The bed's lands: one per spring pin of the bed, used or not."
    );
    let mut last = String::new();
    for (index, land) in lands.iter().enumerate() {
        let group = group(bed, land);
        if group != last {
            let _ = writeln!(w, "\n# {group}.");
            last = group;
        }
        let net = land_nets[index].as_deref().unwrap_or("NotConnected()");
        let _ = writeln!(
            w,
            "Land(name=\"{}\", role=\"{}\", P1={net})",
            names.lands[index],
            land.role.name()
        );
    }

    if has_holes {
        let _ = writeln!(
            w,
            "\n# The fixture's dowels and screws, and the DUT's locating pins."
        );
        for alignment in bed.alignment() {
            let _ = writeln!(
                w,
                "Hole(name=\"{name}\", footprint=\"Alignment_{name}\")",
                name = alignment.name
            );
        }
        for (index, (_, dia)) in panel.holes.iter().enumerate() {
            let _ = writeln!(
                w,
                "Hole(name=\"H{}\", footprint=\"{}\")",
                index + 1,
                hole_footprint(*dia)
            );
        }
    }
    if fiducials > 0 {
        let _ = writeln!(w);
        for index in 0..fiducials {
            let _ = writeln!(w, "Fiducial(name=\"FID{}\")", index + 1);
        }
    }

    let _ = writeln!(w, "\n{HAND_MARKER}\n");

    let copper = match layers {
        Layers::Two => 2,
        Layers::Four | Layers::FourSignal => 4,
    };
    let _ = writeln!(
        w,
        "Board(\n    name=\"{name}\",\n    layout_path=\"layout\",\n    layers={copper},\n    config=BoardConfig(\n        design_rules=DesignRules(\n            constraints=Constraints(\n                copper=Copper(\n                    minimum_clearance=0.1,\n                    minimum_track_width=0.15,\n                    minimum_annular_width=0.1,\n                    minimum_via_diameter=0.5,\n                    copper_to_hole_clearance=0.25,\n                    copper_to_edge_clearance={},\n                ),\n                holes=Holes(minimum_through_hole=0.3, hole_to_hole_clearance=0.25),\n            ),\n            netclasses=[",
        emit::EDGE_CLEARANCE_MM
    );
    for class in emit::classes(bed, layers, plan.is_some_and(|plan| plan.mux.is_some())) {
        let _ = writeln!(
            w,
            "                NetClass(name=\"{}\", clearance={:?}, track_width={:?}, via_diameter={:?}, via_drill={:?}),",
            class.name,
            class.clearance,
            class.track_width,
            emit::VIA_DIA_MM,
            emit::VIA_DRILL_MM
        );
    }
    let _ = writeln!(w, "            ],\n        ),\n    ),\n)");
    w
}

fn list(boards: &[u32]) -> String {
    boards
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_identifiers() {
        assert_eq!(short("TP_UART0_TX.TP"), "UART0_TX");
        assert_eq!(short("PWR.TP_3V3.TP"), "PWR_3V3");
        assert_eq!(short("TP7"), "TP7");
        assert_eq!(identifier("4-signal"), "N4_signal");
    }

    #[test]
    fn switchyard_lands_are_named_by_port() {
        let lands = Bed::SwitchyardRev1.lands(105.0, 74.0).unwrap();
        let names = Names::new(Bed::SwitchyardRev1, &lands, None);
        let unique: BTreeSet<&String> = names.lands.iter().collect();
        assert_eq!(unique.len(), lands.len());
        for wanted in [
            "DUT0_S0",
            "DUT7_VT_A",
            "DUT7_VT_B",
            "DUT3_GND_C",
            "SENSE_ID6",
        ] {
            assert!(names.lands.iter().any(|name| name == wanted), "{wanted}");
        }
    }
}
