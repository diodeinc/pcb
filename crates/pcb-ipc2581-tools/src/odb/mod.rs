//! ODB++ export for bare-board fabrication: the layers the Gerber export
//! images and the drill layers, as rows of the matrix, imaged by the board
//! step or panel hierarchy within each step's profile.

mod layers;
mod panel;

use std::ops::Range;

use anyhow::Result;
use odbpp::write::{Features, Layer, Model, Step};
use pcb_ir::dialects::ipc::{ArtworkScope, Design, LayoutStepKind};
use pcb_ir::geom::Resolution;

/// One matrix row as the board step images it: the layer, its features, and
/// the records of each net among them.
pub(crate) struct Row {
    pub layer: Layer,
    pub features: Features,
    #[allow(dead_code, reason = "the step's net data will read it")]
    pub nets: Vec<(String, Range<usize>)>,
}

/// The design as an ODB++ product model named `name` at board-array scope.
pub fn build_odb_model(imported: &Design, name: &str, resolution: Resolution) -> Result<Model> {
    build_odb_model_for_scope(imported, name, ArtworkScope::ArrayFlattened, resolution)
}

/// The design as an ODB++ product model named `name` for `view`: the canonical
/// single board, or the file's root step hierarchy with `STEP-REPEAT`.
pub fn build_odb_model_for_scope(
    imported: &Design,
    name: &str,
    view: ArtworkScope,
    resolution: Resolution,
) -> Result<Model> {
    let single_board = view == ArtworkScope::Board
        || (imported.geometry.layout.repeats.is_empty()
            && pcb_ir::dialects::ipc::root_step(&imported.geometry)
                .is_some_and(|(_, step)| step.kind == LayoutStepKind::Board));
    if !single_board {
        return panel::build_panel_model(imported, name, resolution);
    }
    let (layers, features) = layers::board_rows(imported, resolution)?
        .into_iter()
        .map(|row| (row.layer, row.features))
        .unzip();
    let step = Step {
        name: "pcb".to_string(),
        profile: layers::board_profile(imported, resolution)?,
        features,
        ..Step::default()
    };
    Ok(Model {
        name: name.to_string(),
        layers,
        steps: vec![step],
        attrs: Vec::new(),
        source: format!("pcb {}", env!("CARGO_PKG_VERSION")),
        date: chrono::Local::now().format("%Y%m%d.%H%M%S").to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc2581::Ipc2581;
    use odbpp::write::LayerType;

    fn usb_micro_b() -> Model {
        // Git may check the fixture out with CRLF on Windows.
        let xml = include_str!("../commands/dfm/fixtures/usb_micro_b.xml").replace("\r\n", "\n");
        let resolution = Resolution::default();
        let imported =
            pcb_ir::import::ipc2581::import_design(&Ipc2581::parse(&xml).unwrap(), resolution)
                .unwrap();
        build_odb_model(&imported, "usb_micro_b", resolution).unwrap()
    }

    #[test]
    fn board_exports_a_valid_model_stacked_top_to_bottom() {
        let model = usb_micro_b();
        let dir = tempfile::tempdir().unwrap();
        let report = model.write(dir.path()).unwrap();
        assert_eq!(report.errors(), 0);

        let rows: Vec<_> = model
            .layers
            .iter()
            .map(|l| (l.name.as_str(), l.kind))
            .collect();
        assert_eq!(
            rows,
            [
                ("F.Silkscreen", LayerType::SilkScreen),
                ("F.Paste", LayerType::SolderPaste),
                ("F.Mask", LayerType::SolderMask),
                ("F.Cu", LayerType::Signal),
                ("B.Cu", LayerType::Signal),
                ("B.Mask", LayerType::SolderMask),
                ("B.Paste", LayerType::SolderPaste),
                ("B.Silkscreen", LayerType::SilkScreen),
                ("drill_pth", LayerType::Drill),
            ]
        );
        let drill = model.layers.last().unwrap();
        assert_eq!(drill.span, Some(("F.Cu".into(), "B.Cu".into())));
        // The four shield slots, the board's only holes, are drawn as lines
        // typed as plated.
        let features =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/drill_pth/features"))
                .unwrap();
        let slots = features.lines().filter(|l| l.starts_with("L "));
        assert_eq!(slots.filter(|l| l.ends_with(";0=0")).count(), 4);

        // Names that legalize alike stay distinct layers.
        let mut merged = model.clone();
        merged.layers[0].name = "f.paste".into();
        let dir = tempfile::tempdir().unwrap();
        merged.write(dir.path()).unwrap();
        assert!(dir.path().join("steps/pcb/layers/f.paste_2").is_dir());
    }

    #[test]
    fn a_model_the_validator_rejects_is_not_written() {
        let mut model = usb_micro_b();
        model.steps[0].profile.clear();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.tgz");
        let error = model.write(&out).unwrap_err().to_string();
        assert!(
            error.starts_with("refusing to write an invalid ODB++ product model"),
            "{error}"
        );
        assert!(!out.exists());
    }
}
