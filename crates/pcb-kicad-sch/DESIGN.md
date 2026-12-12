# KiCad schematic reconciliation

## Compatibility invariant

`pcb apply` accepts any KiCad schematic hierarchy whose connectivity is
equivalent to the evaluated Zener netlist. It does not require a particular
sheet structure, label strategy, wire layout, item order, or placement policy.
The only required reconciliation metadata is the Zener component path and
symbol-slot identity stored on each managed symbol. Deterministic UUIDs on
generated labels, wires, sheets, and other items do not grant continued
ownership of those items.

Analysis interprets the schematic as KiCad does. Full reconciliation refreshes
netlist-derived symbol fields and assembly flags and prunes obsolete generated
module sheets as described below. Otherwise, it preserves equivalent schematics
and makes the smallest repair needed to restore equivalence.

KiCad power symbols are adopted by their exact effective net name and
connectivity. They do not require Zener identity metadata or a particular
library definition. A net symbol specified by Zener is the preferred way to
create a missing name driver; it is not a canonical representation imposed on
an existing equivalent schematic.

Generation may give a new module instance its own child sheet and file. Later
applications preserve user reorganizations rather than restoring that layout.
Full reconciliation removes an obsolete generated subtree only when its page
filenames, page UUIDs and incoming sheet UUIDs still identify the generated
module paths and parent-relative filenames, and it contains no live managed
symbols, linked modules, drawings, native documentation symbols or
user-organized pages. Root pages are always retained. This narrow cleanup also
removes the child files and relationship metadata; renamed or relocated pages
and sheets containing live content remain authoritative. Orphan power symbols,
labels, wires, buses and bus entries alone do not retain obsolete pages. Scoped
issue repairs do not prune pages.

## Shared sheets

One `.kicad_sch` file may place several Zener module instances. A sheet's
hidden `Path` field names the module its instance places, relative to the
module of the page that contains the sheet; sheets without one add nothing,
so the root and every other page keep absolute paths. On a page instance
under module `P`, a managed symbol's `Path` and a local label's name (or its
`pcb:net` binding) are relative to `P`, the way KiCad scopes local labels to
the sheet instance. A managed symbol's UUID derives from its written `Path`
and unit, so all instances share it, and each instance's reference lives in
the symbol's `(instances)` entry for that sheet path.

Analysis resolves every page instance through its module. Reconciliation
expands each page placed under a module into one virtual page per instance
with absolute paths, reconciles the flat document as usual, and folds the
result back. Instances whose pages are equal, apart from references,
instance annotations and the UUIDs of non-symbol items, share one page; the
largest group keeps the original file, and a tie goes to the group
reconciliation left untouched there. KiCad shares every field except
reference and unit, so instances whose values, flags, wiring or drawing
differ move together to `<stem>_<module>.kicad_sch`, named for their first
module, whose page UUID records the page they split from. When they match
the shared page again they move back and the page is removed. Pages the user
created are never merged. An instance that cannot be written relative to its
module is written relative to its parent's module on its own page. Scoped
repairs translate issue keys through the expansion, and new symbols placed
on a shared page go to the instance of their module.

Layout identity does not depend on any of this: footprints are keyed by the
UUID of the full Zener path, computed from the netlist.

## Shared core

`pcb-kicad-sch` owns parsing, serialization, connectivity analysis,
reconciliation, in-memory edits, and source patching. It has no filesystem
operations and supports WASM without a separate feature mode.

- `reconcile::plan_reconciliation` serves `pcb apply` and interactive editors.
  It returns verified, reversible document edits for topology repair.
- `reconcile::sync_netlist_derived_symbol_properties` refreshes assembly flags
  in place without repairing topology.
- Read-only queries expose symbol pin placement, visual bounds, and the source
  items behind connectivity results.

The caller owns project discovery, loading, atomic writes, and rollback.
The `pcbc` adapter converts the verified edits into minimal source patches,
writes them, then reloads and verifies the project. It makes no additional
semantic decisions.

## Repair model

`pcb apply` and interactive repairs share four stages:

- **Inspect** (`analysis::inspect_schematic`) reduces the document and the
  netlist to one connectivity graph and reports issues with the exact items
  that formed them. It is the only connectivity model; consumers never
  recompute which net a wire belongs to.
- **Decide** (`plan_connectivity_repair`) turns selected issues, plus any
  items the consumer has chosen to remove, into a `ConnectivityRepairIntent`:
  items to remove, symbols that must leave an invalid overlap, nets to
  reconnect, and the driver kind each of those nets needs on each page. Label
  scope changes what KiCad's netlister computes, so PCB chooses it. A short or
  unexpected connection is cut by a minimum node cut over the physical
  adjacency graph, verified through the reducer; whole-island teardown is the
  last resort when no finite cut exists.
- **Realize** applies the intent's removals and relocations, then only adds
  geometry. PCB's realizer places one driver per island with a one-bend stub,
  deriving each driver's kind with the same rule the intent reports; an
  editor may use its own router instead.
- **Verify** accepts a realization only if every selected issue is gone and no
  new issue appeared. Scoped repairs may leave unrelated existing issues
  unresolved; full reconciliation requires netlist equivalence. `pcb apply`
  verifies through reconciliation, which also proves its edits reversible.
  An external realizer calls `verify_connectivity_repair`, which additionally
  requires that nothing outside the intent changed.
