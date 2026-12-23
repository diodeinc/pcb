#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = ["numpy>=2", "scipy>=1.14"]
# [tool.ty.analysis]
# allowed-unresolved-imports = ["numpy.**", "scipy.**"]
# ///
"""Fit the weights of the rectify placement score.

    crates/rectify/scripts/fit.py --library DIR... --board DIR... [--holdout DIR...]

The directories hold `.kicad_mod` files with correct model transforms, laid out
as for `pcb rectify bench`. `--library` models share their footprint's origin,
so they are fitted a second time with the STEP origin moved.

Builds pcbc and reads every scored placement from it, so the features always
match the code. Cross-validation picks the regularization. Similar footprints
stay in one fold, and holdout footprints similar to a fitted one are reported
apart. Pass `--holdout` once, after every other choice is made.
"""

from __future__ import annotations

import argparse
import collections
import hashlib
import json
import pathlib
import re
import subprocess

import numpy as np
from scipy.optimize import minimize

ROOT = pathlib.Path(__file__).resolve().parents[3]
REWARDS = [
    "lands_touched",
    "pins_in_drills",
    "pegs_in_drills",
    "outline_close",
    "outline_near",
    "at_datum",
    "z_up",
    "y_up",
]
PENALTIES = [
    "bridged_lands",
    "land_offset",
    "drill_offset",
    "through_board",
    "hover",
    "outline_error",
]
# Library models would teach the fit to answer zero, so this one is set by hand.
FIXED = {"shift": -0.5}
NAMES = [*REWARDS, *PENALTIES, *FIXED]
# Share of each kind of footprint in the loss, per footprint.
LIBRARY, MOVED, BOARD = 0.7, 0.5, 1.5
L2_GRID = [1e-6, 1e-5, 1e-4, 1e-3, 1e-2]
FOLDS = 5


class Case:
    """The placements of one footprint."""

    def __init__(self, path: pathlib.Path, record: dict, weight: float, kind: str):
        rows = np.array(record["placements"])
        columns = {name: i for i, name in enumerate(record["features"])}
        if columns.keys() != set(NAMES):
            raise SystemExit(f"features differ: {columns.keys() ^ set(NAMES)}")
        self.path, self.weight, self.kind = path, weight, kind
        self.right, self.score = rows[:, 0] > 0, rows[:, 1]
        self.features = rows[:, [2 + columns[name] for name in NAMES]]


def load(dirs: list[pathlib.Path], weight: float, kind: str, *flags: str) -> list[Case]:
    if not dirs:
        return []
    command = [ROOT / "target/release/pcbc", "rectify", "evidence", *flags, *dirs]
    cases, skipped = [], 0
    with subprocess.Popen(command, stdout=subprocess.PIPE, text=True) as process:
        for line in process.stdout or []:
            data = json.loads(line)
            if data["record"].get("placements"):
                path = pathlib.Path(data["path"])
                cases.append(Case(path, data["record"], weight, kind))
            else:
                skipped += 1
    if process.returncode:
        raise SystemExit(f"rectify evidence failed: {process.returncode}")
    print(f"{kind}: {len(cases)} footprints, {skipped} without a usable model")
    return sorted(cases, key=lambda case: case.path)


def similarity_keys(path: pathlib.Path) -> list[tuple]:
    """Two footprints that share any key are the same part or package family.

    The name key is known to be broad, for example all plain R, C, L and D chip
    sizes share one, which errs on the safe side by making the split stricter.
    """
    text = path.read_text(encoding="utf-8")
    words = re.findall(r"[a-z]{2,}", path.stem.lower())
    keys: list[tuple] = [("name", *words[:2]) if words else ("name", path.stem[:5])]
    pads = re.findall(
        r"\(pad\s+\S+\s+\w+\s+\w+\s*\(at ([^)]*)\)\s*\(size ([^)]*)\)", text
    )
    if pads:
        shapes = [tuple(map(float, f"{at} {size}".split())) for at, size in pads]
        keys.append(("pads", *sorted(shapes)))
    if data := re.search(r"\(data\s*\|([^|]*)\|", text):
        keys.append(("model", hashlib.sha256(data[1].encode()).hexdigest()))
    elif model := re.search(r'\(model\s+"?([^"\s)]+)', text):
        keys.append(("model", pathlib.PurePath(model[1]).stem))
    return keys


def group(cases: list[Case]) -> dict[pathlib.Path, int]:
    """Numbers the groups of similar footprints, in a fixed random order."""
    parent: dict[tuple, tuple] = {}

    def find(key: tuple) -> tuple:
        while parent.setdefault(key, key) != key:
            key = parent[key]
        return key

    first = {}
    for path in sorted({case.path for case in cases}):
        keys = similarity_keys(path)
        first[path] = keys[0]
        for key in keys[1:]:
            parent[find(key)] = find(keys[0])
    roots = sorted({find(key) for key in first.values()})
    order = np.random.default_rng(1).permutation(len(roots))
    number = dict(zip(roots, order.tolist()))
    return {path: number[find(key)] for path, key in first.items()}


def loss(cases: list[Case], weights: np.ndarray) -> tuple[float, np.ndarray]:
    """Mean negative log-probability of the right placements, and its gradient."""
    total, value, gradient = 0.0, 0.0, np.zeros(len(NAMES))
    for case in cases:
        if not case.right.any():
            continue
        score = case.features @ weights
        p = np.exp(score - score.max())
        p /= p.sum()
        right = max(p[case.right].sum(), 1e-300)
        value -= case.weight * np.log(right)
        gradient += case.weight * (p - p * case.right / right) @ case.features
        total += case.weight
    return value / total, gradient / total


def fit(cases: list[Case], l2: float) -> np.ndarray:
    def objective(weights: np.ndarray) -> tuple[float, np.ndarray]:
        value, gradient = loss(cases, weights)
        return value + l2 * weights @ weights, gradient + 2 * l2 * weights

    bounds: list[tuple] = [(0, None)] * len(REWARDS) + [(None, 0)] * len(PENALTIES)
    bounds += [(value, value) for value in FIXED.values()]
    start = np.array([0.0] * (len(NAMES) - len(FIXED)) + list(FIXED.values()))
    return minimize(objective, start, jac=True, bounds=bounds, method="L-BFGS-B").x


def passes(case: Case, score: np.ndarray) -> bool:
    return bool(case.right[score.argmax()])


def report(title: str, cases: list[Case], weights: list[np.ndarray]) -> None:
    """Prints passes with the current weights and the new ones, one per case."""
    counts = collections.defaultdict(lambda: np.zeros(5, int))
    for case, new_weights in zip(cases, weights):
        old, new = passes(case, case.score), passes(case, case.features @ new_weights)
        counts[case.kind] += [1, old, new, new and not old, old and not new]
    for kind, (n, old, new, fixed, broken) in counts.items():
        print(f"{title} {kind}: {old} -> {new} of {n}, fixed {fixed}, broken {broken}")


def main() -> None:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    for name in ("library", "board", "holdout"):
        parser.add_argument(f"--{name}", type=pathlib.Path, nargs="+", default=[])
    args = parser.parse_args()
    if not args.library + args.board:
        parser.error("pass --library or --board")
    build = ["cargo", "build", "--release", "-p", "pcbc", "--target-dir", "target"]
    subprocess.run(build, cwd=ROOT, check=True)

    cases = load(args.library, LIBRARY, "library")
    cases += load(args.library, MOVED, "library, moved origin", "--move-origin")
    cases += load(args.board, BOARD, "board")
    holdout = load(args.holdout, 1.0, "holdout")
    # Holdout footprints can join groups, so they must not take part in the folds.
    groups = group(cases)
    print(f"{len(set(groups.values()))} groups of similar footprints")

    folds = [groups[case.path] % FOLDS for case in cases]
    parts = [[c for c, f in zip(cases, folds) if f == i] for i in range(FOLDS)]
    # `loss` counts only footprints for which the solver tried a right placement.
    sizes = [sum(c.weight for c in part if c.right.any()) for part in parts]
    if np.count_nonzero(sizes) < 2:
        raise SystemExit(
            "too few groups of similar footprints to cross-validate: "
            "add footprints of other package families"
        )
    best = (np.inf, 0.0, [])
    for l2 in L2_GRID:
        by_fold = [
            fit([c for c, f in zip(cases, folds) if f != fold], l2)
            for fold in range(FOLDS)
        ]
        losses = [
            loss(part, w)[0] if size else 0.0
            for part, size, w in zip(parts, sizes, by_fold)
        ]
        mean = float(np.average(losses, weights=sizes))
        print(f"l2 {l2:g}: cross-validated loss {mean:.4f}")
        best = min(best, (mean, l2, by_fold), key=lambda item: item[0])
    _, l2, by_fold = best
    weights = fit(cases, l2).round(2)

    report("cross-validated", cases, [by_fold[fold] for fold in folds])
    report("fitted", cases, [weights] * len(cases))
    groups = group(cases + holdout)
    fitted = {groups[case.path] for case in cases}
    for title, similar in (("unlike any fitted", False), ("similar to fitted", True)):
        part = [c for c in holdout if (groups[c.path] in fitted) == similar]
        report(title, part, [weights] * len(part))
    print(f"\nl2 {l2:g}, weights for `Evidence::score`:")
    for name, value in zip(NAMES, weights):
        print(f"    {value:+.2f} * self.{name}")


if __name__ == "__main__":
    main()
