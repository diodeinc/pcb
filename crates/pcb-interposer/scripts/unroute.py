"""Remove every track and via that is not locked.

Request: `board`. Reply: `removed`, how many went.
"""

from __future__ import annotations

import pcbnew
from interposer import reply, request

board_path = request()["board"]
board = pcbnew.LoadBoard(board_path)
loose = [track for track in board.GetTracks() if not track.IsLocked()]
for track in loose:
    board.Remove(track)
if loose:
    pcbnew.SaveBoard(board_path, board)
reply(removed=len(loose))
