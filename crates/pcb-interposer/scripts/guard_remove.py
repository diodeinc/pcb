import sys

import pcbnew

board_path, name = sys.argv[1], sys.argv[2]
board = pcbnew.LoadBoard(board_path)
for zone in list(board.Zones()):
    if zone.GetIsRuleArea() and zone.GetZoneName() == name:
        board.Remove(zone)
if not pcbnew.SaveBoard(board_path, board):
    sys.exit("Failed to save unguarded board")
