use crate::common;

#[test]
fn board_path_and_legacy_calls_register_the_same_project() {
    for args in [
        r#"name="Test", path="hardware", layers=2"#,
        r#"name="Test", layout_path="hardware", layers=2"#,
        r#""Test", "hardware", None, 2"#,
    ] {
        for schematic in [false, true] {
            let source = format!(
                "load(\"@stdlib/board_config.zen\", \"Board\", \"Project\")\ncheck(Project != None, \"Project re-export\")\nBoard({args}, schematic={})",
                if schematic { "True" } else { "False" }
            );
            let result = common::eval_zen(vec![("test.zen".into(), source)]);
            assert!(result.is_success(), "{args}: {:?}", result.diagnostics);
            let output = result.output.unwrap();
            let tree = output.module_tree();
            let root = tree
                .values()
                .find(|module| module.path().is_root())
                .unwrap();
            let properties = root.properties();
            assert_eq!(
                properties
                    .get("layout_path")
                    .unwrap()
                    .to_value()
                    .unpack_str(),
                Some("package://test/hardware")
            );
            assert_eq!(
                properties
                    .get("layout_name")
                    .unwrap()
                    .to_value()
                    .unpack_str(),
                Some("Test")
            );
            assert!(properties.contains_key("board_config.Test"));
            if schematic {
                assert_eq!(
                    properties
                        .get("schematic_path")
                        .unwrap()
                        .to_value()
                        .unpack_str(),
                    Some("package://test/hardware")
                );
                assert_eq!(
                    properties
                        .get("schematic_name")
                        .unwrap()
                        .to_value()
                        .unpack_str(),
                    Some("Test")
                );
            } else {
                assert!(!properties.contains_key("schematic_path"));
                assert!(!properties.contains_key("schematic_name"));
            }
        }
    }
}

#[test]
fn board_rejects_invalid_paths_and_configs() {
    for (args, message) in [
        (
            r#"name="Test", path="""#,
            "Board() requires a non-empty path",
        ),
        (
            r#"name="Test", layout_path="""#,
            "Board() requires a non-empty path",
        ),
        (r#""Test", """#, "Board() requires a non-empty path"),
        (r#"name="Test""#, "Board() requires a non-empty path"),
        (
            r#"name="Test", path="new", layout_path="old""#,
            "Board() accepts either path or layout_path, not both",
        ),
        (
            r#""Test", "new", layout_path="old""#,
            "Board() accepts either path or layout_path, not both",
        ),
        (
            r#""Test", "a", layers=4, config=DesignRules()"#,
            "BoardConfig",
        ),
    ] {
        let source = format!(
            "load(\"@stdlib/board_config.zen\", \"Board\", \"DesignRules\")\nBoard({args})"
        );
        let result = common::eval_zen(vec![("test.zen".into(), source)]);
        assert!(!result.is_success(), "{args} should fail");
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.to_string().contains(message)),
            "{:?}",
            result.diagnostics
        );
    }
}

#[test]
fn board_and_default_board_config_match_across_layers_and_copper_weights() {
    for (layers, oz, expected_diameter, expected_outer) in [
        (4, "1oz", 0.45, 0.035),
        (4, "2oz", 0.6, 0.07),
        (6, "2oz", 0.6, 0.07),
        (8, "2oz", 0.6, 0.07),
    ] {
        let source = format!(
            r#"
load("@stdlib/board_config.zen", "Board", "CopperWeight", "DefaultBoardConfig", "ViaDimension")
vias = [struct(diameter=0.7, drill=0.35), ViaDimension(diameter=0.7, drill=0.35), {{"diameter": 0.7, "drill": 0.35}}]
Board(name="Direct", path="a", layers={layers}, outer_copper_weight="{oz}", via_dimensions=vias)
Board(name="Explicit", path="b", config=DefaultBoardConfig(layers={layers}, outer_copper_weight=CopperWeight("{oz}"), via_dimensions=vias))
"#
        );
        let result = common::eval_zen(vec![("test.zen".into(), source)]);
        assert!(
            result.is_success(),
            "{layers}L {oz}: {:?}",
            result.diagnostics
        );
        let output = result.output.unwrap();
        let [direct, explicit] = ["board_config.Direct", "board_config.Explicit"].map(|key| {
            let value = output.sch_module().properties().get(key).unwrap();
            serde_json::from_str::<serde_json::Value>(value.unpack_str().unwrap()).unwrap()
        });
        assert_eq!(direct, explicit, "mismatch for {layers}L {oz}");
        let rules = &direct["design_rules"];
        assert_eq!(rules["netclasses"][0]["via_diameter"], expected_diameter);
        let stackup = direct["stackup"]["layers"].as_array().unwrap();
        for copper in [stackup.first().unwrap(), stackup.last().unwrap()] {
            assert_eq!(copper["thickness"], expected_outer, "{layers}L {oz}");
        }
        assert_eq!(stackup[2]["thickness"], 0.0152, "{layers}L {oz}");
        let vias = rules["predefined_sizes"]["via_dimensions"]
            .as_array()
            .unwrap();
        let custom = serde_json::json!({"diameter": 0.7, "drill": 0.35});
        assert_eq!(vias.iter().filter(|&via| via == &custom).count(), 1);
    }
}
