use anyhow::Result;

use crate::helpers::*;

/// `moved("OldModule", "NewModule")` renames the footprint on the board in
/// place: it is the same footprint, where the designer put it.
#[test]
fn test_moved_renames_path_and_preserves_position() -> Result<()> {
    let temp = fixture("moved")?;
    let result = layout(temp.path(), "Board")?;
    let initial = footprints(&std::fs::read_to_string(&result.pcb_file)?);
    assert_eq!(initial.len(), 1, "Should have 1 footprint");
    assert_eq!(initial["R1"].path, "OldModule.R");

    std::fs::copy(
        temp.path().join("Board_renamed.zen"),
        temp.path().join("Board.zen"),
    )?;
    assert!(
        schematic(temp.path(), "Board")?
            .moved_paths
            .contains_key("OldModule")
    );
    let result = layout(temp.path(), "Board")?;
    let updated = footprints(&std::fs::read_to_string(&result.pcb_file)?);
    assert_eq!(updated.len(), 1, "Should still have 1 footprint");
    assert_eq!(updated["R1"].path, "NewModule.R");
    assert_eq!(updated["R1"].placement, initial["R1"].placement);
    assert_eq!(updated["R1"].uuid, initial["R1"].uuid);
    // The rename is not a removal and an addition.
    let log = std::fs::read_to_string(&result.log_file)?;
    assert_test_snapshot!("moved_step2.log", log);
    Ok(())
}
