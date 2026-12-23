# rectify

`rectify` checks and corrects the rotation and offset of STEP models referenced
by KiCad footprints. It infers the transform from model geometry and the
footprint's copper pads, drilled holes and drawn outlines.

## Check and fix footprints

Run `check` before changing any files:

```bash
pcb rectify check path/to/components/
pcb rectify check path/to/components/ --jsonl
pcb rectify check path/to/components/ --strict
```

The command searches directories recursively for `.kicad_mod` files. Use
`--kind smd`, `--kind tht`, or `--kind mixed` to restrict the footprint type.
`--jsonl` writes machine-readable findings, evaluation errors, and correction
candidates.

Apply the proposed transforms only after reviewing the check output:

```bash
pcb rectify fix path/to/components/
```

`fix` rewrites the `(rotate ...)` and `(offset ...)` values in every flagged
footprint. Commit or back up the source files before running it.

The default comparison permits a Z-axis-equivalent rotation and an offset error
of at most 0.20 mm on each axis. `--strict` requires the exact stored rotation
and reduces the offset limit to 0.10 mm.

## Solver model

For each footprint, the solver:

1. Reads its lands, drills, Fab, courtyard and silkscreen outlines, and its
   referenced or embedded STEP model.
2. Tessellates the STEP model into triangles.
3. Rasterizes each of the 24 axis-aligned rotations supported by KiCad into a
   0.10 mm image of the model's lowest surface.
4. Proposes heights for the board plane: the model's lowest point, its flat
   undersides, and the STEP file's own `Z = 0`.
5. Proposes XY translations that line the model up with the outlines, the
   drills, or the lands.
6. Scores every combination and keeps the best.

All footprint types use the same score. It is a weighted sum of how a real part
would sit on the board:

- Every land has a lead on it, near its center, and the lead stays on the land.
  A lead is a patch of one material at the board plane. A patch that joins lands
  of different numbers is the plastic body, not a lead.
- Every connected drill has a pin through it and every mechanical drill a peg,
  near the center. Nothing else goes through the board. A body that covers a
  drill is not a pin.
- The body rests on the board and matches the drawn outline.
- `Z = 0` of the STEP file is the board plane, and the model's `+Z` or `+Y`
  axis points away from the board. These are conventions, so they count for less
  than the geometry together.

Small plated holes inside an SMD land of the same number are thermal vias, not
pin holes. Overlapping pads of the same number are one land.

The weights in `src/solver/evidence.rs` were fitted to about 1,200 footprints
with a known transform: KiCad library parts and parts from real boards. See
"Fit the score weights" below.

The solver cannot tell apart placements that fit equally well, such as a
symmetric part turned by 180 degrees. In a model of one color, it cannot tell
flush terminals from the body, so a leadless part can end up upside down. The
same can happen when faces of two materials overlap at the same height: the
solver sees only the material with more triangles in the model. Parts that hang
below the board edge and bodies that stand off the board without a supporting
surface often get the wrong height.

## Developer commands

`pcb rectify` also provides `solve`, `patch`, `audit`, and `bench` for
solver development. These commands are hidden from the normal
`pcb rectify --help` output. Set `RUST_LOG=warn` or a narrower filter to enable
diagnostic logging.

### Benchmark the solver

`bench` compares inferred transforms with the transforms stored in a set of
footprints. It replaces each stored transform with a deterministic randomized
starting transform before solving, so the benchmark measures geometry-based
inference rather than preservation of the existing value.

```bash
pcb rectify bench path/to/components
pcb rectify bench path/to/components --mode strict
pcb rectify bench path/to/components --kind smd
pcb rectify bench path/to/components --initial-transform-seed 2
pcb rectify bench path/to/components --jsonl
```

Use `--use-stored-initial-transform` only when comparing against the older
benchmark behavior. The benchmark reports pass rate, reward score, exact
rotation rate, high-percentile offset error, and per-footprint-type results.

### Fit the score weights

`scripts/fit.py` refits the weights to your own footprints. It needs
[uv](https://docs.astral.sh/uv/) and directories of footprints whose stored
transforms are correct:

```bash
crates/rectify/scripts/fit.py --library path/to/kicad-parts/ --board path/to/board-parts/
```

The script builds `pcbc`, reads every placement the solver scores, and prints
the new weights next to the number of footprints that pass with the current and
the new ones. Copy the weights into `Evidence::score` by hand. If you add or
remove a feature, add it to or remove it from the lists at the top of the script.

Pass library parts that share their footprint's origin as `--library`. The
script fits them a second time with the STEP origin moved, because vendor models
often have another origin. Pass all other parts as `--board`.

Judge a change by the `cross-validated` counts, not by the `fitted` ones. When
every choice is made, run once more with `--holdout` and footprints you have not
looked at. The script reports holdout footprints that resemble a fitted one
separately, because they say little about new parts. Change the weights only if
the new ones are clearly better there.

Run the crate tests with:

```bash
cargo test -p rectify
```
