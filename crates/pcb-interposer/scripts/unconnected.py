import sys

import pcbnew

board = pcbnew.LoadBoard(sys.argv[1])
board.BuildConnectivity()
with open(sys.argv[2], "w") as report:
    report.write(str(board.GetConnectivity().GetUnconnectedCount(True)))
