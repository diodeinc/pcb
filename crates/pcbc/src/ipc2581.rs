use anyhow::Context as _;
use clap::{Args, Subcommand, ValueEnum};
use pcb_ir::geom::Resolution;
use pcb_sch::bom::{
    Alternative as SchAlternative, Bom, BomEntry, Capacitor, GenericComponent, Resistor,
    trim_description,
};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use pcb_ipc2581_tools::accessors::{CharacteristicsData, IpcAccessor};
use pcb_ipc2581_tools::commands::bom::{emit_jlc_bom_csv, extract_bom_lines};
use pcb_ipc2581_tools::step::IpcScene;
use pcb_ipc2581_tools::{
    BoardSide, LayoutTarget, OutputFormat, RenderFormat, UnitFormat, ViewMode, commands,
    manufacturing, utils,
};

#[derive(Args)]
pub struct Ipc2581Args {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Show high-level board summary
    Info {
        /// IPC-2581 XML file to inspect
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        #[arg(short, long, default_value = "text")]
        format: OutputFormat,
        #[arg(short, long, default_value = "mm")]
        units: UnitFormat,
    },
    /// Emit the deterministic PCBA assembly report as JSON
    Assembly(AssemblyArgs),
    /// Check that the file states everything a release's manufacturing IPC-2581 must
    ///
    /// A schema-valid file with nets on copper, components with packages and
    /// pin-linked pads placed where their pads are and a BOM reference that
    /// states their population, a stackup that states thickness and copper
    /// weights, plated or non-plated on every hole, and one copper and one
    /// mask layer per outer side. A value the file does not state fails;
    /// nothing is assumed. Surface finish, solder mask color, and the Diode
    /// design BOM are not checked. Exits non-zero when any requirement fails;
    /// --format json prints each requirement with its problems.
    Check {
        /// IPC-2581 XML file to check
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        #[arg(short, long, default_value = "text")]
        format: OutputFormat,
    },
    /// Generate Bill of Materials (BOM)
    Bom {
        /// IPC-2581 XML file to inspect
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        #[arg(short, long, default_value = "text")]
        format: BomFormat,
        /// Run in offline mode without fetching part availability
        #[arg(long)]
        offline: bool,
    },
    /// Generate the test-fixture interposer board for a board-array panel
    Interposer(InterposerArgs),
    /// List ICT fixture contacts (components with an `Ict` BOM characteristic)
    Ict {
        /// IPC-2581 XML file to export from
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// Output CSV file path. If omitted, writes CSV to stdout.
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: Option<PathBuf>,
        /// Component side to include
        #[arg(long, default_value = "both")]
        side: commands::cpl::CplSideFilter,
    },
    /// Generate component placement data (CPL)
    ///
    /// Coordinates are in the IPC-2581 board frame, matching
    /// `gerber --layout-target board` from the same file; KiCad's drill/place
    /// origin is not recorded in IPC-2581.
    Cpl {
        /// IPC-2581 XML file to export from
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// Output CSV file path. If omitted, writes CSV to stdout.
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: Option<PathBuf>,
        /// Component side to include
        #[arg(long, default_value = "both")]
        side: commands::cpl::CplSideFilter,
        /// Exclude BOM RefDes entries marked populate=false
        #[arg(long)]
        exclude_dnp: bool,
        /// CSV columns to write
        #[arg(long, default_value = "release")]
        format: commands::cpl::CplFormat,
    },
    /// Apply provenance, population, BOM selections, and optional STEP models in one pass
    Hydrate(HydrateArgs),
    /// Edit IPC-2581 data
    Edit {
        #[command(subcommand)]
        command: EditCommands,
    },
    /// Create and inspect IPC-2581 board array data
    #[command(alias = "panel")]
    BoardArray {
        #[command(subcommand)]
        command: BoardArrayCommands,
    },
    /// Tile assembly panels into a fabrication panel
    FabPanel {
        #[command(subcommand)]
        command: FabPanelCommands,
    },
    /// Export a filtered IPC-2581 function-mode view. Fabrication mode strips non-manufacturing data.
    View {
        /// Input IPC-2581 XML file
        #[arg(value_hint = clap::ValueHint::FilePath)]
        input: PathBuf,
        #[arg(short, long)]
        mode: ViewMode,
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: PathBuf,
    },
    /// Export board summary and stackup to HTML
    Html {
        /// IPC-2581 XML file to export
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// Output HTML file path
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: Option<PathBuf>,
        /// Unit format for dimensions
        #[arg(short, long, default_value = "mm")]
        units: UnitFormat,
    },
    /// Export IPC-2581 outlines as a KiCad-importable DXF
    Outline {
        /// IPC-2581 XML file to export from
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// What to export: the canonical board, or the file's root step with every repeat materialized.
        #[arg(long, default_value = "board-array")]
        layout_target: LayoutTarget,
        /// Also draw nested assembly-panel boundaries, not just the fabrication outlines.
        #[arg(long)]
        nested_outlines: bool,
        /// Output DXF file path
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: PathBuf,
    },
    /// Export the board as a STEP assembly: its body and holes, outer copper,
    /// solder mask and legend, and the component models embedded in the file
    Step {
        /// IPC-2581 XML file to export from
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// Output STEP file path
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: PathBuf,
    },
    /// Export the board as a GLB file for 3D viewers, with what `pcb gltf export`
    /// draws: every copper layer, plated barrels, paste, mask, legend and models
    Gltf {
        /// IPC-2581 XML file to export from
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// Output GLB file path
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: PathBuf,
    },
    /// Render the finished board, top and bottom side by side, or one side, or one IPC-2581 layer
    Render(RenderArgs),
    /// Draw the fabrication drawing a bare-board shop builds to, as a PDF
    ///
    /// A4 sheets: the board's dimensioned outline with its specification,
    /// layer stack and notes; its drill pattern and drill table; for an array
    /// file, the array as delivered, and its tooling holes and fiducials on a
    /// sheet for each side that carries fiducials; then every layer the
    /// fabricator images, two to a sheet, each to scale and in a colour of
    /// its own: of one board, and for an array file of the whole array too.
    /// A fabrication panel from `fab-panel create` is drawn as a fab panel:
    /// the stock with every assembly panel placed on it, to be routed out and
    /// delivered, then each assembly panel's own sheets, then its layers.
    /// Lettered in TX-02 where it is installed (or found in `PCB_FONT_DIR`),
    /// and in the bundled face elsewhere.
    FabDrawing(FabDrawingArgs),
    /// Check IPC-2581 geometry against a fabrication process design kit
    Dfm {
        #[command(subcommand)]
        command: DfmCommands,
    },
    /// Estimate panel bow from the through-stack copper distribution
    Warp {
        /// IPC-2581 XML file to analyze
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// Write a field report, with the copper and deflection maps, here
        #[arg(long, value_hint = clap::ValueHint::FilePath)]
        report: Option<PathBuf>,
    },
    /// Export IPC-2581 fabrication layers as manufacturing files
    Gerber(GerberArgs),
    /// Export the board or board array as an ODB++ product model, refusing one that fails validation
    Odb {
        /// IPC-2581 XML file to export from
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// What to export: the canonical board, or the file's root step with its step-repeat hierarchy.
        #[arg(long, default_value = "board-array")]
        layout_target: LayoutTarget,
        /// Output directory, or a .tgz file
        #[arg(short, long, value_hint = clap::ValueHint::AnyPath)]
        output: PathBuf,
        /// Include assembly/fabrication drawings, glue, courtyard, and document layers
        #[arg(long)]
        include_auxiliary_layers: bool,
    },
}

#[derive(Args)]
#[command(group = clap::ArgGroup::new("source").required(true))]
struct AssemblyArgs {
    /// IPC-2581 XML file to inspect
    #[arg(value_hint = clap::ValueHint::FilePath, group = "source")]
    file: Option<PathBuf>,
    /// Start from an earlier assembly report instead (`-` reads stdin);
    /// only reports of the current schema version are accepted
    #[arg(
        long,
        value_name = "FILE|-",
        group = "source",
        conflicts_with = "scope",
        value_hint = clap::ValueHint::FilePath
    )]
    report: Option<PathBuf>,
    /// Counting scope: one canonical board or the complete board array
    #[arg(long, default_value = "board-array")]
    scope: LayoutTarget,
    #[command(flatten)]
    population: PopulationArgs,
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum CheckFormat {
    Text,
    Json,
}

#[derive(Args)]
struct InterposerArgs {
    /// Board-array IPC-2581 XML file (`board-array create` output), or a
    /// board export with --single-board. The fixture probes the face the
    /// ICT test points are on; a panel probed on top goes on it face down
    #[arg(value_hint = clap::ValueHint::FilePath)]
    input: PathBuf,
    /// Test one singulated board in a nest instead of the panel: the
    /// input's board, placed on the bed (face down when its test points
    /// are on top), may overhang the bed along its pogo rows; the upper
    /// shroud nests it
    #[arg(long)]
    single_board: bool,
    /// Also put pogos on test points that have an `ict` role but not the
    /// TestPoint ICT footprint (warned about either way); their pads may
    /// be too small or too close together for a pogo
    #[arg(long)]
    probe_non_ict_footprints: bool,
    /// Build nothing: list what the input's ICT test points get wrong for
    /// this bed and fixture, as text or as JSON (`--check json`), and fail
    /// when there is anything. Takes the options the build would, so it
    /// checks the fixture they ask for
    #[arg(
        long,
        value_name = "FORMAT",
        num_args = 0..=1,
        default_missing_value = "text",
        conflicts_with_all = ["output", "project", "fixture_map", "upper_shroud", "lower_relief", "fixture_bom", "route", "ipc"],
    )]
    check: Option<CheckFormat>,
    /// Not to be used. With --check, report findings of this code (as the
    /// check prints it, `ict.untested` for one) as warnings, which do not
    /// fail it. The fixture is no better for it: it still tests less than
    /// the panel, or cannot be built at all, and whoever reads the passing
    /// check does not know. Fix the test points or the panel instead
    #[arg(long, value_name = "CODE", value_delimiter = ',')]
    check_warn: Vec<pcb_interposer::check::Code>,
    /// Output `.kicad_pcb` path; a sibling `.kicad_pro` is written too, and a
    /// `.kicad_dru` on a bed with high voltage
    #[arg(short, long, value_hint = clap::ValueHint::FilePath, required_unless_present_any = ["project", "check"])]
    output: Option<PathBuf>,
    /// Write the interposer as a Zener project in this directory instead:
    /// `<dir>/<name>.zen` owns the netlist and `<dir>/layout/` holds the
    /// board. With a project already there, keep its source, sync its
    /// layout, and find parts added to the source a place on the board
    #[arg(long, value_hint = clap::ValueHint::DirPath, conflicts_with = "output")]
    project: Option<PathBuf>,
    /// Also write the fixture map (tested boards + contact→land bindings) as JSON
    #[arg(long, value_hint = clap::ValueHint::FilePath)]
    fixture_map: Option<PathBuf>,
    /// Also write the upper shroud, the stiff printed part between the
    /// interposer and the DUT, as OpenSCAD source (beds with stack dowels);
    /// `-D 'part="assembly"'` renders the assembled stack
    #[arg(long, value_hint = clap::ValueHint::FilePath)]
    upper_shroud: Option<PathBuf>,
    /// Also write the lower shroud's relief map: what reaches below the
    /// interposer, where, and how deep a relief it needs, as JSON
    #[arg(long, value_hint = clap::ValueHint::FilePath)]
    lower_relief: Option<PathBuf>,
    /// Also write the fixture BOM and stack report as Markdown
    #[arg(long, value_hint = clap::ValueHint::FilePath)]
    fixture_bom: Option<PathBuf>,
    /// Copper layers, 2, 4 or 4-signal; 4 adds two inner GND planes and, on a
    /// bed with high voltage, holds its exposed clearance on every net;
    /// 4-signal a GND plane (In1) and a signal layer (In2)
    #[arg(long, default_value = "2")]
    layers: pcb_interposer::Layers,
    /// Fixture bed the bottom lands mate: s13 or switchyard-rev1
    #[arg(long, default_value = "s13")]
    bed: pcb_interposer::Bed,
    /// On switchyard-rev1, keep a board that spans several cells on one
    /// primary cell for VTarget, VLogic and SWD together, instead of
    /// putting each on whichever of its cells is nearest
    #[arg(long)]
    primary_cell: bool,
    /// On switchyard-rev1, test every board of a panel with more boards
    /// than the bed has cells: boards share a cell's supply, SWD and other
    /// lines as a bus, and one reset line per group of boards, one from
    /// each bus, picks which group is out of reset
    #[arg(long, conflicts_with = "probe_swd")]
    mux_swd: bool,
    /// On switchyard-rev1, test every board of a panel with probes plugged
    /// into the interposer doing the programming: boards share SWCLK and
    /// SWDIO on this many buses (by default the fewer of the panel grid's
    /// rows and columns), which reach no land and want a connector added
    /// to the project; each board has a reset line of its own from the
    /// bed, and each bus's other lines one land
    #[arg(long, value_name = "BUSES", num_args = 0..=1, default_missing_value = "0")]
    probe_swd: Option<usize>,
    /// Feed test points marked `vtarget` from the bed's logic supply: for
    /// boards whose one rail is their I/O rail
    #[arg(long)]
    supply_from_vlogic: bool,
    /// Extra board in mm along the front of a panel larger than the bed's
    /// zone, for parts added by hand
    #[arg(long, default_value = "0")]
    front_strip: f64,
    /// Interposer number (1-1023) the bed's ID straps encode; required by switchyard-rev1
    #[arg(long)]
    interposer_id: Option<u16>,
    /// Order number to derive the interposer number from instead (a 10-bit check of it, not the number itself)
    #[arg(long, conflicts_with = "interposer_id")]
    order: Option<String>,
    /// Auto-route the interposer with FreeRouting (requires Java 25+)
    #[arg(long)]
    route: bool,
    /// Route a project even with parts placed by hand under the fixture's
    /// upper shroud, and list them instead: the shroud is then yours to cut
    /// to clear them
    #[arg(long, requires = "project")]
    allow_under_shroud: bool,
    /// Also export the finished board as manufacturing IPC-2581 XML
    #[arg(long, value_hint = clap::ValueHint::FilePath)]
    ipc: Option<PathBuf>,
    /// Skip embedding component 3D STEP models when exporting IPC-2581
    #[arg(long, requires = "ipc")]
    no_models: bool,
}

#[derive(Args)]
struct HydrateArgs {
    /// IPC-2581 XML file to hydrate (.xml or .xml.zst)
    #[arg(value_hint = clap::ValueHint::FilePath)]
    file: PathBuf,
    /// JSON hydrate manifest (or '-' for stdin)
    #[arg(short, long, value_name = "FILE|-", value_hint = clap::ValueHint::FilePath)]
    manifest: PathBuf,
    /// Output IPC-2581 XML file (.xml, .xml.zst, or '-' for stdout)
    #[arg(short, long, value_hint = clap::ValueHint::AnyPath)]
    output: PathBuf,
}

#[derive(Args)]
struct RenderArgs {
    /// IPC-2581 XML file to render from
    #[arg(value_hint = clap::ValueHint::FilePath)]
    file: PathBuf,
    /// Render this layer's processed geometry instead, for example F.Cu
    #[arg(short, long, conflicts_with = "side")]
    layer: Option<String>,
    /// Render only this side of the finished board: copper under the mask, the finish in its
    /// openings and the legend, with everything beneath the outer copper left out.
    #[arg(long)]
    side: Option<BoardSide>,
    /// Output file path. If omitted, auto renders to the terminal when possible.
    #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
    output: Option<PathBuf>,
    /// Render format. Auto infers SVG/PNG from the output extension or uses terminal graphics.
    #[arg(short, long, default_value = "auto")]
    format: RenderFormat,
    /// What to render: the canonical board, or the file's root step with every repeat materialized.
    #[arg(long, default_value = "board-array")]
    layout_target: LayoutTarget,
}

#[derive(Args)]
struct FabDrawingArgs {
    /// IPC-2581 XML file to draw
    #[arg(value_hint = clap::ValueHint::FilePath)]
    file: PathBuf,
    /// What to draw: the board alone, or the array the file lays it out in.
    #[arg(long, default_value = "board-array")]
    layout_target: LayoutTarget,
    /// Title, where the board's own name is not wanted
    #[arg(long)]
    title: Option<String>,
    /// Revision. Defaults to the design's BOM revision.
    #[arg(long)]
    revision: Option<String>,
    /// Output PDF file path
    #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
    output: PathBuf,
}

#[derive(Args)]
struct GerberArgs {
    /// IPC-2581 XML file to export from
    #[arg(value_hint = clap::ValueHint::FilePath)]
    file: PathBuf,
    /// What to export: the canonical board, or the file's root step with every repeat materialized.
    #[arg(long, default_value = "board-array")]
    layout_target: LayoutTarget,
    /// Output directory, or a .zip file for an archived manufacturing package
    #[arg(short, long, value_hint = clap::ValueHint::AnyPath)]
    output: PathBuf,
    /// Include assembly/fabrication drawings, glue, courtyard, and document layers
    #[arg(long)]
    include_auxiliary_layers: bool,
    /// Write V-score relief debug SVGs to this directory.
    #[arg(long, hide = true, value_hint = clap::ValueHint::DirPath)]
    debug_reliefs: Option<PathBuf>,
}

#[derive(Subcommand)]
enum EditCommands {
    /// Remove provably isolated interior through-via lands; preserve drills and endpoint lands
    RemoveUnusedViaLands {
        /// Board, board-array, or fab-panel IPC-2581 XML file
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// Output IPC-2581 XML file (or - for stdout)
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: PathBuf,
    },
    /// Apply manufacturer, MPN, and supplier selections to BOM entries
    Bom {
        /// IPC-2581 XML file to hydrate
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// JSON file containing path-based manufacturer, MPN, and supplier selections
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        selections: PathBuf,
        /// Output IPC-2581 XML file
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: PathBuf,
    },
    /// Change the population of the named designators; the rest keep theirs
    Population {
        /// IPC-2581 XML file to edit
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        #[command(flatten)]
        population: PopulationArgs,
        /// Output IPC-2581 XML file
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: PathBuf,
    },
    /// Record a production run's parties, BOM header, history and configuration properties
    Provenance {
        /// IPC-2581 XML file to edit
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// JSON file with the provenance to record
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        provenance: PathBuf,
        /// Output IPC-2581 XML file
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: PathBuf,
    },
}

#[derive(Subcommand)]
enum DfmCommands {
    /// Run PDK-derived DFM checks and emit a report
    Check {
        /// IPC-2581 XML file to check
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// Fabrication PDK: standard (US), global (Global), or a TOML path
        #[arg(long, default_value = crate::dfm::DEFAULT_DFM_PDK)]
        pdk: PathBuf,
        /// What to check: the canonical board, or the file's root step with every repeat materialized.
        #[arg(long, default_value = "board-array")]
        layout_target: LayoutTarget,
        /// Write the full report, a SQLite database, to this path. A JSON
        /// summary is always printed to stdout.
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: Option<PathBuf>,
    },
}

#[derive(Args, Debug, Clone, Copy, Default)]
struct CopperBalanceArgs {
    /// Enable automatic copper balancing.
    #[arg(long, conflicts_with = "no_copper_balance")]
    copper_balance: bool,
    /// Disable automatic copper balancing.
    #[arg(long, conflicts_with = "copper_balance")]
    no_copper_balance: bool,
}

impl CopperBalanceArgs {
    fn resolve(self, default: bool) -> bool {
        if self.copper_balance {
            true
        } else if self.no_copper_balance {
            false
        } else {
            default
        }
    }
}

#[derive(Subcommand)]
enum BoardArrayCommands {
    /// Create a rectangular board array. Generated array size must be 70-420 mm per side.
    Create {
        /// Input IPC-2581 XML
        #[arg(value_hint = clap::ValueHint::FilePath)]
        input: PathBuf,
        /// Use mouse-bite tabs (default).
        #[arg(long, conflicts_with_all = ["mouse_bite_placement", "v_score"])]
        mouse_bite: bool,
        /// Route mouse-bite frame pockets for overhanging embedded STEP models without changing packing.
        #[arg(long, conflicts_with = "v_score")]
        component_relief: bool,
        /// Use V-scores instead of tabs.
        #[arg(long, conflicts_with = "mouse_bite_placement")]
        v_score: bool,
        /// Analyze where mouse-bite tabs would go on the board: writes JSON, not a panel.
        #[arg(long, conflicts_with_all = ["auto", "sheet", "columns", "rows", "board_margin", "edge_rail", "copper_balance", "no_copper_balance", "part", "order", "run", "no_rail_art", "no_board_serial"])]
        mouse_bite_placement: bool,
        /// Choose the smallest fitting A-series board array automatically.
        #[arg(long)]
        auto: bool,
        /// Force auto board array generation to one A-series sheet size. Implies --auto.
        #[arg(long)]
        sheet: Option<commands::board_array_auto::AutoSheetSize>,
        /// Number of board columns. Must be between 1 and 10. Defaults to 1.
        #[arg(long)]
        columns: Option<u32>,
        /// Number of board rows. Must be between 1 and 10. Defaults to 1.
        #[arg(long)]
        rows: Option<u32>,
        /// Board margin in millimeters. Defaults to 5. Uses CSS shorthand: all | vertical horizontal | top horizontal bottom | top right bottom left.
        #[arg(long, num_args = 1..=4, value_name = "MARGIN")]
        board_margin: Vec<f64>,
        /// Edge rail in millimeters. Defaults to 5. Uses CSS shorthand: all | vertical horizontal | top horizontal bottom | top right bottom left.
        #[arg(long, num_args = 1..=4, value_name = "RAIL")]
        edge_rail: Vec<f64>,
        #[command(flatten)]
        copper_balance: CopperBalanceArgs,
        /// Bare-board part number, printed and encoded in the rail artwork of an automatic mouse-bite array.
        #[arg(long)]
        part: Option<String>,
        /// Order number for the rail artwork.
        #[arg(long)]
        order: Option<String>,
        /// Production run for the rail artwork.
        #[arg(long)]
        run: Option<String>,
        /// Leave the frame of an automatic mouse-bite array without artwork.
        #[arg(long)]
        no_rail_art: bool,
        /// Leave each board without an area for its own serial.
        #[arg(long)]
        no_board_serial: bool,
        /// Output IPC-2581 XML (placement JSON with --mouse-bite-placement), or '-' for stdout
        #[arg(short, long, value_hint = clap::ValueHint::AnyPath)]
        output: PathBuf,
    },
    /// Report how the board packs into each automatic sheet size, and which
    /// sheet an order should use. Writes no board array.
    Plan {
        /// Input IPC-2581 XML with one board
        #[arg(value_hint = clap::ValueHint::FilePath)]
        input: PathBuf,
        /// Boards to order; adds order math and a recommended sheet
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        quantity: Option<u32>,
        /// Minimum board arrays per order
        #[arg(long, default_value_t = 1, requires = "quantity", value_parser = clap::value_parser!(u32).range(1..))]
        moq: u32,
        #[arg(short, long, default_value = "text")]
        format: OutputFormat,
    },
}

#[derive(Subcommand)]
enum FabPanelCommands {
    /// Create a fabrication panel with reserved process margins
    Create {
        /// Assembly panel IPC-2581 files. Repeat a path to request multiple copies.
        #[arg(
            required = true,
            num_args = 1..=32,
            value_name = "ASSEMBLY_PANEL",
            value_hint = clap::ValueHint::FilePath
        )]
        inputs: Vec<PathBuf>,
        /// Fabrication panel size in inches. Defaults to 18x24.
        #[arg(long, value_enum, value_name = "SIZE")]
        panel_size: Option<FabPanelSize>,
        /// Edge margin in millimeters. Defaults to 50.8 vertical and 25.4 horizontal. Uses CSS shorthand: all | vertical horizontal | top horizontal bottom | top right bottom left.
        #[arg(long, num_args = 1..=4, value_name = "MARGIN")]
        edge_margin: Vec<f64>,
        /// Gap between assembly panels in millimeters. Defaults to 7.62.
        #[arg(long, value_name = "GAP")]
        panel_gap: Option<f64>,
        /// Emit only the usable packing area and rebase it to the origin.
        #[arg(long)]
        emit_usable_area: bool,
        #[command(flatten)]
        copper_balance: CopperBalanceArgs,
        /// Output IPC-2581 XML file, or '-' for stdout
        #[arg(short, long, value_hint = clap::ValueHint::AnyPath)]
        output: PathBuf,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum FabPanelSize {
    #[value(name = "12x18")]
    Inches12x18,
    #[value(name = "16x18")]
    Inches16x18,
    #[value(name = "18x24")]
    Inches18x24,
    #[value(name = "21x24")]
    Inches21x24,
}

impl FabPanelSize {
    fn spec(self) -> commands::fab_panel::FabPanelSpec {
        match self {
            Self::Inches12x18 => commands::fab_panel::FabPanelSpec::INCHES_12_X_18,
            Self::Inches16x18 => commands::fab_panel::FabPanelSpec::INCHES_16_X_18,
            Self::Inches18x24 => commands::fab_panel::FabPanelSpec::INCHES_18_X_24,
            Self::Inches21x24 => commands::fab_panel::FabPanelSpec::INCHES_21_X_24,
        }
    }
}

/// Designators whose population differs from the document's.
#[derive(Args)]
struct PopulationArgs {
    /// Designators to leave unpopulated
    #[arg(long, value_delimiter = ',', value_name = "REFDES")]
    dnp: Vec<String>,
    /// Designators to populate
    #[arg(long, value_delimiter = ',', value_name = "REFDES")]
    populate: Vec<String>,
}

/// Write a 3D model of the board in `file` to `output`, but never over `file`.
fn write_model(file: &Path, output: &Path, model: &[u8]) -> anyhow::Result<()> {
    if output.exists() && file.canonicalize().ok() == output.canonicalize().ok() {
        anyhow::bail!("Output {} is the board itself", output.display());
    }
    std::fs::write(output, model).with_context(|| format!("Failed to write {}", output.display()))
}

pub fn execute(args: Ipc2581Args, resolution: Resolution) -> anyhow::Result<()> {
    utils::color::init_color();

    match args.command {
        Commands::Info {
            file,
            format,
            units,
        } => commands::info::execute(&file, format, units, resolution),
        Commands::Assembly(AssemblyArgs {
            file,
            report,
            scope,
            population,
        }) => {
            let mut report = match (file, report) {
                (Some(file), _) => {
                    let ipc = pcb_ipc2581_tools::ipc2581::Ipc2581::parse(
                        &pcb_ipc2581_tools::utils::file::load_ipc_file(&file)?,
                    )?;
                    let imported = pcb_ir::import::ipc2581::import_design(&ipc, resolution)?;
                    pcb_ipc2581_tools::assembly::build_report(&imported, scope, resolution)?
                }
                (None, Some(path)) => {
                    let json = if path.as_os_str() == "-" {
                        let mut json = Vec::new();
                        std::io::stdin()
                            .read_to_end(&mut json)
                            .context("Failed to read the assembly report from stdin")?;
                        json
                    } else {
                        std::fs::read(&path)
                            .with_context(|| format!("Failed to read {}", path.display()))?
                    };
                    pcb_ipc2581_tools::assembly::parse_report(&json)?
                }
                (None, None) => unreachable!("clap requires a report source"),
            };
            pcb_ipc2581_tools::assembly::set_population(
                &mut report,
                &population.dnp,
                &population.populate,
            )?;
            let output = serde_json::to_vec_pretty(&report)?;
            pcb_ui::write_stdout(|stdout| {
                stdout.write_all(&output)?;
                stdout.write_all(b"\n")
            })?;
            Ok(())
        }
        Commands::Check { file, format } => {
            if commands::check::execute(&file, format, resolution)? {
                Ok(())
            } else {
                anyhow::bail!("{} is not release-ready", file.display())
            }
        }
        Commands::Bom {
            file,
            format,
            offline,
        } => bom(&file, format, offline),
        Commands::Interposer(InterposerArgs {
            input,
            single_board,
            probe_non_ict_footprints,
            check,
            check_warn,
            output,
            project,
            fixture_map,
            upper_shroud,
            lower_relief,
            fixture_bom,
            layers,
            bed,
            primary_cell,
            mux_swd,
            probe_swd,
            supply_from_vlogic,
            front_strip,
            interposer_id,
            order,
            route,
            allow_under_shroud,
            ipc,
            no_models,
        }) => {
            let interposer_id = match order {
                Some(order) => {
                    let id = pcb_interposer::bed::order_id(&order)?;
                    let notice = format!(
                        "Interposer ID {id} checks order {}",
                        order.trim().to_ascii_uppercase()
                    );
                    // A check's stdout is its report and nothing else.
                    if check.is_some() {
                        eprintln!("{notice}");
                    } else {
                        println!("{notice}");
                    }
                    Some(id)
                }
                None => interposer_id,
            };
            let cell_use = if primary_cell {
                pcb_interposer::CellUse::Primary
            } else {
                pcb_interposer::CellUse::Split
            };
            let footprints = if probe_non_ict_footprints {
                pcb_interposer::Footprints::Any
            } else {
                pcb_interposer::Footprints::IctOnly
            };
            let mode = if single_board {
                pcb_interposer::Mode::SingleBoard
            } else {
                pcb_interposer::Mode::Panel
            };
            let options = pcb_interposer::Options {
                mode,
                footprints,
                layers,
                bed,
                cell_use,
                interposer_id,
                share: match (mux_swd, probe_swd) {
                    (true, _) => pcb_interposer::Share::Bed,
                    (false, Some(0)) => pcb_interposer::Share::Probe(None),
                    (false, Some(buses)) => pcb_interposer::Share::Probe(Some(buses)),
                    (false, None) => pcb_interposer::Share::None,
                },
                supply_from_logic: supply_from_vlogic,
                front_strip,
                project: project.is_some(),
            };
            // Not clap's `requires`: it waives a requirement on an option
            // that conflicts with one given, as --check does with every
            // build's --output or --project.
            anyhow::ensure!(
                check.is_some() || check_warn.is_empty(),
                "--check-warn is for --check: a build warns of what it finds and stops at what it \
                 cannot build, whatever it is told"
            );
            if let Some(format) = check {
                let mut report = pcb_interposer::check(&input, &options);
                report.demote(&check_warn);
                let text = match format {
                    CheckFormat::Text => report.to_text(),
                    CheckFormat::Json => report.to_json(),
                };
                pcb_ui::write_stdout(|stdout| stdout.write_all(text.as_bytes()))?;
                if !report.passed() {
                    let count = report.count(pcb_interposer::check::Severity::Error);
                    anyhow::bail!(
                        "ICT check failed: {count} error{}",
                        if count == 1 { "" } else { "s" }
                    );
                }
                return Ok(());
            }
            let output = match (&project, output) {
                (Some(dir), _) => interposer_project(&input, &options, dir, route, allow_under_shroud)?,
                (None, Some(output)) => {
                    let (pcb, pro, rules) = pcb_interposer::generate(&input, &options)?;
                    std::fs::write(&output, pcb)
                        .with_context(|| format!("write {}", output.display()))?;
                    std::fs::write(output.with_extension("kicad_pro"), pro)
                        .with_context(|| format!("write project beside {}", output.display()))?;
                    // Rules an earlier run left would bind this board too.
                    let dru_path = output.with_extension("kicad_dru");
                    match rules {
                        Some(rules) => std::fs::write(&dru_path, rules)
                            .with_context(|| format!("write {}", dru_path.display()))?,
                        None if dru_path.exists() => std::fs::remove_file(&dru_path)
                            .with_context(|| format!("remove stale {}", dru_path.display()))?,
                        None => {}
                    }
                    println!(
                        "✓ Wrote interposer {} and {}",
                        output.display(),
                        output.with_extension("kicad_pro").display()
                    );
                    output
                }
                (None, None) => unreachable!("clap requires --output without --project"),
            };
            let pro_path = output.with_extension("kicad_pro");
            if upper_shroud.is_some() || lower_relief.is_some() || fixture_bom.is_some() {
                let files =
                    pcb_interposer::fixture(&input, &options)?;
                for (path, text, what) in [
                    (upper_shroud, files.shroud, "upper shroud"),
                    (lower_relief, files.relief, "lower-shroud relief map"),
                    (fixture_bom, files.bom, "fixture BOM"),
                ] {
                    if let Some(path) = path {
                        std::fs::write(&path, text)
                            .with_context(|| format!("write {}", path.display()))?;
                        println!("✓ Wrote {what} {}", path.display());
                    }
                }
            }
            if let Some(map_path) = fixture_map {
                let map =
                    pcb_interposer::fixture_map(&input, &options)?;
                std::fs::write(&map_path, map)
                    .with_context(|| format!("write {}", map_path.display()))?;
                println!("✓ Wrote fixture map {}", map_path.display());
            }
            if route {
                let board_name = output
                    .file_stem()
                    .context("output path has no file name")?
                    .to_string_lossy()
                    .to_string();
                // FreeRouting occasionally reports a net complete while its
                // session drops one leg, more often under tight clearances;
                // KiCad's connectivity of the stitched board is the check,
                // and a fresh run usually closes the gap. The best attempt
                // is kept.
                const ATTEMPTS: usize = 3;
                let generated =
                    std::fs::read(&output).with_context(|| format!("read {}", output.display()))?;
                // Placement is not routing's to change.
                let poses = pcb_interposer::place::poses(&String::from_utf8_lossy(&generated));
                // FreeRouting does not always hold the clearance it is
                // given at vias; each offender's net is ripped up and
                // rerouted around a guard, a bounded number of times.
                const REPAIRS: usize = 3;
                let uniform = layers.uniform_clearance(bed);
                // Over GND planes, FreeRouting is deterministic, so a
                // rerun changes the guards instead: unguarded GND pads
                // first, then a via site reserved in each, which reopens
                // a pad sealed off unguarded but crowds other boards.
                let rings = |attempt: usize| {
                    use pcb_interposer::guard::Rings;
                    match layers {
                        pcb_interposer::Layers::Four if attempt == 1 => Rings::None,
                        pcb_interposer::Layers::Four => Rings::Sites,
                        pcb_interposer::Layers::Two | pcb_interposer::Layers::FourSignal => {
                            Rings::Pour
                        }
                    }
                };
                let route = |output: &Path| {
                    crate::freerouting::execute(output, &pro_path, &board_name, 20, &|dsn| {
                        // A uniform clearance is the DSN's own already.
                        match (uniform, bed.hv_clearance()) {
                            (None, Some(hv)) => pcb_interposer::dsn::expose(dsn, hv),
                            _ => Ok(()),
                        }
                    })
                };
                // Best attempt: fewest unconnected plus offending vias.
                let attempts = match layers {
                    pcb_interposer::Layers::Four => 2,
                    pcb_interposer::Layers::Two | pcb_interposer::Layers::FourSignal => ATTEMPTS,
                };
                let mut best: Option<((usize, usize), Vec<u8>)> = None;
                for attempt in 1..=attempts {
                    std::fs::write(&output, &generated)
                        .with_context(|| format!("write {}", output.display()))?;
                    let sites = pcb_interposer::guard::add(&output, rings(attempt), uniform)?;
                    let mut routed = route(&output);
                    for _ in 0..REPAIRS {
                        if routed.is_err() {
                            break;
                        }
                        let ripped = pcb_interposer::repair::rip_up(&output, bed)?;
                        if ripped == 0 {
                            break;
                        }
                        println!(
                            "{ripped} via{} too close to a pad or the edge; ripping up and rerouting",
                            if ripped == 1 { "" } else { "s" }
                        );
                        routed = route(&output);
                    }
                    pcb_interposer::guard::remove(&output)?;
                    // Stitch whatever board state routing left behind — a
                    // partial result published before a routing error still
                    // gets a coherent GND — then surface the routing error.
                    let vias = pcb_interposer::stitch::stitch(&output, &sites)?;
                    println!("✓ Stitched {vias} GND vias");
                    routed?;
                    let moved = pcb_interposer::place::moved(
                        &poses,
                        &std::fs::read_to_string(&output)
                            .with_context(|| format!("read {}", output.display()))?,
                    );
                    if !moved.is_empty() {
                        std::fs::write(&output, &generated)
                            .with_context(|| format!("write {}", output.display()))?;
                        anyhow::bail!(
                            "routing moved or dropped {}; the board is back as it was before \
                             routing",
                            moved.join(", ")
                        );
                    }
                    let gaps = pcb_interposer::stitch::unconnected(&output)?;
                    let faults = pcb_interposer::repair::violations(&output, bed)?;
                    if best
                        .as_ref()
                        .is_none_or(|((g, f), _)| gaps + faults < g + f)
                    {
                        best = Some(((gaps, faults), std::fs::read(&output)?));
                    }
                    if gaps + faults == 0 {
                        break;
                    }
                    if attempt < attempts {
                        println!(
                            "{gaps} connection{} unconnected, {faults} via{} breaking clearance; rerouting (attempt {}/{attempts})",
                            if gaps == 1 { "" } else { "s" },
                            if faults == 1 { "" } else { "s" },
                            attempt + 1
                        );
                    }
                }
                if let Some(((gaps, faults), board)) = best {
                    std::fs::write(&output, board)
                        .with_context(|| format!("write {}", output.display()))?;
                    if gaps > 0 {
                        eprintln!(
                            "warning: {gaps} connection{} still unconnected after {attempts} routing attempts",
                            if gaps == 1 { "" } else { "s" }
                        );
                    }
                    if faults > 0 {
                        eprintln!(
                            "warning: {faults} via{} still too close to a pad or the board edge",
                            if faults == 1 { "" } else { "s" }
                        );
                    }
                }
            }
            if let Some(ipc_path) = ipc {
                crate::release::export_ipc2581(&output, &ipc_path, !no_models)
                    .context("export interposer IPC-2581")?;
                pcb_interposer::tolerance::hold(&ipc_path, bed)
                    .context("state the alignment holes' tolerances")?;
                println!("✓ Wrote IPC-2581 {}", ipc_path.display());
            }
            Ok(())
        }
        Commands::Ict { file, output, side } => commands::ict::execute(
            &file,
            &commands::ict::IctOptions { output, side },
            resolution,
        ),
        Commands::Cpl {
            file,
            output,
            side,
            exclude_dnp,
            format,
        } => commands::cpl::execute(
            &file,
            &commands::cpl::CplOptions {
                output,
                side,
                exclude_dnp,
                format,
            },
            resolution,
        ),
        Commands::Hydrate(HydrateArgs {
            file,
            manifest,
            output,
        }) => commands::hydrate::execute(&file, &manifest, &output),
        Commands::Edit { command } => match command {
            EditCommands::RemoveUnusedViaLands { file, output } => {
                commands::unused_via_lands::execute(&file, &output, resolution)
            }
            EditCommands::Bom {
                file,
                selections,
                output,
            } => commands::bom_edit::execute_selections(&file, &selections, &output),
            EditCommands::Population {
                file,
                population,
                output,
            } => commands::population_edit::execute(
                &file,
                &population.dnp,
                &population.populate,
                &output,
            ),
            EditCommands::Provenance {
                file,
                provenance,
                output,
            } => commands::provenance_edit::execute(&file, &provenance, &output),
        },
        Commands::BoardArray { command } => match command {
            BoardArrayCommands::Create {
                input,
                mouse_bite: _,
                component_relief,
                v_score,
                mouse_bite_placement,
                auto,
                sheet,
                columns,
                rows,
                board_margin,
                edge_rail,
                copper_balance,
                part,
                order,
                run,
                no_rail_art,
                no_board_serial,
                output,
            } => {
                use commands::board_array::{Separation, placement};
                let separation = if v_score {
                    Separation::VScore
                } else if component_relief {
                    Separation::MouseBiteWithRelief
                } else {
                    Separation::MouseBite
                };
                if mouse_bite_placement {
                    return placement::execute(&input, &output, component_relief, resolution);
                }
                let board_serial = if no_board_serial {
                    commands::board_array::BoardSerial::Skip
                } else {
                    commands::board_array::BoardSerial::Area
                };
                let copper_balance = copper_balance.resolve(true);
                let labels = commands::board_array::ArrayLabels { part, order, run };
                let automatic = auto || sheet.is_some();
                let rail_art = (automatic && !v_score && !no_rail_art).then_some(&labels);
                if labels != Default::default() && rail_art.is_none() {
                    anyhow::bail!(
                        "--part, --order and --run label rail artwork, which only an automatic \
                         mouse-bite array without --no-rail-art carries"
                    );
                }
                if automatic {
                    if columns.is_some()
                        || rows.is_some()
                        || !board_margin.is_empty()
                        || !edge_rail.is_empty()
                    {
                        anyhow::bail!(
                            "--auto/--sheet cannot be combined with manual board array options"
                        );
                    }
                    commands::board_array::execute_auto(
                        &input,
                        &output,
                        sheet,
                        copper_balance,
                        separation,
                        board_serial,
                        rail_art,
                        resolution,
                    )
                } else {
                    let board_margin_mm = if board_margin.is_empty() {
                        commands::board_array::BoardMarginMm::all(5.0)
                    } else {
                        commands::board_array::BoardMarginMm::from_css_shorthand(&board_margin)?
                    };
                    let edge_rail_mm = if edge_rail.is_empty() {
                        commands::board_array::BoardMarginMm::all(5.0)
                    } else {
                        commands::board_array::BoardMarginMm::from_css_shorthand_named(
                            "edge rail",
                            &edge_rail,
                        )?
                    };
                    commands::board_array::execute(
                        &input,
                        &output,
                        &commands::board_array::BoardArrayCreateOptions {
                            columns: columns.unwrap_or(1),
                            rows: rows.unwrap_or(1),
                            board_margin_mm,
                            edge_rail_mm,
                        },
                        copper_balance,
                        separation,
                        board_serial,
                        resolution,
                    )
                }
            }
            BoardArrayCommands::Plan {
                input,
                quantity,
                moq,
                format,
            } => commands::board_array::plan::execute(
                &input,
                format,
                quantity.map(|quantity| commands::board_array_auto::Order { quantity, moq }),
                resolution,
            ),
        },
        Commands::FabPanel { command } => match command {
            FabPanelCommands::Create {
                inputs,
                panel_size,
                edge_margin,
                panel_gap,
                emit_usable_area,
                copper_balance,
                output,
            } => {
                let mut spec = panel_size.map(FabPanelSize::spec).unwrap_or_default();
                if !edge_margin.is_empty() {
                    spec.edge_margin_mm = commands::EdgeInsetsMm::from_css_shorthand_named(
                        "edge margin",
                        &edge_margin,
                    )?;
                }
                if let Some(panel_gap) = panel_gap {
                    spec.panel_gap_mm = panel_gap;
                }
                spec.emit_usable_area = emit_usable_area;
                commands::fab_panel::execute(
                    &inputs,
                    &output,
                    spec,
                    copper_balance.resolve(false),
                    resolution,
                )
            }
        },
        Commands::View {
            input,
            mode,
            output,
        } => commands::view::execute(&input, mode, &output),
        Commands::Html {
            file,
            output,
            units,
        } => commands::html_export::execute(&file, output.as_deref(), units, resolution),
        Commands::Outline {
            file,
            layout_target,
            nested_outlines,
            output,
        } => commands::outline::execute(
            &file,
            &commands::outline::OutlineOptions {
                output,
                layout_target,
                nested_outlines,
            },
            resolution,
        ),
        Commands::Step { file, output } => pcb_ir::pool().install(|| {
            let xml = utils::file::load_ipc_file(&file)?;
            let name = file.file_stem().map_or("board".into(), |s| s.to_string_lossy());
            let mut step = Vec::new();
            let report = pcb_ipc2581_tools::step::export(&xml, &name, resolution, &mut step)?;
            for warning in &report.warnings {
                eprintln!("warning: {warning}");
            }
            write_model(&file, &output, &step)
        }),
        Commands::Gltf { file, output } => {
            // On every core, not `pcb_ir::pool()`: a viewer waits for this, and
            // more threads add little to its memory.
            let xml = utils::file::load_ipc_file(&file)?;
            let name = file.file_stem().map_or("board".into(), |s| s.to_string_lossy());
            let IpcScene {
                mut scene,
                models,
                manifest,
            } = pcb_ipc2581_tools::step::scene(&xml, resolution, true)?;
            let mut glb = Vec::new();
            let mut report = pcb_step::Report::default();
            pcb_gltf::export_scene(
                &mut scene,
                &|file| models.load(file),
                &name,
                manifest,
                &pcb_gltf::ModelCache::from_env(),
                &mut glb,
                &mut report,
            )?;
            for warning in &report.warnings {
                eprintln!("warning: {warning}");
            }
            write_model(&file, &output, &glb)
        }
        Commands::Render(RenderArgs {
            file,
            layer,
            side,
            output,
            format,
            layout_target,
        }) => commands::render::execute(
            &file,
            &commands::render::RenderCommandOptions {
                subject: layer.map_or_else(
                    || {
                        let both = vec![BoardSide::Top, BoardSide::Bottom];
                        commands::render::RenderSubject::Sides(side.map_or(both, |side| vec![side]))
                    },
                    commands::render::RenderSubject::Layer,
                ),
                output,
                format,
                layout_target,
            },
            resolution,
        ),
        Commands::FabDrawing(FabDrawingArgs {
            file,
            layout_target,
            title,
            revision,
            output,
        }) => commands::fab_drawing::execute(
            &file,
            &commands::fab_drawing::FabDrawingCommandOptions {
                output,
                target: layout_target,
                title,
                revision,
            },
            resolution,
        ),
        Commands::Dfm { command } => match command {
            DfmCommands::Check {
                file,
                pdk,
                layout_target,
                output,
            } => match commands::dfm::execute_check(
                &file,
                &commands::dfm::CheckOptions {
                    pdk,
                    output,
                    layout_target,
                },
                crate::dfm::DFM_RESOLUTION,
            )? {
                commands::dfm::CheckOutcome::Passed => Ok(()),
                commands::dfm::CheckOutcome::Failed(error) => Err(error),
            },
        },
        Commands::Odb {
            file,
            layout_target,
            output,
            include_auxiliary_layers,
        } => pcb_ir::pool().install(|| {
            let xml = utils::file::load_ipc_file(&file)?;
            let ipc = pcb_ipc2581_tools::ipc2581::Ipc2581::parse(&xml)?;
            drop(xml);
            let imported = pcb_ipc2581_tools::odb::import_design_for_odb(
                ipc,
                include_auxiliary_layers,
                resolution,
            )?;
            let name = file.file_stem().map_or("board".into(), |s| s.to_string_lossy());
            let model = pcb_ipc2581_tools::odb::build_odb_model(
                &imported,
                &name,
                &pcb_ipc2581_tools::odb::OdbExportOptions {
                    scope: layout_target.artwork_scope(),
                    include_auxiliary_layers,
                },
                resolution,
            )?;
            drop(imported);
            let report = model.write(&output)?;
            println!(
                "✓ IPC-2581 exported ODB++ with {} step(s), {} layer(s) and {} validator warning(s) to {}",
                model.steps.len(),
                model.layers.len(),
                report.warnings(),
                output.display()
            );
            Ok(())
        }),
        Commands::Warp { file, report } => {
            commands::warp::execute(&file, report.as_deref(), resolution)
        }
        Commands::Gerber(GerberArgs {
            file,
            layout_target,
            output,
            include_auxiliary_layers,
            debug_reliefs,
        }) => {
            let package = manufacturing::export_manufacturing_package(
                &file,
                &output,
                &manufacturing::ManufacturingExportOptions {
                    view: layout_target.artwork_scope(),
                    relief_debug_dir: debug_reliefs,
                    include_auxiliary_layers,
                },
                resolution,
            )?;
            println!(
                "✓ IPC-2581 exported {} manufacturing file(s) to {}",
                package.files.len(),
                output.display()
            );
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BomFormat {
    Text,
    Json,
    /// JLCPCB CSV from the IPC BOM, without availability requests.
    Jlc,
}

fn build_generic_component(data: &CharacteristicsData) -> Option<GenericComponent> {
    fn parse<T: std::str::FromStr>(s: &Option<String>) -> Option<T> {
        s.as_ref()?.parse().ok()
    }
    match data.component_type.as_deref()? {
        "resistor" => Some(GenericComponent::Resistor(Resistor {
            resistance: parse(&data.resistance)?,
            voltage: parse(&data.voltage),
            power: None,
        })),
        "capacitor" => Some(GenericComponent::Capacitor(Capacitor {
            capacitance: parse(&data.capacitance)?,
            dielectric: parse(&data.dielectric),
            esr: parse(&data.esr),
            voltage: parse(&data.voltage),
        })),
        _ => None,
    }
}

fn bom(file: &Path, format: BomFormat, offline: bool) -> anyhow::Result<()> {
    let content = utils::file::load_ipc_file(file)?;
    let ipc = pcb_ipc2581_tools::ipc2581::Ipc2581::parse(&content)?;
    let accessor = IpcAccessor::new(&ipc);
    if matches!(format, BomFormat::Jlc) {
        let csv = emit_jlc_bom_csv(&accessor);
        pcb_ui::write_stdout(|writer| writer.write_all(csv.as_bytes()))?;
        return Ok(());
    }
    let mut bom = extract_bom_from_ipc(&accessor);
    if !offline {
        use pcb_ui::prelude::*;
        let file_name = file.file_name().unwrap_or_default().to_string_lossy();
        let spinner = Spinner::builder(format!("{file_name}: Fetching availability")).start();
        let ctx = pcb_diode_api::WorkspaceContext::from_path(file);
        let token = pcb_diode_api::auth::get_api_token_with_context(&ctx)
            .context("Not authenticated. Run `pcb auth login` to authenticate.")?;
        // A BOM without sourcing data must not pass for a successful lookup.
        pcb_diode_api::match_bom_with_context(
            &ctx,
            token.as_deref(),
            None,
            &mut bom,
            pcb_sch::bom::BOARD_QUANTITY,
        )
        .context(
            "Failed to fetch availability data (use --offline for a BOM without sourcing data)",
        )?;
        spinner.finish();
    }
    pcb_ui::write_stdout(|writer| match format {
        BomFormat::Json => write!(writer, "{}", bom.ungrouped_json()),
        BomFormat::Text => bom.write_table(writer, pcb_sch::bom::BOARD_QUANTITY),
        BomFormat::Jlc => unreachable!("JLC output is handled before availability lookup"),
    })?;
    Ok(())
}

fn extract_bom_from_ipc(accessor: &IpcAccessor) -> Bom {
    let mut entries = std::collections::HashMap::new();
    let mut designators = std::collections::HashMap::new();
    for line in extract_bom_lines(accessor) {
        let generic_data = line
            .design_entry
            .and_then(|entry| serde_json::from_value::<GenericComponent>(entry).ok())
            .or_else(|| build_generic_component(&line.characteristics));
        entries.insert(
            line.path.clone(),
            BomEntry {
                mpn: line.mpn,
                alternatives: line
                    .characteristics
                    .alternatives
                    .into_iter()
                    .map(|alt| SchAlternative {
                        mpn: alt.mpn,
                        manufacturer: alt.manufacturer,
                    })
                    .collect(),
                manufacturer: line.manufacturer,
                package: line.characteristics.package,
                value: line.characteristics.value,
                description: trim_description(line.description),
                generic_data,
                dnp: line.dnp,
                skip_bom: false,
                properties: line.characteristics.properties,
            },
        );
        designators.insert(line.path, line.designator);
    }
    Bom::new(entries, designators)
}

/// Write, or bring up to date, the interposer's Zener project in `dir`,
/// and return its layout board. A new project is written whole. One
/// already there keeps its source: its layout is synced to it, and parts
/// the source gained are found a place on the board.
fn interposer_project(
    input: &Path,
    options: &pcb_interposer::Options,
    dir: &Path,
    route: bool,
    allow_under_shroud: bool,
) -> anyhow::Result<PathBuf> {
    let name = dir
        .file_name()
        .context("the project directory has no name")?
        .to_string_lossy()
        .to_string();
    let source = dir.join(format!("{name}.zen"));
    let board = dir.join("layout").join(format!("{name}.kicad_pcb"));
    if source.exists() {
        println!("Keeping {}", source.display());
    } else {
        let files = pcb_interposer::project(input, options, &name)?;
        // Rules an earlier project left there would bind this board too.
        let rules = format!("layout/{name}.kicad_dru");
        if !files.iter().any(|(path, _)| *path == rules) && dir.join(&rules).exists() {
            std::fs::remove_file(dir.join(&rules))
                .with_context(|| format!("remove stale {rules}"))?;
        }
        for (path, contents) in files {
            let path = dir.join(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create {}", parent.display()))?;
            }
            std::fs::write(&path, contents).with_context(|| format!("write {}", path.display()))?;
        }
        println!("✓ Wrote interposer project {}", source.display());
    }
    crate::layout::execute(crate::layout::LayoutArgs {
        file: source,
        no_open: true,
        ..Default::default()
    })?;
    use pcb_interposer::place::{self, Tracks};
    let mut regions = pcb_interposer::regions(input, options)?;
    // A project keeps the outline its board was written with, or one
    // somebody has drawn since: parts go on that board, not on the one
    // these arguments describe. One that agrees with them changes nothing.
    let layout =
        std::fs::read_to_string(&board).with_context(|| format!("read {}", board.display()))?;
    if let Some(drawn) = place::outline(&layout)
        && drawn
            .iter()
            .zip(regions.board)
            .any(|(drawn, asked)| (drawn - asked).abs() > 0.01)
    {
        let span =
            |[x0, y0, x1, y1]: [f64; 4]| format!("x {x0:.1} to {x1:.1}, y {y0:.1} to {y1:.1} mm");
        eprintln!(
            "warning: the project's board spans {}, not the {} these arguments describe: a \
             project keeps the outline it was written with. For another --front-strip, write \
             a new project",
            span(drawn),
            span(regions.board)
        );
        regions.board = drawn;
    }
    let covered = |under: &[String]| {
        format!(
            "{} on the top face under the DUT or the fixture's upper shroud, which has holes for \
             the spring pins only",
            under.join(", "),
        )
    };
    const CUT: &str = "the shroud needs cutting to clear each before it is printed";
    // Look before anything moves or the routing comes off: a refusal
    // leaves the board as it was, and a part placed below goes under
    // neither the shroud nor the DUT.
    let under = place::under(&board, regions)?;
    if route && !under.is_empty() && !allow_under_shroud {
        anyhow::bail!(
            "{}; move {} clear (a panel larger than the bed's zone takes a --front-strip when its \
             project is first written), or cut the shroud to clear {1} and pass \
             --allow-under-shroud",
            covered(&under),
            if under.len() == 1 { "it" } else { "them" }
        );
    }
    if !under.is_empty() {
        eprintln!("warning: {}; {CUT}", covered(&under));
    }
    let tracks = if route {
        Tracks::Rerouted
    } else {
        Tracks::Kept
    };
    let placed = place::place(&board, regions, tracks)?;
    if route {
        let ripped = place::unroute(&board)?;
        if ripped > 0 {
            println!("Removed {ripped} tracks and vias to route again");
        }
    }
    for part in &placed {
        println!("✓ Placed {part}");
    }
    if !placed.is_empty() {
        println!(
            "  These places are a first guess. Move the parts in KiCad to where they belong; a \
             part on the board stays where it is put, and routing moves none."
        );
    }
    Ok(board)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn mouse_bite_flags_combine_with_layout_but_placement_analysis_stands_alone() {
        let base = [
            "pcb",
            "ipc2581",
            "board-array",
            "create",
            "board.xml",
            "-o",
            "out",
        ];
        for args in [
            vec!["--mouse-bite", "--auto"],
            vec!["--component-relief", "--auto"],
            vec!["--component-relief", "--mouse-bite-placement"],
            vec!["--component-relief", "--mouse-bite", "--columns", "2"],
            vec!["--mouse-bite", "--columns", "2"],
            vec!["--auto", "--no-board-serial"],
            vec!["--v-score", "--no-board-serial"],
        ] {
            assert!(crate::Cli::try_parse_from(base.into_iter().chain(args)).is_ok());
        }
        for args in [
            vec!["--mouse-bite-placement", "--auto"],
            vec!["--component-relief", "--v-score"],
            vec!["--mouse-bite-placement", "--mouse-bite"],
            vec!["--mouse-bite-placement", "--no-copper-balance"],
            vec!["--mouse-bite-placement", "--no-board-serial"],
        ] {
            assert!(crate::Cli::try_parse_from(base.into_iter().chain(args)).is_err());
        }
    }

    #[test]
    fn ipc_bom_keeps_dnp_alternatives_and_generic_data() {
        let ipc = pcb_ipc2581_tools::ipc2581::Ipc2581::parse(include_str!(
            "../../pcb-ipc2581-tools/src/commands/testdata/portable_bom.xml"
        ))
        .unwrap();
        let bom = extract_bom_from_ipc(&IpcAccessor::new(&ipc));
        assert!(bom.entries["ipc::R10"].dnp);
        assert_eq!(bom.entries["ipc::R2"].alternatives[1].mpn, "TEXTUAL");
        assert_eq!(
            bom.entries["ipc::R2"].description.as_deref(),
            Some("resistor description")
        );
        assert!(matches!(
            bom.entries["ipc::R10"].generic_data,
            Some(GenericComponent::Resistor(_))
        ));
        let lines: serde_json::Value = serde_json::from_str(&bom.ungrouped_json()).unwrap();
        assert_eq!(lines[0]["mpn"], "PRIMARY");
        assert_eq!(lines[0]["component_type"], "Inductor");
        assert_eq!(lines[0]["current"]["nominal"], "2");
        assert_eq!(lines[1]["component_type"], "Resistor");
    }

    #[test]
    fn plan_moq_needs_a_quantity_but_its_default_does_not() {
        let base = ["pcb", "ipc2581", "board-array", "plan", "board.xml"];
        for (args, ok) in [
            (vec![], true),
            (vec!["--quantity", "5"], true),
            (vec!["--quantity", "5", "--moq", "5"], true),
            (vec!["--moq", "5"], false),
        ] {
            let parsed = crate::Cli::try_parse_from(base.into_iter().chain(args.clone()));
            assert_eq!(parsed.is_ok(), ok, "{args:?}");
        }
    }

    #[test]
    fn fab_drawing_writes_a_pdf() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("board.xml");
        let output = dir.path().join("fab.pdf");
        std::fs::write(
            &input,
            include_str!("../../pcb-ipc2581-tools/src/assembly/testdata/report.xml"),
        )
        .unwrap();
        let cli = crate::Cli::try_parse_from([
            "pcb",
            "ipc",
            "fab-drawing",
            input.to_str().unwrap(),
            "--layout-target",
            "board",
            "-o",
            output.to_str().unwrap(),
        ])
        .unwrap();
        let crate::Commands::Ipc2581(args) = cli.command else {
            panic!("expected IPC command")
        };
        execute(args, Resolution::default()).unwrap();
        let pdf = std::fs::read(output).unwrap();
        assert!(pdf.starts_with(b"%PDF-"));
    }

    #[test]
    fn mouse_bite_placement_writes_analysis_json_instead_of_panel_xml() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("board.xml");
        let output = dir.path().join("report.json");
        std::fs::write(
            &input,
            include_str!("../../pcb-ipc2581-tools/src/assembly/testdata/report.xml"),
        )
        .unwrap();
        let cli = crate::Cli::try_parse_from([
            "pcb",
            "ipc2581",
            "board-array",
            "create",
            input.to_str().unwrap(),
            "--mouse-bite-placement",
            "-o",
            output.to_str().unwrap(),
        ])
        .unwrap();
        let crate::Commands::Ipc2581(args) = cli.command else {
            panic!("expected IPC command")
        };
        execute(args, Resolution::default()).unwrap();
        let report: serde_json::Value =
            serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(report["phase"], "tab-placement-only");
        assert_eq!(report["manufacturing_ready"], false);
        assert!(!report["intervals"].as_array().unwrap().is_empty());
        assert!(report["placement"]["tab_count"].as_u64().unwrap() > 0);
    }

    #[test]
    fn no_models_opt_out_and_hydrate_subcommand_parse() {
        for args in [
            vec!["pcb", "publish", "--no-models"],
            vec!["pcb", "dfm", "board.zen", "--no-models"],
            vec!["pcb", "quote", "board.zen", "--no-models"],
            vec![
                "pcb",
                "ipc",
                "interposer",
                "panel.xml",
                "-o",
                "out.kicad_pcb",
                "--ipc",
                "out.xml",
                "--no-models",
            ],
            vec![
                "pcb",
                "ipc",
                "hydrate",
                "in.xml.zst",
                "--manifest",
                "hydrate.json",
                "-o",
                "out.xml.zst",
            ],
        ] {
            assert!(crate::Cli::try_parse_from(args.clone()).is_ok(), "{args:?}");
        }
        // --no-models on interposer requires --ipc.
        assert!(
            crate::Cli::try_parse_from([
                "pcb",
                "ipc",
                "interposer",
                "panel.xml",
                "-o",
                "out.kicad_pcb",
                "--no-models",
            ])
            .is_err()
        );
    }
}
