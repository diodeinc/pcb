from __future__ import annotations

import sys

import pcbnew

brd_filename = sys.argv[1]
ses_filename = sys.argv[2]
brd = pcbnew.LoadBoard(brd_filename)
if not pcbnew.ImportSpecctraSES(brd, ses_filename):
    sys.exit("Failed to import SES file into board")

filler = pcbnew.ZONE_FILLER(brd)
if not filler.Fill(brd.Zones()):
    sys.exit("Failed to fill zones after SES import")

if not pcbnew.SaveBoard(brd_filename, brd):
    sys.exit("Failed to save board after SES import")
