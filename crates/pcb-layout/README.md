# PCB layout synchronization

`pcb-layout` synchronizes a Zener netlist with a KiCad PCB file. The netlist
controls circuit metadata and hierarchy. The KiCad file retains user-authored
placement, routing, zones, and graphics.

Sync edits the text of the `.kicad_pcb` file, in the KiCad 10 format. It does
not use KiCad's Python API, and a sync of a KiCad 10 board with library
footprints and module layouts from KiCad 9 or 10 does not run KiCad at all.
It runs `kicad-cli`, on a temporary copy, in four cases:

- A sync places or replaces a library footprint that it cannot read as KiCad
  10 saves it: one that neither KiCad 9 or 10 nor their footprint generator
  wrote, or one from KiCad 9 that has a zone. One run saves all of them.
- A new instance of a module takes its layout from a board that an older
  KiCad than 9 saved, or from a KiCad 9 board with an item whose KiCad 10
  form sync does not know. One save upgrades each such layout.
- The board itself was saved by an older KiCad. One save upgrades it.
- The board's text names a font that the board does not embed yet. One save
  embeds it. A font that KiCad did not find stays a warning and is not tried
  again.

`sync::footprint::as_saved` holds what KiCad 10 corrects when it loads a
footprint file and what it writes differently from KiCad 9, and
`sync::fragment::from_kicad_9` the same for the nets, tracks, vias and zones
of a module layout.

## Synchronization model

The board file holds two kinds of data:

- The **view** is everything the netlist owns: which footprints and groups
  exist, and each footprint's footprint ID, reference, value, fields, DNP and
  BOM flags, and pad nets. `sync::view::get` derives it from the schematic.
- The **complement** is everything else, which belongs to the designer:
  placement, orientation, side, locks, text presentation, routing, zones, and
  graphics, and fields added in KiCad. It stays in the file and is never
  rewritten.

```text
schematic --get--> View --+
                          +--plan--> [Op] --render--> board text
board text --extract--> Board --+
```

`plan` is a pure function from the view and the parsed board to a list of
operations. `render` turns each operation into an edit of the span of the node
it changes, or an insertion where KiCad would save a new item. Everything else
passes through byte for byte. This gives the invariants:

1. After a sync, the board matches the netlist.
2. Placement and routing of entities that still exist are unchanged.
3. A board that is in sync has an empty plan and is not written.
4. The same inputs produce the same bytes, on every machine.
5. A sync that cannot finish fails while planning, before the board is written.
6. KiCad saves a synced board back unchanged.
7. A sync leaves no field that only an earlier netlist set. What the designer
   owns cannot be worked out as what the netlist lacks: a field it dropped would
   count as the designer's.

`generate_layout_in` reads the board once, applies `moved()` renames, implicit
net renames, the sync, and the board configuration (title block, stackup, design
rules) to the text in memory, and writes the file once, atomically.

## Identity and authority

| Entity | Identity | Netlist controls | KiCad controls |
|---|---|---|---|
| Footprint | Hierarchical path | Footprint ID, reference, value, DNP state, fields, pad nets | Position, orientation, layer, lock state, UUIDs, text presentation |
| Group | Hierarchical path | Name and membership of footprints and child groups | Routing and graphics in the group |
| Net | Name | Name and pad connections | Routed items on the net |

A footprint whose footprint ID changes is replaced in place. The new footprint
takes the placement, lock, fields, and UUID of the old one, and its pads take
the UUIDs of the old pads with the same number, nearest first, so KiCad DRC
exclusions keep referring to the same items.

A field comes from the netlist, the footprint library, or a person. Its UUID
says which: sync gives a field the netlist sets a UUID derived from the
footprint's and the field's name, which KiCad keeps. When the netlist drops a
field with that mark, the field has its library's value again, or goes when the
library has none. A field without the mark stays, and gets the mark if the
netlist sets it, as on a board from before there were marks. A marked field that
someone renames is theirs.

A footprint with an unchanged footprint ID keeps its board copy. Run
`pcb layout <FILE> --sync-footprints` to replace every managed footprint that
differs from its library definition.

A board stores one embedded file, such as a 3D model, per file name. New and
replaced footprints bring their library's files. When footprints have different
models with one name, the model the board already has keeps the name, and the board
holds each other one under a name with the start of its checksum, such as
`part-1a2b3c4d.step`, which its footprint refers to.

New UUIDs are derived from hierarchical paths, so they do not depend on when or
where the sync runs.

## Operations

`layout.log` lists the operations of the last sync, one per line:

| Operation | Meaning |
|---|---|
| `GR_REMOVE`, `FP_REMOVE` | A group or footprint the netlist no longer has |
| `FP_REPLACE` | A footprint replaced by its library definition |
| `FP_ADD` | A new footprint, with its pose and how it was placed |
| `LAYOUT_COPY` | Routing, zones, and graphics copied from a module layout |
| `FILE_EMBED` | An embedded file added to or replaced on the board |
| `GR_ADD`, `GR_MEMBERS` | A new group, or a change of membership |
| `FP_SET`, `FP_FLAGS` | A field or flag of a footprint that stays |
| `FP_MARK` | Fields marked as the netlist's, or no longer |
| `FP_UNSET` | A field the netlist no longer sets and the library lacks |
| `PAD_NET`, `PAD_PINTYPE` | The net or pin type of a pad |

## Module layouts

A new group whose module has a layout of its own (`layout_path`) starts from
that layout when all its direct member footprints are new in this sync. Existing
groups and repairs of a missing group wrapper never reapply a layout, because
that would move footprints the designer has placed. When nested modules both
qualify, the outermost wins.

For such a group, sync:

1. Places each footprint the module layout has where the layout has it.
2. Packs footprints the layout lacks beside it.
3. Treats the whole group as one rigid block during placement.
4. Copies tracks, vias, zones, and graphics with the same translation.
5. Maps the layout's nets to board nets through pad connectivity, and drops the
   net of an item whose net the board does not have.
6. Raises the priority of copied zones by one.

A module without a layout on disk is placed like any other group.

## Hierarchical placement

New footprints and groups are packed from the leaves toward the root
(`sync/hierplace.rs`). The algorithm sorts items by area, evaluates placements
beside previously placed items, and selects a compact deterministic arrangement
next to what is already on the board. Spacing increases with hierarchy depth and
is capped at 10 mm.

## Verification

```bash
cargo test -p pcb-layout
```

The integration tests need `kicad-cli` from KiCad 10. They check, among other
things, that KiCad saves every synced fixture board back byte for byte.

Snapshot changes affect final board state or the operation log. Review them with
`cargo insta review`; do not accept them without examining the underlying
behavior change.
