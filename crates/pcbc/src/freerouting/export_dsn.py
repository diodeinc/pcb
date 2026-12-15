import pcbnew
import sys

brd_filename = sys.argv[1]
dsn_filename = sys.argv[2]
brd = pcbnew.LoadBoard(brd_filename)
if not pcbnew.ExportSpecctraDSN(brd, dsn_filename):
    sys.exit("Failed to export DSN file from board")
