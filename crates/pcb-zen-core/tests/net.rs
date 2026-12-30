use crate::common;

use crate::common::eval_zen;

snapshot_eval!(net_with_symbol, {
    "test.zen" => r#"
        # Create a symbol
        my_symbol = Symbol(
            name = "TestSymbol",
            definition = [
                ("VCC", ["1"]),
            ]
        )

        # Create a net with a symbol
        power_net = Net("POWER", symbol = my_symbol)

        # Print the net directly
        print("Power net:", power_net)
    "#
});

snapshot_eval!(net_symbol_from_library, {
    "C146731.kicad_sym" => include_str!("resources/C146731.kicad_sym"),
    "test.zen" => r#"
        # Load a symbol from a library file
        lib_symbol = Symbol(library = "C146731.kicad_sym")

        # Create a net with the library symbol
        data_net = Net("DATA", symbol = lib_symbol)

        # Print the net directly
        print("Data net:", data_net)
        print("Data net symbol:", data_net.symbol)
    "#
});

snapshot_eval!(net_rejects_invalid_symbol, {
    "test.zen" => r#"
        # Try to create a net with an invalid symbol (should fail)
        Net("TEST", symbol = "not a symbol")
    "#
});

snapshot_eval!(net_symbol_deep_copy, {
    "test.zen" => r#"
        # Create a symbol and a net
        sym1 = Symbol(name = "Symbol1", definition = [("A", ["1"])])
        
        net1 = Net("NET1", symbol = sym1)
        
        # Create another net with the same symbol
        net2 = Net("NET2", symbol = sym1)
        
        # Print both nets
        print("Net1:", net1)
        print("Net1 symbol:", net1.symbol)
        print("Net2:", net2)
        print("Net2 symbol:", net2.symbol)
    "#
});

snapshot_eval!(net_duplicate_names_error, {
    "test.zen" => r#"
        en1 = Net("EN")
        en2 = Net("EN")

        Component(
            name = "U1",
            footprint = File("@kicad-footprints/Resistor_SMD.pretty/R_0402_1005Metric.kicad_mod"),
            pin_defs = {"EN": "1"},
            pins = {"EN": en1},
        )

        Component(
            name = "U2",
            footprint = File("@kicad-footprints/Resistor_SMD.pretty/R_0402_1005Metric.kicad_mod"),
            pin_defs = {"EN": "1"},
            pins = {"EN": en2},
        )

    "#,
});

snapshot_eval!(net_collision_in_child_module_error, {
    "child.zen" => r#"
        sig1 = Net("SIG")
        sig2 = Net("SIG")
    "#,
    "test.zen" => r#"
        Child = Module("child.zen")
        Child(name = "child1")
    "#,
});

snapshot_eval!(net_field_with_direct_type, {
    "test.zen" => r#"
        # Create a net type with direct type constructor
        Signal = builtin.net_type("Signal", frequency=int)
        
        # Create instance
        clk = Signal("CLK", frequency=8000000)
        
        print("clk.frequency:", clk.frequency)
        check(clk.frequency == 8000000, "clk.frequency should be 8000000")
    "#
});

snapshot_eval!(net_field_type_mismatch, {
    "test.zen" => r#"
        # Create a net type with string field
        Power = builtin.net_type("Power", voltage=str)
        
        # This should fail - providing int instead of str
        vcc = Power("VCC", voltage=123)
    "#
});

snapshot_eval!(net_base_attrs_unset, {
    "test.zen" => r#"
        n = Net("N")

        print("has voltage:", hasattr(n, "voltage"))
        print("has impedance:", hasattr(n, "impedance"))
        print("voltage:", n.voltage)
        print("impedance:", n.impedance)
    "#
});

snapshot_eval!(net_cast_base_attrs, {
    "test.zen" => r#"
        Signal = builtin.net_type("Signal")

        sig = Signal("SIG")
        base = Net(sig)

        print("has voltage:", hasattr(base, "voltage"))
        print("has impedance:", hasattr(base, "impedance"))
        print("voltage:", base.voltage)
        print("impedance:", base.impedance)
    "#
});

snapshot_eval!(net_explicit_none_clears_inherited_voltage, {
    "test.zen" => r#"
        Power = builtin.net_type("Power", voltage=field(str | None, default=None))

        vcc = Power("VCC", voltage="5V")
        cleared = Power(vcc, voltage=None)

        print("base voltage:", vcc.voltage)
        print("cleared voltage:", cleared.voltage)
    "#
});

snapshot_eval!(net_field_with_enum, {
    "test.zen" => r#"
        # Create enum and net type with enum field
        Level = enum("LOW", "HIGH")
        Signal = builtin.net_type("Signal", level=Level)
        
        # Create instances
        sig1 = Signal("SIG1", level=Level("HIGH"))
        sig2 = Signal("SIG2", level=Level("LOW"))
        
        print("sig1.level:", sig1.level)
        check(sig1.level == Level("HIGH"), "sig1.level should be HIGH")
    "#
});

snapshot_eval!(net_field_multiple_fields, {
    "test.zen" => r#"
        # Create net type with multiple fields of different types
        Power = builtin.net_type("Power", 
            voltage=field(str, "3.3V"),
            max_current=field(int, 1000),
            regulated=field(bool, True)
        )
        
        # Create instance overriding some defaults
        vcc = Power("VCC", voltage="5V", max_current=2000)
        
        print("vcc.voltage:", vcc.voltage)
        print("vcc.max_current:", vcc.max_current)
        print("vcc.regulated:", vcc.regulated)
        
        check(vcc.voltage == "5V", "voltage override should work")
        check(vcc.max_current == 2000, "max_current override should work")
        check(vcc.regulated == True, "regulated default should apply")
    "#
});

snapshot_eval!(interface_net_template_naming, {
    "test.zen" => r#"
        # Test interface net naming - always includes field name with prefix
        
        # Create a regular net
        net = Net("REGULAR_VCC")
        
        # Define single-net interface
        Power = interface(
            NET = Net("VCC"),
        )
        
        # Create power interface instance - always suffixes field name
        power = Power("POWER")
        
        print("regular net:", net.name)
        print("interface net:", power.NET.name)
        
        # Check that interface includes field name with prefix
        check(power.NET.name == "POWER_VCC", "Interface net should include field name suffix")
    "#,
});

#[test]
fn net_dir_lists_net_attribute() {
    let result = common::eval_zen(vec![(
        "test.zen".to_string(),
        r#"
        Power = interface(
            NET = Net("VCC"),
        )

        power = Power("POWER")
        net = Net("SIG")

        check("NET" in dir(power.NET), "dir(power.NET) should include NET")
        check("NET" in dir(net), "dir(net) should include NET")
    "#
        .to_string(),
    )]);

    assert!(result.is_success(), "eval failed: {:?}", result.diagnostics);
}

snapshot_eval!(net_type_cast_preserves_name_across_modules, {
    "interfaces.zen" => r#"
        # Typed net definitions for testing net type promotion
        Power = builtin.net_type("Power")
        Ground = builtin.net_type("Ground")
    "#,
    "component.zen" => r#"
        # Component expecting plain Net (not Power/Ground typed net)
        P1 = io(Net)
        P2 = io(Net)

        Component(
            name = "R",
            prefix = "R",
            footprint = File("@kicad-footprints/Resistor_SMD.pretty/R_0402_1005Metric.kicad_mod"),
            pin_defs = {"P1": "1", "P2": "2"},
            pins = {"P1": P1, "P2": P2},
            type = "resistor",
            properties = {"value": "10kOhm"},
        )
    "#,
    "child.zen" => r#"
        # Child module that receives Power/Ground typed nets and passes to component
        load("interfaces.zen", "Power", "Ground")
        
        io_V3V3 = io(Power)
        io_GND = io(Ground)
        
        Resistor = Module("component.zen")
        
        # This should trigger net type cast: Power/Ground -> Net
        # The net names should be preserved
        R1 = Resistor(name = "R1", P1 = io_V3V3, P2 = io_GND)
    "#,
    "test.zen" => r#"
        # Parent module that creates typed nets with specific names
        load("interfaces.zen", "Power", "Ground")
        
        Child = Module("child.zen")
        
        V3V3 = Power("3V3")
        GND = Ground()
        
        print("Created Power:", V3V3.name)
        print("Created Ground:", GND.name)
        
        Child(name = "child", io_V3V3 = V3V3, io_GND = GND)
        
        # Verify net names are preserved (typed nets don't have field suffix)
        check(V3V3.name == "3V3", "Power net should be '3V3'")
        check(GND.name == "GND", "Ground net should be 'GND'")
    "#
});

snapshot_eval!(power_ground_have_default_symbols, {
    "interfaces.zen" => r#"
        Power = builtin.net_type(
            "Power",
            symbol=field(Symbol, default=Symbol(name="VCC", definition=[("VCC", ["1"])])),
            voltage=str,
        )

        Ground = builtin.net_type(
            "Ground",
            symbol=field(Symbol, default=Symbol(name="GND", definition=[("GND", ["1"])])),
        )

        Analog = builtin.net_type("Analog")
        Gpio = builtin.net_type("Gpio")
        Pwm = builtin.net_type("Pwm")
    "#,
    "test.zen" => r#"
        load("interfaces.zen", "Power", "Ground", "Analog", "Gpio", "Pwm")

        # Test that Power has default symbol
        vcc = Power("VCC")
        print("Power net:", vcc)
        print("Power symbol:", vcc.symbol)
        check(vcc.symbol != None, "Power should have default symbol")

        # Test that Ground has default symbol
        gnd = Ground("GND")
        print("Ground net:", gnd)
        print("Ground symbol:", gnd.symbol)
        check(gnd.symbol != None, "Ground should have default symbol")

        # Test that Analog/Gpio/Pwm work (no default symbols expected)
        analog = Analog("ANALOG")
        gpio = Gpio("GPIO")
        pwm = Pwm("PWM")

        print("Analog net:", analog.name)
        print("Gpio net:", gpio.name)
        print("Pwm net:", pwm.name)
    "#
});

#[test]
fn net_field_physical_value_coerces_from_string() {
    let result = common::eval_zen(vec![(
        "test.zen".to_string(),
        r#"
        Power = builtin.net_type("Power", voltage=Voltage)

        vcc = Power("VCC", voltage="5V")
        check(vcc.voltage == Voltage("5V"), "voltage string should coerce to Voltage")
    "#
        .to_string(),
    )]);

    assert!(result.is_success(), "eval failed: {:?}", result.diagnostics);
}

#[test]
fn net_field_physical_value_coerces_from_string_with_field_default() {
    let result = common::eval_zen(vec![(
        "test.zen".to_string(),
        r#"
        Ground = builtin.net_type("Ground", voltage=field(Voltage, default=Voltage("0V")))

        gnd = Ground("GND", voltage="0V")
        check(gnd.voltage == Voltage("0V"), "field(...) voltage string should coerce to Voltage")
    "#
        .to_string(),
    )]);

    assert!(result.is_success(), "eval failed: {:?}", result.diagnostics);
}

#[test]
fn net_field_nullable_voltage_coerces_from_string() {
    let result = common::eval_zen(vec![(
        "test.zen".to_string(),
        r#"
        Power = builtin.net_type("Power", voltage=field(Voltage | None, default=None))

        vcc = Power("VCC", voltage="3.3V")
        check(vcc.voltage == Voltage("3.3V"), "nullable field(...) voltage string should coerce to Voltage")
    "#
        .to_string(),
    )]);

    assert!(result.is_success(), "eval failed: {:?}", result.diagnostics);
}

#[test]
fn net_field_nullable_impedance_coerces_from_string() {
    let result = common::eval_zen(vec![(
        "test.zen".to_string(),
        r#"
        Net = builtin.net_type("Net", impedance=field(Impedance | None, default=None))

        clk = Net("CLK", impedance="50")
        check(clk.impedance == Impedance("50"), "nullable field(...) impedance string should coerce to Impedance")
    "#
        .to_string(),
    )]);

    assert!(result.is_success(), "eval failed: {:?}", result.diagnostics);
}

#[test]
fn net_field_composed_physical_type_coerces_from_string() {
    let result = common::eval_zen(vec![(
        "test.zen".to_string(),
        r#"
        SlewNet = builtin.net_type(
            "SlewNet",
            slew_rate=field((Voltage / builtin.Time) | None, default=None),
        )

        signal = SlewNet("SIGNAL", slew_rate="5V/us")
        check(signal.slew_rate.unit == "V/s", "composed field should retain dimensions")
        check(signal.slew_rate.value == 5000000, "composed field should apply prefixes")
    "#
        .to_string(),
    )]);

    assert!(result.is_success(), "eval failed: {:?}", result.diagnostics);
}

#[test]
fn loaded_net_field_nullable_voltage_coerces_from_string() {
    let result = common::eval_zen(vec![
        (
            "lib.zen".to_string(),
            r#"
            Power = builtin.net_type("Power", voltage=field(Voltage | None, default=None))
        "#
            .to_string(),
        ),
        (
            "test.zen".to_string(),
            r#"
            load("lib.zen", "Power")

            vcc = Power("VCC", voltage="3.3V")
            check(vcc.voltage == Voltage("3.3V"), "loaded nullable field(...) voltage string should coerce to Voltage")
        "#
            .to_string(),
        ),
    ]);

    assert!(result.is_success(), "eval failed: {:?}", result.diagnostics);
}

#[test]
fn net_constructor_positional_cast_preserves_behavior() {
    let result = eval_zen(vec![(
        "test.zen".to_string(),
        r#"
            Power = builtin.net_type("Power")

            other_net = Net("SIG")
            power = Power(other_net)

            Component(
                name = "U1",
                footprint = File("@kicad-footprints/Resistor_SMD.pretty/R_0402_1005Metric.kicad_mod"),
                pin_defs = {"P1": "1"},
                pins = {"P1": power},
                skip_bom = True,
            )

            check(power.name == "SIG", "positional cast should preserve the base net name")
        "#
        .to_string(),
    )]);

    assert!(
        !result.diagnostics.has_errors(),
        "did not expect errors, got: {:?}",
        result.diagnostics
    );

    let eval_output = result.output.expect("expected eval output");
    let sch_result = eval_output.to_schematic_with_diagnostics();
    assert!(
        !sch_result.diagnostics.has_errors(),
        "schematic conversion failed: {:?}",
        sch_result.diagnostics
    );
    let schematic = sch_result.output.expect("expected schematic output");
    assert_eq!(schematic.nets["SIG"].kind, "Net");
}

snapshot_netlist_eval!(net_property_conflict_warns, {
    "test.zen" => r#"
        load("@stdlib/units.zen", "Impedance")
        load("@stdlib/interfaces.zen", "DiffPair")

        p = Net("P")
        n = Net("N")
        first = DiffPair(P=p, N=n, impedance=Impedance(90))
        second = DiffPair(P=p, N=n, impedance=Impedance(100))

        Component(
            name = "U1",
            footprint = File("@kicad-footprints/Resistor_SMD.pretty/R_0402_1005Metric.kicad_mod"),
            pin_defs = {"1": "1", "2": "2"},
            pins = {"1": first.P, "2": first.N},
            skip_bom = True,
        )
        Component(
            name = "U2",
            footprint = File("@kicad-footprints/Resistor_SMD.pretty/R_0402_1005Metric.kicad_mod"),
            pin_defs = {"1": "1", "2": "2"},
            pins = {"1": second.P, "2": second.N},
            skip_bom = True,
        )
    "#
});

#[test]
fn diff_pair_and_nested_interfaces_keep_distinct_nets() {
    let result = eval_zen(vec![(
        "test.zen".to_string(),
        r#"
load("@stdlib/interfaces.zen", "DiffPair", "Usb2", "Usb3")

dp = DiffPair("DP")
usb2 = Usb2("USB")
usb3 = Usb3("U3")

shared = Net("SHARED")
Aliased = interface(D=DiffPair(P=shared, N=shared))
aliased = Aliased("AL")

Component(
    name = "U1",
    footprint = File("@kicad-footprints/Resistor_SMD.pretty/R_0402_1005Metric.kicad_mod"),
    pin_defs = {"1": "1", "2": "2", "3": "3", "4": "4", "5": "5", "6": "6", "7": "7", "8": "8"},
    pins = {
        "1": dp.P,
        "2": dp.N,
        "3": usb2.D.P,
        "4": usb2.D.N,
        "5": usb3.SSTX.P,
        "6": usb3.SSRX.P,
        "7": aliased.D.P,
        "8": aliased.D.N,
    },
    skip_bom = True,
)
"#
        .to_string(),
    )]);

    assert!(
        !result.diagnostics.has_errors(),
        "did not expect errors, got: {:?}",
        result.diagnostics
    );

    let schematic = result
        .output
        .expect("expected eval output")
        .to_schematic_with_diagnostics()
        .output
        .expect("expected schematic output");

    let distinct: std::collections::HashSet<_> = [
        "DP_P",
        "DP_N",
        "USB_D_P",
        "USB_D_N",
        "U3_SSTX_P",
        "U3_SSRX_P",
    ]
    .iter()
    .map(|name| schematic.nets[*name].id)
    .collect();
    assert_eq!(distinct.len(), 6);
    assert_eq!(schematic.nets["AL_D_SHARED"].ports.len(), 2);
}

#[test]
fn net_ids_survive_edits_to_other_modules() {
    let build = |extra: &str| {
        let module = |extra: &str| {
            format!(
                r#"
Net = builtin.net_type("Net")
IN = io(Net)
{extra}
mid = Net()
Component(
    name = "U1",
    footprint = File("@kicad-footprints/Resistor_SMD.pretty/R_0402_1005Metric.kicad_mod"),
    pin_defs = {{"1": "1", "2": "2"}},
    pins = {{"1": IN, "2": mid}},
    skip_bom = True,
)
"#
            )
        };
        let board = r#"
Net = builtin.net_type("Net")
sig = Net()
Module("A.zen")(name = "A", IN = sig)
Module("B.zen")(name = "B", IN = sig)
"#;
        eval_zen(vec![
            ("A.zen".to_string(), module(extra)),
            ("B.zen".to_string(), module("")),
            ("board.zen".to_string(), board.to_string()),
        ])
        .output
        .expect("expected eval output")
        .to_schematic_with_diagnostics()
        .output
        .expect("expected schematic output")
    };

    let before = build("");
    let after = build("extra = Net()");
    assert!(after.nets.contains_key("A.extra"));
    for (name, net) in &before.nets {
        assert_eq!(after.nets[name].id, net.id, "{name}");
    }

    // Module signatures refer to nets by the same ids.
    let module_ios: Vec<_> = after
        .instances
        .values()
        .filter_map(|instance| match instance.attributes.get("__signature") {
            Some(pcb_sch::AttributeValue::Json(signature)) => {
                signature["parameters"][0]["value"]["Net"]["id"].as_u64()
            }
            _ => None,
        })
        .collect();
    assert_eq!(module_ios, [after.nets["sig"].id; 2]);
}
