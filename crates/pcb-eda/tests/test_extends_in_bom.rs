use pcb_eda::kicad::symbol_library::KicadSymbolLibrary;

#[test]
fn extends_output_flags_override_or_inherit() {
    for (parent, child, expected) in [
        ("", "(in_bom no)", false),
        ("(in_bom no)", "(in_bom yes)", true),
        ("", "", true),
        ("(in_bom no)", "", false),
        ("", "(in_pos_files no)", false),
        ("(in_pos_files no)", "(in_pos_files yes)", true),
        ("(in_pos_files no)", "", false),
    ] {
        let flag = if format!("{parent}{child}").contains("in_pos_files") {
            "in_pos_files"
        } else {
            "in_bom"
        };
        let content = format!(
            r#"(kicad_symbol_lib
                (symbol "Base" {parent})
                (symbol "Child" (extends "Base") {child})
                (symbol "Grandchild" (extends "Child"))
            )"#
        );
        let lib = KicadSymbolLibrary::from_string(&content).unwrap();
        for name in ["Child", "Grandchild"] {
            let symbol = lib.get_symbol_lazy_as_eda(name).unwrap().unwrap();
            let (value, other) = match flag {
                "in_bom" => (symbol.in_bom, symbol.in_pos_files),
                _ => (symbol.in_pos_files, symbol.in_bom),
            };
            assert_eq!((value, other), (expected, true), "{name}: {content}");
            let raw = symbol.raw_sexp().unwrap().find_list(flag);
            assert_eq!(
                raw.map(|items| items[1].as_atom() == Some("yes"))
                    .unwrap_or(true),
                expected,
                "raw {name}: {content}"
            );
        }
    }
}
