# pcb-ipc2581-tools

`pcb-ipc2581-tools` implements the `pcb ipc2581` command group. The `pcb ipc`
alias provides the same commands.

Run `pcb ipc2581 --help` for available inspection, editing, rendering, and
manufacturing commands, and `pcb ipc2581 <command> --help` for their options.

## Geometry accuracy

Global `--accuracy-um N` sets the geometry approximation budget to an integer
1–100 µm (default 10). It applies to IPC-2581 geometry, Gerber operations, and
IPC HTML reports, not comparison or feature-significance tolerances. DFM stays
at 10 µm and copper balancing at 50 µm. KiCad exports, external commands, and
interposer generation are not controlled by this flag. Smaller budgets may cost
more time and memory; coarse approximation can lose small features.

## Release readiness

`check` says whether a file is what a release's `manufacturing/ipc2581.xml`
must be, and exits non-zero when it is not. A file that cannot be read as an
IPC-2581 design, such as one with no `Ecad` section, is an error on stderr,
not a report. It requires standard IPC-2581
only: surface finish, solder mask color, and the Diode design BOM are not
checked, so release creation can still refuse a file that passes.

```bash
pcb ipc check design.xml --format json
```

The JSON has `schema_version` (1), `input` (`path`, and the `sha256` and
`size_bytes` of the bytes on disk, compressed if the file is), `ready`, and
`requirements`. Every requirement is listed, in a fixed order, with its `id`,
`title`, `ok`, and `problems`; a problem has a `message` and, when it covers
several things, their `count` and the first few as `examples`. The ids are `schema`,
`copper_nets`, `components`, `component_placement`, `board_thickness`,
`copper_weights`, `hole_plating`, and `surface_layers`. Messages and examples are for people; act on `ready`, `id`, and
`ok`. A new field or requirement keeps `schema_version`; a renamed or removed
one raises it.

## Assembly and production metadata

`assembly` reports the complete board array by default; `--scope board` selects
one canonical board. See the [assembly report contract](docs/assembly-report.md).

`edit bom` applies path-based manufacturer, MPN, and supplier selections from
JSON. Both `--selections` and `--output` are required; see the
[selection format](src/commands/hydrate/bom.rs).

```bash
pcb ipc edit bom design.xml --selections selections.json --output selected.xml
```

`edit population` sets `RefDes@populate` on the named designators only:
`false` for `--dnp`, `true` for `--populate`. Every other designator keeps the
population it was authored with; a designator outside the BOM is an error. The
assembly report, `cpl --exclude-dnp`, and board arrays of the edited file follow
the population. An unchanged population leaves the file byte-for-byte intact.

`edit provenance --provenance <json>` records a production run's parties, BOM
header, history, and configuration properties; see the
[JSON example](src/commands/testdata/provenance.json). Board arrays preserve
this provenance, and `info --format json` reports it under `provenance`.

Use `view --mode fabrication` to create an IPC-2581C fabrication projection.
The projection removes BOM/AVL, package, placement, assembly, solder-paste,
documentation, logical-net, and DFX data. It retains physical construction,
manufacturing artwork, physical nets, panel repeats, and definitions referenced
by the retained geometry.

## DFM process design kits

`dfm check` defaults to `global`. Use `--pdk standard` for US bare board
fabrication or pass a versioned TOML file for a custom check:

```bash
pcb ipc dfm check fabrication-panel.xml --pdk standard --output panel.dfm
```

See the [PDK and report formats](docs/dfm.md) for built-in coverage,
manufacturer-specific omissions, advisory checks, and custom PDKs. A passing
report covers only the selected checks, not full IPC compliance or certification.

Complete reports are SQLite databases with diagnostics, native vector artwork,
and the exact PDK source for external viewers. PCB does not generate DFM HTML or
host a viewer.

## Panels and copper balancing

Automatic board arrays (`--auto` or `--sheet`) keep the best packing, then
orient the complete emitted panel toward a 210 mm height: A7, A6, and A5 are
portrait; A4 and A3 are landscape. This rigid rotation preserves boards,
spacing, rails, tooling, routed slots, and balanced copper. Manual arrays keep
their specified orientation.

Board-array creation balances copper by default; use `--no-copper-balance`
to disable it. Fabrication-panel creation requires `--copper-balance` to enable
balancing. Both commands accept either flag, but not both together. See the
[copper-balancing strategy](docs/copper-balancing.md).

`board-array plan` lists the grid, board count, and utilization that
`board-array create --sheet` gives on each sheet from A7 to A3. With
`--quantity` (and an optional `--moq`, the minimum number of arrays per order),
it adds the arrays, boards, and surplus each sheet orders. It then recommends the
sheet that orders the least array area, excluding A3 whenever a smaller sheet
fits the board. Ties favor the smaller sheet. `--format json` writes the same
report as JSON.

`board-array create` uses routed slots and perforated tabs by default;
`--v-score` selects V-scores. `--mouse-bite-placement` only analyzes placement and writes JSON.
Add `--component-relief` to creation or placement analysis to clear overhanging
embedded STEP models from the frame. This does not change packing. If the
available stock is insufficient, creation fails rather than moving boards.
Without the flag, routing follows the board outline and skips STEP analysis.
The tab perforations are declared mouse bites, which [DFM](docs/dfm.md#rule-semantics)
holds to their own diameter limit and does not measure to the board edge. The
drill file tags their tool `MechanicalDrill,Breakout`.
The [experimental tab geometry and physical-acceptance limits](../pcb-ir/src/geom/mouse_bite/README.md)
apply even when manufacturing files are generated.

`fab-panel create` packs assembly panels into a fabrication panel. Repeat an
input path to request multiple copies:

```bash
pcb ipc2581 fab-panel create \
  --panel-size 16x18 \
  --output fabrication-panel.xml \
  assembly-a.xml assembly-a.xml assembly-b.xml
```

`--emit-usable-area` omits process margins from the output profile and rebases
the packing area to the origin, retaining stock size and margins in metadata.
For example, an 18 by 24 inch panel with `--edge-margin 25.4` emits a 16 by
22 inch profile.

Inputs must have identical physical stackups, units, and IPC revisions, and
each must have a panel layout root with nonempty profile bounds. The first input
provides the stackup and canonical physical layer definitions. Packing uses
profile bounding boxes; it does not validate rounded-rectangle shape or winding,
nor does accepting a profile establish manufacturing qualification.

The generated panel applies the fabrication projection by default. Gerber
manufacturing export writes one profile and a drawing of the assembly panels:

- `Fab_Panel_Outline.gm1` (`Profile,NP`) contains the emitted panel outline,
  the stock panel by default or its usable packing area with
  `--emit-usable-area`, with the assembly-panel and board profile cutouts and
  generated routing reliefs as its openings.
- `Assembly_Panel_Outlines.gm1` (`ArrayDrawing`) contains the nominal
  assembly-panel outlines, where the fabricator routs each assembly panel out.
  It is not a second profile, so readers do not take the panels for openings.

The outline files do not apply cutter compensation. Drill and route features
remain in their XNC files. A plated hole that a board's outline cuts through is
tagged `CastellatedDrill`.

`fab-drawing` draws a fabrication panel from `fab-panel create` as a fab
panel: a first sheet with the stock, its process margins, every assembly panel
outlined with its placement ID (`P1`, `P2`, …) and type letter, the
specification, layer stack, and a note to rout out and deliver the assembly
panels with the frame as scrap. The assembly panel types and their placements
follow. Each distinct assembly panel then gets the sheets of a board array as if
it were the file: its board outline and drill table, the array, and its own
tooling holes and fiducials. The layers follow at fab-panel scale, which is what
the fabricator images. Castellated holes are called out on the board outline and
in the drill table.

The command supports up to 32 assembly panels and fails without writing an
output when it cannot find a layout.

## In-memory library

Disable the default `cli` feature (`--no-default-features`) to exclude terminal
output, network availability lookups, native Zstandard, and file command
wrappers; native CLI behavior remains enabled by default.

Import/export and DFM use the same implementations in both configurations.
`manufacturing::build_manufacturing_package` reuses an imported design; the
resulting package exposes individual files and `to_zip()` for an in-memory
archive. `geometry::render::layer_artwork` returns a `LayerView` containing
artwork for the shared SVG/PNG renderers.

`assembly::build_report` builds the assembly report from the same imported design.

Run tests with `cargo test -p pcb-ipc2581-tools`.
