"""Guard what the router must keep off, before routing.

Request: `board`, `rules`, and `rings`: "rings" to ring every GND pad and
reserve its escape via, "sites" to reserve only a via site overlapping each
(inner GND planes), "none" for no GND guard. Reply: `sites`, the escape via
sites reserved, in mm. See `src/guard.rs` for why each guard is there.
"""

from __future__ import annotations

import math

import pcbnew
from interposer import Rules, disk, guard, radius_of, reply, request, rim_sites, save

req = request()
rules = Rules(req["rules"])
board_path, name = req["board"], rules.guard_name
MODE = req["rings"]
board = pcbnew.LoadBoard(board_path)
gnd = board.FindNet("GND").GetNetCode()

CLEARANCE = rules.pour_clearance
# How far a GND pad's ring reaches past the pad: the thermal gap, a ring
# of fill above its 0.25 minimum thickness, and the fill's clearance to
# foreign tracks.
MARGIN = pcbnew.FromMM(0.3) + pcbnew.FromMM(0.35) + CLEARANCE
VIA_RADIUS = rules.via_radius
# The via, the clearance foreign tracks keep, and a ring of fill joining
# the via to the pour.
SITE_GUARD = VIA_RADIUS + CLEARANCE + pcbnew.FromMM(0.3)
# Minimum fill width plus the clearance on both sides, plus a hair.
CORRIDOR = pcbnew.FromMM(0.25) + 2 * CLEARANCE + pcbnew.FromMM(0.2)
# What an escape via beside a pad keeps from the pad's edge.
SITE_GAP = pcbnew.FromMM(0.3)
SITE_REACH = pcbnew.FromMM(4.0)
SITE_STEP = pcbnew.FromMM(0.25)
EDGE_KEEPIN = rules.edge_keepin
# Half the widest track (Power, 0.8 mm) plus a hair: the notch a guard
# leaves around a foreign pad so any track can still end at its center.
NOTCH_TRACK = pcbnew.FromMM(0.45)

pads = [pad for footprint in board.GetFootprints() for pad in footprint.Pads()]


def notched(shape, layer):
    """A guard shape minus a notch around every foreign pad on its layer:
    a pad's center must stay reachable by the widest track at that pad's
    clearance."""
    for other in pads:
        if other.GetNetCode() in (gnd, 0) or not other.IsOnLayer(layer):
            continue
        notch = NOTCH_TRACK + other.GetOwnClearance(layer)
        if shape.Collide(other.GetPosition(), notch):
            shape.BooleanSubtract(disk(other.GetPosition(), notch))
    return shape


inside = pcbnew.SHAPE_POLY_SET()
board.GetBoardPolygonOutlines(inside, False)
inside.Deflate(
    EDGE_KEEPIN, pcbnew.CORNER_STRATEGY_ROUND_ALL_CORNERS, pcbnew.FromMM(0.01)
)
blockers = [pad for pad in pads if pad.GetNetCode() != gnd]


def site_ok(point):
    """A GND via fits here against every fixed foreign pad and hole."""
    if not inside.Collide(point):
        return False
    for other in blockers:
        for layer in (pcbnew.F_Cu, pcbnew.B_Cu):
            if not other.IsOnLayer(layer):
                continue
            reach = (
                radius_of(other)
                + max(other.GetOwnClearance(layer), CLEARANCE)
                + VIA_RADIUS
            )
            if (other.GetPosition() - point).EuclideanNorm() < reach:
                return False
    return True


def escape_site(pad, gap=SITE_GAP):
    center = pad.GetPosition()
    soldered = pad.IsOnLayer(pcbnew.F_Paste) or pad.IsOnLayer(pcbnew.B_Paste)
    if not soldered:
        # A land: on its rim, the via's copper lapping the land's and its
        # hole under the mask, so the bed's pogo lands on unbroken gold;
        # across the land rows first, where neighboring lands leave room.
        for x, y in rim_sites(center.x, center.y, radius_of(pad), VIA_RADIUS):
            point = pcbnew.VECTOR2I(x, y)
            if site_ok(point):
                return point
        if site_ok(center):
            return center
    r = radius_of(pad) + VIA_RADIUS + gap
    while r <= radius_of(pad) + SITE_REACH:
        steps = max(12, int(2 * math.pi * r / SITE_STEP))
        for k in range(steps):
            angle = 2 * math.pi * k / steps
            point = pcbnew.VECTOR2I(
                center.x + round(r * math.cos(angle)),
                center.y + round(r * math.sin(angle)),
            )
            if site_ok(point):
                return point
        r += SITE_STEP
    return None


def corridor(a, b, width=CORRIDOR):
    dx, dy = b.x - a.x, b.y - a.y
    length = math.hypot(dx, dy)
    nx, ny = -dy / length * width / 2, dx / length * width / 2
    poly = pcbnew.SHAPE_POLY_SET()
    poly.NewOutline()
    for x, y in (
        (a.x + nx, a.y + ny),
        (b.x + nx, b.y + ny),
        (b.x - nx, b.y - ny),
        (a.x - nx, a.y - ny),
    ):
        poly.Append(round(x), round(y))
    return poly


sites = []

# The router keeps only its default clearance to the board edge: a
# no-via band along every outline edge keeps vias out of the board's
# copper-to-edge clearance.
edges = pcbnew.SHAPE_POLY_SET()
board.GetBoardPolygonOutlines(edges, False)
for i in range(edges.OutlineCount()):
    chain = edges.COutline(i)
    for k in range(chain.PointCount()):
        a, b = chain.CPoint(k), chain.CPoint((k + 1) % chain.PointCount())
        if a != b:
            for layer in (pcbnew.F_Cu, pcbnew.B_Cu):
                guard(board, name, corridor(a, b, 2 * EDGE_KEEPIN), layer, tracks=False)


for footprint in board.GetFootprints():
    item = str(footprint.GetFPID().GetLibItemName())
    alignment = item.startswith("Alignment_")
    fiducial = item.startswith("Fiducial_")
    for pad in footprint.Pads():
        size = pad.GetSize()
        if alignment:
            # The pad's clearance, as the board's rules measure it, lies
            # inside this disk: a slot's ends reach past the keep-out disk
            # drawn from its narrow side.
            radius = max(size.x, size.y) // 2 + pad.GetOwnClearance(pcbnew.F_Cu)
            for layer in (pcbnew.F_Cu, pcbnew.B_Cu):
                guard(board, name, disk(pad.GetPosition(), radius), layer)
        elif fiducial:
            # Netless, so the router ignores its clearance.
            for layer in (pcbnew.F_Cu, pcbnew.B_Cu):
                if pad.IsOnLayer(layer):
                    radius = radius_of(pad) + pad.GetOwnClearance(layer)
                    guard(board, name, disk(pad.GetPosition(), radius), layer)
        elif pad.GetNetCode() == gnd and MODE == "sites":
            # Over GND planes: only a via site overlapping the pad (in it,
            # on a land), kept clear of tracks by the via's own clearance.
            site = escape_site(pad, -pcbnew.FromMM(0.05))
            if site is not None:
                sites.append(site)
                for layer in (pcbnew.F_Cu, pcbnew.B_Cu):
                    guard(
                        board,
                        name,
                        notched(disk(site, VIA_RADIUS + CLEARANCE), layer),
                        layer,
                    )
        elif pad.GetNetCode() == gnd and MODE == "rings":
            layer = pcbnew.F_Cu if pad.IsOnLayer(pcbnew.F_Cu) else pcbnew.B_Cu
            other_layer = pcbnew.B_Cu if layer == pcbnew.F_Cu else pcbnew.F_Cu
            center = pad.GetPosition()
            site = escape_site(pad)
            shape = disk(center, radius_of(pad) + MARGIN)
            if site is not None:
                sites.append(site)
                if site != center:
                    shape.BooleanAdd(corridor(center, site))
                    shape.BooleanAdd(disk(site, SITE_GUARD))
                guard(
                    board,
                    name,
                    notched(disk(site, SITE_GUARD), other_layer),
                    other_layer,
                )
            guard(board, name, notched(shape, layer), layer)

save(board, board_path, "guarded")
reply(sites=[[pcbnew.ToMM(site.x), pcbnew.ToMM(site.y)] for site in sites])
