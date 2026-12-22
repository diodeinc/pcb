"""Count the connections the board still lacks, by KiCad's connectivity.

Request: `board`. Reply: `unconnected`.
"""

from __future__ import annotations

import pcbnew
from interposer import reply, request

board = pcbnew.LoadBoard(request()["board"])
board.BuildConnectivity()
reply(unconnected=board.GetConnectivity().GetUnconnectedCount(True))
