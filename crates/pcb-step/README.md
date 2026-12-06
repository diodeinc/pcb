# pcb-step

`pcb-step` writes the STEP AP214 assembly for a `.kicad_pcb` file without OCCT:
the board body is emitted directly as a BRep, and every footprint's STEP
model is copied through with its ids renumbered. Its output matches what
`kicad-cli pcb export step --include-silkscreen --include-soldermask`
produces, and it is around two orders of magnitude faster. It began life
as `kicad-step` in the KiCad tree.

```bash
pcb step export board.kicad_pcb -o board.step
```

Models are read from the board's embedded files by default. To allow files on
disk, use `--project-models` for the board's directory (`${KIPRJMOD}`),
`--model-var NAME=DIR`, or `--model-dir DIR`. Variables come from these options,
not the environment. Resolved paths, including symlinks, must stay under an
allowed directory; external models must be regular files no larger than 256 MiB.

## What is exported

The defaults follow KiCad's exporter (`pcbnew/exporters/step/`):

- **Board body**: one solid per `Edge.Cuts` outline. `z = 0` is the
  bottom of the lowest dielectric, as in KiCad. Without a `(stackup ...)`
  section the stack is built the way `BOARD_STACKUP::BuildDefaultStackupList`
  does it (35 µm copper, 10 µm masks). Colour is the front mask colour from
  the stackup, darkened by 0.2 and encoded to sRGB. One deliberate
  difference: when no copper is exported (none of `--include-pads`,
  `--include-tracks`, `--include-zones`), the body spans the board's full
  manufactured thickness, outer copper and solder mask included, so it
  measures what the stackup adds up to (the board's `(thickness)` without
  a stackup). KiCad's body is only the dielectrics and inner copper, so
  its board-only export is short by both copper foils and both masks. The
  mask and silkscreen faces and the models move out to the new faces with
  their usual offsets, and drills and machining cut the whole body, with
  depths still measured from the outer copper surface. When any copper is
  exported, the body is KiCad's, `z ∈ [0, T]` with `T` the sum of the
  dielectric and inner copper layers, and outer copper sits outside it, so
  copper solids never overlap the body. `pcb gltf export` always exports
  outer copper, so its body is KiCad's too.
- **Drills**: every pad drill, plated or not, cut clean through. Round
  drills are cylinders; slots are stadiums of two lines and two arcs. Via
  drills are cut only with `--cut-vias-in-body`.
- **Via finish and machining**, where this is deliberately more physical
  than KiCad: the body is dielectric plus via fill, so a filled or capped
  via is left solid (KiCad cuts it), and mask-only features (tenting,
  covering, plugging) do not touch it (KiCad ignores them too). Blind vias
  are pockets with a flat floor. Backdrills, counterbores and countersinks
  on pads and vias are cut as KiCad cuts them, with depths measured from
  the outer copper surface, but as exact cylinders, annular shoulders and
  cones rather than boolean results. A round hole is one radius-versus-depth
  profile, so any combination of these is a single analytic wall set.
- **Outline**: `gr_line`, `gr_arc`, `gr_circle`, `gr_rect`, `gr_poly`
  (including arc segments) and the `fp_*` equivalents on `Edge.Cuts`. Arcs
  and circles stay analytic. Beziers are flattened. Several outlines give
  several solids; closed loops inside an outline are cutouts. Edges are
  chained with KiCad's 0.01 mm tolerance.
- **Drills that cross an edge or another hole** are merged in with a loop
  boolean, so castellations and overlapping slots come out as one clean
  shell instead of failing.
- **Components**: every `model` with a `.step`/`.stp` name, placed with
  KiCad's transform (position, rotation, bottom flip, model offset, then
  the model's own rotation, 0.05 mm above the copper, or above the full
  body when no copper is exported). Embedded files are
  read directly; `${VAR}` and relative paths use the opt-in resolver above.
  A file used by several footprints, or embedded twice under different names,
  is copied once and instanced. Uniform scale is baked into the copy. DNP and
  unspecified footprints are included unless `--no-dnp`/`--no-unspecified`;
  `--component-filter` takes reference designator globs.
- **Donor STEP files** are copied without interpretation: the displayed
  representations are found through the product structure, the assembly
  tree is walked through `NEXT_ASSEMBLY_USAGE_OCCURRENCE` the way OCCT
  does and rebuilt with explicit product occurrences and transformed
  representation relationships, as KiCad writes them. Surface styles are
  kept, curve styles and parametric curves are dropped (as OCCT does on write), and
  lengths and angles are converted from the donor's units. Reals are
  rewritten with 12 significant digits, OCCT's precision, and each model's
  representations declare the 1e-4 mm accuracy KiCad reads models at.
  Copied geometry and styles must be AP214-compatible; this is not a
  general converter for entities specific to newer STEP protocols.

- **Copper** (`--include-pads`, `--include-tracks`, `--include-zones`,
  `--include-inner-copper`), following KiCad's exporter: pads are one
  exact prism per pad per layer; tracks, arc tracks, via annular rings and
  zone fills on one layer and net are unioned in 2D and each island is
  extruded; plated pads and vias get a 25 µm copper tube through the
  stack. Three products, `<board>_copper`, `<board>_pad` and
  `<board>_via`, coloured as KiCad colours them. Three deliberate
  differences: pads are exactly the copper thickness (KiCad adds 5 µm
  unless `--no-extra-pad-thickness`); layer copper is cut at the drill
  wall so it meets the plating tube instead of overlapping it, which makes
  through-hole pads 1 to 10% lighter than KiCad's; and tracks and zones
  are cut away under every pad that overlaps them, whatever its net, so
  nothing overlaps a pad solid (KiCad leaves both, and the 5 µm hides the
  overlap). Fills go stale when a pad is placed after the last refill, so
  clearance is never assumed; each pad and drill is tested against the
  island before it joins the boolean. Pads are also bitten by holes and
  vias through them, as KiCad cuts them. The 2D work is pcb-ir: arc-aware
  contours, `i_overlay` booleans, connected components, point queries. Rings are then cleaned (0.2 µm vertex merge, pinch
  splitting, 2 µm collinear simplification) and chord runs refitted to
  arcs, so islands are compact and every shell is manifold. Unused-layer
  removal on pads and vias uses touching tracks and containing fills as
  the connectivity test.

- **Silkscreen and solder mask**, on by default (`--no-silkscreen` and
  `--no-soldermask` leave them out), as KiCad exports them: flat faces 0.04 mm and
  0.015 mm above the outer copper (and as far below the back copper), or
  above the full body when no copper is exported, one product per side,
  coloured from the stackup with KiCad's
  transparency. Silkscreen is the union of the layer's graphics and text
  with the drills, backdrills and counterbores taken out, clipped to the
  board. Where strokes meet at so shallow an angle that the corner of
  their edges lies within KiCad's 5 µm maximum error of the round
  joint, the joint is drawn as that corner. Each side's faces share one
  plane and are one surface model with one style. Text is KiCad's
  stroke font (the `newstroke` crate, U+0020 to U+FFEE) laid out
  with KiCad's spacing, justification, italic tilt and markup;
  `${NAME}` variables come from the project file beside the board, and
  `${REFERENCE}`/`${VALUE}` from the footprint. The mask is the board
  minus every opening: pads on the mask layer grown by their margin (pad,
  then footprint, then the board's clearance), untented via rings grown
  by the board's clearance with their drills, graphics and text drawn on
  the mask layer, and machined mouths. One deliberate difference: pads
  open the mask whether or not pads are exported, where kicad-cli only
  opens them with `--include-pads`. Dashed, dotted and dash-dot strokes
  are cut into KiCad's pattern from the board's plot ratios. Text boxes
  wrap their text to the box with KiCad's word breaking, anchor it by
  its justification and margins, and draw their border. Knockout text
  is the text's hull, or a text box's frame, with the glyphs cut out.
  Text with a `(face ...)` is drawn in that outline font when the board
  embeds it, shaped with HarfBuzz's rules and laid out at KiCad's 1.4 em
  per size; any face the board does not embed is drawn in the bundled
  Liberation Sans, the metric-compatible stand-in for Arial under the
  [SIL Open Font License](fonts/LICENSE), so the export never depends on
  the fonts installed where it runs. Not drawn: tables and barcodes.

Missing model files are warned about and skipped; a model that exists but
cannot be read makes the exit code 1 after the file is written, both as
`kicad-cli` does. A board with no closed outline is an error, where KiCad
would silently export its bounding box.

The output is deterministic across thread counts.

## Validation

`scripts/oracle.py` loads two STEP files through OCCT (via `cadquery`) and
compares them: `BRepCheck` validity of every solid, occurrence count, board
volume and bounding box, and per-reference component volumes and bounding
boxes.

```bash
uv run --with cadquery crates/pcb-step/scripts/oracle.py ours.step kicad.step
```

`scripts/faces.py` compares the silkscreen and solder mask faces of two
files, pairing them by centroid and area and listing the ones left over,
which is how the drawn items are checked against kicad-cli.

```bash
uv run --with cadquery crates/pcb-step/scripts/faces.py ours.step kicad.step
```

`scripts/corpus.py` runs both exporters over every board under a directory,
times them, runs the oracle on each pair and prints the speedup, size ratio
and match count.

## Not done

- `--fuse-shapes` and `--net-filter` are not implemented.
- Non-uniform model scale is skipped with a warning; KiCad converts such
  models to B-splines.
- A donor that itself uses `MAPPED_ITEM` is rejected.
- A donor OCCT cannot build solids from is copied as is; KiCad's OCCT
  pipeline heals some such files on write, this exporter has no kernel to
  do that with.
- Presentation entities are copied per donor rather than deduplicated
  across the file, so files with many small styled faces are a few percent
  larger than OCCT's.
