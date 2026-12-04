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
fn board_rejects_empty_missing_or_ambiguous_paths() {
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
    ] {
        let source = format!("load(\"@stdlib/board_config.zen\", \"Board\")\nBoard({args})");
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
fn board_rejects_bare_design_rules_instead_of_ignoring_them() {
    let source = r#"
load("@stdlib/board_config.zen", "Board", "DesignRules", "NetClass")
Board("Test", "a", layers=4, config=DesignRules(netclasses=[NetClass(name="Fast", track_width=0.5)]))
"#;
    let result = common::eval_zen(vec![("test.zen".into(), source.into())]);
    assert!(!result.is_success());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.to_string().contains("BoardConfig")),
        "{:?}",
        result.diagnostics
    );
}

#[test]
fn board_and_default_board_config_match_across_layers_and_copper_weights() {
    for layers in [2, 4, 6, 8, 10] {
        for oz in ["1oz", "2oz"] {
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
            let tree = output.module_tree();
            let props = tree
                .values()
                .find(|m| m.path().is_root())
                .unwrap()
                .properties();
            let direct: serde_json::Value = serde_json::from_str(
                props
                    .get("board_config.Direct")
                    .unwrap()
                    .to_value()
                    .unpack_str()
                    .unwrap(),
            )
            .unwrap();
            let explicit: serde_json::Value = serde_json::from_str(
                props
                    .get("board_config.Explicit")
                    .unwrap()
                    .to_value()
                    .unpack_str()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(direct, explicit, "mismatch for {layers}L {oz}");
            let vias = direct["design_rules"]["predefined_sizes"]["via_dimensions"]
                .as_array()
                .unwrap();
            assert_eq!(vias.len(), 6);
            assert_eq!(
                vias.last(),
                Some(&serde_json::json!({"diameter": 0.7, "drill": 0.35}))
            );
            let via_diam = direct["design_rules"]["netclasses"][0]["via_diameter"]
                .as_f64()
                .unwrap();
            let expected_via = if layers == 4 && oz == "2oz" {
                0.6
            } else {
                0.45
            };
            assert_eq!(
                via_diam, expected_via,
                "Default netclass for {layers}L {oz}"
            );
        }
    }
}
