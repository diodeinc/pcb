use anyhow::Result;

use crate::helpers::*;

/// A component that changes footprint gets the new footprint's geometry in
/// the placement of the old one, and keeps the identity KiCad refers to it by.
#[test]
fn test_fpid_change_replaces_footprint_geometry() -> Result<()> {
    let temp = fixture("fpid_change")?;
    let result = layout(temp.path(), "Board")?;
    let initial = footprint(&std::fs::read_to_string(&result.pcb_file)?, "R1")?;
    assert!(
        initial.fpid.contains("R_0402_1005Metric"),
        "{}",
        initial.fpid
    );
    let spacing = |placed: &Placed| (placed.pads[1].at.0 - placed.pads[0].at.0).abs();

    std::fs::copy(
        temp.path().join("Board_0603.zen"),
        temp.path().join("Board.zen"),
    )?;
    let result = layout(temp.path(), "Board")?;
    let board = std::fs::read_to_string(&result.pcb_file)?;
    let updated = footprint(&board, "R1")?;
    let log = std::fs::read_to_string(&result.log_file)?;
    assert_test_snapshot!("fpid_change_step2.log", log);

    assert!(
        updated.fpid.contains("R_0603_1608Metric"),
        "{}",
        updated.fpid
    );
    // The pads of an 0603 are further apart than those of an 0402.
    assert!(spacing(&updated) > spacing(&initial));
    assert_eq!(updated.placement, initial.placement);
    assert_eq!(updated.uuid, initial.uuid);
    let uuids = |placed: &Placed| {
        placed
            .pads
            .iter()
            .map(|pad| pad.uuid.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(uuids(&updated), uuids(&initial));

    // The board is in sync again.
    let result = layout(temp.path(), "Board")?;
    assert_eq!(std::fs::read_to_string(&result.log_file)?, "");
    assert!(std::fs::read_to_string(&result.pcb_file)? == board);
    Ok(())
}
