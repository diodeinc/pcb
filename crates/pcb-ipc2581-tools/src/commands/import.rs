//! Import an uploaded IPC-2581 file as a release's `manufacturing/ipc2581.xml`.
//!
//! Import is deterministic: the same upload and the same stated values give
//! the same file. It changes the upload in three ways only, and records each
//! in the file's history:
//!
//! - known exporter deviations from the schema are put right;
//! - a value the upload leaves unstated is written when, and only when, the
//!   caller states it ([`Stated`]); a stated value never replaces one the
//!   upload states;
//! - BOM items are marked `LayoutOnly`, since an upload approves no sourcing.
//!
//! The result must pass [`check`](super::check); otherwise import returns the
//! failed report and no file.

use std::collections::{HashMap, HashSet};
#[cfg(feature = "cli")]
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use ipc2581::edit::{Doc, Edit, Node};
use ipc2581::types::{FinishType, LayerFunction, Side};
use ipc2581::{Ipc2581, XmlWriter};
use pcb_ir::geom::Resolution;
use sha2::{Digest, Sha256};

use super::check::{self, Report};
use crate::accessors::{ColorInfo, DESIGN_BOM_SOURCE, IpcAccessor, copper_weight_oz};

/// Values a person or a model states for an upload that leaves them out.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stated {
    /// An IPC-2581 surface finish, such as `ENIG-N`.
    pub surface_finish: Option<FinishType>,
    /// A solder mask ink color by name, such as `green`.
    pub soldermask_color: Option<String>,
    pub board_thickness_mm: Option<f64>,
    pub outer_copper_weight_oz: Option<f64>,
    pub inner_copper_weight_oz: Option<f64>,
}

impl Stated {
    pub const KEYS: [&'static str; 5] = [
        "surface-finish",
        "soldermask-color",
        "board-thickness",
        "outer-copper-weight",
        "inner-copper-weight",
    ];

    /// Read `key=value` pairs. Lengths are millimeters and weights oz/ft².
    pub fn parse<S: AsRef<str>>(pairs: &[S]) -> Result<Self> {
        let mut stated = Self::default();
        let mut seen = HashSet::new();
        for pair in pairs {
            let pair = pair.as_ref();
            let (key, value) = pair
                .split_once('=')
                .with_context(|| format!("expected KEY=VALUE, got '{pair}'"))?;
            let (key, value) = (key.trim(), value.trim());
            ensure!(seen.insert(key), "'{key}' is set more than once");
            let positive = || -> Result<f64> {
                let number: f64 = value
                    .parse()
                    .with_context(|| format!("'{key}' needs a number, got '{value}'"))?;
                ensure!(
                    number.is_finite() && number > 0.0,
                    "'{key}' must be greater than zero"
                );
                Ok(number)
            };
            match key {
                "surface-finish" => {
                    let finish = FinishType::from_ipc(value)
                        .or_else(|_| FinishType::from_ipc(&value.to_uppercase()))
                        .ok()
                        .with_context(|| {
                            format!(
                                "'{value}' is not an IPC-2581 surface finish; use one of: {}",
                                ipc2581::schema_enumeration("surfaceFinishType").join(", ")
                            )
                        })?;
                    stated.surface_finish = Some(finish);
                }
                "soldermask-color" => {
                    let ink = ColorInfo {
                        name: Some(value.to_owned()),
                        rgb: None,
                    };
                    ensure!(
                        !value.starts_with('#') && ink.rgb_color().is_some(),
                        "'{value}' is not a solder mask color name, such as green or black"
                    );
                    stated.soldermask_color = Some(value.to_owned());
                }
                "board-thickness" => stated.board_thickness_mm = Some(positive()?),
                "outer-copper-weight" => stated.outer_copper_weight_oz = Some(positive()?),
                "inner-copper-weight" => stated.inner_copper_weight_oz = Some(positive()?),
                _ => bail!(
                    "'{key}' is not a value import can state; the keys are: {}",
                    Self::KEYS.join(", ")
                ),
            }
        }
        Ok(stated)
    }
}

/// An import's outcome: the release-ready file, or why there is none.
#[derive(Debug, Clone)]
pub struct Import {
    /// The canonical file, present only when `report.ready`.
    pub xml: Option<String>,
    /// Every change made to the upload, as recorded in the file's history.
    pub changes: Vec<String>,
    /// The readiness report of the imported file.
    pub report: Report,
}

/// Import `upload`, an IPC-2581 document that came from `source_name`.
pub fn import(
    upload: &str,
    source_name: &str,
    stated: &Stated,
    resolution: Resolution,
) -> Result<Import> {
    let doc = Doc::parse(upload)?;
    let ipc = Ipc2581::parse(upload)?;
    let mut plan = Plan {
        doc: &doc,
        ipc: &ipc,
        edits: Vec::new(),
        changes: Vec::new(),
        new_specs: String::new(),
        outer: Vec::new(),
        spec_names: doc
            .find_all("Spec")
            .into_iter()
            .filter_map(|spec| doc.attr(spec, "name").map(str::to_owned))
            .collect(),
    };
    plan.normalize();
    plan.state(stated, resolution)?;
    plan.mark_layout_only();
    let Plan {
        mut edits,
        changes,
        new_specs,
        ..
    } = plan;
    if !new_specs.is_empty() {
        let header = doc
            .find_all("CadHeader")
            .into_iter()
            .next()
            .context("the file has no CadHeader to hold a Spec")?;
        edits.push(doc.append_inside(header, new_specs));
    }
    let digest = Sha256::digest(upload.as_bytes());
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut comment = format!("pcb ipc import of {source_name} (sha256 {digest})");
    for change in &changes {
        comment.push_str("; ");
        comment.push_str(change);
    }
    edits.extend(crate::utils::history::file_revision_edits(&doc, &comment)?);
    let xml = doc.apply(edits)?;
    let report = check::check(&xml, resolution)?;
    Ok(Import {
        xml: report.ready.then_some(xml),
        changes,
        report,
    })
}

struct Plan<'a> {
    doc: &'a Doc<'a>,
    ipc: &'a Ipc2581,
    edits: Vec<Edit>,
    changes: Vec<String>,
    /// Specs to append to the CadHeader, in one edit.
    new_specs: String,
    spec_names: HashSet<String>,
    /// Layers to add to the Stackup outside the outer copper, in one pass.
    outer: Vec<Outer>,
}

/// A StackupLayer to add on the outer side of an outer copper layer.
struct Outer {
    layer: String,
    top: bool,
    /// A solder mask lies outside a coating.
    mask: bool,
    spec: String,
}

impl Plan<'_> {
    /// Put right the deviations from the schema that known exporters write
    /// and that change nothing a consumer reads.
    fn normalize(&mut self) {
        let doc = self.doc;
        // Allegro omits the required status; PROPOSED claims the least.
        for stackup in doc.find_all("Stackup") {
            if doc.attr(stackup, "stackupStatus").is_none() {
                self.edits
                    .push(doc.set_attr(stackup, "stackupStatus", "PROPOSED"));
                self.changes
                    .push("normalized: Stackup given stackupStatus PROPOSED".into());
            }
        }
        // Allegro draws a slot in step coordinates and leaves out the
        // Location the schema requires; the origin says the same.
        let unplaced = doc
            .find_all("SlotCavity")
            .into_iter()
            .filter(|slot| doc.child(*slot, "Location").is_none())
            .filter_map(|slot| doc.children(slot).first().copied())
            .collect::<Vec<_>>();
        if !unplaced.is_empty() {
            self.changes.push(format!(
                "normalized: {} slots given the Location 0,0 their outlines assume",
                unplaced.len()
            ));
        }
        for first in unplaced {
            self.edits
                .push(doc.insert_before(first, r#"<Location x="0" y="0"/>"#));
        }
        // The schema keys physical and logical nets together, so a PhyNet
        // may not repeat a LogicalNet's name, yet Allegro names each pair
        // alike. Nothing downstream of a release reads the physical nets.
        let logical = doc
            .find_all("LogicalNet")
            .into_iter()
            .filter_map(|net| doc.attr(net, "name"))
            .collect::<HashSet<_>>();
        let mut removed = 0usize;
        for group in doc.find_all("PhyNetGroup") {
            let repeats = doc.children(group).into_iter().any(|net| {
                doc.name(net) == "PhyNet"
                    && doc
                        .attr(net, "name")
                        .is_some_and(|name| logical.contains(name))
            });
            if repeats {
                self.edits.push(doc.delete(group));
                removed += 1;
            }
        }
        if removed > 0 {
            self.changes.push(format!(
                "normalized: removed {removed} PhyNetGroups whose nets repeat LogicalNet names"
            ));
        }
        // Allegro turns the dictionary shapes its PhyNetPoints use with an
        // Xform the schema has no place for. Only a shape no layer feature
        // draws loses it; the others stay as written and fail the schema.
        let references = |nodes: Vec<Node>| {
            let mut counts = HashMap::<&str, usize>::new();
            for node in nodes {
                if let Some(id) = doc.attr(node, "id") {
                    *counts.entry(id).or_default() += 1;
                }
            }
            counts
        };
        let refs = ["StandardPrimitiveRef", "UserPrimitiveRef"];
        let all = references(refs.iter().flat_map(|name| doc.find_all(name)).collect());
        let net_points = references(
            doc.find_all("PhyNetPoint")
                .into_iter()
                .flat_map(|point| doc.children(point))
                .filter(|child| refs.contains(&doc.name(*child)))
                .collect(),
        );
        let mut dropped = 0usize;
        for entry in ["EntryStandard", "EntryUser"]
            .iter()
            .flat_map(|name| doc.find_all(name))
        {
            let Some(id) = doc.attr(entry, "id") else {
                continue;
            };
            if all.get(id) != net_points.get(id) {
                continue;
            }
            for shape in doc.children(entry) {
                if let Some(xform) = doc.child(shape, "Xform") {
                    self.edits.push(doc.delete(xform));
                    dropped += 1;
                }
            }
        }
        if dropped > 0 {
            self.changes.push(format!(
                "normalized: removed the Xform of {dropped} dictionary shapes only PhyNetPoints use"
            ));
        }
    }

    /// Write each stated value where the upload states none.
    fn state(&mut self, stated: &Stated, resolution: Resolution) -> Result<()> {
        let (doc, ipc) = (self.doc, self.ipc);
        if *stated == Stated::default() {
            return Ok(());
        }
        let accessor = IpcAccessor::new(ipc);
        let details = accessor.stackup_details();
        let stackup = doc
            .find_all("Stackup")
            .into_iter()
            .next()
            .context("the file has no Stackup to state a value in")?;
        let layers = &ipc
            .ecad()
            .context("the file has no Ecad section")?
            .cad_data
            .layers;
        let stack_layer = |name: &str| {
            doc.find_all("StackupLayer")
                .into_iter()
                .find(|layer| doc.attr(*layer, "layerOrGroupRef") == Some(name))
        };

        if let Some(mm) = stated.board_thickness_mm {
            if let Some(known) = details
                .as_ref()
                .and_then(|details| details.overall_thickness_mm)
                .filter(|known| *known > 0.0)
            {
                bail!("the file already states a board thickness of {known} mm");
            }
            let units = ipc.ecad().map(|ecad| ecad.cad_header.units);
            let value = ipc2581::write::fmt_units(mm, units.context("the file has no units")?);
            self.edits
                .push(doc.set_attr(stackup, "overallThickness", &value));
            self.changes.push(format!("stated board-thickness={mm} mm"));
        }

        if let Some(color) = &stated.soldermask_color {
            let inks = accessor.stackup_inks();
            let unstated = layers
                .iter()
                .filter(|layer| {
                    layer.layer_function == LayerFunction::Soldermask
                        && matches!(layer.side, Some(Side::Top | Side::Bottom))
                        && !inks
                            .iter()
                            .any(|(inked, ink)| inked.name == layer.name && ink.is_stated())
                })
                .map(|layer| (ipc.resolve(layer.name), layer.side == Some(Side::Top)))
                .collect::<Vec<_>>();
            ensure!(
                !unstated.is_empty(),
                "the file already states its solder mask color"
            );
            let general = format!(
                r#"<General type="MATERIAL"><Property text="Color : {}"/></General>"#,
                escape(color)
            );
            let mut stacked = Vec::new();
            let mut placed = 0usize;
            for (name, top) in unstated {
                // Allegro keeps its mask layers out of the Stackup, where a
                // mask's color is read from.
                let Some(layer) = stack_layer(name) else {
                    let spec = self.unique_spec_name(&format!("SOLDERMASK_{name}"));
                    self.new_specs.push_str(&format!(
                        r#"<Spec name="{}">{general}</Spec>"#,
                        escape(&spec)
                    ));
                    self.outer.push(Outer {
                        layer: name.to_owned(),
                        top,
                        mask: true,
                        spec,
                    });
                    placed += 1;
                    continue;
                };
                stacked.push((layer, name));
            }
            self.state_in_specs(&stacked, "SOLDERMASK", &general, |spec| {
                // KiCad writes its placeholder where the color goes.
                let placeholder = doc
                    .children(spec)
                    .into_iter()
                    .flat_map(|item| doc.children(item))
                    .find(|property| {
                        doc.attr(*property, "text")
                            .is_some_and(|text| text.starts_with("Color :"))
                    });
                match placeholder {
                    Some(property) => doc.set_attr(property, "text", &format!("Color : {color}")),
                    None => first_inside(doc, spec, general.clone()),
                }
            })?;
            if placed > 0 {
                self.changes.push(format!(
                    "placed {placed} solder mask layers in the Stackup, outside the outer copper, to hold their color"
                ));
            }
            self.changes
                .push(format!("stated soldermask-color={color}"));
        }

        let imported = pcb_ir::import::ipc2581::import_design(ipc, resolution)?;
        // Every copper layer is one or the other: outer on the top or the
        // bottom side, inner anywhere else.
        for (key, weight, outer) in [
            ("outer-copper-weight", stated.outer_copper_weight_oz, true),
            ("inner-copper-weight", stated.inner_copper_weight_oz, false),
        ] {
            let Some(weight) = weight else { continue };
            let unstated = layers
                .iter()
                .filter(|layer| {
                    crate::layers::is_copper(layer.layer_function)
                        && matches!(layer.side, Some(Side::Top | Side::Bottom)) == outer
                        && !copper_weight_oz(&imported, layer.name).is_some_and(|oz| oz > 0.0)
                })
                .map(|layer| ipc.resolve(layer.name))
                .collect::<Vec<_>>();
            ensure!(
                !unstated.is_empty(),
                "the file already states the weight of every copper layer '{key}' covers"
            );
            let conductor = format!(
                r#"<Conductor type="WEIGHT"><Property value="{}" unit="OZ"/></Conductor>"#,
                ipc2581::write::fmt_num(weight)
            );
            let mut stacked = Vec::new();
            for name in unstated {
                let layer = stack_layer(name).with_context(|| {
                    format!("copper layer '{name}' is not in the Stackup, so its weight cannot be stated")
                })?;
                stacked.push((layer, name));
            }
            self.state_in_specs(&stacked, "COPPER", &conductor, |spec| {
                first_inside(doc, spec, conductor.clone())
            })?;
            self.changes.push(format!("stated {key}={weight} oz"));
        }

        if let Some(finish) = stated.surface_finish {
            if let Some(known) = details.as_ref().and_then(|d| d.surface_finish.as_ref()) {
                bail!("the file already states the surface finish {}", known.name);
            }
            self.state_finish(finish)?;
            self.changes
                .push(format!("stated surface-finish={}", finish.as_str()));
        }
        self.place_outer_layers()
    }

    /// A finish as KiCad writes one: a coating layer on each outer side, in
    /// the Stackup next to that side's copper, referencing the finish Spec.
    fn state_finish(&mut self, finish: FinishType) -> Result<()> {
        let (doc, ipc) = (self.doc, self.ipc);
        let spec = self.unique_spec_name("SURFACE_FINISH");
        self.new_specs.push_str(&format!(
            r#"<Spec name="{}"><SurfaceFinish type="{}"/></Spec>"#,
            escape(&spec),
            finish.as_str()
        ));
        let mut layers_xml = String::new();
        for (name, side) in [("COATING_TOP", "TOP"), ("COATING_BOTTOM", "BOTTOM")] {
            ensure!(
                !ipc.ecad().is_some_and(|ecad| {
                    let mut layers = ecad.cad_data.layers.iter();
                    layers.any(|layer| ipc.resolve(layer.name) == name)
                }),
                "the file already has a layer named {name}"
            );
            layers_xml.push_str(&format!(
                r#"<Layer name="{name}" layerFunction="COATINGCOND" side="{side}" polarity="POSITIVE"/>"#
            ));
            self.outer.push(Outer {
                layer: name.to_owned(),
                top: side == "TOP",
                mask: false,
                spec: spec.clone(),
            });
        }
        let last_layer = doc
            .find_all("Layer")
            .into_iter()
            .next_back()
            .context("the file has no Layer")?;
        self.edits.push(doc.insert_after(last_layer, layers_xml));
        Ok(())
    }

    /// Add the outer layers to the Stackup as KiCad orders them: outward
    /// from each side's copper, its coating and then its mask.
    fn place_outer_layers(&mut self) -> Result<()> {
        let (doc, ipc) = (self.doc, self.ipc);
        if self.outer.is_empty() {
            return Ok(());
        }
        let ecad = ipc.ecad().context("the file has no Ecad section")?;
        let copper = |side| {
            let mut copper = ecad.cad_data.layers.iter().filter(|layer| {
                crate::layers::is_copper(layer.layer_function) && layer.side == Some(side)
            });
            let layer = copper.next()?;
            copper.next().is_none().then(|| ipc.resolve(layer.name))
        };
        let (top, bottom) = copper(Side::Top).zip(copper(Side::Bottom)).context(
            "placing a layer in the Stackup needs exactly one top and one bottom copper layer",
        )?;
        let stacked = doc.find_all("StackupLayer");
        let position = |name: &str| {
            stacked
                .iter()
                .position(|layer| doc.attr(*layer, "layerOrGroupRef") == Some(name))
                .with_context(|| format!("copper layer '{name}' is not in the Stackup"))
        };
        let (top_at, bottom_at) = (position(top)?, position(bottom)?);
        // Outward is toward the start of the Stackup on the side listed first.
        let top_first = top_at < bottom_at;

        // A Stackup that numbers its layers numbers all of them, in order;
        // renumbering by position keeps that order with the new layers in it.
        let sequences = stacked
            .iter()
            .map(|layer| doc.attr(*layer, "sequence")?.parse::<f64>().ok())
            .collect::<Vec<_>>();
        let numbered = sequences.iter().all(Option::is_some);
        ensure!(
            numbered || sequences.iter().all(Option::is_none),
            "the Stackup numbers only some of its layers, so a layer cannot be placed in it"
        );
        ensure!(
            !numbered || sequences.windows(2).all(|pair| pair[0] < pair[1]),
            "the Stackup does not list its layers in sequence order, so a layer cannot be placed in it"
        );
        // Numbering continues from the first layer's own number.
        let base = sequences.first().copied().flatten().unwrap_or(0.0);
        ensure!(
            base.fract() == 0.0 && base >= 0.0,
            "the Stackup numbers its layers from {base}, so a layer cannot be placed in it"
        );
        let base = base as usize;
        let mut shift = 0usize;
        for (index, layer) in stacked.iter().enumerate() {
            // The layers to write before or after this one, in file order.
            let placed = |before: bool, shift: &mut usize| {
                let mut here = self
                    .outer
                    .iter()
                    .filter(|outer| {
                        index == if outer.top { top_at } else { bottom_at }
                            && before == (outer.top == top_first)
                    })
                    .collect::<Vec<_>>();
                here.sort_by_key(|outer| outer.mask != before);
                let mut xml = String::new();
                for outer in here {
                    let at = base + index + *shift + usize::from(!before);
                    *shift += 1;
                    let sequence = if numbered {
                        format!(r#" sequence="{at}""#)
                    } else {
                        String::new()
                    };
                    xml.push_str(&format!(
                        r#"<StackupLayer layerOrGroupRef="{}" thickness="0.0" tolPlus="0.0" tolMinus="0.0"{sequence}><SpecRef id="{}"/></StackupLayer>"#,
                        escape(&outer.layer),
                        escape(&outer.spec)
                    ));
                }
                xml
            };
            let before = placed(true, &mut shift);
            let own = base + index + shift;
            let after = placed(false, &mut shift);
            if !before.is_empty() {
                self.edits.push(doc.insert_before(*layer, before));
            }
            if numbered && sequences[index] != Some(own as f64) {
                self.edits
                    .push(doc.set_attr(*layer, "sequence", &own.to_string()));
            }
            if !after.is_empty() {
                self.edits.push(doc.insert_after(*layer, after));
            }
        }
        Ok(())
    }

    /// An upload approves no sourcing, so its BOM lines describe the layout
    /// only. Left alone when the file already carries a design BOM.
    fn mark_layout_only(&mut self) {
        let doc = self.doc;
        let has_design_bom = doc
            .find_all("Textual")
            .into_iter()
            .any(|textual| doc.attr(textual, "definitionSource") == Some(DESIGN_BOM_SOURCE));
        if has_design_bom {
            return;
        }
        let mut text = XmlWriter::new();
        text.empty_element(
            "Textual",
            &[
                ("definitionSource", DESIGN_BOM_SOURCE),
                ("textualCharacteristicName", "LayoutOnly"),
                ("textualCharacteristicValue", "true"),
            ],
        );
        let text = text.into_string();
        let mut marked = 0usize;
        for item in doc.find_all("BomItem") {
            if let Some(characteristics) = doc.child(item, "Characteristics") {
                self.edits
                    .push(doc.append_inside(characteristics, text.clone()));
            } else if let Some(category) = doc.attr(item, "category") {
                self.edits.push(doc.append_inside(
                    item,
                    format!(r#"<Characteristics category="{category}">{text}</Characteristics>"#),
                ));
            } else {
                // Without a category the item cannot hold the mark; the
                // check reports it.
                continue;
            }
            marked += 1;
        }
        if marked > 0 {
            self.changes
                .push(format!("marked {marked} BOM items LayoutOnly"));
        }
    }

    /// State a value for `layers`, each a StackupLayer and its layer's name:
    /// `write` puts it in the Spec a layer reads, and a layer that reads none
    /// gets a new Spec of `content`, named after `prefix`.
    ///
    /// A Spec other StackupLayers read too is not written in, since that
    /// would state the value for them as well. The layers get a copy of it.
    fn state_in_specs(
        &mut self,
        layers: &[(Node, &str)],
        prefix: &str,
        content: &str,
        write: impl Fn(Node) -> Edit,
    ) -> Result<()> {
        let doc = self.doc;
        let at = |node: Node| doc.span(node).start;
        let mut by_spec = Vec::<(Node, Vec<Node>)>::new();
        for (layer, name) in layers {
            match self.spec_of(*layer) {
                Some(spec) => match by_spec.iter_mut().find(|(known, _)| at(*known) == at(spec)) {
                    Some((_, readers)) => readers.push(*layer),
                    None => by_spec.push((spec, vec![*layer])),
                },
                None => self.new_spec(*layer, &format!("{prefix}_{name}"), content),
            }
        }
        for (spec, readers) in by_spec {
            let shared = doc.find_all("StackupLayer").into_iter().any(|layer| {
                !readers.iter().any(|reader| at(*reader) == at(layer))
                    && self.spec_of(layer).is_some_and(|read| at(read) == at(spec))
            });
            if !shared {
                self.edits.push(write(spec));
                continue;
            }
            let name = doc.attr(spec, "name").context("a Spec has no name")?;
            let name = self.unique_spec_name(name);
            let copy = doc.edited(spec, vec![doc.set_attr(spec, "name", &name), write(spec)])?;
            self.new_specs.push_str(&copy);
            for reader in readers {
                let spec_ref = self
                    .spec_ref_of(reader)
                    .context("a Spec is read by no SpecRef")?;
                self.edits.push(doc.set_attr(spec_ref, "id", &name));
            }
        }
        Ok(())
    }

    /// The SpecRef a StackupLayer's Spec is read through: its last.
    fn spec_ref_of(&self, stackup_layer: Node) -> Option<Node> {
        let doc = self.doc;
        doc.children(stackup_layer)
            .into_iter()
            .rfind(|child| doc.name(*child) == "SpecRef")
    }

    /// The Spec a StackupLayer reads.
    fn spec_of(&self, stackup_layer: Node) -> Option<Node> {
        let doc = self.doc;
        let id = doc.attr(self.spec_ref_of(stackup_layer)?, "id")?;
        doc.find_all("Spec")
            .into_iter()
            .find(|spec| doc.attr(*spec, "name") == Some(id))
    }

    /// A new Spec holding `content`, referenced from `stackup_layer`.
    fn new_spec(&mut self, stackup_layer: Node, name: &str, content: &str) {
        let name = self.unique_spec_name(name);
        self.new_specs.push_str(&format!(
            r#"<Spec name="{}">{content}</Spec>"#,
            escape(&name)
        ));
        self.edits.push(self.doc.append_inside(
            stackup_layer,
            format!(r#"<SpecRef id="{}"/>"#, escape(&name)),
        ));
    }

    fn unique_spec_name(&mut self, base: &str) -> String {
        let mut name = base.to_owned();
        let mut suffix = 1;
        while !self.spec_names.insert(name.clone()) {
            suffix += 1;
            name = format!("{base}_{suffix}");
        }
        name
    }
}

/// `xml` as the first content of `node`, where every Spec item may go.
fn first_inside(doc: &Doc, node: Node, xml: String) -> Edit {
    match doc.children(node).first() {
        Some(first) => doc.insert_before(*first, xml),
        None => doc.append_inside(node, xml),
    }
}

/// `text` as an XML attribute value.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('"', "&quot;")
}

/// Import `input` to `output`, or print why it is not release-ready.
#[cfg(feature = "cli")]
pub fn execute(
    input: &Path,
    output: &Path,
    set: &[String],
    format: crate::OutputFormat,
    resolution: Resolution,
) -> Result<bool> {
    let stated = Stated::parse(set)?;
    let upload = crate::utils::file::load_ipc_file(input)?;
    let name = input.file_name().map_or_else(
        || input.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let imported = import(&upload, &name, &stated, resolution)?;
    if let Some(xml) = &imported.xml {
        crate::utils::file::save_ipc_file(output, xml)?;
    }
    match format {
        crate::OutputFormat::Json => {
            let json = serde_json::to_vec_pretty(&serde_json::json!({
                "imported": imported.xml.is_some(),
                "changes": imported.changes,
                "check": imported.report,
            }))?;
            pcb_ui::write_stdout(|stdout| {
                stdout.write_all(&json)?;
                stdout.write_all(b"\n")
            })?;
        }
        crate::OutputFormat::Text => {
            for change in &imported.changes {
                eprintln!("  {change}");
            }
            if imported.xml.is_some() {
                eprintln!("✓ Imported {name} to {}", output.display());
            } else {
                check::print_report(&imported.report);
                eprintln!("Nothing was written.");
            }
        }
    }
    Ok(imported.xml.is_some())
}

#[cfg(test)]
mod tests {
    use super::check::Requirement;
    use super::*;

    /// A KiCad export of one connector that states neither finish nor mask
    /// color and carries no design BOM.
    const EXPORT: &str = include_str!("dfm/fixtures/usb_micro_b.xml");

    fn import_stating(upload: &str, pairs: &[&str]) -> Result<Import> {
        let stated = Stated::parse(pairs)?;
        import(upload, "board.xml", &stated, Resolution::default())
    }

    /// `xml` without the times the history records.
    fn untimed(xml: &str) -> String {
        let mut out = String::new();
        let mut rest = xml;
        while let Some(at) = ["lastChange=\"", "datetime=\""]
            .iter()
            .filter_map(|open| Some(rest.find(open)? + open.len()))
            .min()
        {
            out.push_str(&rest[..at]);
            rest = &rest[at..];
            rest = &rest[rest.find('"').unwrap()..];
        }
        out + rest
    }

    #[test]
    fn a_stated_value_is_written_recorded_and_never_replaced() {
        let pairs = ["surface-finish=enig-n", "soldermask-color=green"];
        let xml = import_stating(EXPORT, &pairs).unwrap().xml.unwrap();

        let ipc = Ipc2581::parse(&xml).unwrap();
        let accessor = IpcAccessor::new(&ipc);
        let finish = accessor.stackup_details().unwrap().surface_finish.unwrap();
        assert_eq!(finish.name, "ENIG");
        let inks = accessor.stackup_inks();
        let masks = inks
            .iter()
            .filter(|(layer, _)| layer.layer_function == LayerFunction::Soldermask)
            .map(|(_, ink)| ink.name.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(masks, [Some("green"); 2]);

        let record = "stated soldermask-color=green; stated surface-finish=ENIG-N; marked 1 BOM items LayoutOnly";
        assert!(xml.contains("pcb ipc import of board.xml (sha256 "));
        assert!(xml.contains(record), "history lacks: {record}");

        // The same upload and values give the same file, whenever imported.
        let again = import_stating(EXPORT, &pairs).unwrap().xml.unwrap();
        assert_eq!(untimed(&xml), untimed(&again));

        for pair in ["soldermask-color=black", "surface-finish=OSP"] {
            let error = import_stating(&xml, &[pair]).unwrap_err().to_string();
            assert!(error.contains("already states"), "{pair}: {error}");
        }
    }

    #[test]
    fn an_unstated_value_stops_the_import_and_names_its_key() {
        let imported = import_stating(EXPORT, &[]).unwrap();
        assert_eq!(imported.xml, None);
        let failed = imported
            .report
            .failed()
            .map(|result| (result.id, result.problems[0].set))
            .collect::<Vec<_>>();
        assert_eq!(
            failed,
            [
                (Requirement::SurfaceFinish, Some("surface-finish")),
                (Requirement::SoldermaskColor, Some("soldermask-color")),
            ]
        );
    }

    /// What Allegro writes and the schema refuses: no stackup status, a slot
    /// drawn in step coordinates with no Location, and physical nets named
    /// like the logical ones.
    #[test]
    fn allegro_deviations_from_the_schema_are_put_right() {
        let nets = r#"<LogicalNet name="GND"><PinRef pin="1" componentRef="J18"/></LogicalNet><PhyNetGroup name="nets"><PhyNet name="GND"><PhyNetPoint x="1" y="1" layerRef="F.Cu" netNode="END" exposure="EXPOSED"><Circle diameter="0.5"/></PhyNetPoint></PhyNet></PhyNetGroup>"#;
        let edits = [
            (r#" stackupStatus="PROPOSED""#.to_owned(), String::new()),
            (
                r#"<Location x="17.50" y="-18.60"/>
              <Oval width="0.850" height="0.550"/>"#
                    .to_owned(),
                r#"<Outline><Polygon><PolyBegin x="17.075" y="-18.875"/><PolyStepSegment x="17.925" y="-18.875"/><PolyStepSegment x="17.925" y="-18.325"/><PolyStepSegment x="17.075" y="-18.325"/><PolyStepSegment x="17.075" y="-18.875"/></Polygon><LineDesc lineEnd="NONE" lineWidth="0"/></Outline>"#
                    .to_owned(),
            ),
            (
                r#"<LayerFeature layerRef="F.Cu">"#.to_owned(),
                format!(r#"{nets}<LayerFeature layerRef="F.Cu">"#),
            ),
        ];
        let pairs = ["surface-finish=ENIG-N", "soldermask-color=green"];
        let mut upload = EXPORT.replace("\r\n", "\n");
        for (from, to) in &edits {
            let edited = upload.replacen(from, to, 1);
            assert_ne!(edited, upload, "the fixture lacks {from}");
            upload = edited;
        }
        let imported = import_stating(&upload, &pairs).unwrap();
        assert!(imported.xml.is_some(), "{:?}", imported.report);
        let normalized = imported
            .changes
            .iter()
            .filter(|change| change.starts_with("normalized: "))
            .count();
        assert_eq!(normalized, 3, "{:?}", imported.changes);
    }

    /// Allegro keeps its mask layers out of the Stackup and numbers the
    /// Stackup from 1. A mask's color is read from the Stackup, so stating
    /// one places the mask there, outside the coating of its side's copper.
    #[test]
    fn a_mask_absent_from_the_stackup_is_placed_outside_its_copper() {
        let mut upload = EXPORT.to_owned();
        for number in (0..=8).rev() {
            let from = format!(r#"sequence="{number}""#);
            upload = upload.replace(&from, &format!(r#"sequence="{}""#, number + 1));
        }
        let doc = Doc::parse(&upload).unwrap();
        let masks = doc
            .find_all("StackupLayer")
            .into_iter()
            .filter(|layer| {
                matches!(
                    doc.attr(*layer, "layerOrGroupRef"),
                    Some("F.Mask" | "B.Mask")
                )
            })
            .map(|layer| doc.delete(layer))
            .collect::<Vec<_>>();
        assert_eq!(masks.len(), 2);
        let upload = doc.apply(masks).unwrap();

        let pairs = ["surface-finish=ENIG-N", "soldermask-color=green"];
        let imported = import_stating(&upload, &pairs).unwrap();
        let xml = imported.xml.expect("the import is release-ready");
        let doc = Doc::parse(&xml).unwrap();
        let stacked = doc
            .find_all("StackupLayer")
            .into_iter()
            .map(|layer| {
                let attr = |name| doc.attr(layer, name).unwrap();
                (attr("layerOrGroupRef"), attr("sequence"))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            stacked,
            [
                ("F.Silkscreen", "1"),
                ("F.Paste", "2"),
                ("F.Mask", "3"),
                ("COATING_TOP", "4"),
                ("F.Cu", "5"),
                ("DIELECTRIC_1", "6"),
                ("B.Cu", "7"),
                ("COATING_BOTTOM", "8"),
                ("B.Mask", "9"),
                ("B.Paste", "10"),
                ("B.Silkscreen", "11"),
            ]
        );
    }

    /// A Spec's weight outranks a layer's thickness, so a weight written in
    /// a Spec two layers read would restate the one that needed nothing.
    #[test]
    fn a_stated_weight_leaves_a_layer_sharing_the_spec_as_it_was() {
        let upload = EXPORT
            .replacen(r#"<SpecRef id="B.Cu_1"/>"#, r#"<SpecRef id="F.Cu_1"/>"#, 1)
            .replacen(
                r#"layerOrGroupRef="F.Cu" thickness="0.0350""#,
                r#"layerOrGroupRef="F.Cu" thickness="0.0""#,
                1,
            );
        // The check names the one key that states the missing weight.
        let report = check::check(&upload, Resolution::default()).unwrap();
        let keys = report
            .failed()
            .filter(|result| result.id == Requirement::CopperWeights)
            .flat_map(|result| &result.problems)
            .map(|problem| problem.set)
            .collect::<Vec<_>>();
        assert_eq!(keys, [Some("outer-copper-weight")]);
        let pairs = [
            "outer-copper-weight=2",
            "surface-finish=ENIG-N",
            "soldermask-color=green",
        ];
        let xml = import_stating(&upload, &pairs).unwrap().xml.unwrap();
        let ipc = Ipc2581::parse(&xml).unwrap();
        let design = pcb_ir::import::ipc2581::import_design(&ipc, Resolution::default()).unwrap();
        let weight = |name: &str| {
            let layers = &ipc.ecad().unwrap().cad_data.layers;
            let layer = layers.iter().find(|layer| ipc.resolve(layer.name) == name);
            copper_weight_oz(&design, layer.unwrap().name).unwrap()
        };
        assert_eq!(weight("F.Cu"), 2.0);
        assert!((weight("B.Cu") - 1.0).abs() < 0.01, "{}", weight("B.Cu"));
    }

    /// `sequence` is optional; a Stackup without it is ordered as written.
    #[test]
    fn a_finish_is_placed_in_a_stackup_that_numbers_no_layer() {
        let mut upload = EXPORT.to_owned();
        for number in 0..=8 {
            upload = upload.replace(&format!(r#" sequence="{number}""#), "");
        }
        assert!(!upload.contains("sequence="));
        let pairs = ["surface-finish=ENIG-N", "soldermask-color=green"];
        let xml = import_stating(&upload, &pairs).unwrap().xml.unwrap();
        assert!(!xml.contains("sequence="));
        let order = [
            "F.Mask",
            "COATING_TOP",
            "F.Cu",
            "DIELECTRIC_1",
            "B.Cu",
            "COATING_BOTTOM",
            "B.Mask",
        ]
        .map(|name| {
            xml.find(&format!(r#"<StackupLayer layerOrGroupRef="{name}""#))
                .unwrap()
        });
        assert!(order.is_sorted(), "{order:?}");
    }
}
