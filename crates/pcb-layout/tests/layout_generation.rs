use anyhow::Result;

use crate::helpers::*;

fn netclass_patterns_snapshot(path: impl AsRef<std::path::Path>) -> Result<String> {
    let json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    let patterns = json
        .get("net_settings")
        .and_then(|settings| settings.get("netclass_patterns"))
        .ok_or_else(|| anyhow::anyhow!("netclass_patterns not found in .kicad_pro file"))?;
    let mut patterns: Vec<serde_json::Value> = serde_json::from_value(patterns.clone())?;
    patterns.sort_by(|a, b| {
        let a = a
            .get("pattern")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let b = b
            .get("pattern")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        a.cmp(b)
    });
    Ok(serde_json::to_string_pretty(&patterns)?)
}

macro_rules! layout_test {
    ($test:ident, $name:expr, $board_name:expr) => {
        layout_test!($test, $name, $board_name, false);
    };
    ($test:ident, $name:expr, $board_name:expr, $snapshot_kicad_pro:expr) => {
        #[test]
        fn $test() -> Result<()> {
            let temp = fixture($name)?;
            let result = layout(temp.path(), $board_name)?;
            assert!(result.created, "the layout is new");
            assert!(result.netlist_file.exists(), "Netlist file should exist");

            // What the sync put on the board, and the operations that put it there.
            let board = std::fs::read_to_string(&result.pcb_file)?;
            assert_test_snapshot!(format!("{}.layout", $name), summary(&board));
            let log = std::fs::read_to_string(&result.log_file)?;
            assert_test_snapshot!(format!("{}.log", $name), log);

            // Snapshot netclass_patterns from .kicad_pro if requested
            if $snapshot_kicad_pro {
                let kicad_pro_path = result.pcb_file.with_extension("kicad_pro");
                assert!(kicad_pro_path.exists(), "kicad_pro file should exist");
                let content = netclass_patterns_snapshot(kicad_pro_path)?;
                assert_test_snapshot!(format!("{}.netclass_patterns.json", $name), content);
            }

            Ok(())
        }
    };
}

// Schematic: A couple BMI270 modules in Starlark.
layout_test!(test_layout_generation_with_simple, "simple", "MyBoard");

layout_test!(
    test_layout_generation_with_module_layout,
    "module_layout",
    "Main"
);

layout_test!(
    test_layout_generation_with_component_side_sync,
    "component_side_sync",
    "Board"
);

layout_test!(
    test_layout_generation_with_multi_pads,
    "multi_pads",
    "MultiPads"
);

layout_test!(test_layout_generation_with_dnp, "dnp", "MyBoard");

layout_test!(test_layout_generation_with_zones, "zones", "Board");

layout_test!(test_layout_generation_with_tracks, "tracks", "Board");

layout_test!(test_layout_generation_with_graphics, "graphics", "Board");

layout_test!(test_layout_generation_with_complex, "complex", "Board");

layout_test!(
    test_layout_generation_with_netclass_assignment,
    "netclass_assignment",
    "netclass",
    true
);

layout_test!(
    test_layout_generation_with_not_connected,
    "not_connected",
    "Board"
);

layout_test!(
    test_layout_generation_with_not_connected_single_pin_multi_pad,
    "not_connected_single_pin_multi_pad",
    "Board"
);
