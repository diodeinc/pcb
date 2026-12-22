# pcb-interposer

Generates the test-fixture interposer for an assembly panel: a board with a
spring pin on its top face under each of the panel's ICT test points, and
lands on its bottom face that mate the test station's bed. The command is
`pcb ipc2581 interposer`.

## From panel to board

1. `contacts`, `panel`: read the panel's outline, tooling and `ict` test
   points from its IPC-2581 file (`pcb ipc2581 board-array create` output).
2. `sheet`, `single`: lay a panel that is not the bed's own sheet, or one
   singulated board, over the bed.
3. `plan`, `mux`: bind each contact to a land of the bed (`bed`, `pattern`).
4. `emit`, `pogo`: write the KiCad board, with every signal net unrouted.
5. `zen`, `place`: optionally write it as a Zener project, and find a place
   for parts added to that project by hand.
6. `shroud`, `parts`: write the bench fixture's printed parts and BOM.
7. `route`: route the board (below).
8. `tolerance`: state the alignment holes' tolerances in the exported
   IPC-2581.

Steps 1 to 6 are deterministic and need no other program. Steps 5 and 7 run
KiCad.

## Routing

`route::route` runs FreeRouting and the passes that make its result a board
the rules accept. Each pass covers something FreeRouting or KiCad's Specctra
export does not do:

| Pass | Module | Script | Why |
| --- | --- | --- | --- |
| Guard | `guard` | `guard_add.py` | The router takes GND pads as connected by the pour and seals them in; it does not see hole keep-outs, fiducials or the edge clearance. |
| Expose | `dsn` | `dsn_expose.py` | KiCad exports one clearance per net class; a high-voltage bed needs one for bare copper and one for coated. |
| Repair | `repair` | `repair.py` | FreeRouting sets some vias closer to a pad or the edge than it was told to. Their nets are ripped up and routed again. |
| Unguard | `guard` | `guard_remove.py` | The guards are for the router only. |
| Stitch | `stitch` | `stitch.py` | GND is not routed: vias tie the two pours together around what the router drew. |
| Check | `stitch`, `repair` | `unconnected.py`, `repair.py` | FreeRouting reports nets complete that it left open. A board with gaps is routed afresh, up to three attempts, and the best is kept. |

`--keep-routing <dir>` keeps each attempt's DSN and boards, in a new or an
empty directory.

## The scripts

The passes that need KiCad are Python in `scripts/`, run in KiCad's own
interpreter by `script::run`. `scripts/interposer.py` states how they are
called and holds what they share. A script takes the board's rules from the
generator (`script::Rules`) and repeats none of its numbers.

They are checked like the repository's other Python (`ruff`, `ty`).
`scripts/tests` holds the tests that need no KiCad:

```sh
uv run --locked pytest crates/pcb-interposer/scripts/tests
```

## Tools

| Tool | Version | Needed for |
| --- | --- | --- |
| KiCad, with its Python module `pcbnew` | 10 | `--project`, `--route`, `--ipc` |
| Java | 25 or later | `--route` |
| FreeRouting | 2.3.0 | `--route`. Downloaded and checked against a pinned hash on first use, unless `FREEROUTING_JAR` names a copy. |
| OpenSCAD | 2021.01 or later | Rendering the `--upper-shroud` output. Not needed to write it. |

`nix develop .#interposer` has all four at pinned versions, and a pinned
FreeRouting, so routing downloads nothing. Outside Nix, `KICAD_CLI` and
`KICAD_PYTHON_INTERPRETER` name a KiCad that is not where the platform
usually has it.

Routing a two-layer board is not reproducible run to run: two FreeRouting
runs on one input differ, and some leave a connection open. Everything
before routing is reproducible.
