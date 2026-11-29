use anyhow::Result;
use pcb_ir::dialects::assembly::Scope;
use pcb_ir::dialects::ipc::Design;
use pcb_ir::dialects::placement::{Document as PlacementDocument, lower_single_board};

pub fn extract_single_board_placements(imported: &Design) -> Result<PlacementDocument> {
    lower_single_board(&imported.assembly_document(Scope::BoardArray)?)
}

#[cfg(test)]
mod tests {
    use pcb_ir::import::ipc2581::import_design;
    use std::io::Cursor;

    use ipc2581::Ipc2581;
    use pcb_ir::dialects::assembly::{BomCategory, Population};
    use pcb_ir::dialects::placement::PlacementSide;
    use pcb_ir::geom::Point;

    use super::*;

    #[test]
    fn panel_cpl_uses_repeated_board_local_placements() {
        let ipc = Ipc2581::parse(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="panel"/>
  </Content>
  <Ecad>
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="F.Cu" layerFunction="COMPONENT_TOP" side="TOP"/>
      <Step name="board" type="BOARD">
        <Component refDes="R1" packageRef="R_0603" part="10k" layerRef="F.Cu" mountType="SMT">
          <Xform rotation="90"/>
          <Location x="1.25" y="2.5"/>
        </Component>
      </Step>
      <Step name="panel" type="PALLET">
        <StepRepeat stepRef="board" x="50" y="60" nx="2" ny="1" dx="20" dy="0"/>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#,
        )
        .unwrap();
        let placements = extract_single_board_placements(
            &import_design(&ipc, pcb_ir::geom::Resolution::default()).unwrap(),
        )
        .unwrap();

        assert_eq!(placements.components.len(), 1);
        let component = &placements.components[0];
        assert_eq!(component.designator, "R1");
        assert_eq!(component.side, PlacementSide::Top);
        assert_eq!(component.at, Point::new(1.25, 2.5));
        assert_eq!(component.rotation_degrees, 90.0);
    }

    /// One BOM per variant: `second` names the BOM the design is built to.
    fn two_variants(second: &str) -> Result<PlacementDocument> {
        let bom = |name: &str, r1: &str, r2: &str| {
            format!(
                r#"<Bom name="{name}"><BomHeader assembly="{name}" revision="1"/>
    <BomItem OEMDesignNumberRef="10k" quantity="2" category="ELECTRICAL">
      <RefDes name="R1" packageRef="R_0603" populate="{r1}" layerRef="F.Cu"/>
      <RefDes name="R2" packageRef="R_0603" populate="{r2}" layerRef="F.Cu"/>
      <RefDes name="R2" packageRef="R_0603" populate="true" layerRef="F.Cu"/>
    </BomItem></Bom>"#
            )
        };
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <BomRef name="{second}"/>
  </Content>
  {}
  {}
  <Ecad>
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="F.Cu" layerFunction="COMPONENT_TOP" side="TOP"/>
      <Step name="board" type="BOARD">
        <Component refDes="R1" packageRef="R_0603" part="10k" layerRef="F.Cu" mountType="SMT">
          <Location x="1" y="2"/>
        </Component>
        <Component refDes="R2" packageRef="R_0603" part="10k" layerRef="F.Cu" mountType="SMT">
          <Location x="3" y="2"/>
        </Component>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#,
            bom("fitted", "true", "true"),
            bom("depopulated", "false", "false"),
        );
        let ipc = Ipc2581::parse(&xml).unwrap();
        extract_single_board_placements(
            &import_design(&ipc, pcb_ir::geom::Resolution::default()).unwrap(),
        )
    }

    #[test]
    fn population_follows_the_bom_the_design_is_built_to() {
        // The variants disagree about both parts; only the BOM the design
        // names decides.
        let fitted = two_variants("fitted").unwrap();
        assert!(
            fitted
                .components
                .iter()
                .all(|component| component.population == Population::Populate)
        );
        // That BOM lists R2 twice, and disagrees with itself.
        let error = two_variants("depopulated").unwrap_err();
        assert!(error.to_string().contains("'R2'"), "{error:#}");
    }

    #[test]
    fn dm0002_preserves_bom_categories_in_placement() {
        let compressed = include_bytes!("../../ipc2581/tests/data/DM0002-IPC-2518.xml.zst");
        let xml = zstd::decode_all(Cursor::new(compressed)).unwrap();
        let xml = std::str::from_utf8(&xml).unwrap();
        let imported = import_design(
            &Ipc2581::parse(xml).unwrap(),
            pcb_ir::geom::Resolution::default(),
        )
        .unwrap();

        let placements = extract_single_board_placements(&imported).unwrap();
        assert_eq!(placements.components.len(), 59);
        assert_eq!(
            placements
                .components
                .iter()
                .filter(|component| component.bom_category == Some(BomCategory::Document))
                .count(),
            6
        );
        assert!(
            placements
                .components
                .iter()
                .filter(|component| component.bom_category != Some(BomCategory::Document))
                .all(|component| component.side == PlacementSide::Top)
        );
    }

    #[test]
    fn panel_cpl_rejects_multiple_component_bearing_steps() {
        let ipc = Ipc2581::parse(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="panel"/>
  </Content>
  <Ecad>
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="F.Cu" layerFunction="COMPONENT_TOP" side="TOP"/>
      <Step name="left_board" type="BOARD">
        <Component refDes="R1" part="10k" layerRef="F.Cu" mountType="SMT">
          <Location x="1" y="2"/>
        </Component>
      </Step>
      <Step name="right_board" type="BOARD">
        <Component refDes="R1" part="10k" layerRef="F.Cu" mountType="SMT">
          <Location x="3" y="4"/>
        </Component>
      </Step>
      <Step name="panel" type="PALLET">
        <StepRepeat stepRef="left_board" x="0" y="0"/>
        <StepRepeat stepRef="right_board" x="10" y="0"/>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#,
        )
        .unwrap();

        let error = extract_single_board_placements(
            &import_design(&ipc, pcb_ir::geom::Resolution::default()).unwrap(),
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("multiple component-bearing repeated Steps")
        );
    }
}
