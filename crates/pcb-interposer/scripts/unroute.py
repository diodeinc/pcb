import sys

import pcbnew

board_path, report_path = sys.argv[1:3]
board = pcbnew.LoadBoard(board_path)
loose = [track for track in board.GetTracks() if not track.IsLocked()]
for track in loose:
    board.Remove(track)
if loose:
    pcbnew.SaveBoard(board_path, board)
with open(report_path, "w") as report:
    report.write(str(len(loose)))
