use ipc2581::Ipc2581;

use super::*;
use crate::geom::path::{ContourBuf, PathCmd};
use crate::geom::{LineCap, Paint, StrokeStyle};
use crate::import::ipc2581::import_design;

fn import(xml: &str) -> Design {
    import_design(&Ipc2581::parse(xml).unwrap(), Resolution::default()).unwrap()
}

/// Every drilled opening of the Board scope, which its one occurrence holds.
fn board_holes(imported: &Design, resolution: Resolution) -> Result<Vec<PhysicalHole>> {
    imported.physical_holes_of(ArtworkScope::Board, LayoutOccurrenceId::Root, resolution)
}

fn board_image(imported: &Design, layer: &str) -> ContourSet {
    let layer = imported.layer_id(layer).unwrap();
    imported
        .composed_layer_image(layer, ArtworkScope::Board, Resolution::default())
        .unwrap()
}

/// Whether `image` leaves `hole` open, up to the uncertainty of both.
fn is_cut_out(image: &ContourSet, hole: &ContourSet) -> bool {
    let core = hole.disk_erode(image.uncertainty_mm + hole.uncertainty_mm);
    image.intersection(&core.unwrap()).unwrap().is_empty()
}

fn termination_of<'a>(
    imported: &Design,
    terminations: &'a [PhysicalTermination],
    designator: &str,
    pin: &str,
) -> &'a PhysicalTermination {
    let named = |termination: &&PhysicalTermination| {
        imported.resolve(termination.pin) == pin
            && imported
                .component_definition(termination.component.component)
                .and_then(|component| component.source.ref_des)
                .is_some_and(|reference| imported.resolve(reference) == designator)
    };
    terminations.iter().find(named).unwrap()
}

#[test]
fn stacked_spans_share_no_depth_but_single_layer_spans_meet_their_layer() {
    let mut interner = ipc2581::Interner::default();
    let layers = ["L1", "D1", "L2", "D2", "L3"].map(|name| interner.intern(name));
    let [l1, _, l2, _, l3] = layers;
    let span = |from, to| FeatureSpan::FromTo {
        from: Some(from),
        to: Some(to),
    };
    let overlap = |left, right| feature_spans_overlap(left, right, Some(&layers));
    assert!(!overlap(span(l1, l2), span(l2, l3)), "stacked microvias");
    assert!(overlap(span(l1, l3), span(l2, l3)), "nested spans");
    assert!(
        overlap(span(l1, l2), FeatureSpan::Layer(l2)),
        "terminal layer"
    );
    assert!(
        overlap(span(l1, l3), FeatureSpan::Layer(l2)),
        "interior layer"
    );
    assert!(!overlap(span(l1, l2), FeatureSpan::Layer(l3)));
    assert!(
        feature_spans_overlap(span(l1, l2), span(l2, l3), None),
        "an unresolved order keeps the shared terminal layer as evidence"
    );
}

#[test]
fn physical_associations_propagate_geometry_budget_errors() {
    let imported = import(physical_fixture());
    let scope = ArtworkScope::Board;
    let coarse = Resolution::default();
    let fine = coarse.with_accuracy(crate::geom::GeometryAccuracy::new(0.0001).unwrap());
    let lands = imported.physical_lands(scope, coarse).unwrap();

    // Individually valid images can exceed the tighter budget when combined.
    let hole_error = imported
        .derive_physical_holes(scope, &lands, &|_| true, fine)
        .unwrap_err();
    let mask_error = imported.mask_openings(scope, &lands, fine).unwrap_err();
    let terminations = imported.derive_physical_terminations(&lands);
    let mut holes = board_holes(&imported, fine).unwrap();
    holes[0].span = FeatureSpan::ThroughBoard;
    let assembly_error = imported
        .attach_hole_terminations(&lands, &terminations, &mut holes)
        .unwrap_err();
    for error in [hole_error, mask_error, assembly_error] {
        assert!(
            matches!(
                error.downcast_ref::<crate::geom::AccuracyError>(),
                Some(crate::geom::AccuracyError::BudgetExceeded { .. })
            ),
            "{error}"
        );
    }
}

#[test]
fn domain_queries_do_not_materialize_unrelated_layers() {
    // Neither a paste layer nor a hole-protection layer is any business
    // of the land and opening queries.
    for function in ["SOLDERPASTE", "HOLEFILL"] {
        let xml = physical_fixture().replace(
            "<Layer name=\"PASTE\" layerFunction=\"SOLDERPASTE\"",
            &format!("<Layer name=\"PASTE\" layerFunction=\"{function}\""),
        );
        let mut imported = import(&xml);
        make_artwork_invalid(&mut imported, "PASTE");

        let lands = imported.physical_lands(ArtworkScope::Board, Resolution::default());
        assert_eq!(lands.unwrap().len(), 7);
        let holes = board_holes(&imported, Resolution::default()).unwrap();
        assert_eq!(holes.len(), 1);
        assert_eq!(holes[0].termination, Association::Unresolved);
        assert!(holes[0].protection.is_empty());
        assert!(
            imported
                .physical_view(ArtworkScope::Board, Resolution::default())
                .unwrap_err()
                .to_string()
                .contains("mixes Fill and Stroke paths"),
            "{function}"
        );
    }
}

#[test]
fn a_sided_hole_fill_closes_only_its_own_surface() {
    // A through hole on an unsided drill layer under fill declared on
    // the top side alone. The same fill covers a hole from the top whose
    // depth the source leaves out, which no fill is known to close.
    let xml = physical_fixture()
            .replace(
                "<Layer name=\"DRILL\"",
                r#"<Layer name="FILL" layerFunction="HOLEFILL" side="TOP" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="BOTTOM"/></Layer>
      <Layer name="OPEN_DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="TOP"/></Layer>
      <Layer name="DRILL""#,
            )
            .replace(
                "      </Step>",
                r#"        <LayerFeature layerRef="FILL"><Set><Features><Location x="5" y="5"/><Location x="8" y="5"/><StandardPrimitiveRef id="paste"/></Features></Set></LayerFeature>
        <LayerFeature layerRef="OPEN_DRILL"><Set><Hole name="H2" diameter="0.3" platingStatus="PLATED" plusTol="0" minusTol="0" x="8" y="5"/></Set></LayerFeature>
      </Step>"#,
            );
    Ipc2581::validate(&xml).unwrap();
    let imported = import(&xml);
    let copper = ["TOP", "BOTTOM"].map(|name| {
        let layer = imported.layer_id(name).unwrap();
        imported.layer_definition(layer).unwrap().name
    });
    let [top, bottom] = imported
        .surface_openings(ArtworkScope::Board, copper, Resolution::default())
        .unwrap();
    let hole = Point::new(5.0, 5.0);
    assert!(!top.contains_point(hole));
    assert!(bottom.contains_point(hole));
    assert!(top.contains_point(Point::new(8.0, 5.0)));
}

#[test]
fn assembly_view_matches_physical_view_on_assembly_facts() {
    // A spanned plated hole under a hole-fill feature, so the full view
    // carries protection evidence the assembly view leaves out.
    let xml = physical_fixture()
            .replace(
                "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\"/>",
                r#"<Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="BOTTOM"/></Layer>
      <Layer name="FILL" layerFunction="HOLEFILL" side="ALL" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="BOTTOM"/></Layer>"#,
            )
            .replace(
                "      </Step>",
                r#"        <LayerFeature layerRef="FILL"><Set><Features><Location x="5" y="5"/><StandardPrimitiveRef id="paste"/></Features></Set></LayerFeature>
      </Step>"#,
            );
    Ipc2581::validate(&xml).unwrap();
    let mut imported = import(&xml);
    let (scope, resolution) = (ArtworkScope::Board, Resolution::default());
    let full = imported.physical_view(scope, resolution).unwrap();
    assert!(!full.mask_openings.is_empty());
    assert!(!full.holes[0].protection.is_empty());
    assert!(full.holes[0].termination.resolved().is_some());
    assert!(
        full.paste_islands
            .iter()
            .any(|island| island.termination.resolved().is_some())
    );
    let holes = full
        .holes
        .iter()
        .map(|hole| AssemblyHole {
            id: hole.id,
            image: hole.image.clone(),
            plating: hole.plating,
            termination: hole.termination.clone(),
            termination_basis: hole.termination_basis,
            pad: hole.pad.clone(),
        })
        .collect::<Vec<_>>();
    let expected = format!(
        "{:?}",
        (&full.lands, &full.terminations, &full.paste_islands, &holes)
    );
    let narrow = |imported: &Design| {
        let view = imported.assembly_view(scope, resolution).unwrap();
        format!(
            "{:?}",
            (
                view.lands,
                view.terminations,
                view.paste_islands,
                view.holes
            )
        )
    };
    assert_eq!(narrow(&imported), expected);

    // Mask and hole-protection artwork no physical view accepts leaves
    // the assembly facts unchanged.
    make_artwork_invalid(&mut imported, "MASK");
    make_artwork_invalid(&mut imported, "FILL");
    assert!(imported.physical_view(scope, resolution).is_err());
    assert_eq!(narrow(&imported), expected);

    // Paste artwork is the assembly view's own business.
    make_artwork_invalid(&mut imported, "PASTE");
    let error = imported.assembly_view(scope, resolution).unwrap_err();
    assert!(error.to_string().contains("mixes Fill and Stroke paths"));
}

#[test]
fn unresolved_hole_spans_keep_land_links_without_geometry_association() {
    let xml = physical_fixture().replace(
            "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\"/>",
            "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\"><Span fromLayer=\"TOP\"/></Layer>",
        );
    Ipc2581::validate(&xml).expect("one-ended drill span conforms to IPC-2581C");
    let imported = import(&xml);
    let holes = board_holes(&imported, Resolution::default()).unwrap();

    assert_eq!(holes.len(), 1);
    assert_eq!(holes[0].lands.len(), 2);
    assert!(
        holes[0]
            .lands
            .iter()
            .any(|association| matches!(association.land, Association::Resolved(_)))
    );
    assert_eq!(holes[0].termination, Association::Unresolved);
    assert_eq!(
        imported
            .physical_view(ArtworkScope::Board, Resolution::default())
            .unwrap()
            .holes[0]
            .termination,
        Association::Unresolved
    );
}

#[test]
fn slot_land_links_survive_routing_without_changing_final_copper() {
    for height in [0.4, 1.2] {
        let xml = physical_fixture().replace(
                "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\"/>",
                "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\"><Span fromLayer=\"TOP\" toLayer=\"BOTTOM\"/></Layer>",
            ).replace(
                "<Hole name=\"H1\" diameter=\"0.3\" platingStatus=\"PLATED\" plusTol=\"0\" minusTol=\"0\" x=\"5\" y=\"5\"/>",
                &format!("<SlotCavity name=\"S1\" platingStatus=\"PLATED\" plusTol=\"0\" minusTol=\"0\"><Location x=\"5\" y=\"5\"/><Oval width=\"2\" height=\"{height}\"/></SlotCavity>"),
            );
        Ipc2581::validate(&xml).unwrap();
        let imported = import(&xml);
        let holes = board_holes(&imported, Resolution::default()).unwrap();
        assert_eq!(holes.len(), 1);
        let hole = &holes[0];
        assert_eq!(hole.kind, PhysicalHoleKind::Slot);
        let top = imported.layer_id("TOP").unwrap();
        let link = hole.lands.iter().find(|link| link.layer == top).unwrap();
        let land = *link
            .land
            .resolved()
            .expect("routing must not erase source identity");
        let source = imported.feature_definition(land.0.feature).unwrap();
        assert_eq!(source.center, Point::new(5.0, 5.0));
        let final_lands = imported
            .physical_lands(ArtworkScope::Board, Resolution::default())
            .unwrap();
        let residue = final_lands.iter().find(|candidate| candidate.id == land);
        if height < 1.0 {
            let residue = residue.expect("narrow slot leaves copper on both sides");
            assert_eq!(residue.image.connected_components().len(), 2);
            assert!(residue.image.intersection(&hole.image).unwrap().is_empty());
        } else {
            assert!(residue.is_none(), "wide slot removes all land copper");
        }
        let view = imported
            .physical_view(ArtworkScope::Board, Resolution::default())
            .unwrap();
        assert_eq!(view.lands.len(), final_lands.len());
        assert_eq!(
            view.holes[0]
                .lands
                .iter()
                .find(|link| link.layer == top)
                .unwrap()
                .land,
            Association::Resolved(land)
        );
        // The slot sits inside its pin's source land, so it serves that
        // pin even though it clears the copper it overlaps. A wide slot
        // leaves no surviving copper and so no termination.
        let termination = view
            .terminations
            .iter()
            .find(|termination| termination.lands.contains(&land))
            .map(|termination| termination.id);
        assert_eq!(termination.is_some(), height < 1.0);
        let expected = termination.map_or(Association::Unresolved, Association::Resolved);
        assert_eq!(view.holes[0].termination, expected);
        let assembly = imported
            .assembly_view(ArtworkScope::Board, Resolution::default())
            .unwrap();
        assert_eq!(assembly.holes[0].termination, expected);
    }
}

#[test]
fn source_contacts_survive_complete_routing_and_clearing_in_a_panel() {
    for clear in [false, true] {
        let mut pads = String::new();
        let mut slots = String::new();
        for (x, y) in [(10, 20), (10, 22), (8, 20), (8, 22)] {
            pads.push_str(&format!(r#"<Set><Pad padstackDefRef="P"><Location x="{x}" y="{y}"/><StandardPrimitiveRef id="land"/><PinRef componentRef="J1" pin="S1"/></Pad></Set>"#));
            let height = if clear { 0.4 } else { 1.2 };
            slots.push_str(&format!(r#"<Set geometry="P"><SlotCavity name="slot-{x}-{y}" platingStatus="PLATED" plusTol="0" minusTol="0"><Location x="{x}" y="{y}"/><Oval width="1.8" height="{height}"/></SlotCavity></Set>"#));
            if clear {
                pads.push_str(&format!(r#"<Set polarity="NEGATIVE"><Features><Location x="{x}" y="{y}"/><StandardPrimitiveRef id="clear"/></Features></Set>"#));
            }
        }
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="ASSEMBLY"/><StepRef name="panel"/>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="land"><Circle diameter="1"/></EntryStandard>
      <EntryStandard id="clear"><Circle diameter="1.5"/></EntryStandard>
    </DictionaryStandard>
  </Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
    <Layer name="ROUT" layerFunction="ROUT" side="ALL" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="TOP"/></Layer>
    <Step name="board" type="BOARD">
      <PadStackDef name="P"/>
      <Component refDes="J1" packageRef="pkg" part="part" layerRef="TOP" mountType="THMT"><Xform rotation="90"/><Location x="10" y="20"/></Component>
      <LayerFeature layerRef="TOP">{pads}</LayerFeature>
      <LayerFeature layerRef="ROUT">{slots}</LayerFeature>
    </Step>
    <Step name="panel" type="PALLET"><StepRepeat stepRef="board" x="100" y="50" nx="2" ny="1" dx="30" dy="0" mirror="true"/></Step>
  </CadData></Ecad>
</IPC-2581>"#
        );
        let accuracy = crate::geom::GeometryAccuracy::new(0.001).unwrap();
        let resolution = Resolution::default().with_accuracy(accuracy);
        let imported = import_design(&Ipc2581::parse(&xml).unwrap(), resolution).unwrap();
        for (scope, count) in [(ArtworkScope::Board, 4), (ArtworkScope::ArrayFlattened, 8)] {
            let view = imported.physical_view(scope, resolution).unwrap();
            assert!(view.lands.is_empty(), "all final copper must stay removed");
            assert_eq!(view.source_lands.len(), count);
            assert_eq!(view.holes.len(), count);
            let by_id = view
                .source_lands
                .iter()
                .map(|land| (land.id, land))
                .collect::<HashMap<_, _>>();
            let mut linked = BTreeSet::new();
            for hole in &view.holes {
                assert_eq!(hole.lands.len(), 1);
                let id = *hole.lands[0].land.resolved().unwrap();
                let land = by_id[&id];
                assert_eq!(imported.resolve(land.pin.unwrap()), "S1");
                assert_eq!(land.component.resolved().unwrap().layout, id.0.layout);
                assert!(!land.image.is_empty());
                assert_eq!(hole.at, land.at);
                assert_eq!(hole.board, land.board);
                assert!(
                    linked.insert(id),
                    "each slot must link a distinct source land"
                );
            }
            assert_eq!(linked.len(), count);

            // One occurrence's openings are the scope's, derived alone.
            let facts = |hole: &PhysicalHole| {
                let lands = hole.lands.iter();
                let lands = lands.map(|link| (link.layer, link.land.clone()));
                (hole.id, hole.at, hole.board, lands.collect::<Vec<_>>())
            };
            let mut alone = Vec::new();
            for (_, occurrence) in imported.layout_occurrences(scope).unwrap() {
                let holes = imported
                    .physical_holes_of(scope, occurrence, resolution)
                    .unwrap();
                assert!(holes.iter().all(|hole| hole.id.0.layout == occurrence));
                alone.extend(holes.iter().map(facts));
            }
            alone.sort_by_key(|(id, ..)| *id);
            assert_eq!(alone, view.holes.iter().map(facts).collect::<Vec<_>>());
        }
    }
}

fn spanned_slot_fixture(order: [&str; 3], clear_inner: bool) -> String {
    let layers = order
        .map(|name| {
            let side = match name {
                "L0" => "TOP",
                "L1" => "INTERNAL",
                "L2" => "BOTTOM",
                _ => unreachable!(),
            };
            format!(
                r#"<Layer name="{name}" layerFunction="SIGNAL" side="{side}" polarity="POSITIVE"/>"#
            )
        })
        .join("\n");
    let clear = if clear_inner {
        r#"<Set polarity="NEGATIVE"><Features><Location x="0" y="0"/><Contour><Polygon>
              <PolyBegin x="-3" y="-3"/><PolyStepSegment x="3" y="-3"/>
              <PolyStepSegment x="3" y="3"/><PolyStepSegment x="-3" y="3"/>
              <PolyStepSegment x="-3" y="-3"/>
            </Polygon></Contour></Features></Set>"#
    } else {
        ""
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/>
    <DictionaryStandard units="MILLIMETER"><EntryStandard id="land"><Oval width="2.6" height="1"/></EntryStandard></DictionaryStandard>
  </Content>
  <Ecad name="design"><CadHeader units="MILLIMETER"/><CadData>
    {layers}
    <Layer name="ROUT" layerFunction="ROUT" side="ALL" polarity="POSITIVE"><Span fromLayer="L0" toLayer="L2"/></Layer>
    <Stackup name="stack"><StackupGroup name="group">
      <StackupLayer layerOrGroupRef="L2" sequence="2"/>
      <StackupLayer layerOrGroupRef="L0" sequence="0"/>
      <StackupLayer layerOrGroupRef="L1" sequence="1"/>
    </StackupGroup></Stackup>
    <Step name="board" type="BOARD">
      <PadStackDef name="P"/>
      <LayerFeature layerRef="L0"><Set><Pad padstackDefRef="P"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad></Set></LayerFeature>
      <LayerFeature layerRef="L1"><Set><Pad padstackDefRef="P"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad></Set>{clear}</LayerFeature>
      <LayerFeature layerRef="L2"><Set><Pad padstackDefRef="P"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad></Set></LayerFeature>
      <LayerFeature layerRef="ROUT"><Set geometry="P">
        <SlotCavity name="slot" platingStatus="PLATED" plusTol="0" minusTol="0"><Location x="0" y="0"/><Oval width="2" height="0.6"/></SlotCavity>
      </Set></LayerFeature>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#
    )
}

#[test]
fn hole_land_links_follow_physical_order_under_declaration_permutations() {
    for order in [["L0", "L1", "L2"], ["L2", "L0", "L1"], ["L1", "L2", "L0"]] {
        let xml = spanned_slot_fixture(order, true);
        let imported = import(&xml);
        let holes = board_holes(&imported, Resolution::default()).unwrap();
        assert_eq!(holes.len(), 1);
        assert!(board_image(&imported, "L1").is_empty());
        let linked_layers = holes[0]
            .lands
            .iter()
            .map(|link| {
                assert!(link.land.resolved().is_some());
                imported.resolve(imported.layer_definitions[link.layer.0 as usize].name)
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            linked_layers,
            BTreeSet::from(["L0", "L1", "L2"]),
            "declarations {order:?}"
        );
    }
}

#[test]
fn a_drill_over_several_lands_of_its_padstack_links_those_at_its_location() {
    // The x of each L0 land linked to the opening at x = 0, or none when the
    // association is ambiguous.
    let linked = |lands: [&str; 2]| {
        let pad = |x: &str| {
            format!(
                r#"<Pad padstackDefRef="P"><Location x="{x}" y="0"/><StandardPrimitiveRef id="land"/></Pad>"#
            )
        };
        let layer = |pads: &str| format!(r#"<LayerFeature layerRef="L0"><Set>{pads}</Set>"#);
        let source = spanned_slot_fixture(["L0", "L1", "L2"], false);
        let xml = source.replace(&layer(&pad("0")), &layer(&lands.map(pad).concat()));
        assert_ne!(xml, source);
        let imported = import(&xml);
        let l0 = imported.layer_id("L0").unwrap();
        let holes = board_holes(&imported, Resolution::default()).unwrap();
        holes[0]
            .lands
            .iter()
            .filter(|link| link.layer == l0)
            .map(|link| {
                let land = link.land.resolved()?;
                Some(imported.feature_definition(land.0.feature)?.center.x)
            })
            .collect::<Option<Vec<_>>>()
    };
    // The neighbour's land comes first in the file.
    assert_eq!(linked(["0.5", "0"]), Some(vec![0.0]));
    assert_eq!(linked(["0", "0"]), Some(vec![0.0, 0.0]));
    assert_eq!(linked(["0.5", "-0.5"]), None);
}

#[test]
fn slot_cutouts_follow_physical_order_under_declaration_permutations() {
    let mut reference = None;
    for order in [["L0", "L1", "L2"], ["L2", "L0", "L1"], ["L1", "L2", "L0"]] {
        let xml = spanned_slot_fixture(order, false);
        let imported = import(&xml);
        let holes = board_holes(&imported, Resolution::default()).unwrap();
        for name in ["L0", "L1", "L2"] {
            let image = board_image(&imported, name);
            assert!(!image.is_empty());
            assert!(
                is_cut_out(&image, &holes[0].image),
                "{name}, declarations {order:?}"
            );
            let expected = reference.get_or_insert_with(|| image.clone());
            assert!(image.difference(expected).unwrap().is_empty());
            assert!(expected.difference(&image).unwrap().is_empty());
        }
    }
}

#[test]
fn tied_stackup_sequences_keep_source_order() {
    // KiCad 9 numbers every ply of a multi-ply dielectric the same.
    let xml =
        spanned_slot_fixture(["L0", "L1", "L2"], false).replace("sequence=\"1\"", "sequence=\"0\"");
    let imported = import(&xml);
    let holes = board_holes(&imported, Resolution::default()).unwrap();
    assert_eq!(holes.len(), 1);
    assert_eq!(holes[0].lands.len(), 3);
}

#[test]
fn invalid_or_ambiguous_physical_stacks_do_not_fall_back_to_declarations() {
    let xml = spanned_slot_fixture(["L0", "L1", "L2"], false);
    for (from, to, message) in [
        ("sequence=\"1\"", "", "mixes numbered and unnumbered"),
        (
            "layerOrGroupRef=\"L1\"",
            "layerOrGroupRef=\"L0\"",
            "repeats a layer reference",
        ),
        (
            "<StackupLayer layerOrGroupRef=\"L1\" sequence=\"1\"/>",
            "",
            "omits declared copper",
        ),
        (
            "</Stackup>",
            "</Stackup><Stackup name=\"extra\"/>",
            "exactly one stackup",
        ),
    ] {
        // Import reports the unusable order and keeps going; the
        // association query, which cannot answer without it, rejects it.
        let invalid = Ipc2581::parse(&xml.replace(from, to)).unwrap();
        let imported = import_design(&invalid, Resolution::default()).unwrap();
        assert!(
            imported
                .geometry
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains(message)),
            "{:?}",
            imported.geometry.diagnostics
        );
        let error = board_holes(&imported, Resolution::default()).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
}

#[test]
fn slot_extraction_degrades_under_a_malformed_stackup() {
    let xml = spanned_slot_fixture(["L0", "L1", "L2"], false)
        .replace(" sequence=\"1\"", "")
        .replace(
            "<Stackup name=",
            "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\"/><Stackup name=",
        );
    for z_axis in [false, true] {
        let xml = if z_axis {
            xml.replace("</SlotCavity>", "<MaterialCut depth=\"0.1\"/></SlotCavity>")
        } else {
            xml.clone()
        };
        let ipc = Ipc2581::parse(&xml).unwrap();
        let cad = &ipc.ecad().unwrap().cad_data;
        // Without a physical order the slot reaches only the layers its
        // span names: L0 and L2, never the L1 between them.
        for (name, through_slots) in [("ROUT", 1), ("DRILL", 0), ("L0", 1), ("L1", 0)] {
            let layer = cad
                .layers
                .iter()
                .find(|layer| ipc.resolve(layer.name) == name)
                .unwrap();
            let document = crate::import::ipc2581::extract_step_layer_local(
                &ipc,
                &cad.steps[0],
                &cad.layers,
                layer,
                name,
                Resolution::default(),
            )
            .expect("an invalid stackup never fails extraction");
            let copper = name.starts_with('L');
            assert_eq!(
                document
                    .features
                    .iter()
                    .filter(|feature| feature.kind == FeatureKind::Slot)
                    .count(),
                if z_axis && copper { 0 } else { through_slots },
                "{name} z_axis={z_axis}"
            );
            // Reported once per import, and only when a through slot
            // on a spanned layer needs the order at all.
            assert_eq!(
                document
                    .diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.message.contains("stackup is invalid"))
                    .count(),
                usize::from(!z_axis),
                "{name} z_axis={z_axis}"
            );
        }
    }
}

#[test]
fn slot_spans_preserve_unnumbered_and_absent_stackup_order() {
    let xml = spanned_slot_fixture(["L0", "L1", "L2"], false);
    let start = xml.find("<Stackup name=").unwrap();
    let end = xml.find("</Stackup>").unwrap() + "</Stackup>".len();
    for stackup in [
        "",
        r#"<Stackup name="stack"><StackupGroup name="group">
              <StackupLayer layerOrGroupRef="L0"/>
              <StackupLayer layerOrGroupRef="L1"/>
              <StackupLayer layerOrGroupRef="L2"/>
            </StackupGroup></Stackup>"#,
    ] {
        let mut xml = xml.clone();
        xml.replace_range(start..end, stackup);
        let imported = import(&xml);
        let holes = board_holes(&imported, Resolution::default()).unwrap();
        assert_eq!(holes[0].lands.len(), 3);
        let image = board_image(&imported, "L1");
        assert!(!image.is_empty());
        assert!(is_cut_out(&image, &holes[0].image));
    }
}

#[test]
fn derives_exact_physical_terminations_separately_from_paste() {
    Ipc2581::validate(physical_fixture()).expect("fixture conforms to IPC-2581C");
    let imported = import(physical_fixture());
    let physical = imported
        .physical_view(ArtworkScope::Board, Resolution::default())
        .unwrap();

    assert_eq!(physical.lands.len(), 7);
    let u1_pin = imported
        .components
        .iter()
        .find(|component| {
            component
                .source
                .ref_des
                .is_some_and(|reference| imported.resolve(reference) == "U1")
        })
        .unwrap();
    let u1 = u1_pin.source.ref_des.unwrap();
    let shared_pin_lands = physical
        .lands
        .iter()
        .filter(|land| {
            land.component_refs.contains(&u1)
                && land.pin.is_some_and(|pin| imported.resolve(pin) == "1")
        })
        .collect::<Vec<_>>();
    assert_eq!(shared_pin_lands.len(), 3);
    assert_eq!(
        shared_pin_lands
            .iter()
            .map(|land| land.id)
            .collect::<BTreeSet<_>>()
            .len(),
        3,
        "physical lands remain distinct even when they share one logical pin"
    );

    assert_eq!(physical.terminations.len(), 5);
    assert_eq!(
        physical
            .terminations
            .iter()
            .filter(|termination| {
                imported
                    .component_definition(termination.component.component)
                    .is_some_and(|component| component.source.ref_des == Some(u1))
            })
            .count(),
        3,
        "separate lands with one logical pin remain separate terminations"
    );
    assert!(
        physical
            .terminations
            .iter()
            .all(|termination| imported.resolve(termination.pin) != "PAD0")
    );
    assert_eq!(
        physical
            .terminations
            .iter()
            .filter(|termination| termination.pin_type == PackagePinType::Surface)
            .count(),
        4
    );
    let through = physical
        .terminations
        .iter()
        .find(|termination| termination.pin_type == PackagePinType::Through)
        .unwrap();
    assert_eq!(through.lands.len(), 2);
    assert_eq!(
        through.mount_type,
        Some(PackagePinMountType::ThroughHolePin)
    );

    assert_eq!(physical.paste_islands.len(), 9);
    // Pads by their location; graphic features by the area they cover.
    let association = |at: Point| {
        let island = physical
            .paste_islands
            .iter()
            .find(|island| island.at == at)
            .or_else(|| {
                physical
                    .paste_islands
                    .iter()
                    .find(|island| island.image.bbox().contains_point(at))
            })
            .unwrap();
        (island.termination.clone(), island.termination_basis)
    };
    let u1_pin_at = |at: Point| {
        physical
            .terminations
            .iter()
            .find(|termination| {
                termination.at == at && termination.population == Population::DoNotPopulate
            })
            .unwrap()
            .id
    };
    let linked_surface = physical
        .paste_islands
        .iter()
        .find(|island| island.at == Point::new(5.0, 5.0))
        .unwrap();
    assert_eq!(linked_surface.population, Population::DoNotPopulate);
    assert_eq!(
        association(Point::new(5.0, 5.0)),
        (
            Association::Resolved(u1_pin_at(Point::new(5.0, 5.0))),
            Some(AssociationBasis::SourceIdentity)
        )
    );
    assert_eq!(
        association(Point::new(40.0, 5.0)),
        (
            Association::Resolved(through.id),
            Some(AssociationBasis::SourceIdentity)
        )
    );
    // An offset location breaks identity, but the paste still sits on
    // the pin's land.
    assert_eq!(
        association(Point::new(5.1, 5.0)),
        (
            Association::Resolved(u1_pin_at(Point::new(5.0, 5.0))),
            Some(AssociationBasis::ExactGeometry)
        )
    );
    // Wide paste over two separate terminations of one logical pin.
    assert_eq!(
        association(Point::new(15.0, 5.0)),
        (
            Association::Ambiguous(vec![
                u1_pin_at(Point::new(14.0, 5.0)),
                u1_pin_at(Point::new(16.0, 5.0)),
            ]),
            Some(AssociationBasis::ExactGeometry)
        )
    );
    // Paste named for U1 over U2's land contradicts its own component.
    let u2_pin = physical
        .terminations
        .iter()
        .find(|termination| termination.at == Point::new(25.0, 5.0))
        .unwrap()
        .id;
    assert_eq!(
        association(Point::new(25.0, 5.0)),
        (
            Association::Conflicting(vec![u2_pin]),
            Some(AssociationBasis::ExactGeometry)
        )
    );
    // Only a non-electrical land, or no land at all, lies under these.
    assert_eq!(
        association(Point::new(8.0, 5.0)),
        (Association::Unresolved, None)
    );
    assert_eq!(
        association(Point::new(35.0, 5.0)),
        (Association::Unresolved, None)
    );

    assert_eq!(physical.mask_openings.len(), 1);
    assert!(matches!(
        physical.mask_openings[0].lands,
        Association::Resolved(_)
    ));
    assert_eq!(physical.holes.len(), 1);
    assert_eq!(physical.holes[0].lands.len(), 2);
    assert!(
        physical.holes[0]
            .lands
            .iter()
            .any(|association| matches!(association.land, Association::Resolved(_)))
    );
}

#[test]
fn termination_net_comes_from_its_lands_and_keeps_disagreement() {
    // J1 pin 1 is one termination with a TOP and a BOTTOM land.
    let top = r#"<Set net="N3"><Pad padstackDefRef="tht-padstack"><Location x="40" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="J1" pin="1"/></Pad></Set>
        </LayerFeature>"#;
    let bottom =
        r#"<LayerFeature layerRef="BOTTOM"><Set net="N3"><Pad padstackDefRef="tht-padstack">"#;
    let j1_net = |top_net: &str, bottom_net: &str| {
        let xml = physical_fixture()
            .replace(top, &top.replace(r#" net="N3""#, top_net))
            .replace(bottom, &bottom.replace(r#" net="N3""#, bottom_net));
        let imported = import(&xml);
        let physical = imported
            .physical_view(ArtworkScope::Board, Resolution::default())
            .unwrap();
        let j1 = physical
            .terminations
            .iter()
            .find(|termination| termination.pin_type == PackagePinType::Through)
            .unwrap();
        assert_eq!(j1.lands.len(), 2);
        let name = |net: &Symbol| imported.resolve(*net).to_owned();
        match &j1.net {
            Association::Resolved(net) => Association::Resolved(name(net)),
            Association::Unresolved => Association::Unresolved,
            Association::Ambiguous(nets) => Association::Ambiguous(nets.iter().map(name).collect()),
            Association::Conflicting(nets) => {
                Association::Conflicting(nets.iter().map(name).collect())
            }
        }
    };
    let resolved = |net: &str| Association::Resolved(net.to_owned());

    assert_eq!(j1_net(r#" net="N3""#, r#" net="N3""#), resolved("N3"));
    assert_eq!(
        j1_net(r#" net="N3""#, r#" net="N4""#),
        Association::Conflicting(vec!["N3".to_owned(), "N4".to_owned()])
    );
    assert_eq!(j1_net("", r#" net="N3""#), resolved("N3"));
    assert_eq!(j1_net("", ""), Association::Unresolved);
}

#[test]
fn paste_links_by_identity_then_by_the_one_termination_it_overlaps() {
    let xml = paste_link_fixture();
    Ipc2581::validate(xml).expect("fixture conforms to IPC-2581C");
    let imported = import(xml);
    let physical = imported
        .physical_view(ArtworkScope::Board, Resolution::default())
        .unwrap();
    let termination = |designator: &str, pin: &str| {
        termination_of(&imported, &physical.terminations, designator, pin).id
    };
    let association = |at: Point| {
        let island = physical
            .paste_islands
            .iter()
            .find(|island| island.image.bbox().contains_point(at))
            .unwrap();
        (island.termination.clone(), island.termination_basis)
    };
    assert_eq!(physical.paste_islands.len(), 4);

    // KiCad names an exposed pad's paste windows PAD0, PAD1, and so on,
    // which no package pin matches. The window lies inside pin 9's land.
    assert_eq!(
        association(Point::new(0.5, 0.5)),
        (
            Association::Resolved(termination("U1", "9")),
            Some(AssociationBasis::ExactGeometry)
        )
    );
    // Paste naming both J1 and J2 contradicts U1's land.
    assert_eq!(
        association(Point::new(-0.5, -0.5)),
        (
            Association::Conflicting(vec![termination("U1", "9")]),
            Some(AssociationBasis::ExactGeometry)
        )
    );
    // A1 and B12 share one stacked land; identity picks A1.
    assert_ne!(termination("J1", "A1"), termination("J1", "B12"));
    assert_eq!(
        association(Point::new(10.0, 0.0)),
        (
            Association::Resolved(termination("J1", "A1")),
            Some(AssociationBasis::SourceIdentity)
        )
    );
    // Paste larger than its pin also covers a mechanical land, which is
    // no termination.
    assert_eq!(
        association(Point::new(20.3, 0.0)),
        (
            Association::Resolved(termination("J2", "1")),
            Some(AssociationBasis::ExactGeometry)
        )
    );
}

#[test]
fn paste_regions_union_islands_and_link_one_pad_each() {
    let xml = paste_region_fixture();
    Ipc2581::validate(xml).expect("fixture conforms to IPC-2581C");
    let imported = import(xml);
    let view = imported
        .assembly_view(ArtworkScope::Board, Resolution::default())
        .unwrap();
    let pad = |designator: &str, pin: &str| {
        termination_of(&imported, &view.terminations, designator, pin).pad
    };
    let region = |x: f64, y: f64| {
        let at = Point::new(x, y);
        let mut regions = view
            .paste_regions
            .iter()
            .filter(|region| region.image.bbox().contains_point(at));
        let region = regions.next().unwrap();
        assert!(regions.next().is_none());
        region
    };
    let populated = Association::Resolved(Population::Populate);
    assert_eq!(view.paste_islands.len(), 13);
    assert_eq!(view.paste_regions.len(), 6);
    // Every island belongs to exactly one region.
    let mut islands = view
        .paste_regions
        .iter()
        .flat_map(|region| region.islands.iter().copied())
        .collect::<Vec<_>>();
    islands.sort();
    let mut expected = view
        .paste_islands
        .iter()
        .map(|island| island.id)
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(islands, expected);

    // A 3 by 3 parent aperture drawn over its own four windows is one
    // region, the rectangle. The windows link by geometry.
    let exposed = region(0.0, 0.0);
    assert_eq!(exposed.islands.len(), 5);
    assert!((exposed.image.area() - 9.0).abs() < 1e-6);
    assert_eq!(exposed.pad, Association::Resolved(pad("U1", "9")));
    assert_eq!(exposed.pad_basis, Some(AssociationBasis::ExactGeometry));
    assert_eq!(exposed.population, populated);

    // A1 and B12 share one exactly stacked land, so each pin's paste
    // prints the same pad. So does a duplicated paste feature.
    assert_eq!(pad("J1", "A1"), pad("J1", "B12"));
    for x in [10.0, 20.0] {
        let stacked = region(x, 0.0);
        assert_eq!(stacked.islands.len(), 2);
        assert!((stacked.image.area() - 0.09).abs() < 1e-6);
        assert_eq!(stacked.pad_basis, Some(AssociationBasis::SourceIdentity));
        assert_eq!(stacked.population, populated);
    }
    assert_eq!(
        region(10.0, 0.0).pad,
        Association::Resolved(pad("J1", "A1"))
    );
    assert_eq!(region(20.0, 0.0).pad, Association::Resolved(pad("J2", "1")));

    // A clear inside the paste stays cut out of its region.
    let cleared = region(40.0, 0.0);
    let hole = std::f64::consts::PI * 0.25 * 0.25;
    // Arcs flatten to chords, which leave the hole slightly smaller.
    assert!((cleared.image.area() - (4.0 - hole)).abs() < 0.01);
    assert_eq!(cleared.pad, Association::Resolved(pad("U3", "1")));

    // One pin drawn as two lands is one pad, so paste over both resolves.
    assert_ne!(pad("Q1", "1"), pad("Q1", "2"));
    let lands = region(30.25, 0.0);
    let island = view
        .paste_islands
        .iter()
        .find(|island| island.id == lands.islands[0])
        .unwrap();
    assert!(matches!(&island.termination, Association::Ambiguous(ids) if ids.len() == 2));
    assert_eq!(lands.pad, Association::Resolved(pad("Q1", "1")));
    assert_eq!(lands.pad_basis, Some(AssociationBasis::ExactGeometry));

    // Paste of two different pads that touches is one region naming
    // both, and parts that disagree on population conflict.
    let touching = region(30.0, 2.0);
    assert_eq!(touching.islands.len(), 2);
    assert!((touching.image.area() - 0.5).abs() < 1e-6);
    assert_eq!(
        touching.pad,
        Association::Ambiguous(vec![pad("Q1", "2"), pad("Q2", "1")])
    );
    assert_eq!(touching.pad_basis, Some(AssociationBasis::SourceIdentity));
    assert_eq!(
        touching.population,
        Association::Conflicting(vec![Population::Populate, Population::DoNotPopulate])
    );
}

fn make_artwork_invalid(imported: &mut Design, layer: &str) {
    let layer = imported.layer_id(layer).unwrap();
    let source_layer = imported
        .step_layers
        .iter()
        .find(|step_layer| step_layer.layer == layer)
        .unwrap()
        .document_layer as usize;
    let feature = imported.geometry.layers[source_layer].features.start as usize;
    let start = imported.geometry.arena.paths.len() as u32;
    imported.geometry.push_path(
        Paint::Fill {
            rule: crate::geom::FillRule::NonZero,
        },
        [ContourBuf::new(vec![
            PathCmd::move_to(Point::new(0.0, 0.0)),
            PathCmd::line_to(Point::new(1.0, 0.0)),
            PathCmd::line_to(Point::new(1.0, 1.0)),
            PathCmd::close(),
        ])],
    );
    imported.geometry.push_path(
        Paint::Stroke(StrokeStyle::new(0.1, LineCap::Round)),
        [ContourBuf::new(vec![
            PathCmd::move_to(Point::new(0.0, 0.0)),
            PathCmd::line_to(Point::new(1.0, 1.0)),
        ])],
    );
    imported.geometry.features[feature].paths = Span::new(start, 2);
}

#[test]
fn physical_preparation_can_refine_retained_source_geometry() {
    let imported = import(physical_fixture());
    let coarse = imported
        .physical_view(ArtworkScope::Board, Resolution::default())
        .unwrap();
    let accuracy = crate::geom::GeometryAccuracy::new(0.0001).unwrap();
    let fine_resolution = Resolution::default().with_accuracy(accuracy);
    let fine = imported
        .physical_view(ArtworkScope::Board, fine_resolution)
        .unwrap();
    assert_eq!(fine.lands.len(), coarse.lands.len());
    assert_eq!(fine.paste_islands.len(), coarse.paste_islands.len());
    for (coarse, fine) in coarse.lands.iter().zip(&fine.lands) {
        assert!(fine.image.uncertainty_mm < coarse.image.uncertainty_mm);
        accuracy.check(fine.image.uncertainty_mm).unwrap();
    }
    for region in fine
        .paste_islands
        .iter()
        .map(|p| &p.image)
        .chain(fine.mask_openings.iter().map(|p| &p.image))
        .chain(fine.holes.iter().map(|p| &p.image))
    {
        accuracy.check(region.uncertainty_mm).unwrap();
    }
    let layer = imported.layer_id("TOP").unwrap();
    let image = imported
        .composed_layer_image(layer, ArtworkScope::Board, fine_resolution)
        .unwrap();
    accuracy.check(image.uncertainty_mm).unwrap();
}

#[test]
fn headless_preparation_rejects_already_coarse_feature_commands() {
    let mut imported = import(physical_fixture());
    let layer = imported.layer_id("TOP").unwrap();
    let occurrence = imported
        .feature_occurrences(layer, ArtworkScope::Board)
        .unwrap()[0];
    let coarse = imported
        .feature_region(occurrence, Resolution::default())
        .unwrap();
    let start = imported.geometry.arena.paths.len() as u32;
    imported.geometry.arena.push_path(
        crate::geom::Paint::Fill {
            rule: crate::geom::FillRule::NonZero,
        },
        coarse.to_contours(),
    );
    imported.geometry.features[occurrence.id.feature.0 as usize].paths = Span::single(start);
    let fine =
        Resolution::default().with_accuracy(crate::geom::GeometryAccuracy::new(0.0001).unwrap());
    assert!(imported.feature_region(occurrence, fine).is_err());
    assert!(imported.physical_view(ArtworkScope::Board, fine).is_err());
}

fn physical_fixture() -> &'static str {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <BomRef name="bom"/>
    <DictionaryLineDesc units="MILLIMETER">
      <EntryLineDesc id="line"><LineDesc lineWidth="0" lineEnd="ROUND"/></EntryLineDesc>
    </DictionaryLineDesc>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="land"><Circle diameter="1"/></EntryStandard>
      <EntryStandard id="paste"><Circle diameter="0.4"/></EntryStandard>
      <EntryStandard id="wide-paste"><Circle diameter="3"/></EntryStandard>
    </DictionaryStandard>
  </Content>
  <LogisticHeader>
    <Role id="owner" roleFunction="OWNER"/>
    <Enterprise id="owner-enterprise" code="owner" name="Owner"/>
    <Person name="Owner" enterpriseRef="owner-enterprise" roleRef="owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="test" lastChange="2026-01-01T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="test">
      <SoftwarePackage name="test" vendor="test" revision="1"><Certification certificationStatus="SELFTEST"/></SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
  <Bom name="bom">
    <BomHeader assembly="board" revision="1"/>
    <BomItem OEMDesignNumberRef="part-u1" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="U1" packageRef="pkg" populate="false" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-u2" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="U2" packageRef="pkg" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-j1" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="J1" packageRef="pkg-tht" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
  </Bom>
  <Ecad name="design">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="BOTTOM" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="PASTE" layerFunction="SOLDERPASTE" side="TOP" polarity="POSITIVE"/>
      <Layer name="BOTTOM_PASTE" layerFunction="SOLDERPASTE" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="MASK" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
      <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/>
      <Step name="board" type="BOARD">
        <PadStackDef name="padstack">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="paste"/></PadstackPadDef>
          <PadstackPadDef layerRef="MASK" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="tht-padstack">
          <PadstackHoleDef name="J1-H1" diameter="0.3" platingStatus="PLATED" plusTol="0" minusTol="0" x="0" y="0"/>
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
          <PadstackPadDef layerRef="BOTTOM" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
          <PadstackPadDef layerRef="BOTTOM_PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="paste"/></PadstackPadDef>
        </PadStackDef>
        <Datum x="0" y="0"/>
        <Package name="pkg" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pin>
          <Pin number="PAD0" type="SURFACE" electricalType="UNDEFINED" mountType="UNDEFINED"><Location x="3" y="0"/><StandardPrimitiveRef id="land"/></Pin>
        </Package>
        <Package name="pkg-tht" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="THRU" electricalType="ELECTRICAL" mountType="THROUGH_HOLE_PIN"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pin>
        </Package>
        <Component refDes="U1" packageRef="pkg" part="part-u1" layerRef="TOP" mountType="SMT">
          <Location x="5" y="5"/>
        </Component>
        <Component refDes="U2" packageRef="pkg" part="part-u2" layerRef="TOP" mountType="SMT">
          <Location x="25" y="5"/>
        </Component>
        <Component refDes="J1" packageRef="pkg-tht" part="part-j1" layerRef="TOP" mountType="THMT">
          <Location x="40" y="5"/>
        </Component>
        <LayerFeature layerRef="TOP">
          <Set net="N1"><Pad padstackDefRef="padstack"><Location x="5" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
          <Set net="N1"><Pad padstackDefRef="padstack"><Location x="14" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
          <Set net="N1"><Pad padstackDefRef="padstack"><Location x="16" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="padstack"><Location x="8" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U1" pin="PAD0"/></Pad></Set>
          <Set net="N2"><Pad padstackDefRef="padstack"><Location x="25" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U2" pin="1"/></Pad></Set>
          <Set net="N3"><Pad padstackDefRef="tht-padstack"><Location x="40" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="J1" pin="1"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="BOTTOM"><Set net="N3"><Pad padstackDefRef="tht-padstack"><Location x="40" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="J1" pin="1"/></Pad></Set></LayerFeature>
        <LayerFeature layerRef="PASTE">
          <Set><Pad padstackDefRef="padstack"><Location x="5" y="5"/><StandardPrimitiveRef id="paste"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="padstack"><Location x="5.1" y="5"/><StandardPrimitiveRef id="paste"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="padstack"><Location x="8" y="5"/><StandardPrimitiveRef id="paste"/><PinRef componentRef="U1" pin="PAD0"/></Pad></Set>
          <Set componentRef="U1" geometryUsage="GRAPHIC"><Features><Location x="4.7" y="5"/><Location x="5.3" y="5"/><StandardPrimitiveRef id="paste"/></Features></Set>
          <Set componentRef="U1" geometryUsage="GRAPHIC"><Features><Location x="15" y="5"/><StandardPrimitiveRef id="wide-paste"/></Features></Set>
          <Set componentRef="U1" geometryUsage="GRAPHIC"><Features><Location x="25" y="5"/><StandardPrimitiveRef id="paste"/></Features></Set>
          <Set geometryUsage="GRAPHIC"><Features><Location x="35" y="5"/><StandardPrimitiveRef id="paste"/></Features></Set>
        </LayerFeature>
        <LayerFeature layerRef="BOTTOM_PASTE"><Set><Pad padstackDefRef="tht-padstack"><Location x="40" y="5"/><StandardPrimitiveRef id="paste"/><PinRef componentRef="J1" pin="1"/></Pad></Set></LayerFeature>
        <LayerFeature layerRef="MASK">
          <Set><Pad padstackDefRef="padstack"><Location x="5" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL">
          <Set geometry="padstack"><Hole name="H1" diameter="0.3" platingStatus="PLATED" plusTol="0" minusTol="0" x="5" y="5"/></Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#
}
fn paste_link_fixture() -> &'static str {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <BomRef name="bom"/>
    <DictionaryLineDesc units="MILLIMETER">
      <EntryLineDesc id="line"><LineDesc lineWidth="0" lineEnd="ROUND"/></EntryLineDesc>
    </DictionaryLineDesc>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="exposed"><RectCenter width="3" height="3"/></EntryStandard>
      <EntryStandard id="window"><RectCenter width="1" height="1"/></EntryStandard>
      <EntryStandard id="contact"><RectCenter width="0.3" height="0.3"/></EntryStandard>
      <EntryStandard id="wide-paste"><Circle diameter="1.2"/></EntryStandard>
    </DictionaryStandard>
  </Content>
  <LogisticHeader>
    <Role id="owner" roleFunction="OWNER"/>
    <Enterprise id="owner-enterprise" code="owner" name="Owner"/>
    <Person name="Owner" enterpriseRef="owner-enterprise" roleRef="owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="test" lastChange="2026-01-01T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="test">
      <SoftwarePackage name="test" vendor="test" revision="1"><Certification certificationStatus="SELFTEST"/></SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
  <Bom name="bom">
    <BomHeader assembly="board" revision="1"/>
    <BomItem OEMDesignNumberRef="part-u1" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="U1" packageRef="qfn" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-j1" quantity="1" pinCount="2" category="ELECTRICAL">
      <RefDes name="J1" packageRef="usb-c" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-j2" quantity="1" pinCount="2" category="ELECTRICAL">
      <RefDes name="J2" packageRef="header" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
  </Bom>
  <Ecad name="design">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="PASTE" layerFunction="SOLDERPASTE" side="TOP" polarity="POSITIVE"/>
      <Step name="board" type="BOARD">
        <PadStackDef name="exposed">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="window">
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="window"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="contact">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="wide-paste">
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="wide-paste"/></PadstackPadDef>
        </PadStackDef>
        <Datum x="0" y="0"/>
        <Package name="qfn" type="OTHER" pinOne="9" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="9" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/></Pin>
        </Package>
        <Package name="usb-c" type="OTHER" pinOne="A1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="A1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
          <Pin number="B12" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
        </Package>
        <Package name="header" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
          <Pin number="MP" type="SURFACE" electricalType="MECHANICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0.6" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
        </Package>
        <Component refDes="U1" packageRef="qfn" part="part-u1" layerRef="TOP" mountType="SMT">
          <Location x="0" y="0"/>
        </Component>
        <Component refDes="J1" packageRef="usb-c" part="part-j1" layerRef="TOP" mountType="SMT">
          <Location x="10" y="0"/>
        </Component>
        <Component refDes="J2" packageRef="header" part="part-j2" layerRef="TOP" mountType="SMT">
          <Location x="20" y="0"/>
        </Component>
        <LayerFeature layerRef="TOP">
          <Set net="GND"><Pad padstackDefRef="exposed"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/><PinRef componentRef="U1" pin="9"/></Pad></Set>
          <Set net="GND"><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="A1"/></Pad></Set>
          <Set net="GND"><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="B12"/></Pad></Set>
          <Set net="N1"><Pad padstackDefRef="contact"><Location x="20" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J2" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="20.6" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J2" pin="MP"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="PASTE">
          <Set><Pad padstackDefRef="window"><Location x="0.5" y="0.5"/><StandardPrimitiveRef id="window"/><PinRef componentRef="U1" pin="PAD0"/></Pad></Set>
          <Set componentRef="J1"><Pad padstackDefRef="window"><Location x="-0.5" y="-0.5"/><StandardPrimitiveRef id="window"/><PinRef componentRef="J2" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="A1"/></Pad></Set>
          <Set><Pad padstackDefRef="wide-paste"><Location x="20.3" y="0"/><StandardPrimitiveRef id="wide-paste"/><PinRef componentRef="J2" pin="PAD3"/></Pad></Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#
}
fn paste_region_fixture() -> &'static str {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <BomRef name="bom"/>
    <DictionaryLineDesc units="MILLIMETER">
      <EntryLineDesc id="line"><LineDesc lineWidth="0" lineEnd="ROUND"/></EntryLineDesc>
    </DictionaryLineDesc>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="exposed"><RectCenter width="3" height="3"/></EntryStandard>
      <EntryStandard id="window"><RectCenter width="1" height="1"/></EntryStandard>
      <EntryStandard id="contact"><RectCenter width="0.3" height="0.3"/></EntryStandard>
      <EntryStandard id="half"><RectCenter width="0.5" height="0.5"/></EntryStandard>
      <EntryStandard id="big"><RectCenter width="2" height="2"/></EntryStandard>
      <EntryStandard id="clear"><Circle diameter="0.5"/></EntryStandard>
      <EntryStandard id="wide-paste"><Circle diameter="1.2"/></EntryStandard>
    </DictionaryStandard>
  </Content>
  <LogisticHeader>
    <Role id="owner" roleFunction="OWNER"/>
    <Enterprise id="owner-enterprise" code="owner" name="Owner"/>
    <Person name="Owner" enterpriseRef="owner-enterprise" roleRef="owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="test" lastChange="2026-01-01T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="test">
      <SoftwarePackage name="test" vendor="test" revision="1"><Certification certificationStatus="SELFTEST"/></SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
  <Bom name="bom">
    <BomHeader assembly="board" revision="1"/>
    <BomItem OEMDesignNumberRef="part-u1" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="U1" packageRef="qfn" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-j1" quantity="1" pinCount="2" category="ELECTRICAL">
      <RefDes name="J1" packageRef="usb-c" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-j2" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="J2" packageRef="single" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-q1" quantity="1" pinCount="2" category="ELECTRICAL">
      <RefDes name="Q1" packageRef="fet" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-q2" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="Q2" packageRef="single" populate="false" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-u3" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="U3" packageRef="block" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
  </Bom>
  <Ecad name="design">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="PASTE" layerFunction="SOLDERPASTE" side="TOP" polarity="POSITIVE"/>
      <Step name="board" type="BOARD">
        <PadStackDef name="exposed">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="window">
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="window"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="contact">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="half">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="half"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="half"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="big">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="big"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="big"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="wide-paste">
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="wide-paste"/></PadstackPadDef>
        </PadStackDef>
        <Datum x="0" y="0"/>
        <Package name="qfn" type="OTHER" pinOne="9" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="9" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/></Pin>
        </Package>
        <Package name="usb-c" type="OTHER" pinOne="A1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="A1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
          <Pin number="B12" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
        </Package>
        <Package name="single" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
        </Package>
        <Package name="fet" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
          <Pin number="2" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="2"/><StandardPrimitiveRef id="half"/></Pin>
        </Package>
        <Package name="block" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="big"/></Pin>
        </Package>
        <Component refDes="U1" packageRef="qfn" part="part-u1" layerRef="TOP" mountType="SMT"><Location x="0" y="0"/></Component>
        <Component refDes="J1" packageRef="usb-c" part="part-j1" layerRef="TOP" mountType="SMT"><Location x="10" y="0"/></Component>
        <Component refDes="J2" packageRef="single" part="part-j2" layerRef="TOP" mountType="SMT"><Location x="20" y="0"/></Component>
        <Component refDes="Q1" packageRef="fet" part="part-q1" layerRef="TOP" mountType="SMT"><Location x="30" y="0"/></Component>
        <Component refDes="Q2" packageRef="single" part="part-q2" layerRef="TOP" mountType="SMT"><Location x="30.5" y="2"/></Component>
        <Component refDes="U3" packageRef="block" part="part-u3" layerRef="TOP" mountType="SMT"><Location x="40" y="0"/></Component>
        <LayerFeature layerRef="TOP">
          <Set net="GND"><Pad padstackDefRef="exposed"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/><PinRef componentRef="U1" pin="9"/></Pad></Set>
          <Set net="GND"><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="A1"/></Pad></Set>
          <Set net="GND"><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="B12"/></Pad></Set>
          <Set net="N1"><Pad padstackDefRef="contact"><Location x="20" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J2" pin="1"/></Pad></Set>
          <Set net="N2"><Pad padstackDefRef="contact"><Location x="30" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="Q1" pin="1"/></Pad></Set>
          <Set net="N2"><Pad padstackDefRef="contact"><Location x="30.5" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="Q1" pin="1"/></Pad></Set>
          <Set net="N3"><Pad padstackDefRef="half"><Location x="30" y="2"/><StandardPrimitiveRef id="half"/><PinRef componentRef="Q1" pin="2"/></Pad></Set>
          <Set net="N4"><Pad padstackDefRef="half"><Location x="30.5" y="2"/><StandardPrimitiveRef id="half"/><PinRef componentRef="Q2" pin="1"/></Pad></Set>
          <Set net="N5"><Pad padstackDefRef="big"><Location x="40" y="0"/><StandardPrimitiveRef id="big"/><PinRef componentRef="U3" pin="1"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="PASTE">
          <Set><Pad padstackDefRef="exposed"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/><PinRef componentRef="U1" pin="9"/></Pad></Set>
          <Set><Pad padstackDefRef="window"><Location x="-0.6" y="-0.6"/><StandardPrimitiveRef id="window"/><PinRef componentRef="U1" pin="PAD0"/></Pad></Set>
          <Set><Pad padstackDefRef="window"><Location x="0.6" y="-0.6"/><StandardPrimitiveRef id="window"/><PinRef componentRef="U1" pin="PAD1"/></Pad></Set>
          <Set><Pad padstackDefRef="window"><Location x="-0.6" y="0.6"/><StandardPrimitiveRef id="window"/><PinRef componentRef="U1" pin="PAD2"/></Pad></Set>
          <Set><Pad padstackDefRef="window"><Location x="0.6" y="0.6"/><StandardPrimitiveRef id="window"/><PinRef componentRef="U1" pin="PAD3"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="A1"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="B12"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="20" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J2" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="20" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J2" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="wide-paste"><Location x="30.25" y="0"/><StandardPrimitiveRef id="wide-paste"/><PinRef componentRef="Q1" pin="PAD0"/></Pad></Set>
          <Set><Pad padstackDefRef="half"><Location x="30" y="2"/><StandardPrimitiveRef id="half"/><PinRef componentRef="Q1" pin="2"/></Pad></Set>
          <Set><Pad padstackDefRef="half"><Location x="30.5" y="2"/><StandardPrimitiveRef id="half"/><PinRef componentRef="Q2" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="big"><Location x="40" y="0"/><StandardPrimitiveRef id="big"/><PinRef componentRef="U3" pin="1"/></Pad></Set>
          <Set polarity="NEGATIVE"><Features><Location x="40" y="0"/><StandardPrimitiveRef id="clear"/></Features></Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#
}
