"""Take the routing guards off the board again, after routing.

Request: `board`, `rules`.
"""

from __future__ import annotations

import pcbnew
from interposer import Rules, request, save

req = request()
board_path, name = req["board"], Rules(req["rules"]).guard_name
board = pcbnew.LoadBoard(board_path)
for zone in list(board.Zones()):
    if zone.GetIsRuleArea() and zone.GetZoneName() == name:
        board.Remove(zone)
save(board, board_path, "unguarded")
