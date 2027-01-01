# Changelog

<!--
All notable changes to this project will be documented in this file.
The format is based on Keep a Changelog (https://keepachangelog.com/en/1.1.0/),
and this project adheres to Semantic Versioning (https://semver.org/spec/v2.0.0.html).
-->

## [Unreleased]

## [0.4.123] - 2027-01-01

### Added

- JSON diagnostics from KiCad DRC, such as those of `pcb publish --check`, list the board `items` involved with their description, UUID and position.
- `pcb ipc gltf` exports an IPC-2581 board as a GLB file for 3D viewers, with inner copper, plated barrels and solder paste as in `pcb gltf export`.

### Fixed

- `pcb ipc bom` lists every part of a BOM item that groups several, as KiCad's IPC-2581 export does, instead of one part per item.
- Net ids in the JSON netlist depend only on the net's name, so they no longer change between builds or when another module is edited.
- A net with the name that an unconnected pin gets, such as `Net("NC_R1_P2")`, is a build error. One of the two nets was silently dropped from the netlist.
- Interrupted package downloads no longer fill the disk with temporary files in `~/.pcb/src`. The next fetch of a repository removes those older than an hour.
- Mouse bites from `pcb ipc board-array create` sit on a 0.64 mm pitch instead of 0.635 mm, so the array no longer fails the 10 mil hole-to-hole rule of `pcb ipc dfm check` by a nanometer on curved or angled edges.
- `use_ideal_passives()` from `@stdlib/simulation/helpers.zen` now replaces resistor, capacitor and inductor SPICE models with ideal ones. It did nothing before.
- `pcb gltf export` and `pcb rectify` read STEP faces that extrude or revolve a straight line. `pcb gltf export` left such faces out, so models had holes or were missing.
- `pcb sim` keeps the first instance after a SPICE model file that has no final newline.
- `pcb sim` no longer requires a `SpiceModel` for parts that connect to fewer than two nets, such as mounting holes, test points and fiducials.
- `pcb import` accepts schematics with unquoted UUIDs, as some scripts write them, and names the symbols and files when it cannot find imported symbols in the copied schematic.
- `pcb layout` keeps the jumper pad settings of the library footprint when the symbol declares none, so KiCad DRC no longer reports pads the part joins as unconnected. Run `pcb layout --sync-footprints` once to restore them on a board an older version saved.
- `pcb dfm` evaluates annular ring and drill clearance rules on boards where a drill touches the land of a neighboring via of the same size, or where a via is duplicated, instead of reporting an ambiguous physical-land association.
- An `io()` or `config()` without a name that is never assigned to a top-level variable, such as one inside a list, is reported as an error with its location instead of crashing `pcb build`.
- `pcb import` accepts schematics with repeated properties, repeated `lib_symbols` entries or mirrored text, as KiCad does.
- `generics/Rectifier.zen` and `generics/Zener.zen` accept `mpn` and `manufacturer`, like the other stdlib generics.
- `pcb step export` and `pcb gltf export` draw filled zones on the silkscreen and solder mask layers, and `pcb gltf export` on the paste layers, instead of leaving them out.
- `pcb build` compares the pin numbers of every workspace component with its footprint's pads, including those set with `Symbol(definition=...)` or `pin_defs` and those of `@kicad-symbols` symbols. Such a pin without a pad was left off the board without a message, so a build that passed may now fail; to accept the pin, put `# suppress: symbol.pin.no_pad` above its `Component()`. `symbol.pin.no_pad` and `symbol.pad.no_pin` now point at the `Component()` call.
- `pcb ipc board-array create` finds room for board serials faster on boards with thousands of filled vias.

### Removed

- `assign_spice_model()` from `@stdlib/simulation/helpers.zen`, which did nothing. Set `component.spice_model` in a component modifier instead.

## [0.4.122] - 2026-12-26

### Added

- `pcb ipc check` reports whether an IPC-2581 file is ready to be a release's manufacturing file, with `--format json` for callers.

### Fixed

- `Board(layers=..., outer_copper_weight="2oz")` uses 0.07 mm outer copper and the 2oz Default netclass for 2, 6, 8 and 10 layers, not only 4. Like 4-layer 2oz boards, they omit the impedance netclasses, whose widths assume 1oz outer copper.

## [0.4.121] - 2026-12-25

### Fixed

- `pcb ipc board-array create --mouse-bite` is several times faster on boards where many tab positions cannot be built.
- On Windows, `pcb` no longer fails with "access denied" when one process reads the saved login while another renews it.

## [0.4.120] - 2026-12-24

### Added

- `pcb ipc interposer --bed switchyard-rev1` targets the Switchyard rev-1 bench, including panels larger than its A7 zone. `--interposer-id` or `--order` sets the ID straps, `--primary-cell` keeps a board's supplies and SWD on one cell, and `--front-strip` adds board in front for hand-added parts.
- `pcb ipc interposer --mux-swd` and `--probe-swd` test every board of a panel with more boards than Switchyard has cells, over shared buses or with probes plugged into the interposer. `--supply-from-vlogic` feeds `vtarget` test points from the bed's logic supply.
- `pcb ipc interposer --project <dir>` writes the interposer as a Zener project. Running it again adds new parts to the layout and leaves placed ones where they are. `--allow-under-shroud` permits parts under the fixture's upper shroud.
- `pcb ipc interposer --check` lists what a panel's ICT test points get wrong for the chosen bed and fixture, without building, and fails if it finds anything. `--check json` writes the findings with stable codes. A build prints them as warnings.
- `pcb ipc interposer --upper-shroud`, `--lower-relief` and `--fixture-bom` write the Switchyard fixture's printed shroud, relief map and hardware BOM.
- `pcb ipc interposer --single-board` builds the interposer for one singulated board.
- `pcb ipc interposer --layers 4-signal` leaves In2 for routing.
- `pcb ipc interposer --probe-non-ict-footprints` probes `ict` test points on other footprints.
- `pcb ipc interposer` accepts panels whose ICT test points are on the top face.
- TestPoint `ict="analog"` marks an analog-only contact.
- `pcb ipc board-array create --component-relief` routes mouse-bite frames around parts that overhang the board, using their embedded STEP models.
- `pcb ipc2581 fab-drawing` notes hole and slot sizes that have their own tolerance.
- Linux release binaries list the crates they were built from, so SBOM and vulnerability scanners can read them.

### Changed

- A footprint's `exclude_from_bom` keeps the part out of the BOM, as a symbol's `(in_bom no)` does. This can remove parts from existing BOMs; set `skip_bom=False` to keep one.
- A `[patch]` entry that cannot be applied is an error instead of being ignored: a path without a `pcb.toml`, a `branch` or `rev` patch, a patch of another workspace package, or a second patch of one directory.
- A workspace package that a `[patch]` path points at can no longer be loaded by its own workspace URL, only by the patched URL or a relative path.
- `pcb apply schematic` fails before writing when KiCad cannot load a placed symbol, and names the component, symbol file and problem.
- `pcb apply schematic` accepts symbol libraries from KiCad 9 and older.
- `pcb apply` and `pcb layout` warn instead of failing when KiCad cannot open, and do not try to open it on Linux without a display.
- `pcb rectify audit` and `bench` JSON records no longer carry `pipeline` and `predicted_threshold_mm`.
- `pcb quote` uploads the board compressed, so boards over 96 MB can be quoted.
- `pcb gltf export` splits flat board layers into even triangles, so GPUs draw boards faster. Files grow by about 1%.
- `pcb ipc interposer` fails when a panel has ICT test points on both faces.
- `pcb ipc interposer` names an ENIG finish on two-layer boards and gives each pogo its exact part number.

### Fixed

- `pcb apply schematic` no longer rewrites unchanged symbols after KiCad saves the schematic, or renames symbol aliases when run twice.
- `pcb apply schematic` leaves room for a new symbol's pins, instead of failing when unconnected pins would touch.
- `pcb apply schematic` no longer fails when a placed symbol's `Path` is changed to another component.
- `pcb apply schematic` marks a generated sheet pin no-connect when its net stays inside the sheet, instead of adding a label that fails KiCad ERC.
- A symbol that `extends` another keeps the parent's pin types and flags, and its built-in fields that KiCad saved empty.
- `[patch]` paths outside the workspace work, absolute or relative. Publishing a board with one fails.
- `pcb sync` keeps the dependencies of a package patched to a workspace directory.
- `pcb sync` records the dependencies of a workspace or patched package that the board reaches only through a released package.
- A board in a workspace without a `repository` can load a workspace package by relative path.
- `pcb layout` keeps a part out of the pick-and-place file when its symbol has `(in_pos_files no)` or its footprint has `exclude_from_pos_files`, unless `skip_pos` says otherwise.
- `pcb layout` removes a footprint field, such as `Mpn` or `Power`, once the design no longer sets it, or restores the footprint library's value. Fields added in KiCad stay. The first sync of an existing board changes the UUIDs of the design's fields once; fields that were already left over have to be deleted in KiCad.
- `pcb layout` accepts footprints that embed different 3D models under one filename.
- `pcb build` no longer warns that schematic analysis failed when the KiCad project has not been generated yet.
- `pcb sim` simulates a 0 ohm stdlib resistor as 1 milliohm, so transients no longer hang or abort.
- `pcb rectify` flags far fewer correctly placed models and turns fewer parts on edge or upside down.
- `pcb rectify` reads custom-shape pads, and pads and slots at any angle, as KiCad draws them.
- `pcb rectify check` and `fix` name each footprint they could not evaluate, with the reason.
- `pcb rectify`, `pcb gltf export` and `pcb step export` place the parts of STEP assemblies correctly when the file lists their placements in swapped order.
- `pcb gltf export` and `pcb rectify` read STEP models with a zero-length arc on a circle.
- `pcb ipc interposer` puts USB pairs in the USB net class.
- `pcb ipc interposer --route` keeps traces off GND pad escapes, fiducials, keep-outs and the board edge, and repairs GND islands.

## [0.4.119] - 2026-12-18

## [0.4.118] - 2026-12-18

### Added

- `pcb bom -q N` checks sourcing for N boards (default 5). JSON offers include supplier packaging and mounting when available.

## [0.4.117] - 2026-12-18

## [0.4.116] - 2026-12-17

## [0.4.115] - 2026-12-16

### Fixed

- `pcb ipc board-array create` keeps the printed Data Matrix and serial blank 2.85 mm from the edge of automatic mouse-bite arrays so clamps can clear them. Both keep their original size without reducing the number of boards per sheet.
- `pcb ipc board-array create` no longer fails when a footprint's courtyard does not close, such as a side that overshoots its corner or a crosshair with no outline. Tabs keep clear of the box around that courtyard's lines instead.
- `pcb ipc board-array create --copper-balance` emits the perimeter rim of the balancing web as filled regions (`G36`/`G37` in Gerber) instead of a closed stroked line. CAM tools that took the closed copper line around a 1-up array's board for the PCB outline now read the array frame.

## [0.4.114] - 2026-12-15

### Added

- `pcb ipc board-array create` declares an area on each board for the board's own serial: a square for an inverse QR code, printed light on the bare solder mask, as a `diode.marking_area` of `board_serial_qr` on the board cell. The square is the symbol alone; the mask around it is its quiet zone. It is the design's `QR` part when the board is bare of legend ink there and for the quiet zone around it, otherwise the clearest free 5 mm square on the top, or on the bottom when the top has none. A board with no room for one gets none. Pass `--no-board-serial` to leave the boards unmarked.

### Changed

- `QR` generic has no silkscreen: it reserves bare board for a QR code printed after fabrication, instead of a solid white square.

## [0.4.113] - 2026-12-13

### Fixed

- `pcb ipc2581 odb` writes islands that share an edge as separate surfaces, preserving their geometry and net.
- `pcb odb render` clips positive layers to their explicit profiles before repeating them and reports unreadable job files instead of silently omitting artwork.
- `pcb odb validate` catches overlapping surface polygons, asymmetric flipped stacks, oversized hexagon corners and drilled netlist points with pad dimensions.
- `pcb ipc2581 odb` writes the plus and minus tolerances of IPC-2581 holes and slots as each drill tool's `MAX_TOL` and `MIN_TOL`, instead of zero.
- `pcb ipc2581 odb` reports a solder mask or legend layer on side `ALL` as covering both sides in the job metadata.
- `pcb ipc2581 odb` cuts the routed slots out of a panel whose IPC-2581 file declares no profile for it, as it does for one that declares a profile.
- `pcb ipc2581 odb` places a pad's netlist test point on the copper that remains after later clear features and non-plated holes and slots, and leaves out a pad with no copper left.
- `pcb ipc2581 gerber` and `pcb ipc2581 odb` no longer image a non-plated slot as copper on a copper layer that holds nothing else.
- `pcb ipc2581 odb` names the step whose profile it cannot write.

## [0.4.112] - 2026-12-11

### Added

- `pcb ipc2581 odb` exports the vias filled, plugged or capped, with their IPC-4761 type, backdrills, vias in pads, and the impedance targets of controlled-impedance traces.
- `pcb odb render` renders an ODB++ product model to PNG or SVG: the top or bottom of the board with its solder mask, surface finish, legend and drilled holes, or one layer's artwork with `--layer`. Nested steps such as panels render in place. Texts draw with the job's font, or the ODB++ standard font when the job's font file is empty; resized pads and lines drawn with any symbol render too. Barcodes are skipped with a warning.
- `pcb ipc2581 step` exports the board of an IPC-2581 file as a STEP assembly, without its KiCad project: the body cut by the holes through it, the outer copper, the solder mask and legend in the colours of the file's stackup, and each fitted part with the STEP models `pcb release` embeds in the file.

### Fixed

- `pcb step export` lists each component model's colours in a presentation representation, as AP214 asks, so readers that look for colours only there, such as Foxtrot, no longer draw every model grey.

## [0.4.111] - 2026-12-10

### Added

- `pcb odb validate` checks ODB++ product models, as directories or tar, tgz, `.tar.Z` or zip archives, against the ODB++Design 8.1 specification. It reports each broken rule with a stable code, as an error where the specification requires the rule and a warning where it recommends it, and exits non-zero when a model has errors.
- `pcb ipc2581 odb` exports the board as an ODB++ product model, to a directory or a `.tgz` archive: the copper, solder mask, paste and silkscreen artwork of `pcb ipc2581 gerber`, one drill layer per plating and span, the board profile, the stackup with its dielectrics and board thickness, and the netlist for bare-board electrical test. `--layout-target board-array` writes board arrays and fabrication panels as nested steps, and `--include-auxiliary-layers` adds drawing, glue, courtyard and document layers. It writes nothing when `pcb odb validate` would report errors.

### Changed

- `pcb step export` writes silkscreen about a quarter smaller and faster to load. Shallow joints between silkscreen strokes become sharp corners where those stay within KiCad's 5 µm maximum error of the round joint, and the silkscreen and solder mask faces of each side share one plane and one surface model.
- `pcb step export` without `--include-pads`, `--include-tracks` or `--include-zones` makes the board body the board's full manufactured thickness, outer copper and solder mask included, where KiCad's body leaves both out. Silkscreen, solder mask and component models move out to the new surfaces. Exports with copper keep KiCad's layout.

### Fixed

- `pcb open` reports an error when the KiCad editor it launched exits unsuccessfully, such as a KiCad build that macOS refuses to run, instead of treating it as a normal close. Open in KiCad then shows the failure; edits still get their final sync.
- `pcb open` and `pcb layout` no longer fail after a finished sync when releasing the sandbox lock fails, such as during a brief sandbox platform outage. They warn instead; the lock expires on its own within 90 seconds.
- `pcb step export` no longer adds near-full arcs or stray discs to the solder mask where mask openings meet or run along curved `Edge.Cuts` edges. Such mask faces reached off the board and gave CAD tools unbounded extents.
- `pcb step export` winds every solder mask face the right way round. Thin slivers bounded by short arcs, such as where a mask ring meets a round pad, could come out inside out and fail OCCT's shape check, and their mask openings could leave stray mask behind.
- `pcb gltf export` keeps the flat faces of STEP models flat-shaded beside small fillets, such as on chip resistor and capacitor terminals. Simplification gave those faces the fillets' normals, which lit them with streaks of glare. Cached models are tessellated again once.
- `pcb step export` writes each back silkscreen and solder mask face boundary as a connected path, every edge ending where the next begins, as STEP requires. Their edges ran the opposite way to the loop.

## [0.4.110] - 2026-12-04

### Changed

- `pcb open` on a sandbox `.kicad_pcb` or `.kicad_sch` syncs the same KiCad files as a `.kicad_pro`: the sheets, board, libraries, and 3D models under its folder. Pcbnew now gets project-local footprint libraries and models in subfolders. Unrelated files beside a board, such as notes, are no longer downloaded.
- Recovery sessions saved by pcb 0.4.108 or earlier report a sync conflict for edited files instead of overwriting the sandbox; reconcile them from the local recovery folder.

## [0.4.109] - 2026-12-04

### Changed

- `pcb ipc board-array create --auto` places the rail artwork's printed Data Matrix and its title block as separate pieces, so a title block that does not fit beside the symbol moves to another rail with all its fields instead of dropping them.
- The rail artwork's serial blank is placed only on the left or right rail of the array as emitted, clear of the top and bottom rails that conveyors and marking stations clamp, and ahead of the graduation and coupons so its SERIAL text cell keeps its room.
- The rail artwork's brand tablet is the Diode mark alone on a 3.7 × 3.2 mm copper square, without the wordmark.
- The rail artwork's graduation keeps its outline inside the room it claims, so no piece sits closer than the 0.35 mm rail clearance to another.
- `pcb gltf export` groups copper by layer and adds per-vertex `_NET_ID` attributes to copper, pads, and vias. The root node’s `extras.pcb` manifest is now `pcb-scene/2` and includes stackup metadata and board and footprint bounds.
- `pcb ipc board-array create --copper-balance` measures interior honeycomb cells directly and reuses unchanged sections of the perimeter when pruning narrow pockets.

### Fixed

- Copper balancing checks each rim contact for thin necks and opens undersized pockets at rounded wall ends, in shallow rim notches, and along extended stretches of the perimeter.
- Copper-area estimates include the round ends of wider honeycomb walls where they extend into a neighboring cell.

## [0.4.108] - 2026-12-04

### Added

- `pcb gltf export` (and `pcb-step` board loading) accepts standalone `.kicad_mod` footprints (`(footprint ...)` and legacy KiCad 5 `(module ...)`), rendering pads, drills, paste, silkscreen, and embedded or resolved 3D models without requiring `Edge.Cuts` or adding a board body unless `--synthesize-outline` is passed.
- `pcb ipc fab-drawing` draws a `fab-panel create` fabrication panel as a fab panel: the stock with its margins, layer stack, and every assembly panel outlined, numbered, typed, and placed, then each assembly-panel design's own board, drill, array, and tooling sheets, with fiducial and tooling tags numbered per array.
- Castellated holes, plated holes a board outline cuts through, are tagged `CastellatedDrill` in drill files and called out on fabrication drawings' board outlines and drill tables.
- `pcb ipc board-array create --auto` docks a framed SERIAL cell to each side's serial blank, its value left blank for the serial number as human-readable text and declared on the marking layer in a `Set` tagged `diode.marking_area="serial_text"`. The serial blank is placed before the Morse bar; when the cell does not fit, the blank is placed without it.

### Changed

- `pcb release` names the board step of its IPC-2581 file after the board (`Porter`) instead of the layout file (`layout`), and writes the release version where KiCad left the BOM revision as `${PCB_VERSION}`, so fabrication drawings, board arrays, and fab panels made from a release carry its name and version.
- Fabrication-panel Gerber exports have one profile: `Fab_Panel_Outline.gm1` now carries the cutouts formerly in `Board_Cutouts.gm1`, and `Assembly_Panel_Outlines.gm1` is an `ArrayDrawing` instead of a second `Profile`, so `pcb gerber render` and CAM no longer take the assembly panels for openings.
- Every HTTPS connection from `pcb` and `pcbc` offers the post-quantum hybrid key exchange X25519MLKEM768 first, falling back to X25519, P-256, and P-384 for servers without it. TLS now uses the `aws-lc-rs` crypto provider instead of `ring`.
- `pcb layout` syncs by editing the KiCad board file directly instead of driving KiCad's Python API: a sync is deterministic, writes the board once and only on change, and no longer needs KiCad's Python. Boards are read and written in the KiCad 10 format. `kicad-cli` runs only to upgrade a board from an older KiCad, to convert a module layout older than KiCad 9, or to embed a newly used font; library footprints of any KiCad version are read without it. `layout.log` lists the operations applied; `snapshot.layout.json` is no longer written.
- `pcb layout --check` also asks the sync what it would change, and warns (`layout.sync.pending`) when the netlists compare equal but a sync would still edit the layout.

### Fixed

- `io(NotConnected(), optional=True)` declares an io that stays not connected when omitted, instead of failing with "requires a Net or interface type, got Net".
- The `io()` `default=` deprecation warning has kind `deprecated.io_default`, so `-S` suppresses it, and `pcb fix` rewrites `io(Net, default=NotConnected())` to `io(NotConnected())`.
- `pcb layout` clears the net of a pad the netlist no longer connects, which `pcb layout --check` reported after every sync.
- Two instances of a module that brings its own layout no longer land on each other's routing and zones.
- `pcb layout` keeps one group per module. When a board has several groups named as one module, which older syncs left and KiCad's Duplicate makes, the fullest stays and takes what the others hold; before, the groups traded members and the board was left with half-empty ones.
- `pcb layout` leaves a footprint in a group the designer made inside its module's group, instead of taking it back out.
- `pcb layout` puts the group of a module that is inside a module with one child into the nearest group around it, and removes every duplicate footprint and group of what left the netlist in one sync instead of one per sync.

## [0.4.107] - 2026-11-30

### Added

- `pcb ipc board-array create --auto` declares each side's serial blank on a `DOCUMENT` layer (`Board_Array_Marking_Top`, `Board_Array_Marking_Bottom`) in a `Set` tagged `diode.marking_area="serial_data_matrix"`, with the symbol (`ecc200_12x36`) and module size it is sized for, so marking tooling can find it.

### Changed

- `pcb build` is over 2x faster.
- `pcb layout` and `pcb import` parse, patch, format, and write KiCad files faster.
- Duplicate child names in a module (`module.duplicate_child_name`) are an error instead of a warning.
- `pcb ipc gerber` and `pcb gerber normalize`/`compare` warn about source geometry a layer cannot carry.
- `pcb-ir`: the imported IPC-2581 design is `dialects::ipc::Design` and its physical view is `dialects::physical`; Step-graph artwork and board-array fabrication profiles moved in from `pcb-ipc2581-tools`; the `mask` dialect is removed in favour of `artwork::compose_layer_image`.

### Fixed

- `pcb apply schematic` no longer adds scalar sheet pins for ports a bus-alias sheet pin already carries.
- `pcb layout` no longer warns `layout.sync.stale_footprint` for unchanged embedded 3D models saved by KiCad 9.
- `pcb ipc gerber` numbers copper layers and blind/buried drill spans by the stackup, not declaration order.
- `pcb ipc cpl` takes population from the BOM the design references, so variant BOMs that disagree no longer fail.
- `pcb ipc interposer` handles nested or rotated packing Steps and no longer drills mouse-bite perforations.
- `pcb ipc dfm` reports a feature's Set number as it is in its own Step.
- IPC-2581 rendering keeps butt and square caps on strokes wider than their arc, and PNG output skips zero-width strokes.
- IPC-2581 import warns about holes and slots on layers that cannot image them, skipped user-primitive text, and StepRepeats on non-panel Steps.

## [0.4.106] - 2026-11-29

### Added

- `pcb fmt` accepts multiple file and directory paths.
- `pcb ipc board-array create --auto` draws frame rail artwork (Diode mark, Data Matrix, title block, labels, and coupons); pass `--no-rail-art` to omit it.

### Changed

- `pcb ipc` copper balancing emits a dark-only hexagonal line web instead of perforated solid planes with negative voids.
- Missing BOM part info (`bom.unspecified`, `bom.underspecified`) warns in `pcb build`, `pcb bom`, `pcb layout`, and the LSP, while remaining an error in `pcb publish` and release checks.
- `pcb publish --check` runs in place instead of copying the workspace into `/tmp`, and `pcb publish` evaluates Zener once instead of twice.
- Updated `starlark-rust` to latest upstream for faster evaluation and lower peak memory.

### Fixed

- `pcb apply schematic` keeps sheet pins in sync with module interfaces, places new parts on their module's primary page, stops stacking redundant global labels on sheet-pin nets, and reports `unchanged` on byte-identical outputs.
- `pcb layout` preserves pad UUIDs on footprint updates when same-number pads share a center.
- Starlark LSP go-to-definition and completion edits use UTF-16 columns, fixing positions on lines with non-ASCII characters (e.g., `10kΩ`).
- `builtin.add_component_modifier()` accepts callbacks typed as `Component`.
- Nix builds bundle embedded `pcbc` assets.

## [0.4.105] - 2026-11-23

### Added

- DFM `stackup_template` includes its build: `board_thickness_mm`, `outer_copper_oz`, `inner_copper_oz`.

### Fixed

- DFM picks a stackup template only from a build the PDK's board-thickness rule allows for the board. The JLCPCB PDK drops 11 builds that rule rejects.

## [0.4.104] - 2026-11-23

### Added

- DFM reports name the PDK stackup template the fab builds the board on, as `stackup_template`: the closest to its dielectric gaps, including when a `PROPOSED` stackup matches none. The JLCPCB PDK's templates carry JLCPCB's order `code` and `lamination_fee` flag, refreshed from JLCPCB.
- `advanced` DFM PDK (`pcb dfm --pdk advanced`) for 1-8 layer, 1 oz, through-hole boards that a fine-line fab prices without a manual quote: 0.091 mm copper spacing, 0.074 mm via rings, 6 mil plated holes, 4 mil traces and an 8.5 aspect ratio.

### Fixed

- `pcb ipc info` reports `outer_copper_nominal_oz` and `inner_copper_nominal_oz` only when every layer names that standard weight, as DFM judges each layer. A 30 µm and a 29 µm inner layer no longer report 1 oz.

## [0.4.103] - 2026-11-19

### Changed

- `pcb bom` sends the signed-in user's token and the workspace named in `pcb.toml`, so workspace members also see their workspace's own stock. It still works without signing in.
- `pcb bom` shows the selected source in its table and labels workspace-owned stock `Diode (Reserve)` in table and JSON output, distinct from shared `Diode` stock. Alternative stock counts keep these inventory pools separate.
- `Component()` errors when `mpn` or `manufacturer` is not a string, instead of silently ignoring it.

### Fixed

- Gerber X2 attribute values escape `#`, `&`, `[` and `]` as `\uXXXX`, so net and component names containing them stay readable to CAM systems.
- Gerber filled regions sit on a 1 µm grid, so CAM systems that read coordinates at a coarser resolution (such as ODB++/Genesis at 2.5 nm) no longer see self-intersecting polygons and refuse to import plane layers. Region edges can sit up to 0.5 µm from the traces and pads they meet.
- stdlib `TestPoint` Keystone variants carry their Keystone Electronics part (5005–5009 by color), so boards that use them build instead of failing with missing part information.
- When the API rejects a saved login's refresh token, `pcb` removes the login and asks you to run `pcb auth login`, instead of resending the dead token on every command.
- `pcb layout` writes each netclass impedance target to the `.kicad_pro` as a KiCad tuning profile of the netclass's name, assigned to it, so KiCad and the layout viewer show it. A class with both targets gets the differential one. `pcb import` reads the targets back into the generated `NetClass`.
- `pcb ipc2581 dfm check` measures a hole or slot drilled through several lands of one pad instead of reporting its rules as not evaluated.
- `pcb ipc2581 assembly` links a hole to the termination of its own padstack, and no longer warns `ambiguous_hole_termination` when the terminations it overlaps are one pad.

## [0.4.102] - 2026-11-13

### Changed

- `pcb step export` writes smaller files and is faster on boards with large models.
- JLCPCB and standard DFM PDKs: PTH-to-PTH drill spacing warns below 0.45 mm, fails below 0.40 mm.
- JLCPCB DFM PDK: PTH-to-copper clearance warns below 0.35 mm (outer) / 0.30 mm (inner), fails below 0.24 mm.
- `pcb layout` syncs solder mask clearance and minimum width from the `.zen`, overwriting KiCad values.
- `pcb ipc2581 gerber` tags board array tab perforations as `MechanicalDrill,Breakout`.

### Fixed

- `pcb layout` and `pcb import` store solder mask settings in the `.kicad_pcb` instead of the `.kicad_pro`.
- `pcb ipc2581 dfm check` checks board array tab perforations as mouse bites, so default tab arrays pass. Recreate existing arrays.

## [0.4.101] - 2026-11-11

### Fixed

- `pcb build` and `pcb publish --check` no longer keep every symbol of each KiCad symbol library they load parsed in memory, which ran a large workspace out of memory. A full-workspace check of a registry with 1,920 boards now peaks at 610 MiB instead of 3.9 GiB.

## [0.4.100] - 2026-11-09

### Fixed

- `pcb layout` takes the new embedded 3D model when a footprint's FPID (version) changes, even when the model keeps its STEP filename, instead of keeping the old model on the new footprint. A sync that would give a footprint keeping its board copy a different model under the same filename now fails and names both footprints, and a footprint that keeps its board copy while its library model changed gets a warning.
- `pcb bom` and `pcb ipc2581 bom` read supplier prices as `amountMicros`, the API's current money format, so BOMs get offers, stock, and prices again.
- `pcb bom` and `pcb ipc2581 bom` fail with an error when availability cannot be fetched, instead of printing a BOM without sourcing data and exiting 0. Pass `--offline` for a BOM without sourcing data.

## [0.4.99] - 2026-11-09

### Changed

- `pcb import` accepts a project directory, such as an extracted zip, and writes into an existing board repository's own board instead of beside it.

### Fixed

- `pcb import` rejects layout-only KiCad projects (a board but no schematic) with an error that says so, instead of reporting a missing top-level schematic.
- DFM dielectric gaps apply only to `SPECIFIED` stackups.
- DFM measures netless copper touching one net as that net's copper.
- `pcb layout` reaches a fixed point in one sync: a second sync no longer adds text thickness to new footprint fields or reorders board properties, the stackup, or the title block.
- `pcb import` keeps the source's predefined track and via sizes, even when it has none, instead of adding the stdlib defaults.
- `pcb import` keeps each part's source MPN, manufacturer, designator, and BOM membership, so imported boards build without `bom.unspecified` and layout sync no longer renumbers footprints.
- `pcb import` accepts a sheet file used by several sheet instances. The instances share one module and keep their reference designators; the persistent schematic gives each instance its own copy of the sheet.

## [0.4.98] - 2026-11-07

### Fixed

- `json.encode` and `Board()` configs nested more than 32 levels deep now fail with an error instead of crashing.
- `pcb import` reads the MPN from Altium's `Manufacturer Part` symbol field.
- `pcb build --netlist` and the LSP's `zener/evaluate` return the netlist even when the build has errors; the build still fails.
- The JLCPCB DFM PDK fails odd copper layer counts with `profile.support.even_copper_layers`; a 5-layer board no longer passes for want of a stackup template.
- DFM judges the copper of unpopulated parts with no net, and text touching one net, under the warning-level `.text` rules.
- DFM judges a plated hole of at most 0.5 mm that only drills `SURFACE` pin pads as a via.

## [0.4.97] - 2026-11-01

### Fixed

- Linux builds no longer fail every `Board()` with "nested too deeply to serialize to JSON".

## [0.4.96] - 2026-11-01

### Added

- DFM PDK profiles list the blind and buried spans they drill with `support.drill_spans`.
- `pcb import --skip-drc` skips KiCad DRC and schematic/PCB parity checks of the source board.
- The JLCPCB DFM PDK accepts 2.5–4.5 mm boards from 12 layers and recommends a 0.45 mm NPTH annular ring.

### Changed

- Board arrays default to tabs; use `--v-score` for V-cuts.
- DFM reports isolated `TEXT` copper under warning-level `.text` width and clearance rules.
- DFM stackup template mismatches fail only `SPECIFIED` stackups.
- DFM copper-width findings name their consequence: severed connection, narrowed conductor or lost detail.
- `str()` of a float prints the shortest decimal that round-trips, e.g. `str(12e-12 / 5)` is `2.4000000000000003e-12`.
- `pcb quote --route global`: Diode now assembles every order in the US; quote `global-us` or `us`. BOM matching still covers US and global offers.

### Fixed

- `pcb import` keeps power symbols with real references, such as a PWR_FLAG named `FLG1`, schematic-only instead of failing its consistency check.
- `pcb import` rejects KiCad nightly schematics and boards before running KiCad, naming the file, its version, and the supported versions.
- A failed `pcb import` restores the output directory instead of leaving partial output.
- DFM recognizes NPTH lands anchored off the hole.
- DFM hole clearance honours `NetShort` ties for vias inside the tied pad.
- Crystal, TVS, and Zener SPICE models pass their parameters as physical values, so netlists read `Cp=2.4p` and `FREQ=16meg` instead of float strings.

## [0.4.95] - 2026-10-29

### Changed

- The JLCPCB DFM PDK warns instead of failing on near-minimum via spacing, outer PTH clearance, and 2 oz PTH rings.

### Fixed

- DFM no longer flags NPTH mounting lands, castellation lands at the board edge, or `NetShort`-tied copper at vias and PTHs.
- DFM stops on flex designs when the PDK has no flex profile, instead of applying rigid FR-4 limits.

## [0.4.94] - 2026-10-28

### Added

- The JLCPCB DFM PDK flags stackups whose dielectric gaps match no JLCPCB stackup template for their build.
- `pcb ipc info` reports castellated edges and JLCPCB's castellation rules.

### Fixed

- Correct JLCPCB DFM annular-ring and copper-clearance rules; make inferred hole-spacing limits advisory.
- `pcb ipc board-array create --mouse-bite` falls back to corner tabs and explains when no tab fits.
- `pcb ipc board-array create` refuses V-scores on castellated boards and keeps mouse-bite holes 1 mm from edge plating.

### Changed

- The `standard` DFM PDK tightens weaker limits to the most relaxed JLCPCB 1 oz values, retaining stronger Diode limits.

## [0.4.93] - 2026-10-25

### Added

- `pcb publish --check --netlist-dir <DIR>` writes the JSON netlist of each built `.zen` file to `<DIR>/<path>.json`.

### Fixed

- `load()`, `File()`, and `Path()` can no longer read files outside the workspace, its stdlib, and resolved dependencies through absolute paths, `package://` or `@stdlib` paths, or symlinks.

## [0.4.92] - 2026-10-22

### Changed

- `pcb quote` defaults to `--route global-us` (global bare boards, assembled by Diode in the US), matching Diode's order dialog.
- IPC-2581 import no longer turns polygon chord runs into arcs.

## [0.4.91] - 2026-10-20

### Changed

- The `standard` DFM PDK allows only green and black soldermask.
- RGB and hex soldermask colours map to a colour only within strict bounds; anything else is unrecognized and fails a soldermask colour rule. `pcb ipc info` drops the per-side `approximate` flag.
- IPC-2581 import draws runs of polygon chords that follow one circle as that circle's arc, so the arcs KiCad flattens into micrometre chords flatten again at the accuracy each consumer needs. `pcb ipc2581 dfm check` on a 10.9 MB eight-layer board drops from 29 to about 6 CPU-seconds, most of which went to measuring four routed slots of 1,580 chords each. Findings that depended on chord-scale geometry change: on that board, about 50 copper feature-width findings 5 µm wide beside its routed slots no longer appear, and a few sites move along their feature.

## [0.4.90] - 2026-10-20

### Added

- `pcb ipc info` JSON reports the top and bottom soldermask colours separately.
- `pcb ipc info` JSON reports `drills.via_profiles`: via counts by hole and outer pad diameter.

## [0.4.89] - 2026-10-20

### Added

- `pcb quote <board>.zen` quotes fabrication and assembly of a board's current layout without publishing a release.

### Fixed

- `pcb sim` runs ngspice until the simulation finishes instead of killing it after 5 seconds. Save-time simulation in the LSP keeps the 5-second limit and now reports it in the diagnostic.

## [0.4.88] - 2026-10-19

### Fixed

- Board-array copper balancing no longer stalls on routed (mouse-bite) panels: disk offsets ignore the nanometre vertex clusters overlays leave, which each turned into a full-radius spike. An A4 mouse-bite panel of a 90 × 62 mm board drops from 153 s and 3.6 GB to under 6 s and 0.4 GB, and every board array balances in less memory.

## [0.4.87] - 2026-10-18

### Changed

- `pcb ipc2581 board-array plan` recommends A3 only when no smaller sheet fits the board.

## [0.4.86] - 2026-10-17

### Added

- DFM PDKs can check copper weight, board thickness, surface finish, soldermask colour, and board size.
- `pcb dfm --pdk jlc` selects the JLCPCB profile that fits the board's copper weight, including a new 2 oz profile.
- `pcb ipc info --format json` reports nominal copper weights and a named soldermask colour.
- DFM fails a layout that has no board outline, under every PDK.
- `pcb gerber render` takes a directory or zip of Gerber, drill and job files and renders the finished board, top and bottom or one `--side`, as `pcb ipc2581 render` does.
- `pcb ipc2581 board-array create --auto` tries A3 (297 × 420 mm) after A4, and `--sheet a3` selects it. Board arrays may now be up to 420 mm per side.

### Fixed

- `pcb ipc2581 edit bom` indexes BOM items once instead of scanning the document for every selection; an 858-line BOM on a 64 MB file drops from 8.7 s to 1.6 s.
- Gerber export tiles balance copper without overlaying the whole panel frame for every 64 cells; a mouse-bite array's Gerbers export in about half the time, byte for byte the same.
- `pcb ipc2581 board-array create --mouse-bite` no longer runs out of memory while it balances copper. Each gap-regularization trim after the first reopens only the area near its cut and removes sub-tolerance boundary noise, so the boundary no longer grows from trim to trim and no artifact gaps cause more trims.

## [0.4.85] - 2026-10-15

### Added

- `pcb ipc2581 board-array plan` reports the grid, board count, and utilization of each automatic sheet (A7 to A4). With `--quantity` and an optional `--moq`, it also reports the arrays, boards, and surplus each sheet orders, and recommends the sheet that orders the least array area. `--format json` gives the same data to a planner.

### Changed

- `pcb new board` vendors every DiodeHub dependency (`code.diode.computer/**`), not only the Diode registry, so boards that use a workspace registry still build offline.

## [0.4.84] - 2026-10-15

## [0.4.83] - 2026-10-15

### Added

- `pcb-ir` `ContourSet::area_bounds` bounds the area of the source a region was prepared from, using its recorded uncertainty. Combined with the existing booleans, it bounds the paste area that a set of flattened disks covers or spills.
- `pcb-ir` `ContourSet::intersection_and_difference` returns exactly `intersection` and `difference` of the same operands from one overlay, about 1.8 times faster than the two calls when splitting copper by mask openings.
- `pcb-ir` `ContourSet::side_of` tells whether a region lies wholly inside or wholly outside a `PreparedRegion`, without a boolean.
- `pcb-ir` `AssemblyView::lands` gives the surviving copper lands, as `PhysicalView::lands` does.

### Changed

- `pcb-ir` erodes curved regions about 400 times faster: a 112-vertex rounded pad erodes in about 50 µs instead of 20–30 ms. Disk dilation at fine accuracy budgets, such as 0.5 mm at 0.25 µm, no longer fails the budget.
- DFM measures routed slot widths and copper feature widths faster. A slot whose width cannot be measured makes only the slot width rule incomplete; other slot rules keep their findings.

### Fixed

- `pcb gltf export --synthesize-outline` exports an empty board as an empty scene instead of failing.
- STEP and GLB solder mask no longer bulges past a board edge whose corners happen to lie on one circle, such as a chamfered top: straight runs are refitted as arcs only when their chords stay within 0.02 mm of the arc.
- Custom pads keep the holes their primitives enclose, so an outlined logo is no longer filled solid in copper, mask and paste, and their `gr_curve` primitives are drawn.
- Curves drawn on silkscreen, mask, paste and copper layers are stroked open, without a stroke joining their ends.

## [0.4.82] - 2026-10-14

### Added

- `pcb gltf export --synthesize-outline` reads a standalone `.kicad_mod` footprint.
- `pcb-ir` `ImportedDesign::assembly_view` derives the assembly facts of `physical_view` without mask or hole protection, about 2.5 times faster on large boards.
- `pcb-ir` `AssemblyView::paste_regions` gives the paste of each board side as disjoint connected regions. Each region lists its source paste islands and links to one pad, with its population. `PhysicalTermination::pad` joins the terminations of one pin, and the terminations of exactly stacked lands such as USB-C A1 and B12, into one pad.

### Changed

- Unused via land detection no longer fails on errors in paste, mask or hole-protection artwork, and runs about 25% faster.
- The IPC-2581 assembly report links paste that matches no pin, such as exposed-pad paste windows, to the termination it overlaps.

### Fixed

- `board-array create` honors a board's non-zero Datum.
- `pcb gltf export` draws paste drawn as graphics or text on `F.Paste` and `B.Paste`.
- `pcb step export` and `pcb gltf export` leave vias off unused copper layers as KiCad does.
- `pcb gltf export` names the nets of boards before KiCad 10 instead of numbering them, and keeps a KiCad 10 net named `0`.
- `pcb gltf export` no longer cuts off copper or silkscreen when it synthesizes a missing `Edge.Cuts` outline.
- `pcb import` keeps a symbol pin that has no footprint pad, as KiCad does, and warns instead of failing.
- A `# suppress:` comment on a `Component()` call also suppresses its KiCad symbol findings.

## [0.4.81] - 2026-10-13

### Changed

- `pcb rectify` is built into `pcbc`; the separate `pcb-rectify` binary is gone.

### Fixed

- Schematic reconciliation keeps an empty KiCad field hidden when it fills a hidden netlist value such as a datasheet URL.
- `pcb step export` and `pcb gltf export` draw silkscreen text with every glyph of KiCad's stroke font, CJK included, instead of `?` past U+26FF.
- `pcb step export` and `pcb gltf export` expand silkscreen text variables as KiCad does, including nested names such as `${U${ROW}:VALUE}` and the `\${` escape.
- Footprint validation rejects embedded file data without its closing `|`, which KiCad cannot load.
- `pcb step export` and `pcb gltf export` draw padstack pads with each copper layer's own shape, such as a smaller inner-layer pad, instead of the front shape on every layer.

## [0.4.80] - 2026-10-13

### Changed

- `pcb publish --check` builds the packages it would publish, unless `--no-build` is given.
- `pcb publish` no longer generates Gerbers.

## [0.4.79] - 2026-10-13

### Removed

- `pcb publish` no longer exports a VRML model (`3d/model.wrl`), and `--exclude vrml` is gone.

## [0.4.78] - 2026-10-13

### Added

- `pcb ipc2581 edit provenance` records a production run's parties, BOM header, history attributes, and configuration properties in the IPC-2581 file; board arrays keep them and `pcb ipc2581 info --format json` reports them under `provenance`.
- The IPC-2581 parser keeps every Enterprise, Person, and Role attribute, HistoryRecord `lifecyclePhase`, `externalConfigurationEntryPoint` and ChangeRecs, and `Property@name`.
- `pcb publish --check` lists each publish wave's `pcb.toml` edits and tags.

### Changed

- `pcb publish --check` reads local tags only and makes no Git writes.
- `pcb publish` fails when `vendor/` is not synced.
- The DFM report database documents its tables and columns in SQL comments that `sqlite3 report.dfm .schema` shows: units, coordinate frames, and the keys of its JSON columns.

## [0.4.77] - 2026-10-13

### Added

- `pcb gltf export` reads VRML (`.wrl`) models and keeps non-uniform model scales.
- `pcb gltf export` and `pcb step export` read models that are not embedded only from `--project-models`, `--model-var NAME=DIR` and `--model-dir DIR`.
- `--coverage FILE` lists every model as rendered, hidden, filtered, absent, unsupported or failed; `--require-complete` fails if any are missing.
- `pcb gltf export` embeds a scene manifest in the GLB: footprint identity, DNP and mount metadata, nets, stackup, and the instance that draws each model.
- `pcb gltf export` draws solder paste, bores vias through the body and mask, and trims copper to the board outline, as KiCad's VRML export does.
- `pcb gltf export --synthesize-outline` gives a board without a usable Edge.Cuts a body; `--proxy-missing-models` and `--footprint-only` draw boxes for footprints; `--include-inner-copper` exports inner copper.

### Changed

- `pcb step export` opens the solder mask for pads that sit only on mask or paste layers, and draws graphics on copper layers as copper, as KiCad does.
- Parse KiCad files about 1.5x faster.

### Fixed

- When a git fetch fails over both HTTPS and SSH, pcb reports both errors, HTTPS first, instead of only the SSH one.

## [0.4.76] - 2026-10-12

## [0.4.75] - 2026-10-12

### Added

- `pcb gltf export` writes a GLB of a KiCad board without kicad-cli.

### Changed

- DFM reports are SQLite `.dfm` files, opened with `pcb open`; `pcb dfm` prints a JSON summary. DFM waivers and `pcb dfm --open` are gone.
- `.kicad_sch` files match KiCad 10's output, so KiCad saves no longer rewrite them. The first `pcb apply` rewrites existing sheets once.
- New KiCad projects are named after the board instead of `layout`; `pcb migrate` renames existing ones.
- `pcb apply` keeps Footprint, Value and Datasheet in sync between schematic and board.
- `pcb apply schematic` grows new sheets up to A0.
- Symbol libraries are validated as KiCad loads them.
- `DiffPair(impedance=...)` applies without an `io()` boundary.
- `moved()` is deprecated.
- `pcb import` rejects projects with more than one top-level sheet.
- `pcb publish` checks BOM offers only with `--bump`.
- `pcb publish --check` prints JSON for boards and workspaces; `layoutChecked` is gone.
- `pcb search` is gone; search the registry through the Diode API MCP endpoints.

### Fixed

- `pcb import` handles more KiCad projects, including Altium conversions, symbols excluded from the board, and embedded 3D models.
- `pcb import --force` no longer deletes a KiCad project inside its output.
- `no_connect` pins and no-connect markers behave as in KiCad.
- `pcb apply schematic` reads KiCad 10 project bus aliases.
- `pcb step export` reads `(at x y unlocked)` text and no longer clips silkscreen and mask.
- Board releases block on repeated `sch` warnings.
- `pcb add` no longer fails with "Content hash mismatch".

## [0.4.74] - 2026-10-09

### Changed

- Speed up schematic loading and reconciliation.
- `pcb import` writes the KiCad project to `eda/`, matching `pcb new board`.
- `pcb publish` no longer writes `bom/design_bom.json` or accepts `--exclude bom`; BOMs no longer fall back to the KiCad schematic.
- `pcb publish` builds only the packages it publishes.
- `pcb publish` generates Gerbers from IPC-2581 and no longer writes `cpl.csv`.
- Remove `[patch] stdlib` support; pcb always uses the toolchain stdlib.

### Fixed

- Release source bundles skip git-ignored files.
- `pcb publish --check` removes its temporary staging directory when interrupted or terminated.
- DFM checks no longer exhaust memory on some boards with large copper pours.
- `pcb import` handles copied sheet files, scalar-named bus ports, and footprint names with `.` or `+`.
- `pcb layout` keeps board footprint fields when it replaces a footprint.

## [0.4.73] - 2026-10-07

### Added

- `pcb ipc bom --format jlc` writes a JLC BOM CSV from hydrated IPC-2581.
- `pcb ipc gerber` writes a Gerber job file alongside the manufacturing files.
- `pcb inspect` prints metadata from local KiCad symbol libraries.

### Changed

- `pcb ipc gerber` exports assembly, fabrication, glue, courtyard and document layers only with `--include-auxiliary-layers`.
- Inner copper Gerbers use `.g1`, `.g2`, … extensions.
- `pcb publish` no longer generates ODB++, assembly PDF, STEP, IPC HTML or drill maps.
- Remove `pcb component search` and `pcb component download`; use `pcb search`.

### Fixed

- Gerber export keeps copper pads intact across plated slots.
- Mask and silkscreen text drawn as filled outlines no longer disappears from IPC exports.
- Drill exports match KiCad's blind and buried via attributes.
- `pcb import` binds multi-unit components whose units span several sheets.
- `pcb import` keeps the source board's format version in extracted footprints, so KiCad 10 loads their zone fills.

## [0.4.72] - 2026-10-06

### Fixed

- `pcb layout --check` and `pcb publish --check` report unrouted connections at KiCad's severity and fail on unsuppressed errors.

### Removed

- Stop checking KiCad custom rules before DRC. KiCad builds with the upstream fix fail on a `.kicad_dru` that does not compile; older builds ignore it silently.

## [0.4.71] - 2026-10-05

### Changed

- `pcb new board` uses `eda` as the shared layout and schematic directory.
- `pcb bom` and component search pricing fetch US and Global offers in one compressed BOM match request instead of two.

### Fixed

- `pcb apply schematic` removes obsolete generated module sheets, child files, and retained sheet metadata while preserving live and user-organized sheets.

## [0.4.70] - 2026-10-04

### Added

- `pcb fix` fixes what `pcb build` marks as fixable: KiCad symbol problems, redundant `config()` names and redundant prelude loads.

### Changed

- `pcb publish` updates stale workspace dependency versions in every package it publishes.

### Fixed

- Stop warning about every `condition`, `layer` and `assertion` in KiCad custom rules.
- Report KiCad custom rules with a malformed `condition` or a repeated `layer` before running DRC.

## [0.4.69] - 2026-10-04

### Added

- `pcb ipc fab-drawing` draws the fabrication drawing of a board or a board array as a PDF.
- `pcb build` checks the KiCad symbols of workspace components.

### Changed

- `pcb` now auto-updates to the newest `pcbc` release within the workspace's `pcb-version` lane.
- Gerber export merges draws that continue in a straight line.

### Fixed

- Fix `.matches()` string comparisons for `Length` and `Mass`.
- Report invalid KiCad custom rules before running DRC.
- Fix KiCad 10 native pin-stack parsing.
- Recognize symbol pins hidden with `(hide yes)`.
- `pcb embed-step` replaces a footprint's existing 3D models instead of leaving stale references and embedded files behind.
- `pcb embed-step` writes a footprint KiCad can load when the STEP filename has spaces or parentheses.
- Stop `pcb dfm` from reporting false narrow copper where same-net fills abut.

## [0.4.68] - 2026-10-02

### Changed

- `pcb search` is keyword-only; a multi-word query with no match for every word falls back to matching any word.

### Removed

- `pcb search` no longer shows per-index scores, and `-f json` no longer emits `scoring`.
- Remove the interactive `pcb search` TUI; `pcb search` now requires a query.
- Remove the `kicad:components` search mode from `pcb search`.

## [0.4.67] - 2026-10-02

### Added

- Add `pcb auth endpoint` to print the resolved API URL without authenticating.
- Open `.kicad_sch` files with `pcb open`, including remote sandbox editing with nested-sheet sync and recovery.

### Changed

- `pcb layout`, `pcb build`, `pcb sim`, `pcb publish`, and the LSP no longer write BOM-matched MPNs or datasheets into the design; generic parts keep their authored value.
- `pcb bom` always fetches live availability; `pcb bom --offline` prints the BOM without it.
- `[workspace.bom] strict` is ignored; BOM matching is always exact.
- `pcb migrate` removes the obsolete `[workspace.bom]` table.
- `pcb publish` metadata no longer records `bom.strict`.
- `pcb bom -f json` no longer emits `availability.no_match`; an unknown part is `"match": "MATCH_FAILED"`.

### Fixed

- Restore Global availability in `pcb bom` and `pcb search`.

## [0.4.66] - 2026-10-02

### Changed

- Speed up KiCad schematic reconciliation by reusing placed symbol pins and managed symbol UUIDs.

### Fixed

- Keep connectivity repairs available for partially placed multi-unit symbols, and parse their pin definitions once per repair plan.

## [0.4.65] - 2026-10-01

### Added

- Add `pcb ipc2581 cpl --format jlc` for JLCPCB placement files.
- Warn in DFM and `pcb ipc2581 cpl` when bottom-side rotations from KiCad 9.0.8–9.0.9 or 10.0.0–10.0.4 IPC-2581 files were corrected.
- Add `--dnp` and `--populate` to `pcb ipc2581 assembly`, and `--report` to start from an earlier assembly report of the current schema version instead of the IPC-2581.

### Changed

- Export STEP assemblies as AP214 instead of AP242 for broader CAD importer compatibility.
- Assembly reports are now schema v5, with a `paste_islands` count on each component.
- Cut the memory and time of IPC-2581 edits such as `pcb ipc2581 edit population` on large boards.

### Fixed

- Keep KiCad symbol instance references consistent during schematic apply, including repairing stale annotations after component renumbering.
- Fix bottom-side component rotations in IPC-2581 files written by KiCad 9.0.8–9.0.9 and 10.0.0–10.0.4.
- Keep populated `DOCUMENT` BOM parts in `pcb ipc2581 cpl`, and report their population in `pcb ipc2581 info`.

## [0.4.64] - 2026-09-30

### Changed

- Speed up IPC-2581 Gerber export of copper-balanced panels by clipping nearby lattice tiles in batches.

### Fixed

- Speed up DFM copper-width checks on large boards by constraining finite contacts before checking nearby walls.
- Fix DiodeHub pushes larger than 1 MiB failing with HTTP 401 on Git 2.46–2.53.
- Captured `Path()` values now resolve inside component modifiers; `..` cannot escape `@stdlib` or package paths.
- Fix opening a stdlib file in the editor writing a `.pcb` directory into the toolchain.

## [0.4.63] - 2026-09-30

### Added

- Add `pcb list -m -json [<package>[@<version>]]` to print the local source directory of the stdlib, workspace packages, dependencies, or any registry package.
- Add `pcb ipc edit remove-unused-via-lands` to explicitly remove isolated interior through-via lands from board, board-array, and fab-panel IPC-2581 files while preserving drills and endpoint lands.

### Changed

- Change `pcb ipc2581 edit population` to take `--dnp` and `--populate` deltas that leave every other designator as is.
- Workspaces link to the toolchain stdlib instead of copying it into `.pcb/stdlib`.
- Speed up `pcb ipc2581 dfm check` on boards with many copper clearance or annular ring findings.
- Speed up fetching packages that are not cached yet.
- Remove `pcb doc`; use `pcb list -m -json <package>` and read the source directly.

### Fixed

- Speed up isolated via-land cleanup by reusing spatial indexes and limiting clearance searches to possible contacts.
- Write compact DFM report JSON so formatting does not consume the 128 MiB report budget.
- Shrink DFM reports by about a quarter without changing their format.
- Fix `pcb ipc dfm check` reporting corners and small steps on copper edges as sub-minimum widths.
- Stop `pcb ipc dfm check` from reporting false narrow copper where abutting pour fills meet along a diagonal.
- Shrink the shared package source clone of the Diode registry from about 2 GB to about 20 MB.
- Fix intermittent empty `git command failed` errors while fetching packages.

## [0.4.62] - 2026-09-29

### Added

- Add `pcb ipc2581 edit population --dnp <REFDES,...>` to override which BOM designators are populated.
- Interpret KiCad schematic bus connectivity, including vectors, groups, aliases, and hierarchical buses, while preserving buses during `pcb apply`.

### Changed

- Lower the JLCPCB DFM soldermask-web limit to 0.10 mm and report shortfalls as warnings rather than errors.
- Report bottom-side rotations from `pcb ipc2581 cpl` in KiCad's position-file convention, matching release CPLs.
- Import KiCad designs as persistent schematics, preserving native drawings and PCB layouts while treating source parity mismatches as advisory.

### Fixed

- Shrink copper-balanced array and fab-panel Gerbers by sharing lattice-cell apertures, including clipped boundary cells.
- Export STEP connector subassemblies with explicit product occurrences for better CAD reader placement compatibility.
- Correct STEP wall boundary orientation so shared edges traverse oppositely across board, drill, and machined-hole faces.
- Stop adding mouse-bite tabs for parts of a board outline that no set of tabs can hold.

## [0.4.61] - 2026-09-27

### Added

- Report incomplete assembly data in the standard DFM check.

### Changed

- `pcb bom` totals exclude DNP rows.

### Fixed

- Read IPC-2581 files from older KiCad versions that repeat stackup sequence numbers or write empty text features.

## [0.4.60] - 2026-09-25

### Added

- Include ordered copper and dielectric stackup layers in `pcb ipc2581 info --format json`.

### Changed

- `board-array create --mouse-bite` panelizes a board its tabs cannot hold within the deflection limit, with a warning, instead of failing.
- Mouse-bite tabs may sit beside corners and closer together, so more small boards panelize.

### Fixed

- Keep mouse-bite tabs off castellated edges.
- Stop piling mouse-bite tabs onto a board when part of its outline is out of reach of every tab.

## [0.4.59] - 2026-09-24

### Added

- `pcb ipc render` draws a realistic view of the finished board, array or fab panel: top and bottom side by side, or one with `--side`.
- Add initial DFM support for IPC-2581C net-tie declarations.

### Changed

- Speed up workspace discovery, dependency resolution and `pcb info` in large workspaces.
- `pcb lsp` resolves the workspace at start-up instead of inside the first request.

## [0.4.58] - 2026-09-22

### Fixed

- Stop exporting slots and routed cutouts as copper in Gerber copper layers.
- Fix IPC-2581 import of negative planes, inline pads, donuts, thermals, imprecise arcs and MD5 trailers.
- Fix donut, scaled and slot-cut fiducials, and square holes drilled round.
- Fix DFM false positives on stacked vias and array tooling holes.
- Reject mouse-bite board margins too small for the routed slot, and keep rail fiducials off V-score lines.
- Fix `pcb ipc warp` overstating bow about 20×.
- Fix Gerber macro rotation, non-round line ends and attribute escaping.

### Changed

- DFM checks each board of an array once; reports use schema v2 with a `frames` table.
- Fail the DFM verdict when a required rule cannot be evaluated.
- Speed up Gerber export, DFM, rendering, copper balancing and array generation.
- Shrink board-array SVGs over 100×.
- Grade copper-balance fill more evenly.
- `pcb ipc warp` supports single boards and no longer reports twist.
- Report malformed IPC-2581 attribute values as errors.

## [0.4.57] - 2026-09-21

### Added

- Added `pcb ipc interposer --layers 4` for inner GND planes.

### Changed

- Wait while a sandbox is starting, restoring, or updating, and stop when the API says it is archived or failed.

## [0.4.56] - 2026-09-20

### Fixed

- Share renewable sandbox connections across PCB downloads and KiCad sync; stop safely on editor lease expiry or cancellation, preserving local edits.
- Fix self-touching Gerber regions and custom aperture outlines.
- Keep footprint and pad UUIDs across `pcb layout --sync-footprints` and footprint changes so KiCad DRC exclusions survive.
- Cut stroked copper under IPC-2581 cutouts and set voids.

### Changed

- Export Gerbers as dark-only artwork so copper-balanced panels load quickly in CAM software.
- Speed up Gerber export, most of all for V-scored board arrays.
- Omit redundant moves from Gerber strokes for smaller files.

## [0.4.55] - 2026-09-18

### Fixed

- Preserve colons in instance names during layout sync, keeping existing footprints in place.
- Emit spec-compliant horizontal cut-ins for Gerber region holes.

### Changed

- Split long Gerber arcs for CAM compatibility.
- Reuse LSP validation results for default-input netlist updates instead of evaluating boards twice per edit.
- Make `pcb dfm` check saved layouts without syncing; remove `--no-sync`.
- Accept `.kicad_pcb` and `.kicad_pro` inputs in `pcb dfm`.

## [0.4.54] - 2026-09-17

### Changed

- Layout sync turns on KiCad's font embedding so boards carry the outline fonts their text uses.
- Speed up `pcb dfm` up to 21x on large boards with identical results.
- Add `pcb dfm --no-sync` to check the existing layout without regenerating it.

### Added

- Draw outline-font text on STEP silkscreen and solder mask, with Liberation Sans standing in for faces the board does not embed.

### Fixed

- Stop PCB LSP evaluation memory growth and release evaluation caches between requests.
- Preserve finished-board material when routing array clearance around plated edge pads.
- Keep the exact round caps and thick arcs of thin strokes in STEP silkscreen and copper.

## [0.4.53] - 2026-09-14

### Added

- Add `--mouse-bite` to `board-array create` to route boards out with perforated tabs instead of V-scores.
- Add `--mouse-bite-placement` to `board-array create` to report where breakaway tabs would go on a board.
- Add `pcb step export` to write a STEP assembly for a KiCad board without kicad-cli.
- Draw text boxes, knockout text and dashed strokes on STEP silkscreen and solder mask.

### Changed

- Prefer `Board(path=...)`, retaining `layout_path` as a compatibility alias and rejecting empty paths. New board templates enable persistent schematics while keeping `layout_path` for older compilers.
- Speed up schematic connectivity analysis and repair planning with indexed terminal matching and verified batches of local wire cuts.
- Speed up region construction and unions on layers made of many small, locally overlapping features such as silkscreen and solder mask.
- Remove the unused `pcb-elastic` and `pcb-mechanics` crates and `pcb-ir` analysis meshing left over from the mouse-bite exploration.

### Fixed

- Apply IPC-2581 rotation before mirroring consistently so rotated bottom-side geometry and component placement exports stay aligned.
- Preserve KiCad embedded symbol cache aliases during schematic apply without dangling references or collapsing distinct definitions.
- Avoid redundant explicit net names in imported boards and sheet modules while preserving names that differ from their assigned identifiers.
- Compose IPC-2581 shapes independently with local cutouts and ordered voids, preventing artificial slits and false DFM width violations.
- Wire rotated and mirrored schematic symbol pins at KiCad's physical pin anchors.
- Report and repair missing Zener `NotConnected()` intent as native KiCad no-connect markers.
- Preserve successful BOM matches when another line needs retrying.
- Fix false missing-output errors after applying schematics.
- Accept one KiCad no-connect marker for stacked intentional-open pins, including hidden pins, while preserving physical pad identities and rejecting connected or cross-page collisions.


## [0.4.52] - 2026-09-09

### Added

- Add `pcb publish --check` to run release preflight without publishing.
- Add mesh-based elastic support selection with finite-area connections.
- Add analysis-only `board-array create --mouse-bite` outline eligibility reports.
- Support KiCad 9 schematics, saving edited pages as KiCad 10.
- Add `--accuracy-um` to set the geometry accuracy for Gerber, IPC-2581, and release output.
- Keep circles and ellipses exact in exports and rendering.
- Add reusable polygon-boundary, attachment clearance, cutter reachability, and break-removal connectivity queries to `pcb-ir`, with explicit uncertainty and model limitations.
- Add deterministic elastic support selection with explicit compliance limits, conflict constraints, exhaustive proof status, work budgets, and independent full-system response checks.
- Add standalone elastic support analysis with beam and triangular plate elements, explicit stiffness and constraints, and singular-mode diagnostics.
- Add experimental single mouse-bite tab geometry and reproducible straight/curved break coupons to `pcb-ir`; physical fracture validation remains outstanding.
- Add boundary-following clearance intervals with inward landing checks, preserving substrate geometry and reporting missing obstacle evidence.

### Changed

- Allow schematic and BOM consumers to omit the Starlark interpreter bindings.
- Preserve sheet graphics and text annotations when updating KiCad schematics.
- Add constrained region analysis meshes with boundary provenance, validated input accuracy, refinement diagnostics, and robust element-sided barycentric attachments to `pcb-ir`.
- Group `pcb bom` rows by selected offer.
- Upgrade bundled symbols to KiCad 10 format.
- Create a starter `spec.md` when scaffolding a new board repository.

### Fixed

- Run ngspice correctly when `pcb sim` is given a bare filename in the current directory.
- Reconnect all affected nets when schematic repair moves symbols out of a short.
- Refresh stale schematics when workspace symbol files change.
- Fix false DFM width violations at corners.
- Mark standard-library bare test pads and plated test holes as native KiCad test points.
- Mark standard-library fiducial pads as global fiducials in KiCad layouts.
- Preserve curves that continue after a closed subpath during polygon preparation.
- Require experimental tab anchors and witnesses to be resolved interior points of the original regions.
- Reject experimental tab perforations that overlap support or lack resolved clearance from it.
- Preserve exact arc endpoints during curve preparation to avoid numerical zero-length edges in release builds.
- Report malformed SPICE `PARAMS:` tokens instead of crashing.
- Migrate root-level `.zen` files in container workspaces.
- Exit non-zero from `pcb rectify fix` and `pcb rectify audit` when batch evaluation fails.
- Escape special characters in KiCad `Path` properties during import.
- Keep simplified geometry within the accuracy limit near sharp spikes.
- Respect `in_bom` on KiCad `extends` symbols.
- Import metric-only `0402Metric`/`0603Metric` passives as `01005`/`0201` packages.

## [0.4.51] - 2026-09-05

### Added

- Expand all nine IPC-informed DFM profiles with Diode baseline checks.
- Warn about soldermask webs below 4 mil in IPC profiles.
- Warn about slot clearance and plated-slot enclosure in standard and IPC profiles.

### Fixed

- Avoid supplier API requests during LSP evaluation.
- Keep deleted sheet instances restorable and child schematics loaded.
- Respect physical stackup order in slot cutouts, land links, and DFM checks.
- Preserve hole-to-land links after routing or copper clears.
- Fix IPC-2581 tools test compilation without default features.
- Remove phantom copper on cutout-only layers without hiding drill artwork.
- Fix false hole-clearance exemptions from shared source indices.

## [0.4.50] - 2026-09-05

### Added

- Add prepared signed-distance queries for PCBIR regions and use one boundary index across DFM.

### Fixed

- Support opaque service-account client IDs and proper OAuth Basic encoding.
- Allow off-page schematic placement and avoid existing text and graphics.

## [0.4.49] - 2026-09-04

### Added

- Support service-account authentication.

### Changed

- Default DFM to `standard` and consolidate the bundled JLCPCB PDK.

## [0.4.48] - 2026-09-04

### Added

- Open DFM reports with `pcb open` or `pcb dfm --open`.

### Changed

- Add `yellow-green` as a supported `Led` color.
- Remove `rgb` from the supported `Led` colors.
- Report the standard PDK's 4 mil soldermask-web threshold as a warning.

### Fixed

- Refresh netlist-derived symbol assembly properties during schematic reconciliation.

## [0.4.47] - 2026-09-03

### Changed

- Allow 0.5 mm plated slots (0.6 mm preferred).
- Speed up IPC-2581 DFM geometry checks.

### Fixed

- Preserve authored component constraints in release design BOMs while keeping release netlists hydrated.
- Report a sharp copper tip narrower than the minimum width when it stands alone.
- Check netless pads as isolated copper in DFM reports.
- Ignore nested `NotConnected()` interface members when creating schematic sheet ports.

## [0.4.46] - 2026-09-02

### Changed

- Speed up IPC-2581 assembly analysis by avoiding unrelated copper composition and repeated land scans.

### Fixed

- Fix IPC-2581 hole geometry and manufacturing evidence in PCBA assembly reports.

## [0.4.45] - 2026-09-02

### Changed

- Improve generated schematic placement and repair connectivity issues with minimal verified edits instead of regenerating the affected nets.

## [0.4.44] - 2026-09-02

### Added

- Expose drilled holes, termination associations, and explicit via-protection intent in PCBA assembly reports.

### Changed

- `QR` generic is now a solid silkscreen square with a 5mm, 8mm or 10mm side length

### Fixed

- Fetch remote tags before `pcb publish` determines a board version bump.
- Hide Advice-level diagnostics from `pcb publish` output while preserving warnings and errors.
- Clarified that `pcb layout --check` validates an existing layout without modifying it; the command now fails when that layout is missing.
- Reject stackups with an odd number of copper layers before generating an invalid KiCad board.
- Resolve domain-based package references with `pcb doc --package`.

## [0.4.43] - 2026-09-01

### Added

- Add canonical assembly IR and derive component placement data from it.
- Derive physical electrical terminations from exact IPC-2581 pin and padstack identities.
- Add strict profile-based DFM PDK schema v2, executable JLCPCB 1 oz profiles, and metadata-only IPC 1A-3C profiles.
- Add maximum plated-hole aspect-ratio DFM checks and make IPC 1A-3C profiles executable with opinionated partial IPC-informed baselines.
- Add circular drilled-hole-to-unrelated-copper DFM checks and extend the executable IPC 1A-3C partial baselines with opinionated IPC-informed values.
- Add drilled-feature board-edge DFM checks and extend the executable IPC 1A-3C partial baselines with opinionated IPC-informed values.
- Add a deterministic, versioned PCBA assembly report contract over canonical assembly and physical IR.
- Expose PCBA assembly reports as JSON through `pcb ipc assembly`.
- Preserve external part-library provenance and same-part MPN aliases in IPC-2581 BOM selections.
- Preserve IPC-2581 package geometry and exact board and panel profiles in assembly IR and reports.

### Changed

- Speed up DFM width and gap checks.
- Separate DFM profile support, subject selectors, limits, and named conditional cases in PDK schema v2.

### Fixed

- Keep IPC-2581 `DOCUMENT` BOM entries out of CPL exports.
- Prevent sub-resolution boundary backtracking from producing false DFM width findings.

## [0.4.42] - 2026-09-01

### Added

- Preserve IPC-2581 assembly BOM, package, pin, population, and supporting dictionary source facts in `pcb-ir` imports.

### Changed

- Use a device-style PKCE flow for `pcb auth login` so headless machines can authenticate securely.

## [0.4.41] - 2026-08-31

### Added

- Add self-contained DFM JSON reports with native geometry and PDK source.
- Add WASM APIs for IPC-2581 import, export, and DFM.

### Fixed

- Isolate KiCad CLI temp directories so concurrent ODB exports do not collide.
- Reply to unknown LSP requests with JSON-RPC `MethodNotFound` instead of leaving clients waiting.
- Preserve schematic conversion diagnostics in LSP evaluation.
- Keep the language server running when LSP request or notification parameters are malformed.
- Return JSON-compatible WASM evaluation results with JavaScript numbers and `null`.
- Include standalone board outlines in Gerber exports.
- Inherit symbol descriptions for non-generic BOM components.
- Require external power IOs to have a net symbol or hierarchical label.
- Complete the E48 and E192 standard value tables used by `e48()` and `e192()`.
- `pcb build --config` now rejects unknown root configuration keys.
- PCB commands now exit cleanly when an output pipe closes early.
- JSON configuration inputs preserve signed and unsigned 64-bit integers.
- `pcb fmt` now exits nonzero when a file fails to parse, read, or write in write, diff, and check modes.
- Keep SPICE example DC measurements after later analyses by storing them in ngspice's constant plot.

## [0.4.40] - 2026-08-28

### Fixed

- Restored the public `@stdlib/bom/helpers.zen` `match_component()` helper for user-defined BOM modifiers.

## [0.4.39] - 2026-08-28

### Changed

- Use API-only generic matching with path-independent group caching and House/Extended provenance.
- Add offline dependency resolution and BOM hydration to `pcb dfm` and `pcb lsp`.
- Refresh stale or missing BOM matches during LSP evaluation.
- Keep `pcb build` BOM hydration cache-only.
- Better error handling in launcher.
- Reference designator hints now support custom uppercase component prefixes.

## [0.4.38] - 2026-08-27

### Added

- Add `pcb dfm` for `.zen` boards.

### Changed

- Send structured pin-header parameters to the BOM matcher.
- Hydrate schematics from cached BOM matches, with online refresh for stale or missing entries.
- Added cross-platform `diode://` links that open sandbox layouts in KiCad with live sync and native recovery prompts.
- Place generated schematic net symbols outside full component geometry in deterministic wired staircases, sharing one symbol only across adjacent same-net pins and reserving the routed staircase during component packing.
- The interposer mate constellation is S13: uniform 2×3 blocks with corner mate-detect loops.
- Orient newly generated missing schematic symbols from attached net-symbol pin directions.

### Fixed

- Allow `pcb apply schematic` to connect one logical terminal to multiple physical symbol pins.

## [0.4.37] - 2026-08-26

### Added

- Add the `standard` DFM PDK with copper layer-count checks.
- `pcb apply schematic` reconciles a linked KiCad schematic with its design, planning and applying per-issue repairs; builds of linked projects report schematic-equivalence diagnostics.

### Changed

- Cache `pcb bom` matches per line with stale-data fallback.
- Make IPC DFM copper-clearance checks net-aware.
- Preserve selected BOM offer identities and datasheet URLs in PCB BOM results.

## [0.4.36] - 2026-08-25

### Added

- Added `pcb ipc interposer --ipc` to export the finished board as manufacturing IPC-2581 XML with its BOM.
- TestPoint `ict=` uses a dedicated ICT footprint whose courtyard enforces 3 mm spacing.

### Changed

- `pcb ipc2581 edit bom --selections` preserves canonical manufacturer IDs and selected supplier provenance.
- Interposer mate lands are Ø1.5 mm, sized for the fixture bed's 2.54 mm pogo blocks.
- Interposer pogo pads use the Mill-Max 806 footprint.

## [0.4.35] - 2026-08-24

### Added

- Added `pcb route --engine freerouting` to auto-route boards locally via FreeRouting.
- Added `pcb ipc interposer --route` to auto-route the interposer with FreeRouting and stitch the GND pours with vias.

### Changed

- `pcb preview` and its preview release upload path.
- `pcb vendor` remains available but is hidden from top-level command help.
- Removed deprecated v1 web-component workflows.

### Added

- `pcb publish` warns about unknown BOM parts and parts without supplier offers.

## [0.4.34] - 2026-08-21

### Added

- `pcb ipc interposer` generates the test-fixture interposer board for a board-array panel.

### Fixed

- Nested DiodeHub packages continue resolving when a speculative repository prefix is inaccessible.

## [0.4.33] - 2026-08-21

### Added

- `pcb ipc ict` lists ICT fixture contacts (components with an `Ict` BOM characteristic) as CSV.

### Fixed

- DiodeHub dependency resolution falls back to SSH when HTTPS authentication is unavailable.

## [0.4.32] - 2026-08-20

### Added

- `TestPoint` accepts an optional `ict` fixture role that is copied onto the footprint.
- `pcb ipc dfm check` validates IPC-2581 files against fabrication PDKs.

### Changed

- `pcb bom` caches API matches for ten minutes and reuses an exact stale match offline or when an online refresh fails.
- `pcb bom` sends structured parameters for resistors, capacitors, crystals, LEDs, inductors, ferrite beads, rectifiers, Zener diodes, and TVS diodes to the API matcher.
- `pcb bom` writes the API-selected compatible MPN and manufacturer into output.

### Fixed

- LSP navigation now resolves loaded symbols in the same package scope as evaluation.
- `pcb layout --sync-footprints` refreshes changed embedded 3D models even when their filenames stay the same.
- `pcb bom` again colors planner-selected parts by green, yellow, and red sourceability tiers.
- Copper balancing no longer emits sliver voids where boundary voids graze the fill boundary.
- Pads whose padstack definition is missing now render from their inline primitives.
- Drilled hole and slot diameters now honor feature placement-group scaling.

## [0.4.31] - 2026-08-18

### Added

- `pcb layout --sync-footprints` reloads footprint definitions from source.
- Fabrication panel generation can emit only the usable packing area with `--emit-usable-area`.

### Changed

- Default hole-to-hole clearance is now 0.3 mm.

### Fixed

- IPC-derived Gerbers no longer apply padstack shape offsets twice to rotated pads.
- Board-array rail fiducials now distinguish top and bottom surfaces.
- BOM generation no longer panics when truncating UTF-8 component descriptions.
- Nested modules retain group ownership for copied routing and graphics during layout synchronization.
- Distinct KiCad signal names that sanitize to the same Starlark identifier are now uniquified instead of silently merging onto one net.

## [0.4.30] - 2026-08-14

### Fixed

- Nested DiodeHub packages resolve from their owning git repository.

## [0.4.29] - 2026-08-12

### Changed

- BOM sourcing now uses the API's deterministic offer order for five-board builds.
- Board arrays place rail fiducials and tooling holes on the other rail pair when the preferred pair does not fit.
- Auto board arrays error out when rail fiducials and tooling holes cannot fit.

## [0.4.28] - 2026-08-11

### Changed

- Gerber exports emit simpler, more CAM-compatible copper geometry.
- Copper-balancing voids export as compact shared-aperture flashes.

## [0.4.27] - 2026-08-10

### Changed

- KiCad Python scripts no longer inject package-specific module paths.
- Gerber exports now use a JLCPCB-compatible subset.

### Fixed

- KiCad imports now preserve stackups with more than ten copper layers.
- Gerber X2 fabrication attributes now follow the specification.

## [0.4.26] - 2026-08-08

### Fixed

- Inner copper Gerbers now use KiCad's layer numbering (`In1_Cu`, `In2_Cu`, ...).
- Exported Gerbers declare `%TF.FilePolarity,Positive`.
- Drill tool diameters snap to 1 µm, cleaning up float dust from EDA exports, and the tool table is sorted by diameter.
- Pads with rounded or custom shapes now export as shared Gerber aperture flashes instead of repeated regions, shrinking mask and paste layers.
- Rounded-rectangle pads export as compact parameterized macro apertures, and hexagon and octagon pads as polygon apertures.
- Gerber output no longer repeats object attributes on every object.

## [0.4.25] - 2026-08-07

### Fixed

- Gerber manufacturing exports now expand panel instances for compatibility with CAM systems that do not support aperture blocks.

## [0.4.24] - 2026-08-07

### Added

- `ipc2581 warp` estimates panel bow and twist against the IPC-6012 limit, with an optional HTML report.

### Changed

- Board arrays default to copper balancing; fabrication panels default to no balancing. Both can be overridden.
- Default board configurations now keep copper at least 0.4 mm from the board edge.
- The default 1 oz board netclass now uses a 0.45 mm via diameter with a 0.20 mm drill.
- Removed `pcb layout --temp`; layouts are now always generated in their configured directory.

### Fixed

- `ipc2581 render` now draws the copper inside repeated boards on a board array or fabrication panel.

## [0.4.23] - 2026-08-05

### Added

- `fab-panel create` now automatically balances copper in the gutters between placed assembly panels.

### Changed

- Gerber exports for copper-balanced panels are much smaller.

### Fixed

- Pad shapes with padstack offsets now land at the correct position on rotated pads across all IPC-2581 outputs.

## [0.4.22] - 2026-08-04

### Changed

- `pcb doc` now renders Markdown list items as styled bullets instead of literal hyphens.
- Removed API authentication via AWS credentials.

### Fixed

- Gerber exports now include F.Fab/B.Fab drawings and preserve patterned IPC strokes.

## [0.4.21] - 2026-08-04

### Added

- Added AEC-Q200-qualified Vishay D/CRCW e3 parts as 0402 generic resistor matches through 10 MΩ.

### Changed

- `pcb auth git configure` now accepts a DiodeHub repository URL and scopes Git credentials to its exact HTTPS origin.
- Panasonic house resistor matches now use the current Panasonic Industry manufacturer name.
- The TDK MPZ house ferrite bead now uses the current TDK manufacturer name.

### Fixed

- `pcb auth` now uses the latest stable managed toolchain instead of a workspace's pinned toolchain.

## [0.4.20] - 2026-08-03

### Changed

- Strict (exact MPN) BOM matching is now the default for availability queries; opt out with `[workspace.bom] strict = false`.

## [0.4.19] - 2026-08-03

### Changed

- Legacy Registry references now prefer the canonical DiodeHub identity while remaining compatible with legacy workspace identities.
- Updated the embedded Starlark runtime to the rebased starlark-rust 0.14.2 APIs.
- Updated `pcb lsp` to the LSP 3.18 Rust protocol stack.

### Fixed

- LSP document notification errors no longer stop the language server.
- Hovering local Zener functions now shows their signatures and parameter defaults even when they have no docstring.
- `pcb layout` now keeps generated KiCad board files canonically formatted after updating board settings.
- `pcb auth git` now uses ambient Diode API authentication in managed sandboxes.
- Git dependency resolution now falls back to SSH when DiodeHub HTTPS authentication is unavailable.

## [0.4.18] - 2026-08-03

### Changed

- PCB search and new-board defaults now use the DiodeHub Registry identity.
- Board-array balancing now certifies per-layer regions and reduces density and stack imbalance with variable voids.
- Board-array creation now prints a per-layer copper-balance summary and warns when stackup data is missing.
- Board-array balancing now keeps clear of stray panel-frame copper instead of failing.

### Fixed

- Board-array creation now emits fiducials on both declared copper and solder-mask surfaces.
- Flattened IPC-2581 layer renders no longer drop stroked features such as plane-layer traces.

## [0.4.17] - 2026-07-31

### Fixed

- IPC-2581 BOM selections now fall back to an explicit reference designator when the stable Path is unavailable.

## [0.4.16] - 2026-07-31

### Added

- Added common fabrication panel sizes to `pcb ipc2581 fab-panel create`.
- Added reusable IPC board-array copper-balancing safe-region computation and clearance certification to `pcb-ir`.

### Changed

- IPC-2581 fabrication views and panels now omit non-manufacturing data.
- Split the Nix flake's `pcb` shim and `pcbc` compiler into independent package outputs.

### Fixed

- Fab panels now reserve configurable process margins.
- IPC-2581 parsing now preserves multiple feature children emitted in one `Features` block.
- Split fab-panel outlines and cutouts into separate Gerbers.

## [0.4.15] - 2026-07-29

### Added

- `pcb import` now supports standalone KiCad schematics with accurate pin mapping and library-aware footprint resolution.

### Changed

- Git authentication now leaves repository authorization to DiodeHub.

### Fixed

- Corrected house TVS ratings and clamping-voltage range matching.
- Preserved explicit SSH remotes in PCB-owned Git operations.

## [0.4.14] - 2026-07-28

### Added

- Added `pcb auth git configure` and `pcb auth git unconfigure` to manage host-specific global Git credential configuration for DiodeHub.
- PCB now authenticates its own DiodeHub Git operations without requiring global Git configuration.

### Changed

- `pcb migrate` now rewrites legacy GitHub registry references to DiodeHub.
- Dropped support for Intel Macs; macOS now requires Apple silicon.

## [0.4.13] - 2026-07-27

### Added

- Added `pcb auth git` as a Git credential helper that exchanges PCB authentication for short-lived DiodeHub Bearer credentials.
- Added `pcb ipc2581 fab-panel create` to tile up to 32 assembly panels with identical stackups into a fixed 18 by 24 inch fabrication panel.
- Added read-only `pcb component search` and `pcb component download` commands with pretty and raw JSON output.

### Changed

- Deprecated legacy component API access through `pcb search -m web:components` and the online paths of `pcb new component`.

## [0.4.12] - 2026-07-24

### Changed

- `pcb lsp` now reports its `pcbc` version, executable, client, workspace roots, and startup configuration.

### Fixed

- E-series helpers now consider the nearest value in the adjacent decade without changing exact E-series inputs.
- IPC-2581 board-array output now uses schema-valid history changes and one feature per generated geometry container.
- Prevent `textDocument/didSave` from republishing an open-buffer netlist already emitted by `textDocument/didChange`.

## [0.4.11] - 2026-07-23

### Changed

- Removed legacy LSP schematic position-write APIs.
- `pcb ipc2581 edit bom` now supports strict path-based selections; `--rules` is deprecated.

## [0.4.10] - 2026-07-23

### Added

- Added `pcb toolchain prune [--dry-run]` and `pcb toolchain repair <request>`.

### Changed

- `pcb toolchain show` is now read-only, checks for updates, and supports `--offline`.
- Toolchain install and self-update output now reports component status and failures accurately.
- Bundled `pcb-rectify` now reports its version and takes precedence over `PATH`.

### Fixed

- Avoid duplicate LSP netlist updates for unchanged state.

## [0.4.9] - 2026-07-23

### Added

- `pcb scan` supports page ranges with `--pages START-END`.

### Changed

- LSP schematic position writes support atomic updates and deletions while remaining compatible with legacy clients.

### Fixed

- `[workspace.bom] strict = true` now selects the API's strict BOM matcher instead of sending an ignored request-body field.

## [0.4.8] - 2026-07-22

### Changed

- Added a Murata model for the 0201 2.2 nF house capacitor.
- Added a 0603 2.2 µF, 50 V X5R house capacitor; upgraded the 0402 470 nF part to X7R.

## [0.4.7] - 2026-07-10

### Added

- LSP position saves accept a `baseHash` and return a text edit; evaluation results carry a `contentHash`.

### Changed

- Physical quantity types now compose with `*` and `/` from builtin fundamentals, replacing `builtin.physical_value()`.
- Physical dimensions now use five SI bases while preserving existing electrical units.

## [0.4.6] - 2026-07-08

### Changed

- `pcb scan` now uses the datasheet cache API and skips re-uploading PDFs the backend already has.
- `pcb new component` resolves symbol datasheet URLs through the datasheet cache API and keeps the URL in the symbol instead of vendoring a local PDF copy.

## [0.4.5] - 2026-07-07

### Added

- Added `pcb gerber normalize` to re-emit a Gerber layer through the pcb-ir pipeline.
- Added `pcb ipc2581 dfm` to flag features and gaps narrower than a manufacturing minimum.

### Changed

- Gerber import preserves standard-aperture flashes.
- Board array profile Gerbers emit arcs instead of tessellated segments.

### Fixed

- `pcb sync` no longer downgrades workspace dependency pins when local git tags are stale.
- Gerber regions no longer connect holes with board-length cut-in slivers.
- `pcb open` now accepts sandbox file URIs in the new `/fs/read?path=...` form emitted by Diode Registry and uses the current streamed sandbox exec API.
- Reference designators derived from instance-name hints now honor 4-digit (1000-series) numbers such as `R1000`, `R1500`, and `LED1001` instead of silently auto-renumbering them.
- `pcb doc @stdlib/...` now works from inside any workspace.

## [0.4.4] - 2026-07-03

### Added

- Added `pcb sync --check` to fail CI when hydrated `pcb.toml` manifests or vendored package versions are out of sync. The check covers the whole workspace regardless of the current directory.
- Added `DIODE_API_AUTH=none` to send Diode API requests without attaching client auth, for proxy-injected authentication.

### Changed

- `pcb sync` now applies manifest and vendor updates only after the whole workspace resolves; a resolution failure no longer leaves partially hydrated manifests.
- `pcb sync` and `pcb vendor` no longer create an empty `vendor/` directory when no packages match the vendor patterns.

### Removed

- Removed `pcb sync --offline`; use `pcb build --offline` with a synced manifest for offline reproducibility.

## [0.4.3] - 2026-06-29

### Added

- IPC-2581 mutations now create a history record when the source file does not already have one, including board array creation.
- IPC-2581 board arrays now include panelization metadata.

### Fixed

- Fixed a `pcb build` performance regression in large workspaces with many packages.
- IPC-2581 to Gerber export now emits compound region holes as local Gerber cut-ins.

## [0.4.2] - 2026-06-26

### Added

- Added IPC-2581 board array creation, viewing, and export support to `pcb ipc`.
- Added `pcb rectify check` and `pcb rectify fix`, backed by a bundled `pcb-rectify` sidecar binary, to check and patch KiCad footprint 3D model `(rotate ...)`/`(offset ...)` transforms by matching tessellated STEP geometry against the footprint's pads and holes.

### Fixed

- `pcb` toolchain resolution now only considers fully-published releases. Releases are gated on a `pcb/index/<version>` completion marker written as the final step of publishing, so the shim never resolves or downloads a release whose artifacts are still uploading.
- `NotConnected` is now an open-net constructor, not a net type.

## [0.4.1] - 2026-06-22

### Fixed

- Net kind merging now promotes empty or `NotConnected` placeholders to observed concrete kinds.
- Stdlib TVS matching now includes the `SP3022-01ETG-NM` SOD-882 peak pulse power rating.
- `pcb build` now rejects relative imports into undeclared nested workspace packages and asks users to run `pcb sync`.

## [0.4.0] - 2026-06-17

### Fixed

- Net aliases used inside `io()` interface templates no longer unregister the original net name.
- Child net-symbol position overrides (`# pcb:sch <child>.<NET>.<idx>`) are no longer dropped when the net is renamed across the module boundary.
- Package content hashes ignore generated `pcb.sum` files.
- Read/evaluation paths now require hydrated manifests and never mutate dependency state.
- `pcb info` reports cache dependencies using stable `.pcb/cache` paths.
- Frozen eval root detection uses resolved package roots.
- Restored stdlib `Crystal` support for the `2012_2Pin` package with its bundled KiCad footprint.

### Changes

- Stdlib LEDs now use color-specific KiCad small filled symbols for single-color LEDs.
- Stdlib generic passives, diodes, crystals, ferrite beads, and test points now use KiCad small schematic symbols by default.
- Removed legacy v1/`pcb.sum` resolution, disabled `pcb update`, and dropped obsolete `--locked` read-command flags.
- `pcb migrate` removes deprecated `[workspace].members`; other commands reject it.
- `pcb sync` no longer writes stdlib-only KiCad dependency entries.
- `pcb migrate` now upgrades workspace `pcb-version` after successful latest-toolchain migrations.
- Added `[workspace.bom] strict = true` to require exact MPN matching when fetching BOM availability.
- `pcb publish` release metadata now records strict workspace BOM matching when enabled.
- Bundled selected KiCad library assets into stdlib, including embedded footprint STEP models; `@kicad-symbols` and `@kicad-footprints` now resolve to those bundled assets.
- Legacy `gitlab.com/kicad/libraries/*` manifest dependencies are ignored during resolution because stdlib carries the referenced KiCad assets.
- Updated stdlib generics to use KiCad 10.0.3 symbols and footprints, while keeping `Crystal()` compatible with KiCad 9 four-pin symbols.
- `pcb publish` now bundles only referenced KiCad split-symbol files instead of whole split-library directories.
- Added `pcb +local ...` to run the local toolchain installed by `install.sh --local`.
- `pcb +nightly ...` now caches nightly release metadata for 30 minutes.
- Removed legacy manifest and import support: `[module]`, `[packages]`, `[assets]`, and `[workspace].resolver` are rejected; legacy stdlib load paths are no longer accepted; `pcb migrate` no longer runs V1 codemods.
- Removed deprecated stdlib files and modules, including `config.zen`, `metadata.zen`, `pins.zen`, `kicad/*`, and the generic BJT, diode, MOSFET, standoff, and terminal-block modules.
- Removed deprecated stdlib API shims, including `Properties()`, `Schematics()`, `config_unit()`, `config_properties()`, `*Range` unit aliases, legacy `NetTie` inputs, and legacy resistor, capacitor, ferrite, and inductor inputs.
- Removed deprecated language shims, including `config(convert=...)`, bare `add_property(...)`, `NET=` net casts, module DNP properties, automatic component property key capitalization, legacy `Component(properties={...})` sourcing/DNP keys, and legacy net moved aliases.
- Regular nets now require explicit or assignment-inferred unique names; unnamed or duplicate regular nets fail evaluation.
- `NotConnected` nets are now source-unnamed; explicit names are ignored with a warning and downstream tools assign connection-derived names as needed.
- Added KiCad 10 jumper-pin support.

## [0.3.93] - 2026-06-12

### Changed

- Remote sandbox sync now uses octet-stream writes, refreshes auth during sessions, and keeps recoverable local KiCad session files when sync exits unexpectedly.

## [0.3.92] - 2026-06-09

### Changed

- `pcb publish` package mode now includes board manifests.

## [0.3.91] - 2026-06-08

### Changed

- Added a `No match (unknown part)` type to the `pcb bom` availability legend and summary.

## [0.3.90] - 2026-06-04

### Added

- Added ESR-aware stdlib crystal matching, 24 MHz house parts, and lower-ESR ECS 2520 options.

### Fixed

- `pcb publish` now rehydrates V2 package dependency manifests when publishing dependents of newly tagged workspace packages.

## [0.3.89] - 2026-06-03

### Added

- Render IPC-2581 artwork layers in stackup order, plus non-stackup layer SVGs, in the HTML export through the shared IR geometry pipeline.

### Fixed

- Reduced cache-index SQLite connection churn during `pcb sync` to avoid intermittent crashes.
- Fixed the Nix flake build and exposed both `pcb` and `pcbc`.

## [0.3.88] - 2026-06-02

### Added

- `pcb build` now accepts multiple explicit `.zen` file paths from the same workspace.
- Added `pcb list -m -u` and `pcb list -m -versions` for read-only V2 dependency update discovery.

### Fixed

- `pcb new board` and fresh `pcb import` output no longer create obsolete `pcb.sum` files.

## [0.3.87] - 2026-05-29

### Changed

- Batched IPC/Gerber polygon boolean operations for much faster real-board geometry processing.

### Fixed

- `pcb open` now ignores diagnostics when evaluation still produces usable output.
- `pcb build` now syncs workspace-vendored dependencies before evaluating hydrated MVS v2 projects.
- `pcb publish` V2 source bundles now validate offline without requiring KiCad assets in `.pcb/cache`.
- V2 workspaces now derive KiCad footprint library names from resolved stdlib dependencies.

## [0.3.86] - 2026-05-28

### Added

- Added a 48 V Vishay SMBJ DO-214AA unidirectional TVS house part.
- Added `install.sh --local` to build and install local `pcb` and `pcbc` binaries side-by-side for development.

### Changed

- `config()` now rejects Starlark `record()` types as module input types.
- Lowered the default board-config minimum silkscreen text height from 0.8 mm to 0.6 mm.
- Removed the hidden `pcb package` subcommand.
- `pcb update` now rejects hydrated V2 dependency manifests and points users to `pcb add -u`.
- Workspaces with `pcb-version = "0.4"` or newer now always use MVS v2 dependency resolution.
- `pcb migrate` now hydrates V2 dependency manifests and removes obsolete `pcb.sum` lockfiles.
- Workspace package discovery is now implicit; use `[workspace].exclude` to prune paths.
- Updated the embedded Starlark runtime integration to the current starlark-rust APIs.

### Fixed

- Removed stale KiCad board items that reference layers deleted by layout stackup sync.
- `pcb add -u` now works when the workspace root is also a package directory.
- Use hydrated MVS v2 dependency resolution consistently across CLI, LSP, docs, and WASM evaluation.

## [0.3.85] - 2026-05-21

### Added

- Added Würth Elektronik WE-PMFI 1210 power inductors to stdlib house BOM matching.


## [0.3.84] - 2026-05-21

### Added

- Added remote sandbox URI support for `pcb open` and `pcb layout`.
- Added `pcb open` support for local and remote `.kicad_pcb` files.
- Added a `pcbc` compiler/toolchain binary alongside `pcb` so releases can publish versioned toolchain artifacts.
- Added a rustup-style `pcb` shim crate that selects, installs, and executes the separate versioned `pcbc` toolchain crate from the workspace `pcb-version` lane or a `+<toolchain>` CLI override.
- Added `pcb +nightly ...` and scheduled `pcbc` nightly publishing from the head of `main`.

### Changed

- Treat empty legacy `Component()` sourcing values as missing.
- Error for BOM components without part data unless house matching supports them.

## [0.3.83] - 2026-05-19

### Changed

- Standalone `pcb` releases now use the Diode CDN for faster, less exciting downloads and update checks.

## [0.3.82] - 2026-05-19

### Added

- Added `pcb ipc2581 render` for processed IPC-2581 layer output to SVG, PNG, and terminal graphics, including board outline overlays.
- Added `pcb ipc2581 outline` to export the IPC-2581 board profile as a KiCad-importable DXF.
- Added `pcb ipc2581 gerber` to export IPC-2581 fabrication layers as Gerber X2 files through a canonical artwork pipeline.
- Added initial `gerberx2` crate and `pcb gerber render` SVG/PNG/terminal previews.
- Added `pcb build --diagnostics <path>` to write structured JSON diagnostics for all evaluated root files.
- Added `pcb layout -f json` and `pcb layout --no-sync` for machine-readable layout output and existing-layout discovery.

### Changed

- Added diagnostic kinds for more toolchain diagnostics, including duplicate child names.
- Deprecated legacy `properties=` and sourcing kwargs on `Component()`/`Module()`; use typed kwargs (`dnp`, `skip_bom`, `skip_pos`, `type`, `description`, `part=Part(...)`).
- Deprecated the bare `add_property(...)` global in favor of `builtin.add_property(...)`.
- `pcb new board <name> <repo-url>` now creates a board repository directly, replacing the separate `pcb new workspace` flow.
- `pcb import` now writes directly into a board repository root instead of creating `boards/<name>/` under a workspace.
- Board release uploads now derive the Diode workspace name from the first path segment of `[workspace].repository`, with `[workspace].name` available as an override.
- `pcb layout` now deletes stale copied synced footprints.
- Deprecated stdlib generic modules `generics/TerminalBlock.zen` and `generics/Standoff.zen`, and removed generic BOM matching for standoffs.
- Removed the hidden `pcb build --board-config` JSON output option.

### Fixed

- Fixed remote package imports from non-GitHub/non-GitLab hosts such as `code.diode.computer`.
- Fixed auto-dependency discovery warnings caused by non-import strings that only looked like remote URLs.
- Fixed stdlib LPDDR4 channel impedance defaults to use 40 Ω single-ended and 80 Ω differential routing targets.

## [0.3.81] - 2026-05-11

### Changed

- Explicitly loading prelude-provided stdlib identifiers now emits a warning encouraging use of the @stdlib prelude.
- `pcb self update` now prints release notes between the old and new versions.
- `pcb doc` is now only for package documentation.
- Removed embedded `docs/pages`, embedded changelog rendering, `pcb doc spec`, `pcb doc --install`, and `pcb doc --list`.

### Fixed

- `pcb publish` now tolerates layouts missing release text variables from older `pcb layout` runs by adding them during staging.

## [0.3.80] - 2026-05-11

### Added

- Added stdlib BOM matching for Murata 0201 2.2nF capacitors.
- Added an LPDDR4 channel interface to stdlib.
- Added scoped multi-registry search for registry-backed `pcb search`.
- Builds now validate file-backed KiCad footprint S-expressions and embedded model checksums before layout generation.
- `pcb info -f json` now includes the full transitive external dependency closure using package metadata aligned with workspace packages.
- Added stdlib BOM matching for 0603 and 0805 Würth Elektronik WE-PMI and WE-PMCI power inductors.
- Added stdlib BOM matching for Panasonic ERJ-1GJF and ERJ-1GNF 0201 resistors.

### Changed

- `pcb layout` now initializes release text variables in KiCad project and board files, using `d10d3c0` as the placeholder git hash.
- Embedded STEP writers now use KiCad's current MMH3 checksums instead of legacy SHA-256 checksums.
- `pcb embed-step` is now shown in CLI help.

### Fixed

- Improved `pcb publish` workspace resolution.
- `pcb publish` no longer loads and rewrites boards with KiCad Python just to update release text variables, avoiding headless KiCad failures.
- Fixed 4-digit resistor R-notation for generic BOM matching of sub-10Ω E96 values.
- MVS v2 layout generation now keeps cache-backed footprint library paths workspace-relative.

## [0.3.79] - 2026-05-08

### Added

- Added simpler version footprint and separate QR to stdlib.

### Fixed

- MVS v2 offline builds now load dependency manifests from `vendor/` before falling back to the package cache.

## [0.3.78] - 2026-05-07

### Fixed

- `pcb layout` now embeds footprint-relative 3D models.
- `pcb layout --check` and board publish now use a semantic managed-footprint/connectivity check instead of byte-comparing shadow-synced KiCad files.
- Schematic position parsing for hierarchical labels representing interface nets now works correctly.

## [0.3.77] - 2026-05-07

### Changed

- Capacitor voltage-rating warnings now compare explicit ratings against the connected net voltage difference instead of the inferred 1.5x rounded requirement.
- Hydrated MVS v2 builds now reuse cached loads across packages with identical package-local dependency maps.

## [0.3.76] - 2026-05-06

### Added

- Added SOD-882 TVS diodes with capacitance-based BOM matching.

### Changed

- Capacitors now warn when explicit voltage ratings are below the inferred 1.5x rounded net-voltage requirement.

### Fixed

- KiCad CLI discovery now checks `PATH` before platform fallbacks.
- `pcb search` now refreshes stale local registry and KiCad indexes before non-interactive searches.
- `pcb layout` no longer fails when KiCad groups contain generated tuning-pattern items.
- Capacitor auto voltage ratings now round the 1.5x net-voltage requirement up to common capacitor voltage tiers.

## [0.3.75] - 2026-05-02

### Added

- Added API authentication via AWS credentials.

## [0.3.74] - 2026-04-30

### Added

- Added experimental MVS v2 dependency resolution via `pcb sync` / `pcb add`.

## [0.3.73] - 2026-04-27

### Changed

- Generated component `.zen` files now declare pins as flat top-level `io(Net)` assignments instead of a `Pins = struct(...)` block.
- Component datasheets now prefer `Part` metadata before component-level datasheets, with KiCad symbol datasheets as the final fallback.

## [0.3.72] - 2026-04-27

### Added

- `pcb layout`, `pcb simulate`, and `pcb test` now support repeatable `--config KEY=VALUE` overrides.
- `pcb-version` now requires `major.minor`; auto-deps bumps older workspace minors forward and newer-required minors error out.
- `pcb info -f json` now includes package entrypoints and top-level KiCad symbol names.

### Changed

- Removed `pcb info --tree`; it was not reliable and will be added back later when the dependency-tree semantics are more robust.
- Removed the hidden `pcb mcp` command and deleted the `pcb-mcp` / `rquickjs` integration from the workspace.
- Board releases no longer generate GLB model files.
- ODB++ release exports now use precision 4.
- `pcb info` now computes package dirty status from git metadata more efficiently.

### Fixed

- `pcb doc --package <url>` now prefers matching local workspace members for bare package URLs.
- `pcb doc` now supports `changelog[@latest|@unreleased|@<version>]`.
- Suppressed `binding.rebind` warnings for repeated `_` discard targets in top-level assignments.
- Warn when a BOM-included non-generic component is missing part information.

## [0.3.71] - 2026-04-20

### Added

- Extended house Schottky and TVS BOM ladders with additional higher-voltage entries.

### Fixed

- Avoid collisions in generated footprint library names.

### Added

- `pcb fmt` now supports `--include=kicad-sym|all` to format `.kicad_sym` files during directory walks.

## [0.3.70] - 2026-04-17

### Fixed

- Unresolvable inherited KiCad symbol datasheet paths are now dropped silently instead of emitting build warnings.

## [0.3.69] - 2026-04-17

### Fixed

- Fixed `io` prelude handling for `generics/Rectifier.zen` and `generics/Zener.zen`.
- Generated component .zen files now omit KiCad `no_connect` pins from `io()` and `Component(..., pins=...)`.

## [0.3.68] - 2026-04-17

### Migration Guide

Prefer template-first `io(template)` over `io(type, default=...)`. `default=` for `io()` remains source-compatible for now, but it is deprecated and now emits a warning.

Before:

```python
VDD = io(Power, default=Power("VDD", voltage="3.3V"))
GND = io(Ground, default=Ground("GND"))
```

After:

```python
VDD = io(Power("VDD", voltage="3.3V"))
GND = io(Ground("GND"))
```

Example warning:

```text
Warning: io() parameter `default` is deprecated; prefer template-first `io(template)` instead
    ╭─[ /Users/akhilles/src/diode/registry/reference/TCA9517Ax/TCA9517Ax.zen:46:6 ]
 46 │EN = io("EN", Net, optional=True, default=Net(VCC_A))
    │                             ╰──────────────────────── io() parameter `default` is deprecated; prefer template-first `io(template)` instead
```

Omit explicit connections for `pin.no_connect` pins. If a pin is marked `no_connect`, leave it out of `pins` and `Component()` will wire `NotConnected()` automatically.

Before:

```python
NC = io("NC", Net)

Component(
    name="J1",
    ...,
    pins={"A": A, "B": B, "NC": NC},
)
```

After:

```python
Component(
    name="J1",
    ...,
    pins={"A": A, "B": B},
)
```

Example warning:

```text
Warning: Pin 'NC' on component '1-2199119-3' is marked no_connect but was explicitly connected to Net net 'NC'; omit it from `pins` and Component() will wire NotConnected() automatically
    ╭─[ /Users/akhilles/src/dioderobot/demo/components/TE_Connectivity/1M2199119M3/1M2199119M3.zen:38:8 ]
 38 │    NC=io("NC", Net),
    │             ╰─────── Pin 'NC' on component '1-2199119-3' is marked no_connect but was explicitly connected to Net net 'NC'; omit it from `pins` and Component() will wire NotConnected() automatically
```

Avoid rebinding the same top-level name in a module. If you need to derive a final wiring choice, bind it to a new name instead of overwriting the original `io()` or intermediate value.

Before:

```python
RT = io("RT", Net)

if rt_value == "GND":
    RT = GND
elif rt_value == "VCC":
    RT = VCC
```

After:

```python
RT = io("RT", Net)

if rt_value == "GND":
    rt_pin = GND
elif rt_value == "VCC":
    rt_pin = VCC
else:
    rt_pin = RT
```

Example warning:

```text
Warning: Rebinding 'CURR_FDBK1_OPAMP_MINUS' in the same scope
    ╭─[ /Users/akhilles/src/dioderobot/demo/boards/DM0001/src/ShuntSense.zen:43:1 ]
 43 │CURR_FDBK1_OPAMP_MINUS = GND
    │           ╰─────────── Rebinding 'CURR_FDBK1_OPAMP_MINUS' in the same scope
```

Use `Power()` or `Ground()` for `io()`s that feed power pins instead of plain `Net`.

Before:

```python
VDD = io("VDD", Net)
GND = io("GND", Net)
```

After:

```python
VDD = io(Power())
GND = io(Ground())
```

Example warning:

```text
Warning: Pin 'VDD' on component 'LIS3DH' is a power pin but is connected to plain Net 'VDD'; consider using Power() or Ground()
    ╭─[ /Users/akhilles/src/dioderobot/demo/components/STMicroelectronics/LIS3DH/LIS3DH.zen:16:9 ]
 16 │    VDD=io("VDD", Net),
    │               ╰─────── Pin 'VDD' on component 'LIS3DH' is a power pin but is connected to plain Net 'VDD'; consider using Power() or Ground()
```

Migrate deprecated `generics/Diode.zen` usage to the more specific diode generics:

- Use `generics/Rectifier.zen` for standard and Schottky diodes, including small-signal / signaling diodes.
- Use `generics/Zener.zen` for reverse-breakdown regulation and reference diodes.
- Use `generics/Tvs.zen` for transient-voltage suppressors.

Package mapping:

```text
SMA -> DO-214AC
SMB -> DO-214AA
SMC -> DO-214AB
SOD-123 / SOD-323 / SOD-523 stay the same
```

Rectifier / Schottky:

```python
Diode(package="SMA", variant="Schottky", v_r="40V", i_f="1A", v_f="500mV", A=A, K=K)
Rectifier(package="DO-214AC", technology="Schottky", reverse_voltage="40V", forward_current="1A", forward_voltage="500mV", A=A, K=K)
```

Zener:

```python
Diode(package="SOD-123", variant="Zener", v_r="5.1V", A=A, K=K)
Zener(package="SOD-123", zener_voltage="5.1V", A=A, K=K)
```

TVS:

```python
Tvs(package="DO-214AA", direction="Unidirectional", reverse_standoff_voltage="24V", reverse_clamping_voltage="38.9V", peak_pulse_power="3000W", A=GND, K=VIN)
```

### Added

- Added `generics/Rectifier.zen` and `generics/Zener.zen` with expanded package support and house-part BOM matching coverage.
- `pcb layout` and board publish now fail early when a board was last saved by a newer KiCad major version than the one installed locally.
- `pcb build` now accept repeatable `--config key=value` for setting `config()` parameters.
- Net type physical-value fields now coerce string and scalar inputs like `io()`/`config()`.
- Unnamed `Net()`/typed nets and generated interface child nets now infer names from assignment targets when possible.
- Add `io()` direction metadata plus `input()` / `output()` sugar.
- `config()`, `io()`, `input()`, and `output()` now allow omitting the explicit name when assigned to a top-level variable.
- `config()` now supports discrete `allowed=` sets for scalar and physical-value inputs.
- Preserve KiCad symbol pin metadata and add `Component()` pin/net compatibility warnings.
- Added style advice for redundant explicit names on `io()`, `config()`, nets, and interfaces.
- Add pass-based schematic ERC plumbing and net-site `pin.no_connect` diagnostics with inline suppression support.
- `io(template)` now infers placeholder types and enforces typed-net voltage compatibility.

### Changed

- Component generation no longer automatically scans datasheets.
- Component modifiers can now override `spice_model`.
- House Murata caps now use vendor MLCC models when available.
- `voltage_within()` now accepts nets with voltage metadata or direct `Voltage` values.
- `pcb new component` and `pcb search` component imports now place datasheet artifacts under each component's `docs/` subdirectory.
- Layout sync and KiCad netlist export now normalize file- and package-based footprints to library-aware FPIDs.
- `Component()` now infers `spice_model` from symbol `Sim.*` properties.
- `Simulation()` now accepts `bom_profile=`.
- Module-scoped variable rebinding is now a warning.
- Removed the 10uF 100V 1210 stdlib house capacitor from generic matching due to severe derating.
- `Net` and `Power` now expose unset `voltage` as `None`.
- Deprecated `NET=` net casts now warn; use positional forms like `Power(other_net)`.
- Remove legacy `pcb fork` subcommands and reserve `pcb fork` for future use.

### Fixed

- LSP diagnostics now publish to the `.zen` file that owns the root diagnostic span.

## [0.3.67] - 2026-04-10

### Added

- Added workspace-scoped Diode endpoint overrides via `[workspace].endpoint`, with auth tokens stored per resolved endpoint.

### Changed

- Loading deprecated stdlib physical-unit `*Range` aliases now emits a deprecation warning pointing to the corresponding base unit type.
- Deprecated the stdlib `pins.zen` and `metadata.zen` modules.
- Deprecated the `Schematics()` helper.
- Deprecated generic modules `generics/Bjt.zen`, `generics/Diode.zen`, `generics/Mosfet.zen`, and `generics/OperationalAmplifier.zen`.
- Deprecated non-standard packages in `generics/Inductor.zen`.
- Newly added KiCad symbol properties now default to `justify left top` and `hide yes`.
- `pcb scan` now resolves local PDFs through the shared datasheet materialization cache by default, and `--output` copies the materialized Markdown and images out of that cache.
- `pcb scan` now prints both `PDF:` and `Markdown:` output paths, with local PDF scans reporting the original input PDF path and URL scans reporting the materialized cached PDF path.
- `pcb search` now merges docs full-text results for registry packages and KiCad symbols, with consistent phrase handling across indices.

### Fixed

- `pcb build --offline` now reuses selected locked pseudo-versions for rev-pinned workspace deps.
- `PhysicalValue` is now hashable in Starlark, including after freezing.
- Layout sync no longer creates empty footprint `(embedded_files)` blocks that KiCad removes on save.
- Fixed an LSP memory leak during reparsing.
- Rev-pinned dependencies now override stale lockfile-seeded pseudo-versions during resolution.

## [0.3.66] - 2026-04-06

## [0.3.65] - 2026-04-03

### Added

- Added 10uF 100V 1210 house capacitor in stdlib

### Fixed

- `pcb layout` no longer crashes when a managed component path is numeric-only, such as `1053091102`.
- `pcb build` now warns and drops invalid inherited symbol datasheet paths instead of failing the build.

## [0.3.64] - 2026-04-02

### Added

- Added support for KiCad 10.

## [0.3.63] - 2026-03-30

### Changed

- KiCad symbol is now the source of truth for component metadata (footprint, datasheet, part); generated `.zen` files are minimal wrappers.
- `Component()` inherits `skip_bom` from the KiCad symbol `in_bom` flag (inverted) when not explicitly set.
- `pcb fork add` is now blocked and points users to `pcb sandbox`; `pcb fork remove` and `pcb fork upstream` remain for existing forks.

### Added

- Warn when module `io()`s are declared but never connected to any realized ports.

### Fixed

- Stdlib `Crystal` and `MountingHole` no longer expose unused variant-specific ports.
- Untagged `branch`/`rev` dependencies now use `0.1.1-0...` pseudo-versions so they outrank plain `0.1.0` deps.

## [0.3.62] - 2026-03-27

### Fixed

- `pcb doc --package <url>` now defaults remote packages to the latest tagged version and accepts an explicit `@latest` suffix.

## [0.3.61] - 2026-03-25

### Added

- `pcb new component` now prints a `Module("...")` usage hint when it can infer a qualified URL.

### Fixed

- Auto-deps now only upgrades synced workspace member dependency versions.
- Workspace-namespace dependencies now fail locally with a clear missing-member error instead of remote fetch fallback.

## [0.3.60] - 2026-03-25

### Added

- Board publish now blocks outside CI when any `pcb.toml` uses `[patch]` or `branch`/`rev` dependencies.

### Changed

- Show `Fetching <repo>` progress while populating shared bare repos under `~/.pcb/bare`.
- Vendored remote packages now copy only canonical package files instead of whole cache directories.

### Fixed

- Git HTTPS fallback probes now run non-interactively before falling back to SSH.
- Exclude `pcb.sum` in canonical package hash
- LSP now watches `**/pcb.toml` and `**/pcb.sum` for dependency and workspace updates.
- Auto-deps now sync workspace member versions against tags reachable from the current `HEAD`, avoiding version bumps from future history on historical checkouts.

## [0.3.59] - 2026-03-23

### Added

- `pcb search` now supports `kicad:components` in both the TUI and non-interactive search.

### Changed

- Dependency materialization now archives directly from `~/.pcb/bare` for tagged and pinned dependencies.

### Fixed

- Existing partial bare repos under `~/.pcb/bare` now transparently hydrate to full clones before serving pinned local commits.

## [0.3.58] - 2026-03-21

### Added

- `Usb2TypeC` interface adapter in stdlib to connet USB2 to TypeC
- `Dvp` interface for cameras with 8, 10, 12 and 16 bit width
- `SdRam` interface for 16 bit and 32 bit

### Changed

- `pcb publish` for packages now builds before planning publish waves and aborts if the validation build dirties the repository.

### Fixed

- `pcb update` now consistently scopes nested paths to the containing package.
- Branch and `rev` dependencies now resolve the pseudo-version matching the pinned commit, avoiding flaky `pcb.sum` entries.

## [0.3.57] - 2026-03-18

### Added

- `pcb publish` now supports inferred package bumps from conventional commits with `--bump=infer`.
- `pcb publish -y` now skips the final package publish confirmation prompt.
- Include version in dependency/dependent URLs in search results (e.g. `...@1.0`).

### Changed

- All `@stdlib/kicad/` modules (`PinHeader`, `PinSocket`, `MolexPicoBlade`, `SolderWire`, `TagConnect`) now emit deprecation warnings.
- `pcb publish` now fetches remote state before preflight checks and verifies local main is in sync with the remote.
- `pcb publish` for packages now requires the `CI` environment variable to be set (use `--force` or `CI=true` to bypass).
- Skill setup and instructions now live in `pcb ai` instead of the main `pcb` CLI and MCP server.

### Fixed

- `pcb publish` now generates shorter conventional commit titles for dependency bumps.
- `pcb publish` now rolls back local tags and commits if pushing to remote fails.

## [0.3.56] - 2026-03-14

### Fixed

- Reject same-package package URLs in `Module()` and require relative paths instead of adding self-dependencies.

## [0.3.55] - 2026-03-14

### Fixed

- Stop syncing `Alternatives` and `Matcher` component metadata into KiCad footprint fields during layout sync.
- `pcb bom` now keeps MOQ-expensive offers in BOM output but marks them hard to source in table summaries instead of dropping them.

## [0.3.54] - 2026-03-12

### Added

- Hidden `pcb kq` command to inspect KiCad symbol libraries as structured JSON views (`sym`, `metadata`, `electrical`, `raw`).
- `pcb new component --component-id <id>` now installs a web-searched component non-interactively, with optional `--part-number` fallback and `--manufacturer` override/fallback.
- `[[workspace.kicad_library]]` now supports `parts = "<url>"`, materializing a virtual parts manifest for KiCad symbol repos so `@kicad-symbols/...` symbols can inherit default parts too.

### Changed

- CLI and MCP component search JSON outputs are now aligned, with cleaner payloads and per-source caps for `web:components`.

### Fixed

- `pcb publish` now shows `patch`, `minor`, and `major` bumps for boards consistently, and `major` on `0.x` now produces `1.0.0`.

## [0.3.53] - 2026-03-11

### Added

- `pcb new workspace` now creates an empty `pcb.sum`, so `pcb build --locked --offline` works immediately.
- `pcb scan` now accepts `http(s)` datasheet URLs in addition to local PDF paths and prints the resolved markdown path.
- `Part` is now in the standard library prelude. Use `Part(mpn=..., manufacturer=...)` with `Component(part=...)` for manufacturer sourcing.
- `pcb doc --install` writes embedded documentation to `~/.pcb/docs`; runs automatically on first use and after `pcb self update`.
- `Component()` now inherits default `part`, `alternatives`, and part qualifications from manifest `parts` entries matched by stable `package://` symbol URIs.

### Changed

- `Part` is now the single source of truth for component sourcing. `mpn` and `manufacturer` on `Component()` still work but `part=` is preferred.
- `pcb new` now uses subcommands (`workspace`, `board`, `package`, `component`) instead of `--workspace/--board/--package/--component` flags.
- `pcb new component [DIR]` now imports local component directories; `pcb search --dir` support was removed.
- `Net` is now defined in `@stdlib/interfaces.zen` and available via the stdlib prelude instead of being a language builtin.
- Removed deprecated backward-compatibility shims: `builtin.physical_range()`, `builtin.Voltage`/`Current`/etc. attributes, `using()`.
- `pcb scan` removed `--model` and `--json`; local PDF and URL flows now both resolve to markdown output with default processing.

### Fixed

- `match_component()` now skips non-component children such as `ElectricalCheck` instead of failing on missing `mpn`.
- `pcb update` no longer proposes updates for KiCad asset libraries (symbols, footprints, 3D models) which publish breaking changes in patch releases.
- Auto-dependency detection now resolves relative path imports that cross workspace member boundaries (e.g. `load("../../modules/Lib/Lib.zen", ...)`).
- Layout sync now applies pad assignments to all same-number KiCad pad objects in a footprint.

## [0.3.52] - 2026-03-07

### Added

- `config()` now supports `checks` parameter for validation functions, matching `io()`.
- Stdlib prelude: `Power`, `Ground`, `NotConnected`, `Layout`, and `Board` are now implicitly available in `.zen` files without explicit `load()` statements.

### Changed

- `config()` parameter `convert` is now deprecated and emits a warning.
- Bundle the standard library with `pcb` and make it available automatically in each workspace.

### Fixed

- Preserve KiCad zone priorities during `layout.sync` and bias fragment zones so overlapping fills keep the intended precedence.

## [0.3.51] - 2026-03-04

### Changed

- Bump stdlib to 0.5.11

### Added

- Added typed part metadata with `builtin.Part(...)` and `Component(part=...)`, including JSON netlist serialization and `list[Part]` support for `properties["alternatives"]`.

### Fixed

- Apply MVS-selected KiCad asset versions in resolution/materialization and sibling promotion, preventing `@kicad-*` alias failures after patch updates.
- `pcb update` now ignores prerelease dependency versions when selecting updates.

## [0.3.50] - 2026-03-02

### Changed

- Bump stdlib to 0.5.10

### Fixed

- `pcb publish` now skips tracked paths from regular manifest dependencies and correctly copies tracked asset directories, fixing release staging failures on patched/forked module layouts.

## [0.3.49] - 2026-03-02

### Changed

- Replace `[assets]` with `[[workspace.kicad_library]]` for built-in resolution of KiCad symbol, footprint, and 3D model repositories.
- Embed referenced 3D models directly into `.kicad_pcb` layout files, eliminating the need for external 3D model files at layout time.

## [0.3.48] - 2026-02-28

### Added

- `pcb simulate`: run SPICE simulations directly via ngspice with inline `set_sim_setup()`, `--netlist`/`-o -` output, workspace discovery, and LSP diagnostics on save. Errors on components missing a `SpiceModel` to prevent incomplete netlists.
- Support net names in f-strings for SPICE simulation setup (e.g. `f"V1 {VIN} {GND} AC 1"`), including dot-notation for interface nets (`{POWER.vcc}`).

### Fixed

- Normalize net and component symbol source paths to `package://...`, so emitted schematic/netlist `symbol_path` values no longer leak absolute cache paths.

## [0.3.47] - 2026-02-27

### Fixed

- Ensure `File()` footprint paths resolve to `package://...` when dependency files are read from `~/.pcb/cache`.

## [0.3.46] - 2026-02-26

### Changed

- Use zstd level 17 (was 15) when embedding STEP 3D models into KiCad footprints.
- `Path(..., allow_not_exist=True)` no longer emits missing-path warnings.
- `pcb search` component add now prefers symbol datasheets, using fallback URL scan only when needed.
- `pcb search` add-component now rewrites symbol `Manufacturer_Part_Number`/`Manufacturer_Name` metadata before generating `.zen`.

### Fixed

- Normalize netlist `package_roots` cache paths to `<workspace>/.pcb/cache` for unvendored remote dependencies (including stdlib).
- MCP `resolve_datasheet` now avoids top-level JSON Schema combinators in `inputSchema`, fixing strict MCP clients (e.g., Claude Code) that reject `oneOf` at schema root.

## [0.3.45] - 2026-02-25

### Added

- Added `pcb doc` guides for bringup, changelog, and readme conventions.
- Added MCP tool `resolve_datasheet` to produce cached `datasheet.md` + `images/` from `datasheet_url`, `pdf_path`, or `kicad_sym_path`.
- Added LSP request `pcb/resolveDatasheet`, sharing the same resolve flow as the MCP tool.

### Fixed

- Standalone `.zen` files with inline manifests now map `Board(..., layout_path=...)` to `package://workspace/...`, avoiding absolute-path leakage.
- Stackup sync now emits dielectric `(type ...)` once per grouped layer (not per `addsublayer`), preventing spurious `layout.sync` drift.

## [0.3.44] - 2026-02-20

### Added

- `Component()` now infers missing `footprint` from symbol `Footprint` (`<stem>` or KiCad `<lib>:<fp>`), reducing duplicated footprint data over `.kicad_sym`.

### Changed

- MCP external tool discovery now prefers `mcp --code-mode=false` (raw tools) and falls back to `mcp` only when needed, avoiding nested code-mode wrappers for compatible `pcb-*` backends.

### Fixed

- Reduced `layout.sync` false positives in publish/check flows by normalizing `.kicad_pro` newline writes and ignoring trailing whitespace-only drift when comparing synced layout files.
- Simplified dependency fetch/index concurrency paths and reuse a shared cache index during resolve/fetch phases to reduce open-file pressure on macOS.
- Auto-deps is now conservative and online-only: it adds remote deps only after successful materialization, skips imports already covered by existing `dependencies`/`assets`, and no longer infers missing deps from `pcb.sum`.
- Branch-based dependencies now require commit pinning for reproducibility: online resolve/update pins `branch` deps to `rev`, while `--locked`/`--offline` reject branch-only declarations.
- Fixed dotted pin-name handling by resolving port owners with longest-prefix component matching in netlist/layout/publish flows.

## [0.3.43] - 2026-02-18

### Added

- `pcb import` now imports KiCad design rules (including solder-mask/zone defaults), copies sibling `.kicad_dru`, and prints the generated board `.zen` path.
- `pcb fmt` now formats KiCad S-expression files when given explicit file paths.

### Changed

- Bump stdlib to 0.5.9
- `pcb layout --check` now runs layout sync against a shadow copy.
- Removed `--sync-board-config`; board config sync is now always enabled for layout sync (CLI, MCP `run_layout`, and `pcb_layout::process_layout`).
- Stackup/layers patching in `pcb layout` now uses structural S-expression mutation + canonical KiCad-style formatting, with unconditional patch/write.
- `pcb layout` stackup sync now also patches `general (thickness ...)` from computed stackup thickness.
- Removed MCP resource `zener-docs` (https://docs.pcb.new/llms.txt) from `pcb mcp`, with Zener docs now embedded in `pcb doc`.
- Move board-config/title-block patching to Rust; simplify Python sync; only update `.kicad_pro` netclass patterns when assignments exist.
- `pcb search` now formats generated component `.kicad_sym` and `.kicad_mod` files with the KiCad S-expression formatter.
- `pcb search` now rewrites imported symbol `property "Footprint"` to the local `lib:footprint` form (`<stem>:<stem>`), matching fp-lib-table resolution during layout sync.
- `pcb search` now fails fast unless imported `.kicad_sym` contains exactly one symbol.

### Fixed

- Standardized KiCad unnamed-pin handling: empty/placeholder names now fall back to pin numbers in both import and runtime symbol loading, fixing `Unknown pin name` errors for imported components.
- KiCad symbol variant parsing now selects one style per unit using named-pin coverage (tie: lowest style index), avoiding pin-name overrides while supporting `_N_0` symbols.

## [0.3.42] - 2026-02-13

### Changed

- `config()` physical-value coercion now accepts numeric scalars (`int`/`float`) in addition to strings, matching constructor behavior.
- `config()` now enforces required module inputs: `optional=False` emits an error diagnostic even when `default` is set; omitted `optional` infers from `default`.
- Bump stdlib to 0.5.8

### Fixed

- Fix `package://` resolution for workspace and versioned dependencies, preventing absolute path leakage from `File()`.

## [0.3.41] - 2026-02-12

### Fixed

- Harden `pcb import` passive value parsing (e.g. `1 uF`, `2,2uF`, `1uF/16V`, `10 kΩ`, `R10`) so generic R/C auto-promotion is applied consistently.

## [0.3.40] - 2026-02-12

### Added

- `load()` and `Module()` with relative paths can now cross package boundaries within a workspace, resolved through the dependency system.

### Fixed

- `pcb publish` now works when run from a board directory with a relative `.zen` path (e.g., `pcb publish DM0002.zen`).

### Changed

- Resolve `Path()` and `File()` to stable relative paths for machine-independent build artifacts. 
- Bump stdlib to 0.5.7
- `pcb import` now scaffolds a full workspace (git init, README, .gitignore) when the output directory is new, matching `pcb new --workspace`.

## [0.3.39] - 2026-02-11

### Fixed

- Layout discovery now uses only `.kicad_pro` files, ignoring extra `.kicad_pcb` files in the layout directory.

## [0.3.38] - 2026-02-11

### Added

- `pcb release` now includes `drc.json` in the release archive containing the full KiCad DRC report.
- `pcb import <project.kicad_pro> <output_dir>` to generate a Zener board from a KiCad project.

### Changed

- KiCad layout discovery no longer assumes `layout.kicad_pcb`; it now discovers a single top-level `.kicad_pro` (preferred) or `.kicad_pcb` in the layout directory and errors on ambiguity.

## [0.3.37] - 2026-02-09

### Added

- Reference designator assignment now opportunistically honors unambiguous hierarchical path hints (e.g. `foo.R22.part`).
- `pcb:sch` comments now support optional `mirror=x|y`, and netlist `instances.*.symbol_positions.*` now serializes `mirror` when set.

### Fixed

- Improved LSP file change syncing to prevent spurious diagnostics.

## [0.3.36] - 2026-02-06

### Fixed

- On layout sync, detach all items from removed KiCad groups before deleting the group to avoid `SaveBoard` crashes from stale group handles.

## [0.3.35] - 2026-02-06

### Added

- `pcb new --board` now generates `README.md` and `CHANGELOG.md` files from templates
- `pcb new --package` now generates `README.md` and `CHANGELOG.md` files from templates

### Changed

- Bump stdlib to 0.5.6
- `pcb update <path>` limits updates to a single workspace package when `<path>` points to that package directory.
- Reference designator auto-assignment now uses natural sorting of hierarchical instance names (e.g., `R2` before `R10`).
- Drop support for v1 workspaces

### Fixed

- Stabilize auto-named single-port `NotConnected()` net names (e.g., `NC_R1_P2`) to reduce layout implicit renames.
- Layout sync: explode single-pin multi-pad `NotConnected` nets into per-pad `unconnected-(...)` nets.
- Accept KiCad copper role `jumper` when importing stackups.
- IPC-2581 rev B: parse `FunctionMode` `level` attribute as numeric.
- Restoring missing KiCad groups no longer triggers fragment placement that can move existing footprints.

## [0.3.34] - 2026-02-03

### Added

- `pcb preview <path/to/board.zen>` to generate a preview link for a release.

### Changed

- Board release gerber exports now use Gerber X2 format.
- Board release drill exports now generate separate PTH/NPTH Excellon files and both PDF + GerberX2 drill maps.

### Fixed

- Restore `NotConnected` compatibility: keep normal connectivity (no per-pad net exploding), warn when it connects multiple pins, and only mark pads `no_connect` for single-pin cases.

## [0.3.33] - 2026-02-03

### Changed

- `PhysicalValue` now formats symmetric tolerances as `10k 5%` (instead of `min–max (nominal nom.)`).

## [0.3.32] - 2026-02-02

### Changed

- Unify physical value and range types (e.g. VoltageRange is just an alias to Voltage)
- Deduplicate pin names when generating component .zen file

## [0.3.31] - 2026-02-01

### Added

- `config()` now auto-converts strings to PhysicalValue/PhysicalRange types (e.g., `voltage = "3.3V"`)

### Fixed

- `io()` default values now correctly apply net type promotion (e.g., `default=NotConnected()` promotes to the expected net type)

## [0.3.30] - 2026-02-01

### Added

- Warning for unnamed nets that fall back to auto-assigned `N{id}` names
- NotConnected nets now preserve their type in schematics and can be passed to any net type parameter
- Layout sync now handles NotConnected pads correctly

### Changed

- Bump stdlib to 0.5.4

## [0.3.29] - 2026-01-26

### Changed

- `pcb publish` no longer fails on warnings in non-interactive mode (CI)

### Fixed

- `pcb publish` now correctly handles workspaces with nested packages

## [0.3.28] - 2026-01-26

### Added

- `pcb publish <path/to/board.zen>` to publish a board release

### Removed

- `pcb tag` and `pcb release` are no longer supported. Use `pcb publish <path/to/board.zen>` instead.

### Changed

- Bump stdlib to 0.5.3

## [0.3.27] - 2026-01-23

### Added

- Post-sync detection of stale `moved()` paths that weren't renamed

### Changed

- Bump stdlib to 0.5.2
- Deterministic diagnostic ordering during parallel module evaluation
- `moved()` directives are now skipped if the target path already exists in the layout
- `moved()` now requires at least one path to be a direct child (depth 1)
- `pcb publish` now uses single confirmation prompt instead of two
- `pcb release` now works for boards without a layout directory
- `pcb layout` now auto-detects implicit net renames and patches zones/vias before sync

### Removed

- Remove `board_config.json` generation from `pcb release`

### Fixed

- Validate that member packages do not have `[workspace]` sections during workspace discovery
- `pcb new --board` and `pcb new --package` no longer generate `[workspace]` sections in pcb.toml
- `pcb update` now correctly respects interactive selection for breaking changes
- `pcb release` now correctly identifies the board package when workspace root has dependencies
- `copy_dir_all` now skips hidden files/directories to prevent copying `.pcb/`, `.git/`, etc.

## [0.3.26] - 2026-01-20

### Changed

- Bump stdlib to 0.5.1
- Standardize CLI: `build`/`test`/`fmt` take optional `[PATH]`, `layout`/`bom`/`sim`/`open`/`route`/`release` require `<FILE>`

## [0.3.25] - 2026-01-19

### Added

- Add `pcb mcp eval` to execute JavaScript with MCP tools (also exposed as `execute_tools` MCP tool)
- Add `pcb run add-skill` to install the pcb skill into any git repository
- Add V2 dependency resolution support to `pcb sim` (adds `--offline` and `--locked` flags)
- Add `pcb search --mode` to specify starting mode (`registry:modules`, `registry:components`, `web:components`)
- Add availability, pricing, offers to `pcb search`, `pcb bom -f json`, MCP tools

### Changed

- `pcb layout` now displays sync diagnostics (orphaned zones/vias, moved path warnings) even without `--check`
- Zones/vias referencing deleted nets are now unassigned instead of heuristically reassigned; use `moved()` for intentional net renames
- Change `pcb search --json` to `pcb search -f json` for consistency with other commands
- Rename `pcb search` TUI modes: `registry` → `registry:modules`/`registry:components`, `new` → `web:components`

### Removed

- Remove `--add` flag from `pcb search`
- Remove unused `pcb bom --rules` flag

### Fixed

- Fix `pcb layout` group splitting regression where running layout twice would cause module groups to split into two (one with footprints, one with tracks/zones)
- Fix race condition when populating dependency cache

## [0.3.24] - 2026-01-14

### Added

- `pcb release` now generates a canonical `netlist.json` in the release staging directory

## [0.3.23] - 2026-01-13

### Added

- Add `pcb doc --changelog` to view embedded release notes
- Add `pcb doc --package <url>` for viewing docs of a Zener package
- Add `pcb doc --package <pkg> --list` to list .zen files in a package as a tree
- Add subpath filtering for `pcb doc --package` (e.g., `@stdlib/generics` filters to generics/)

### Changed

- Bump stdlib to 0.4.10
- MCP `search_registry` tool now returns workspace-relative cache paths when run inside a workspace

### Removed

- Remove stdlib hijacking from evaluator. The toolchain now relies on the pinned stdlib version instead of replacing types at runtime.

### Fixed

- Fix repeated gitignore parsing when walking multiple directories

## [0.3.22] - 2026-01-13

### Added

- Add `pcb new --workspace <name> --repo <url>` to create a new workspace
- Add `pcb new --board <name>` to create a new board in an existing workspace
- Add `pcb new --package <path>` to create a new package (e.g., `modules/my_module`)
- Add `pcb new --component` to search and add a new component via the TUI
- Add `pcb doc` command for viewing embedded Zener documentation with fuzzy search
- Add HTML export to `pcb ipc2581` command
- Add surface finish detection and color swatches to `pcb ipc2581 info` and HTML export
- Include IPC-2581 HTML export as release artifact at `manufacturing/ipc2581.html`

### Changed

- Refactor layout sync to use a groups registry (virtual DOM pattern) as source of truth instead of querying KiCad directly

### Removed

- Remove `get_zener_docs` MCP tool (use `pcb doc` CLI command instead)
- Remove `pcb search --legacy` flag and the old interactive API search. Use the default TUI-based registry search instead.
- Remove `pcb clean` command. To recover from cache issues, manually delete files in `~/.pcb`.
- Remove `fab_drawing.html` from release artifacts (replaced by IPC-2581 HTML export)
- Remove `docs/` directory from release staging output

### Fixed

- Fix `pcb layout` crash due to stale SWIG wrappers after removing empty groups
- Fix intermittent "No such file or directory" errors during package fetch caused by race conditions between concurrent `pcb` processes

## [0.3.21] - 2026-01-10

### Added

- Add v2 dependency resolution support to `pcb test`

### Changed

- Use source layout directly in release instead of separate copy
- Change extra footprint sync diagnostic from error to warning
- Show module path and FPID in layout sync diagnostics (extra_footprint, missing_footprint, fpid_mismatch)
- `pcb layout` now auto-replaces footprints when FPID changes (preserving position and nets)
- Speed up workspace discovery by pruning unrelated directories

### Fixed

- Fix `pcb layout --check` only reporting first extra footprint instead of all
- Fix inconsistent handling of invalid pcb.toml files between `pcb build` and `pcb publish`
- Fix fp-lib-table in release staging to use vendored paths instead of .pcb/cache
- Create `<workspace>/.pcb/cache` symlink pointing to `~/.pcb/cache` for stable paths

## [0.3.20] - 2026-01-09

### Added

- Add `pcb route` command for auto-routing using DeepPCB
- Detect footprint sync issues (FPID mismatch, missing/extra components) during layout

### Changed

- Skip version prompt for unpublished packages in `pcb publish` (always 0.1.0)
- Error on path dependencies that point to workspace members
- Error on pcb.toml parse failures

### Fixed

- Fix asset resolution to check vendor directory before cache
- Fix inconsistent vendoring with folder assets and subfiles
- Fix TUI package details not loading after fresh index download

## [0.3.19] - 2026-01-06

### Added

- Add `pcb fork` subcommands (`add`, `remove`, `upstream`) for local package forking
- Add TUI mode to `pcb search` for browsing registry packages

### Changed

- Bump stdlib to 0.4.9

## [0.3.18] - 2026-01-01

### Added

- Add `dirty` status to `pcb info -f json` output
- Warn on duplicate module name

### Changed

- Error on invalid type passed to `io()`
- Format the auto-generated component .zen files

[Unreleased]: https://github.com/diodeinc/pcb/compare/v0.4.123...HEAD
[0.4.123]: https://github.com/diodeinc/pcb/compare/v0.4.122...v0.4.123
[0.4.122]: https://github.com/diodeinc/pcb/compare/v0.4.121...v0.4.122
[0.4.121]: https://github.com/diodeinc/pcb/compare/v0.4.120...v0.4.121
[0.4.120]: https://github.com/diodeinc/pcb/compare/v0.4.119...v0.4.120
[0.4.119]: https://github.com/diodeinc/pcb/compare/v0.4.118...v0.4.119
[0.4.118]: https://github.com/diodeinc/pcb/compare/v0.4.117...v0.4.118
[0.4.117]: https://github.com/diodeinc/pcb/compare/v0.4.116...v0.4.117
[0.4.116]: https://github.com/diodeinc/pcb/compare/v0.4.115...v0.4.116
[0.4.115]: https://github.com/diodeinc/pcb/compare/v0.4.114...v0.4.115
[0.4.114]: https://github.com/diodeinc/pcb/compare/v0.4.113...v0.4.114
[0.4.113]: https://github.com/diodeinc/pcb/compare/v0.4.112...v0.4.113
[0.4.112]: https://github.com/diodeinc/pcb/compare/v0.4.111...v0.4.112
[0.4.111]: https://github.com/diodeinc/pcb/compare/v0.4.110...v0.4.111
[0.4.110]: https://github.com/diodeinc/pcb/compare/v0.4.109...v0.4.110
[0.4.109]: https://github.com/diodeinc/pcb/compare/v0.4.108...v0.4.109
[0.4.108]: https://github.com/diodeinc/pcb/compare/v0.4.107...v0.4.108
[0.4.107]: https://github.com/diodeinc/pcb/compare/v0.4.106...v0.4.107
[0.4.106]: https://github.com/diodeinc/pcb/compare/v0.4.105...v0.4.106
[0.4.105]: https://github.com/diodeinc/pcb/compare/v0.4.104...v0.4.105
[0.4.104]: https://github.com/diodeinc/pcb/compare/v0.4.103...v0.4.104
[0.4.103]: https://github.com/diodeinc/pcb/compare/v0.4.102...v0.4.103
[0.4.102]: https://github.com/diodeinc/pcb/compare/v0.4.101...v0.4.102
[0.4.101]: https://github.com/diodeinc/pcb/compare/v0.4.100...v0.4.101
[0.4.100]: https://github.com/diodeinc/pcb/compare/v0.4.99...v0.4.100
[0.4.99]: https://github.com/diodeinc/pcb/compare/v0.4.98...v0.4.99
[0.4.98]: https://github.com/diodeinc/pcb/compare/v0.4.97...v0.4.98
[0.4.97]: https://github.com/diodeinc/pcb/compare/v0.4.96...v0.4.97
[0.4.96]: https://github.com/diodeinc/pcb/compare/v0.4.95...v0.4.96
[0.4.95]: https://github.com/diodeinc/pcb/compare/v0.4.94...v0.4.95
[0.4.94]: https://github.com/diodeinc/pcb/compare/v0.4.93...v0.4.94
[0.4.93]: https://github.com/diodeinc/pcb/compare/v0.4.92...v0.4.93
[0.4.92]: https://github.com/diodeinc/pcb/compare/v0.4.91...v0.4.92
[0.4.91]: https://github.com/diodeinc/pcb/compare/v0.4.90...v0.4.91
[0.4.90]: https://github.com/diodeinc/pcb/compare/v0.4.89...v0.4.90
[0.4.89]: https://github.com/diodeinc/pcb/compare/v0.4.88...v0.4.89
[0.4.88]: https://github.com/diodeinc/pcb/compare/v0.4.87...v0.4.88
[0.4.87]: https://github.com/diodeinc/pcb/compare/v0.4.86...v0.4.87
[0.4.86]: https://github.com/diodeinc/pcb/compare/v0.4.85...v0.4.86
[0.4.85]: https://github.com/diodeinc/pcb/compare/v0.4.84...v0.4.85
[0.4.84]: https://github.com/diodeinc/pcb/compare/v0.4.83...v0.4.84
[0.4.83]: https://github.com/diodeinc/pcb/compare/v0.4.82...v0.4.83
[0.4.82]: https://github.com/diodeinc/pcb/compare/v0.4.81...v0.4.82
[0.4.81]: https://github.com/diodeinc/pcb/compare/v0.4.80...v0.4.81
[0.4.80]: https://github.com/diodeinc/pcb/compare/v0.4.79...v0.4.80
[0.4.79]: https://github.com/diodeinc/pcb/compare/v0.4.78...v0.4.79
[0.4.78]: https://github.com/diodeinc/pcb/compare/v0.4.77...v0.4.78
[0.4.77]: https://github.com/diodeinc/pcb/compare/v0.4.76...v0.4.77
[0.4.76]: https://github.com/diodeinc/pcb/compare/v0.4.75...v0.4.76
[0.4.75]: https://github.com/diodeinc/pcb/compare/v0.4.74...v0.4.75
[0.4.74]: https://github.com/diodeinc/pcb/compare/v0.4.73...v0.4.74
[0.4.73]: https://github.com/diodeinc/pcb/compare/v0.4.72...v0.4.73
[0.4.72]: https://github.com/diodeinc/pcb/compare/v0.4.71...v0.4.72
[0.4.71]: https://github.com/diodeinc/pcb/compare/v0.4.70...v0.4.71
[0.4.70]: https://github.com/diodeinc/pcb/compare/v0.4.69...v0.4.70
[0.4.69]: https://github.com/diodeinc/pcb/compare/v0.4.68...v0.4.69
[0.4.68]: https://github.com/diodeinc/pcb/compare/v0.4.67...v0.4.68
[0.4.67]: https://github.com/diodeinc/pcb/compare/v0.4.66...v0.4.67
[0.4.66]: https://github.com/diodeinc/pcb/compare/v0.4.65...v0.4.66
[0.4.65]: https://github.com/diodeinc/pcb/compare/v0.4.64...v0.4.65
[0.4.64]: https://github.com/diodeinc/pcb/compare/v0.4.63...v0.4.64
[0.4.63]: https://github.com/diodeinc/pcb/compare/v0.4.62...v0.4.63
[0.4.62]: https://github.com/diodeinc/pcb/compare/v0.4.61...v0.4.62
[0.4.61]: https://github.com/diodeinc/pcb/compare/v0.4.60...v0.4.61
[0.4.60]: https://github.com/diodeinc/pcb/compare/v0.4.59...v0.4.60
[0.4.59]: https://github.com/diodeinc/pcb/compare/v0.4.58...v0.4.59
[0.4.58]: https://github.com/diodeinc/pcb/compare/v0.4.57...v0.4.58
[0.4.57]: https://github.com/diodeinc/pcb/compare/v0.4.56...v0.4.57
[0.4.56]: https://github.com/diodeinc/pcb/compare/v0.4.55...v0.4.56
[0.4.55]: https://github.com/diodeinc/pcb/compare/v0.4.54...v0.4.55
[0.4.54]: https://github.com/diodeinc/pcb/compare/v0.4.53...v0.4.54
[0.4.53]: https://github.com/diodeinc/pcb/compare/v0.4.52...v0.4.53
[0.4.52]: https://github.com/diodeinc/pcb/compare/v0.4.51...v0.4.52
[0.4.51]: https://github.com/diodeinc/pcb/compare/v0.4.50...v0.4.51
[0.4.50]: https://github.com/diodeinc/pcb/compare/v0.4.49...v0.4.50
[0.4.49]: https://github.com/diodeinc/pcb/compare/v0.4.48...v0.4.49
[0.4.48]: https://github.com/diodeinc/pcb/compare/v0.4.47...v0.4.48
[0.4.47]: https://github.com/diodeinc/pcb/compare/v0.4.46...v0.4.47
[0.4.46]: https://github.com/diodeinc/pcb/compare/v0.4.45...v0.4.46
[0.4.45]: https://github.com/diodeinc/pcb/compare/v0.4.44...v0.4.45
[0.4.44]: https://github.com/diodeinc/pcb/compare/v0.4.43...v0.4.44
[0.4.43]: https://github.com/diodeinc/pcb/compare/v0.4.42...v0.4.43
[0.4.42]: https://github.com/diodeinc/pcb/compare/v0.4.41...v0.4.42
[0.4.41]: https://github.com/diodeinc/pcb/compare/v0.4.40...v0.4.41
[0.4.40]: https://github.com/diodeinc/pcb/compare/v0.4.39...v0.4.40
[0.4.39]: https://github.com/diodeinc/pcb/compare/v0.4.38...v0.4.39
[0.4.38]: https://github.com/diodeinc/pcb/compare/v0.4.37...v0.4.38
[0.4.37]: https://github.com/diodeinc/pcb/compare/v0.4.36...v0.4.37
[0.4.36]: https://github.com/diodeinc/pcb/compare/v0.4.35...v0.4.36
[0.4.35]: https://github.com/diodeinc/pcb/compare/v0.4.34...v0.4.35
[0.4.34]: https://github.com/diodeinc/pcb/compare/v0.4.33...v0.4.34
[0.4.33]: https://github.com/diodeinc/pcb/compare/v0.4.32...v0.4.33
[0.4.32]: https://github.com/diodeinc/pcb/compare/v0.4.31...v0.4.32
[0.4.31]: https://github.com/diodeinc/pcb/compare/v0.4.30...v0.4.31
[0.4.30]: https://github.com/diodeinc/pcb/compare/v0.4.29...v0.4.30
[0.4.29]: https://github.com/diodeinc/pcb/compare/v0.4.28...v0.4.29
[0.4.28]: https://github.com/diodeinc/pcb/compare/v0.4.27...v0.4.28
[0.4.27]: https://github.com/diodeinc/pcb/compare/v0.4.26...v0.4.27
[0.4.26]: https://github.com/diodeinc/pcb/compare/v0.4.25...v0.4.26
[0.4.25]: https://github.com/diodeinc/pcb/compare/v0.4.24...v0.4.25
[0.4.24]: https://github.com/diodeinc/pcb/compare/v0.4.23...v0.4.24
[0.4.23]: https://github.com/diodeinc/pcb/compare/v0.4.22...v0.4.23
[0.4.22]: https://github.com/diodeinc/pcb/compare/v0.4.21...v0.4.22
[0.4.21]: https://github.com/diodeinc/pcb/compare/v0.4.20...v0.4.21
[0.4.20]: https://github.com/diodeinc/pcb/compare/v0.4.19...v0.4.20
[0.4.19]: https://github.com/diodeinc/pcb/compare/v0.4.18...v0.4.19
[0.4.18]: https://github.com/diodeinc/pcb/compare/v0.4.17...v0.4.18
[0.4.17]: https://github.com/diodeinc/pcb/compare/v0.4.16...v0.4.17
[0.4.16]: https://github.com/diodeinc/pcb/compare/v0.4.15...v0.4.16
[0.4.15]: https://github.com/diodeinc/pcb/compare/v0.4.14...v0.4.15
[0.4.14]: https://github.com/diodeinc/pcb/compare/v0.4.13...v0.4.14
[0.4.13]: https://github.com/diodeinc/pcb/compare/v0.4.12...v0.4.13
[0.4.12]: https://github.com/diodeinc/pcb/compare/v0.4.11...v0.4.12
[0.4.11]: https://github.com/diodeinc/pcb/compare/v0.4.10...v0.4.11
[0.4.10]: https://github.com/diodeinc/pcb/compare/v0.4.9...v0.4.10
[0.4.9]: https://github.com/diodeinc/pcb/compare/v0.4.8...v0.4.9
[0.4.8]: https://github.com/diodeinc/pcb/compare/v0.4.7...v0.4.8
[0.4.7]: https://github.com/diodeinc/pcb/compare/v0.4.6...v0.4.7
[0.4.6]: https://github.com/diodeinc/pcb/compare/v0.4.5...v0.4.6
[0.4.5]: https://github.com/diodeinc/pcb/compare/v0.4.4...v0.4.5
[0.4.4]: https://github.com/diodeinc/pcb/compare/v0.4.3...v0.4.4
[0.4.3]: https://github.com/diodeinc/pcb/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/diodeinc/pcb/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/diodeinc/pcb/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/diodeinc/pcb/compare/v0.3.93...v0.4.0
[0.3.93]: https://github.com/diodeinc/pcb/compare/v0.3.92...v0.3.93
[0.3.92]: https://github.com/diodeinc/pcb/compare/v0.3.91...v0.3.92
[0.3.91]: https://github.com/diodeinc/pcb/compare/v0.3.90...v0.3.91
[0.3.90]: https://github.com/diodeinc/pcb/compare/v0.3.89...v0.3.90
[0.3.89]: https://github.com/diodeinc/pcb/compare/v0.3.88...v0.3.89
[0.3.88]: https://github.com/diodeinc/pcb/compare/v0.3.87...v0.3.88
[0.3.87]: https://github.com/diodeinc/pcb/compare/v0.3.86...v0.3.87
[0.3.86]: https://github.com/diodeinc/pcb/compare/v0.3.85...v0.3.86
[0.3.85]: https://github.com/diodeinc/pcb/compare/v0.3.84...v0.3.85
[0.3.84]: https://github.com/diodeinc/pcb/compare/v0.3.83...v0.3.84
[0.3.83]: https://github.com/diodeinc/pcb/compare/v0.3.82...v0.3.83
[0.3.82]: https://github.com/diodeinc/pcb/compare/v0.3.81...v0.3.82
[0.3.81]: https://github.com/diodeinc/pcb/compare/v0.3.80...v0.3.81
[0.3.80]: https://github.com/diodeinc/pcb/compare/v0.3.79...v0.3.80
[0.3.79]: https://github.com/diodeinc/pcb/compare/v0.3.78...v0.3.79
[0.3.78]: https://github.com/diodeinc/pcb/compare/v0.3.77...v0.3.78
[0.3.77]: https://github.com/diodeinc/pcb/compare/v0.3.76...v0.3.77
[0.3.76]: https://github.com/diodeinc/pcb/compare/v0.3.75...v0.3.76
[0.3.75]: https://github.com/diodeinc/pcb/compare/v0.3.74...v0.3.75
[0.3.74]: https://github.com/diodeinc/pcb/compare/v0.3.73...v0.3.74
[0.3.73]: https://github.com/diodeinc/pcb/compare/v0.3.72...v0.3.73
[0.3.72]: https://github.com/diodeinc/pcb/compare/v0.3.71...v0.3.72
[0.3.71]: https://github.com/diodeinc/pcb/compare/v0.3.70...v0.3.71
[0.3.70]: https://github.com/diodeinc/pcb/compare/v0.3.69...v0.3.70
[0.3.69]: https://github.com/diodeinc/pcb/compare/v0.3.68...v0.3.69
[0.3.68]: https://github.com/diodeinc/pcb/compare/v0.3.67...v0.3.68
[0.3.67]: https://github.com/diodeinc/pcb/compare/v0.3.66...v0.3.67
[0.3.66]: https://github.com/diodeinc/pcb/compare/v0.3.65...v0.3.66
[0.3.65]: https://github.com/diodeinc/pcb/compare/v0.3.64...v0.3.65
[0.3.64]: https://github.com/diodeinc/pcb/compare/v0.3.63...v0.3.64
[0.3.63]: https://github.com/diodeinc/pcb/compare/v0.3.62...v0.3.63
[0.3.62]: https://github.com/diodeinc/pcb/compare/v0.3.61...v0.3.62
[0.3.61]: https://github.com/diodeinc/pcb/compare/v0.3.60...v0.3.61
[0.3.60]: https://github.com/diodeinc/pcb/compare/v0.3.59...v0.3.60
[0.3.59]: https://github.com/diodeinc/pcb/compare/v0.3.58...v0.3.59
[0.3.58]: https://github.com/diodeinc/pcb/compare/v0.3.57...v0.3.58
[0.3.57]: https://github.com/diodeinc/pcb/compare/v0.3.56...v0.3.57
[0.3.56]: https://github.com/diodeinc/pcb/compare/v0.3.55...v0.3.56
[0.3.55]: https://github.com/diodeinc/pcb/compare/v0.3.54...v0.3.55
[0.3.54]: https://github.com/diodeinc/pcb/compare/v0.3.53...v0.3.54
[0.3.53]: https://github.com/diodeinc/pcb/compare/v0.3.52...v0.3.53
[0.3.52]: https://github.com/diodeinc/pcb/compare/v0.3.51...v0.3.52
[0.3.51]: https://github.com/diodeinc/pcb/compare/v0.3.50...v0.3.51
[0.3.50]: https://github.com/diodeinc/pcb/compare/v0.3.49...v0.3.50
[0.3.49]: https://github.com/diodeinc/pcb/compare/v0.3.48...v0.3.49
[0.3.48]: https://github.com/diodeinc/pcb/compare/v0.3.47...v0.3.48
[0.3.47]: https://github.com/diodeinc/pcb/compare/v0.3.46...v0.3.47
[0.3.46]: https://github.com/diodeinc/pcb/compare/v0.3.45...v0.3.46
[0.3.45]: https://github.com/diodeinc/pcb/compare/v0.3.44...v0.3.45
[0.3.44]: https://github.com/diodeinc/pcb/compare/v0.3.43...v0.3.44
[0.3.43]: https://github.com/diodeinc/pcb/compare/v0.3.42...v0.3.43
[0.3.42]: https://github.com/diodeinc/pcb/compare/v0.3.41...v0.3.42
[0.3.41]: https://github.com/diodeinc/pcb/compare/v0.3.40...v0.3.41
[0.3.40]: https://github.com/diodeinc/pcb/compare/v0.3.39...v0.3.40
[0.3.39]: https://github.com/diodeinc/pcb/compare/v0.3.38...v0.3.39
[0.3.38]: https://github.com/diodeinc/pcb/compare/v0.3.37...v0.3.38
[0.3.37]: https://github.com/diodeinc/pcb/compare/v0.3.36...v0.3.37
[0.3.36]: https://github.com/diodeinc/pcb/compare/v0.3.35...v0.3.36
[0.3.35]: https://github.com/diodeinc/pcb/compare/v0.3.34...v0.3.35
[0.3.34]: https://github.com/diodeinc/pcb/compare/v0.3.33...v0.3.34
[0.3.33]: https://github.com/diodeinc/pcb/compare/v0.3.32...v0.3.33
[0.3.32]: https://github.com/diodeinc/pcb/compare/v0.3.31...v0.3.32
[0.3.31]: https://github.com/diodeinc/pcb/compare/v0.3.30...v0.3.31
[0.3.30]: https://github.com/diodeinc/pcb/compare/v0.3.29...v0.3.30
[0.3.29]: https://github.com/diodeinc/pcb/compare/v0.3.28...v0.3.29
[0.3.28]: https://github.com/diodeinc/pcb/compare/v0.3.27...v0.3.28
[0.3.27]: https://github.com/diodeinc/pcb/compare/v0.3.26...v0.3.27
[0.3.26]: https://github.com/diodeinc/pcb/compare/v0.3.25...v0.3.26
[0.3.25]: https://github.com/diodeinc/pcb/compare/v0.3.24...v0.3.25
[0.3.24]: https://github.com/diodeinc/pcb/compare/v0.3.23...v0.3.24
[0.3.23]: https://github.com/diodeinc/pcb/compare/v0.3.22...v0.3.23
[0.3.22]: https://github.com/diodeinc/pcb/compare/v0.3.21...v0.3.22
[0.3.21]: https://github.com/diodeinc/pcb/compare/v0.3.20...v0.3.21
[0.3.20]: https://github.com/diodeinc/pcb/compare/v0.3.19...v0.3.20
[0.3.19]: https://github.com/diodeinc/pcb/compare/v0.3.18...v0.3.19
[0.3.18]: https://github.com/diodeinc/pcb/compare/v0.3.17...v0.3.18
