"""Find a place on the board for every part that is not on it yet.

Request: `board`; `mode` (below); `board_rect` and `dut_rect`, the board
and the DUT's sheet over it, as [x0, y0, x1, y1] in mm; `under_dut`, the
largest part that may go under the DUT (0 for none); `shroud`, the upper
shroud's footprint or null, which no part goes under; `gap`, what parts
keep from each other; `edge`, what they keep from the board's edge. Reply:
`placed`, a line for each part moved onto the board; `failed`, the parts
with no room; `under`, the footprints found under the shroud, or under the
DUT where none may be, each as its `path`, its footprint's `name` and its
`outline`, the part and where it lies. See `src/place.rs`.
"""

from __future__ import annotations

import pcbnew
from interposer import reply, request

req = request()
board_path = req["board"]
# "place"; "reroute", to place on a board whose unlocked tracks are about
# to be routed again, so are in nothing's way; or "check", to place nothing
# and only report what is under the shroud or the DUT.
MODE = req["mode"]
BX0, BY0, BX1, BY1 = req["board_rect"]
DX0, DY0, DX1, DY1 = req["dut_rect"]
UNDER, GAP, EDGE = req["under_dut"], req["gap"], req["edge"]
# The upper shroud's footprint, on a bed whose fixture has one.
SHROUD = req.get("shroud")
STEP = 0.5
# How far onto the board a pad reaches before its part counts as on it.
ON = 0.05
board = pcbnew.LoadBoard(board_path)
mm = pcbnew.ToMM


def rect_of(fp):
    """The footprint's pads and courtyards, as (x0, y0, x1, y1) in mm."""
    boxes = [pad.GetBoundingBox() for pad in fp.Pads()]
    boxes += [
        item.GetBoundingBox()
        for item in fp.GraphicalItems()
        if item.GetLayer() in (pcbnew.F_CrtYd, pcbnew.B_CrtYd)
    ]
    if not boxes:
        boxes = [fp.GetBoundingBox()]
    return (
        mm(min(b.GetLeft() for b in boxes)),
        mm(min(b.GetTop() for b in boxes)),
        mm(max(b.GetRight() for b in boxes)),
        mm(max(b.GetBottom() for b in boxes)),
    )


def through(fp):
    return any(pad.HasHole() for pad in fp.Pads())


def overlaps(a, b, gap):
    return (
        a[0] < b[2] + gap
        and b[0] < a[2] + gap
        and a[1] < b[3] + gap
        and b[1] < a[3] + gap
    )


def inside(fp):
    """Whether any of the part's pads reach onto the board: one somebody
    placed. A connector may hang over the edge, its own origin and its
    pads' centres past it. A part beside the board may touch the edge, so
    a pad is on the board from ON in."""
    pads = [pad.GetBoundingBox() for pad in fp.Pads()]
    if not pads:
        at = fp.GetPosition()
        return BX0 <= mm(at.x) <= BX1 and BY0 <= mm(at.y) <= BY1
    return any(
        overlaps(
            (mm(b.GetLeft()), mm(b.GetTop()), mm(b.GetRight()), mm(b.GetBottom())),
            (BX0, BY0, BX1, BY1),
            -ON,
        )
        for b in pads
    )


placed = [fp for fp in board.GetFootprints() if inside(fp)]
loose = (
    [fp for fp in board.GetFootprints() if not inside(fp)] if MODE != "check" else []
)

# What a part must keep off, by the face it is on: (rect, on top, on bottom).
obstacles = []
for fp in placed:
    both = through(fp)
    top = fp.GetLayer() == pcbnew.F_Cu
    obstacles.append((rect_of(fp), top or both, (not top) or both))
for track in board.GetTracks():
    if MODE == "reroute" and not track.IsLocked():
        continue
    b = track.GetBoundingBox()
    rect = (mm(b.GetLeft()), mm(b.GetTop()), mm(b.GetRight()), mm(b.GetBottom()))
    via = track.GetClass() == "PCB_VIA"
    obstacles.append(
        (
            rect,
            via or track.GetLayer() == pcbnew.F_Cu,
            via or track.GetLayer() == pcbnew.B_Cu,
        )
    )

# Where each net already has pads.
anchors = {}
for fp in placed:
    for pad in fp.Pads():
        net = pad.GetNetname()
        if net and net != "GND":
            at = pad.GetPosition()
            anchors.setdefault(net, []).append((mm(at.x), mm(at.y)))


def pads_of(fp):
    out = []
    for pad in fp.Pads():
        net = pad.GetNetname()
        if net and net != "GND":
            at = pad.GetPosition()
            out.append((net, mm(at.x), mm(at.y)))
    return out


def airwire(fp):
    """How far each of the part's pads is from the nearest pad of its net."""
    total = 0.0
    for net, x, y in pads_of(fp):
        near = [
            ((x - ax) ** 2 + (y - ay) ** 2) ** 0.5 for ax, ay in anchors.get(net, [])
        ]
        total += min(near) if near else 0.0
    return total


def area(fp):
    r = rect_of(fp)
    return (r[2] - r[0]) * (r[3] - r[1])


lines = []
failed = []
for fp in sorted(loose, key=lambda fp: (-area(fp), fp.GetReference())):
    if fp.GetLayer() != pcbnew.F_Cu:
        fp.Flip(fp.GetPosition(), pcbnew.FLIP_DIRECTION_LEFT_RIGHT)
    both = through(fp)
    # Its target: the middle of the pads it connects to, or the middle of
    # the board's front edge.
    near = [p for net, _, _ in pads_of(fp) for p in anchors.get(net, [])]
    if near:
        target = (
            sum(p[0] for p in near) / len(near),
            sum(p[1] for p in near) / len(near),
        )
    else:
        target = ((BX0 + BX1) / 2, BY0)
    best = None
    for turn in range(4):
        fp.SetOrientationDegrees(90.0 * turn)
        r = rect_of(fp)
        at = fp.GetPosition()
        # The rect, about the footprint's own position.
        rel = (r[0] - mm(at.x), r[1] - mm(at.y), r[2] - mm(at.x), r[3] - mm(at.y))
        big = both or max(r[2] - r[0], r[3] - r[1]) > UNDER
        spot = None
        nx = int((BX1 - BX0) / STEP)
        ny = int((BY1 - BY0) / STEP)
        for i in range(nx + 1):
            x = BX0 + i * STEP
            for j in range(ny + 1):
                y = BY0 + j * STEP
                d = (x - target[0]) ** 2 + (y - target[1]) ** 2
                if spot is not None and d >= spot[0]:
                    continue
                cand = (x + rel[0], y + rel[1], x + rel[2], y + rel[3])
                if (
                    cand[0] < BX0 + EDGE
                    or cand[1] < BY0 + EDGE
                    or cand[2] > BX1 - EDGE
                    or cand[3] > BY1 - EDGE
                ):
                    continue
                if big and overlaps(cand, (DX0, DY0, DX1, DY1), 0.0):
                    continue
                if SHROUD and overlaps(cand, SHROUD, 0.0):
                    continue
                if any(
                    overlaps(cand, rect, GAP)
                    for rect, top, bottom in obstacles
                    if top or (both and bottom)
                ):
                    continue
                spot = (d, x, y)
        if spot is None:
            continue
        fp.SetPosition(pcbnew.VECTOR2I(pcbnew.FromMM(spot[1]), pcbnew.FromMM(spot[2])))
        cost = (round(airwire(fp), 3), turn)
        if best is None or cost < best[0]:
            best = (cost, turn, spot[1], spot[2])
    if best is None:
        failed.append(fp.GetReference())
        continue
    _, turn, x, y = best
    fp.SetOrientationDegrees(90.0 * turn)
    fp.SetPosition(pcbnew.VECTOR2I(pcbnew.FromMM(x), pcbnew.FromMM(y)))
    obstacles.append((rect_of(fp), True, both))
    for net, px, py in pads_of(fp):
        anchors.setdefault(net, []).append((px, py))
    lines.append(f"{fp.GetReference()} at ({x:.1f}, {y:.1f}), turned {90 * turn}°")

# A footprint on the top face under the fixture's upper shroud, which has
# holes for spring pins only, or, with board beside the DUT, under the DUT.
# One still beside the board is under neither, whatever its outline crosses.
# Each goes out with its path and name: whoever reads the reply knows the
# generator's own spring pins from the parts somebody added.
covered = ([SHROUD] if SHROUD else []) + ([(DX0, DY0, DX1, DY1)] if UNDER == 0 else [])
under = []
for fp in board.GetFootprints():
    r = rect_of(fp)
    on_top = fp.GetLayer() == pcbnew.F_Cu and inside(fp)
    if on_top and any(overlaps(r, c, 0.0) for c in covered):
        under.append(
            {
                "outline": f"{fp.GetReference()} (x {r[0]:.1f} to {r[2]:.1f}, y {r[1]:.1f} to {r[3]:.1f} mm)",
                "path": fp.GetFieldText("Path") if fp.HasField("Path") else "",
                "name": str(fp.GetFPID().GetLibItemName()),
            }
        )

if lines:
    pcbnew.SaveBoard(board_path, board)
reply(
    placed=lines,
    failed=failed,
    under=sorted(
        under, key=lambda found: (found["outline"], found["path"], found["name"])
    ),
)
