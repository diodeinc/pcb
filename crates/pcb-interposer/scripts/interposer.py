"""What the interposer's KiCad scripts share.

Each script beside this file is one pass over the interposer board, run in
KiCad's Python by `src/script.rs` as

    python <script>.py <request.json> <reply.json>

The request names the board to work on and whatever the pass needs; the
reply is what it found. A pass that changes the board saves it in place. A
pass that fails exits with a message.

`rules` in a request is the board's rules as the generator stated them
(`Rules` in `src/script.rs`), so no script repeats a number the generated
board already carries. Lengths cross this boundary in millimeters and are
KiCad's integer nanometers inside it.
"""

from __future__ import annotations

import json
import math
import sys

import pcbnew

# Sides of the polygon that stands for a circle.
SIDES = 24
# A via keeps this much more than the copper-to-edge clearance from the
# board's edge.
EDGE_MARGIN = pcbnew.FromMM(0.05)
# How far a via on a land's rim laps the land's copper.
RIM_LAP = pcbnew.FromMM(0.05)
# Across the land rows first, where neighboring lands leave room.
RIM_DIRECTIONS = [(0, -1), (0, 1), (-1, -1), (1, -1), (-1, 1), (1, 1), (-1, 0), (1, 0)]


def request():
    """The request this script was run with."""
    with open(sys.argv[1], encoding="utf-8") as source:
        return json.load(source)


def reply(**found):
    """Write the script's reply."""
    with open(sys.argv[2], "w", encoding="utf-8") as out:
        json.dump(found, out)


class Rules:
    """The board's rules, from a request's `rules`."""

    def __init__(self, rules):
        # Rule areas of this name are the routing guards.
        self.guard_name = rules["guard_name"]
        self.via_width = pcbnew.FromMM(rules["via_dia"])
        self.via_drill = pcbnew.FromMM(rules["via_drill"])
        self.via_radius = self.via_width // 2
        self.edge_clearance = pcbnew.FromMM(rules["edge_clearance"])
        # Where a via's center may sit, in from the board's edge.
        self.edge_keepin = self.edge_clearance + self.via_radius + EDGE_MARGIN
        # The GND pour's clearance to foreign copper.
        self.pour_clearance = pcbnew.FromMM(rules["pour_clearance"])
        # The clearance bare copper keeps at high voltage, on a bed with
        # any, and the net classes that carry it.
        exposed = rules["hv_exposed"]
        self.hv_exposed = pcbnew.FromMM(exposed) if exposed is not None else 0
        self.hv_classes = set(rules["hv_classes"]) if exposed is not None else set()


def save(board, path, what):
    if not pcbnew.SaveBoard(path, board):
        sys.exit(f"Failed to save {what} board")


def radius_of(pad):
    size = pad.GetSize()
    return max(size.x, size.y) // 2


def disk(center, radius):
    poly = pcbnew.SHAPE_POLY_SET()
    poly.NewOutline()
    for k in range(SIDES):
        angle = 2 * math.pi * k / SIDES
        poly.Append(
            center.x + round(radius * math.cos(angle)),
            center.y + round(radius * math.sin(angle)),
        )
    return poly


def guard(board, name, shape, layer, tracks=True):
    """Keep vias, and tracks unless told otherwise, out of `shape` on
    `layer` with a rule area called `name`."""
    for i in range(shape.OutlineCount()):
        zone = pcbnew.ZONE(board)
        zone.SetIsRuleArea(True)
        zone.SetZoneName(name)
        zone.SetLayer(layer)
        zone.SetDoNotAllowTracks(tracks)
        zone.SetDoNotAllowVias(True)
        zone.SetDoNotAllowPads(False)
        zone.SetDoNotAllowFootprints(False)
        zone.SetDoNotAllowZoneFills(False)
        outline = zone.Outline()
        outline.NewOutline()
        chain = shape.COutline(i)
        for k in range(chain.PointCount()):
            point = chain.CPoint(k)
            outline.Append(point.x, point.y)
        board.Add(zone)


def rim_sites(x, y, pad_radius, via_radius):
    """Where a via may sit on the rim of a land at (x, y): its copper
    lapping the land's and its hole under the mask, so the bed's pogo
    still lands on unbroken gold."""
    reach = pad_radius + via_radius - RIM_LAP
    for dx, dy in RIM_DIRECTIONS:
        norm = math.hypot(dx, dy)
        yield x + round(reach * dx / norm), y + round(reach * dy / norm)
