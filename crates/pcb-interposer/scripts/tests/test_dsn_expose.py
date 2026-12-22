"""Run with uv run --locked pytest crates/pcb-interposer/scripts/tests."""

from __future__ import annotations

import re
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from dsn_expose import expose

# A board as KiCad exports it: a spring pin on the target supply (P1) and
# one on a signal (P2), a bed land for each (L1, L2), a ground land (L3)
# and a fiducial, whose pad is on no net. Power and HV carry high voltage.
DSN = """(pcb "board.dsn"
  (parser
    (string_quote ")
    (space_in_quoted_tokens on)
  )
  (resolution um 10)
  (unit um)
  (structure
    (via "Via[0-1]_600:300_um")
    (rule
      (width 250)
      (clearance 200)
      (clearance 50 (type smd_smd))
    )
  )
  (placement
    (component Interposer:Pogo
      (place P1 1000 -1000 front 0 (PN "806-22-001-30-012191"))
      (place P2 5000 -1000 front 0 (PN "806-22-001-30-012191"))
    )
    (component Interposer:Land
      (place L1 1000 -9000 back 180)
      (place L2 5000 -9000 back 180)
      (place L3 9000 -9000 back 180)
    )
    (component Interposer:Fiducial
      (place FID1 9000 -1000 front 0)
    )
  )
  (library
    (image Interposer:Pogo
      (pin Round[T]Pad_2080_um 1 0 0)
    )
    (image Interposer:Land
      (pin Round[B]Pad_2000_um 1 0 0)
    )
    (image Interposer:Fiducial
      (pin Round[T]Pad_1000_um @1 0 0)
    )
  )
  (network
    (net B0.VTARGET
      (pins P1-1 L1-1)
    )
    (net B0.TP3
      (pins P2-1 L2-1)
    )
    (net GND
      (pins L3-1)
    )
    (class kicad_default GND
      (circuit
        (use_via "Via[0-1]_600:300_um")
      )
      (rule
        (width 250)
        (clearance 200)
      )
    )
    (class Power,Default B0.VTARGET
      (circuit
        (use_via "Via[0-1]_600:300_um")
      )
      (rule
        (width 800)
        (clearance 130)
      )
    )
    (class HV,Default B0.TP3
      (circuit
        (use_via "Via[0-1]_600:300_um")
      )
      (rule
        (width 250)
        (clearance 130)
      )
    )
  )
  (wiring
  )
)
"""

# 0.6 mm exposed, plus the 0.1 mm FreeRouting's polygon pads give away.
EXPOSED_UM = 700
DEFAULT, POWER, HV = "n0", "n1", "n2"


@pytest.fixture(scope="module")
def exposed():
    return expose(DSN, 0.6, ["HV", "Power"])


def clearance(dsn, a, b):
    found = re.search(rf"\(clearance ([\d.]+) \(type {a}_{b}\)\)", dsn)
    assert found, f"no clearance for {a}_{b}"
    return float(found.group(1))


def test_tracks_keep_their_class_clearance(exposed):
    # Tracks and vias are under solder mask: the coated clearance holds.
    assert clearance(exposed, HV, HV) == 130
    assert clearance(exposed, HV, POWER) == 130
    assert clearance(exposed, HV, DEFAULT) == 200
    assert clearance(exposed, DEFAULT, DEFAULT) == 200


@pytest.mark.parametrize(
    ("a", "b"),
    [
        # A high-voltage pad against anything.
        (f"{HV}pad", DEFAULT),
        (f"{POWER}pad", f"{DEFAULT}pad"),
        (f"{HV}pad", HV),
        # Any pad against high-voltage copper.
        (f"{DEFAULT}pad", HV),
        (f"{DEFAULT}pad", POWER),
    ],
)
def test_bare_copper_keeps_the_exposed_clearance(exposed, a, b):
    assert clearance(exposed, a, b) == EXPOSED_UM
    assert clearance(exposed, b, a) == EXPOSED_UM


def test_low_voltage_pads_keep_their_class_clearance(exposed):
    assert clearance(exposed, f"{DEFAULT}pad", DEFAULT) == 200
    assert clearance(exposed, f"{DEFAULT}pad", f"{DEFAULT}pad") == 200


def place(dsn, ref):
    found = re.search(rf"\(place {ref} [^\n]*", dsn)
    assert found, f"no placement of {ref}"
    return found.group(0)


def test_pins_take_their_nets_pad_class(exposed):
    assert "(pin 1 (clearance_class n1pad))" in place(exposed, "P1")
    assert "(pin 1 (clearance_class n1pad))" in place(exposed, "L1")
    assert "(pin 1 (clearance_class n2pad))" in place(exposed, "P2")
    assert "(pin 1 (clearance_class n0pad))" in place(exposed, "L3")
    # What a placement already states stays.
    assert '(PN "806-22-001-30-012191")' in place(exposed, "P1")


def test_a_pad_on_no_net_is_still_bare_copper(exposed):
    assert "(pin @1 (clearance_class n0pad))" in place(exposed, "FID1")


def test_net_classes_keep_their_nets_widths_and_vias(exposed):
    for name, net, width, own in [
        (DEFAULT, "GND", 250, 200),
        (POWER, "B0.VTARGET", 800, 130),
        (HV, "B0.TP3", 250, 130),
    ]:
        block = re.search(rf"\(class {name} {re.escape(net)}\n[^\n]*", exposed)
        assert block, f"no class {name}"
        assert '(use_via "Via[0-1]_600:300_um")' in block.group(0)
        # The wire_wire pair is what has FreeRouting build the class's
        # vias on the class's own clearance row.
        assert (
            f"(rule (width {width}) (clearance {own}) "
            f"(clearance {own} (type wire_wire)))" in block.group(0)
        )
    assert "kicad_default" not in exposed


def test_the_result_is_balanced(exposed):
    text = re.sub(r'"[^"]*"', "", exposed.replace('(string_quote ")', ""))
    assert text.count("(") == text.count(")")


def test_other_units_are_refused():
    with pytest.raises(SystemExit, match="unit"):
        expose(DSN.replace("(unit um)", "(unit mm)"), 0.6, ["HV", "Power"])
