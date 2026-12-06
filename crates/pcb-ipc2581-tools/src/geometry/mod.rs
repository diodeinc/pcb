pub mod composite;
pub mod dxf;
pub mod render;

pub(crate) use pcb_ir::dialects::ipc::Document;
pub use pcb_ir::import::ipc2581::extract_layout;

/// One layer of a parsed file as `view` sees it.
#[cfg(test)]
pub(crate) fn extract_layer_for_view(
    ipc: &ipc2581::Ipc2581,
    layer_name: &str,
    view: pcb_ir::dialects::ipc::ArtworkScope,
    resolution: pcb_ir::geom::Resolution,
) -> anyhow::Result<Document> {
    use anyhow::Context;
    let design = pcb_ir::import::ipc2581::import_design(ipc, resolution)?;
    let layer = design
        .layer_id(layer_name)
        .with_context(|| format!("IPC-2581 layer '{layer_name}' was not found"))?;
    design.materialize_layer(layer, view)
}
