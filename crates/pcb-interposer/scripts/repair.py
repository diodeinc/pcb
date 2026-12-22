"""Find the vias that break the board's clearance rules, and rip them up.

Request: `board`, `rules`, and `rip`: whether to remove each offending
via's net and guard the pads it came too close to, or only count. What
is locked stays either way. Reply: `violations`, the offending vias
found, or with `rip` those taken up. See `src/repair.rs`.
"""

from __future__ import annotations

import pcbnew
from interposer import Rules, disk, guard, radius_of, reply, request, save

req = request()
rules = Rules(req["rules"])
board_path, name = req["board"], rules.guard_name
board = pcbnew.LoadBoard(board_path)
gnd = board.FindNet("GND").GetNetCode()
EXPOSED = rules.hv_exposed
HOT = rules.hv_classes
EDGE = rules.edge_clearance
# A guard ring this much wider than the rule, so the rerouted via is not
# set right at its edge again.
MARGIN = pcbnew.FromMM(0.1)
EPS = pcbnew.FromMM(0.001)


def hot(item):
    return bool(HOT & set(item.GetNetClassName().split(",")))


pads = [
    pad
    for footprint in board.GetFootprints()
    for pad in footprint.Pads()
    if pad.GetAttribute() != pcbnew.PAD_ATTRIB_NPTH
]
vias = [item for item in board.GetTracks() if item.GetClass() == "PCB_VIA"]
via_radius = max((via.GetWidth(pcbnew.F_Cu) // 2 for via in vias), default=0)
# Where a via of each radius may sit, inset from the outline by its own
# radius: one inset for all would flag a small via by a big one's size.
insides = {}


def inside_for(radius):
    if radius not in insides:
        inside = pcbnew.SHAPE_POLY_SET()
        board.GetBoardPolygonOutlines(inside, False)
        inside.Deflate(
            EDGE + radius - EPS,
            pcbnew.CORNER_STRATEGY_ROUND_ALL_CORNERS,
            pcbnew.FromMM(0.005),
        )
        insides[radius] = inside
    return insides[radius]


bad_vias, bad_pads = [], []
for via in vias:
    position = via.GetPosition()
    radius = via.GetWidth(pcbnew.F_Cu) // 2
    bad = not inside_for(radius).Collide(position)
    for pad in pads:
        if (
            not HOT
            or pad.GetNetCode() == via.GetNetCode()
            or not (hot(via) or hot(pad))
        ):
            continue
        if (pad.GetPosition() - position).EuclideanNorm() > radius_of(
            pad
        ) + radius + EXPOSED:
            continue
        for layer in (pcbnew.F_Cu, pcbnew.B_Cu):
            if pad.IsOnLayer(layer) and pad.GetEffectiveShape(layer).Collide(
                via.GetEffectiveShape(layer), EXPOSED
            ):
                bad = True
                # Kept as plain values: pcbnew's wrappers go stale once
                # the board is edited.
                spot = (pad.GetPosition().x, pad.GetPosition().y, radius_of(pad))
                if spot not in bad_pads:
                    bad_pads.append(spot)
                break
    if bad:
        bad_vias.append(via)

# A locked via is somebody's own: counted, never ripped up.
ripped = [via for via in bad_vias if not via.IsLocked()]
if req["rip"] and ripped:
    for x, y, pad_radius in bad_pads:
        center, radius = (
            pcbnew.VECTOR2I(x, y),
            pad_radius + EXPOSED + via_radius + MARGIN,
        )
        for layer in (pcbnew.F_Cu, pcbnew.B_Cu):
            guard(board, name, disk(center, radius), layer, tracks=False)
    # Removal last: pcbnew's wrappers go stale once items leave the board.
    # A locked track of such a net stays: the next pass routes to it.
    nets = {via.GetNetCode() for via in ripped if via.GetNetCode() != gnd}
    doomed = [
        item
        for item in board.GetTracks()
        if not item.IsLocked() and (item.GetNetCode() in nets or item in ripped)
    ]
    for item in doomed:
        board.Remove(item)
    save(board, board_path, "ripped-up")

# What a rip-up reports is what it took up, so that the caller stops
# asking once only locked vias are left.
reply(violations=len(ripped if req["rip"] else bad_vias))
