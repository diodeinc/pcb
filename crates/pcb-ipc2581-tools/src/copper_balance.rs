//! Copper-balance planning shared by the board-array and fab-panel panelizers.
//!
//! Each panelizer derives its own certified safe regions and per-layer density
//! targets; the shared solve distributes the selected copper spatially across
//! the stackup and lowers the result to positive IPC-2581 features.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use ipc2581::types::{
    ecad::{FeatureUserPrimitive, SetFeature, Stroke, StrokePath},
    primitives::{
        Contour as IpcContour, LineDesc, LineDescGroup, LineEnd, LineProperty, Point as IpcPoint,
        PolyStep, PolyStepCurve, PolyStepSegment, Polygon, UserPrimitive, UserShape, UserShapeType,
        UserSpecial,
    },
};
use pcb_ir::geom::copper_balance::{
    DenseCopperBalanceMode, DenseCopperBalanceProfile, DenseCopperBalanceResult, HoneycombPolyline,
    SpatialCopperBalanceLayerRequest, SpatialCopperBalanceRequest, StackMomentField,
    generate_spatial_dense_copper_balance,
};
use pcb_ir::geom::path::ContourBuf;
use pcb_ir::geom::region::{rings_to_contours, simplify_shapes};
use pcb_ir::geom::{ContourSet, FillRule, GeometryAccuracy, PathOp, Point, Resolution};
use serde::Serialize;

use crate::ipc2581::Ipc2581;
use pcb_ir::dialects::ipc::CopperBalanceKind;

/// Maximum violation area tolerated when certifying a balancing region.
pub const CERTIFICATE_AREA_TOLERANCE_MM2: f64 = 1e-4;

/// One copper layer prepared for the joint spatial solve.
#[derive(Debug, Clone)]
pub struct PreparedCopperLayer {
    pub layer_name: String,
    /// Copper density measured inside the immutable placed footprints.
    pub target_density: f64,
    /// Signed physical stack weight, or zero when the stackup supplied none.
    pub stack_weight_mm2: f64,
    pub existing_copper: ContourSet,
    /// Certified, initially empty region available for generated copper.
    pub safe_region: ContourSet,
    /// Region the target density is measured and applied over: the immutable
    /// footprints, this layer's safe region, and any copper outside both.
    /// Permanently bare area is excluded, so the solve never budgets copper it
    /// has nowhere to put. See
    /// [`SpatialCopperBalanceLayerRequest::density_domain`].
    pub density_domain: ContourSet,
}

/// Generated IPC features for one balanced layer: either a solid positive
/// plane (`Solid` mode) or dark-only stroked honeycomb web polylines
/// (`Perforated` mode).
#[derive(Debug, Clone, Default)]
pub struct BalanceFeatureSets {
    pub plane: Vec<SetFeature>,
    pub web: Vec<SetFeature>,
}

impl BalanceFeatureSets {
    pub fn is_empty(&self) -> bool {
        self.plane.is_empty() && self.web.is_empty()
    }

    /// Lower one balanced layer to its ordered generated feature sets — either
    /// one positive solid plane or one positive stroked honeycomb web.
    pub(crate) fn into_layer_features(
        self,
        layer_name: &str,
    ) -> Vec<crate::generated::GeneratedLayerFeature> {
        use crate::generated::GeneratedLayerFeature;
        use ipc2581::types::ecad::Polarity;

        let Self { plane, web } = self;
        let balance_features = |kind, features| GeneratedLayerFeature {
            layer_name: layer_name.to_string(),
            polarity: Polarity::Positive,
            copper_balance: Some(kind),
            mouse_bites: false,
            serial_marking: None,
            spec_refs: Vec::new(),
            features,
        };
        let mut features = Vec::new();
        if !plane.is_empty() {
            features.push(balance_features(CopperBalanceKind::Plane, plane));
        }
        if !web.is_empty() {
            features.push(balance_features(CopperBalanceKind::Web, web));
        }
        features
    }
}

/// One copper layer's balancing plan and generated IPC features.
#[derive(Debug, Clone)]
pub struct CopperBalanceLayer {
    pub layer_name: String,
    pub target_density: f64,
    pub stack_weight_mm2: f64,
    pub existing_copper: ContourSet,
    /// Area of this layer's density domain, the denominator behind every
    /// density in [`CopperBalanceLayer::result`].
    pub density_domain_area_mm2: f64,
    pub result: DenseCopperBalanceResult,
    pub features: BalanceFeatureSets,
}

/// Inspectable result of planning automatic copper balance for a panel.
#[derive(Debug, Clone)]
pub struct CopperBalancePlan {
    /// Immutable placed footprints whose density the generated copper extends.
    pub footprints: ContourSet,
    /// Area of the whole panel region the solve ran over. Context only — each
    /// layer's densities are relative to its own density domain.
    pub panel_area_mm2: f64,
    /// Whether the physical stackup supplied signed stack weights. When false,
    /// every layer balances independently with zero through-stack coupling.
    pub stack_weights_available: bool,
    /// What the solve did to the panel's copper-moment field, when the stackup
    /// supplied the weights to measure it.
    pub moment_field: Option<StackMomentField>,
    pub layers: Vec<CopperBalanceLayer>,
}

/// Compact, serializable accounting for one layer's automatic balance.
#[derive(Debug, Clone, Serialize)]
pub struct CopperBalanceLayerReport {
    pub layer_name: String,
    pub mode: CopperBalanceMode,
    pub void_radius_mm: Option<f64>,
    pub min_void_radius_mm: Option<f64>,
    pub max_void_radius_mm: Option<f64>,
    pub stack_weight_mm2: f64,
    pub target_density: f64,
    pub initial_density: f64,
    pub achieved_density: f64,
    pub residual_error: f64,
    pub existing_copper_area_mm2: f64,
    pub desired_added_area_mm2: f64,
    pub generated_area_mm2: f64,
    pub usable_area_mm2: f64,
    /// Denominator behind every density on this layer.
    pub density_domain_area_mm2: f64,
    /// Domain area that holds no copper and can take none: the footprints'
    /// own empty space. Permanently bare area outside the domain — process
    /// margins, clearance rings, material removal — is not counted here
    /// because it never enters the density calculation.
    pub fixed_empty_area_mm2: f64,
    pub void_count: usize,
}

/// Topology selected for one layer's automatic balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CopperBalanceMode {
    None,
    Solid,
    Perforated,
}

/// RMS of the panel's copper-moment field before and after the spatial solve.
///
/// Named separately from [`StackMomentField`] only because the report is
/// serializable and `pcb-ir` carries no serde dependency.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct StackMomentFieldReport {
    pub initial_mean: f64,
    pub initial_rms: f64,
    pub achieved_mean: f64,
    pub achieved_rms: f64,
}

impl From<StackMomentField> for StackMomentFieldReport {
    fn from(field: StackMomentField) -> Self {
        Self {
            initial_mean: field.initial_mean,
            initial_rms: field.initial_rms,
            achieved_mean: field.achieved_mean,
            achieved_rms: field.achieved_rms,
        }
    }
}

/// Compact, serializable accounting for a completed automatic balance plan.
#[derive(Debug, Clone, Serialize)]
pub struct CopperBalanceReport {
    pub panel_area_mm2: f64,
    pub footprint_area_mm2: f64,
    pub stack_weights_available: bool,
    /// Mean and RMS of the copper-moment field before and after the spatial
    /// solve. The mean is spherical bow alone; the RMS carries every shape the
    /// field bends the panel into.
    pub moment_field: Option<StackMomentFieldReport>,
    pub layers: Vec<CopperBalanceLayerReport>,
}

impl CopperBalanceReport {
    /// One short status line per copper layer, what the trade did to the
    /// panel's copper moment, plus a warning when the stackup could not supply
    /// physical stack weights.
    pub fn summary_lines(&self) -> Vec<String> {
        let mut lines = self
            .layers
            .iter()
            .map(|layer| {
                let geometry = match (
                    layer.mode,
                    layer.min_void_radius_mm,
                    layer.max_void_radius_mm,
                ) {
                    (CopperBalanceMode::None, ..) => "no fill".to_string(),
                    (CopperBalanceMode::Solid, ..) => "solid fill".to_string(),
                    (CopperBalanceMode::Perforated, Some(min), Some(max)) => {
                        format!("{} hex voids r {min:.2}-{max:.2} mm", layer.void_count)
                    }
                    (CopperBalanceMode::Perforated, ..) => {
                        format!("{} hex voids", layer.void_count)
                    }
                };
                format!(
                    "balance {}: {geometry}, density {:.3} -> {:.3} (target {:.3})",
                    layer.layer_name,
                    layer.initial_density,
                    layer.achieved_density,
                    layer.target_density
                )
            })
            .collect::<Vec<_>>();
        if let Some(field) = self.moment_field {
            lines.push(format!(
                "balance: stack moment {:.4} -> {:.4} (field rms {:.4} -> {:.4})",
                field.initial_mean, field.achieved_mean, field.initial_rms, field.achieved_rms
            ));
        }
        if !self.layers.is_empty() && !self.stack_weights_available {
            lines.push(
                "balance: stackup thickness data unavailable; layers balanced independently"
                    .to_string(),
            );
        }
        lines
    }
}

impl CopperBalancePlan {
    /// Discard heavy geometry while retaining enough data to audit the result.
    pub fn report(&self) -> CopperBalanceReport {
        CopperBalanceReport {
            panel_area_mm2: self.panel_area_mm2,
            footprint_area_mm2: self.footprints.area(),
            stack_weights_available: self.stack_weights_available,
            moment_field: self.moment_field.map(StackMomentFieldReport::from),
            layers: self
                .layers
                .iter()
                .map(|layer| {
                    let solution = layer.result.solution;
                    let existing_copper_area_mm2 = layer.existing_copper.area();
                    let usable_area_mm2 = layer.result.usable.area();
                    let fixed_empty_area_mm2 = (layer.density_domain_area_mm2
                        - existing_copper_area_mm2
                        - usable_area_mm2)
                        .max(0.0);
                    let (mode, void_radius_mm) = match solution.mode {
                        DenseCopperBalanceMode::None => (CopperBalanceMode::None, None),
                        DenseCopperBalanceMode::Solid => (CopperBalanceMode::Solid, None),
                        DenseCopperBalanceMode::Perforated { void_radius_mm } => {
                            (CopperBalanceMode::Perforated, Some(void_radius_mm))
                        }
                    };
                    let (min_void_radius_mm, max_void_radius_mm) = layer
                        .result
                        .full_void_radius_range_mm()
                        .map_or((None, None), |(min, max)| (Some(min), Some(max)));
                    CopperBalanceLayerReport {
                        layer_name: layer.layer_name.clone(),
                        mode,
                        void_radius_mm,
                        min_void_radius_mm,
                        max_void_radius_mm,
                        stack_weight_mm2: layer.stack_weight_mm2,
                        target_density: solution.target_density,
                        initial_density: solution.initial_density,
                        achieved_density: solution.achieved_density,
                        residual_error: solution.residual_error,
                        existing_copper_area_mm2,
                        desired_added_area_mm2: solution.desired_added_area_mm2,
                        generated_area_mm2: solution.generated_area_mm2,
                        usable_area_mm2,
                        density_domain_area_mm2: layer.density_domain_area_mm2,
                        fixed_empty_area_mm2,
                        void_count: layer.result.void_count(),
                    }
                })
                .collect(),
        }
    }
}

/// Jointly distribute every prepared layer's copper over the panel region,
/// then lower each solved layer to positive IPC features.
///
/// The lattice origin is the panel region's minimum corner, so identical
/// inputs always produce identical geometry.
pub fn solve_copper_balance(
    panel_region: &ContourSet,
    footprints: ContourSet,
    stack_weights_available: bool,
    prepared: Vec<PreparedCopperLayer>,
) -> Result<CopperBalancePlan> {
    let spatial_layers = prepared
        .iter()
        .map(|layer| SpatialCopperBalanceLayerRequest {
            safe_region: &layer.safe_region,
            existing_copper: &layer.existing_copper,
            density_domain: &layer.density_domain,
            target_density: layer.target_density,
            stack_weight_mm2: layer.stack_weight_mm2,
        })
        .collect::<Vec<_>>();
    let balance = generate_spatial_dense_copper_balance(
        DenseCopperBalanceProfile::V1,
        SpatialCopperBalanceRequest {
            panel_region,
            lattice_origin: panel_region.bbox.min,
            layers: &spatial_layers,
        },
    )
    .context("failed to generate spatial copper balance")?;

    let layers = prepared
        .into_iter()
        .zip(balance.layers)
        .map(|(layer, result)| {
            let features = balance_features(&result)?;
            Ok(CopperBalanceLayer {
                layer_name: layer.layer_name,
                target_density: layer.target_density,
                stack_weight_mm2: layer.stack_weight_mm2,
                existing_copper: layer.existing_copper,
                density_domain_area_mm2: layer.density_domain.area(),
                result,
                features,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(CopperBalancePlan {
        footprints,
        panel_area_mm2: panel_region.area(),
        stack_weights_available,
        moment_field: balance.moment_field,
        layers,
    })
}

/// Convert a solved layer to IPC features; empty when nothing was generated.
pub fn balance_features(result: &DenseCopperBalanceResult) -> Result<BalanceFeatureSets> {
    match result.solution.mode {
        DenseCopperBalanceMode::None => Ok(BalanceFeatureSets::default()),
        DenseCopperBalanceMode::Solid => Ok(BalanceFeatureSets {
            plane: ipc_region_features(&result.usable)?,
            ..BalanceFeatureSets::default()
        }),
        DenseCopperBalanceMode::Perforated { .. } => {
            let rim = rim_region(&result.web, result.usable.resolution)?;
            let mut web = ipc_region_features(&rim)?;
            web.extend(ipc_web_features(&result.web));
            Ok(BalanceFeatureSets {
                web,
                ..BalanceFeatureSets::default()
            })
        }
    }
}

/// The solver's rim rings bound one inset and share one aperture. Offset that
/// inset on both sides so each round join ends at the next edge's normal.
/// Flattening independent semicircular caps can leave a radial step there.
fn rim_region(web: &[HoneycombPolyline], resolution: Resolution) -> Result<ContourSet> {
    let mut rims = web.iter().filter(|line| line.rim).peekable();
    let Some(first) = rims.peek() else {
        return Ok(ContourSet::empty(resolution));
    };
    let radius = first.width_mm / 2.0;
    let rings = rims
        .map(|rim| rim.points.iter().map(|p| [p.x, p.y]).collect())
        .collect();
    // Match the solver's rim contact resolution, inside its containment guard.
    let resolution =
        resolution.with_accuracy(resolution.accuracy.min(GeometryAccuracy::micrometres(1)));
    let inset = ContourSet::from_rings(rings, FillRule::NonZero, resolution)?;
    Ok(inset
        .disk_dilate(radius)?
        .difference(&inset.disk_erode(radius)?)?)
}

fn ipc_web_features(polylines: &[HoneycombPolyline]) -> Vec<SetFeature> {
    polylines
        .iter()
        .filter(|polyline| !polyline.rim)
        .filter_map(|polyline| {
            let (&first, rest) = polyline.points.split_first()?;
            if rest.is_empty() {
                return None;
            }
            let begin = IpcPoint {
                x: first.x,
                y: first.y,
            };
            let steps: Vec<PolyStep> = rest
                .iter()
                .map(|point| {
                    PolyStep::Segment(PolyStepSegment {
                        point: IpcPoint {
                            x: point.x,
                            y: point.y,
                        },
                    })
                })
                .collect();
            Some(SetFeature::Stroke(Stroke {
                path: StrokePath::Polyline(Polygon::new(begin, steps)),
                line_desc: Some(LineDescGroup::Inline(LineDesc {
                    line_width: polyline.width_mm,
                    line_end: LineEnd::Round,
                    line_property: Some(LineProperty::Solid),
                })),
            }))
        })
        .collect()
}

/// Signed first-moment weight `t * z` per copper layer, arms measured from
/// the stackup's geometric mid-plane, positive out of the top
/// face. `None` when the stackup cannot locate every copper layer.
///
/// Derived from the same [`pcb_ir::geom::warp::ThermalStack`] the warp
/// estimate reads, so the moment balancing flattens is the moment warp
/// measures.
pub fn physical_copper_stack_weights(ipc: &Ipc2581) -> Option<HashMap<String, f64>> {
    let (stack, copper_names) = crate::warp::physical_stack(ipc).ok()?;
    let expected = ipc
        .ecad()?
        .cad_data
        .layers
        .iter()
        .filter(|layer| crate::layers::is_copper(layer.layer_function))
        .count();
    (copper_names.len() == expected).then(|| {
        copper_names
            .into_iter()
            .zip(stack.conductor_weights())
            .map(|(name, weight)| (name, weight.moment_arm_mm2))
            .collect()
    })
}

/// Convert one positive plane or boundary-web region to IPC contours. Voids
/// are emitted separately as negative dictionary instances.
pub(crate) fn ipc_region_features(region: &ContourSet) -> Result<Vec<SetFeature>> {
    simplify_shapes(region.rings.clone(), FillRule::NonZero)
        .into_iter()
        .map(|shape| {
            let mut contours = rings_to_contours(shape).into_iter();
            let outer = contours
                .next()
                .context("generated copper balance plane has no outer boundary")?;
            let cutouts = contours.collect::<Vec<_>>();
            ipc_contour_feature(&outer, &cutouts)
        })
        .collect()
}

fn ipc_contour_feature(outer: &ContourBuf, cutout_contours: &[ContourBuf]) -> Result<SetFeature> {
    let polygon = ipc_polygon_from_contour(outer)?;
    let cutouts = cutout_contours
        .iter()
        .map(ipc_polygon_from_contour)
        .collect::<Result<Vec<_>>>()?;
    Ok(SetFeature::UserPrimitive(FeatureUserPrimitive {
        primitive: UserPrimitive::UserSpecial(UserSpecial {
            shapes: vec![UserShape {
                shape: UserShapeType::Contour(IpcContour { polygon, cutouts }),
                line_desc: None,
                line_desc_ref: None,
                fill_desc: None,
                fill_desc_ref: None,
            }],
        }),
        x: 0.0,
        y: 0.0,
    }))
}

fn ipc_polygon_from_contour(contour: &ContourBuf) -> Result<Polygon> {
    let mut begin = None;
    let mut steps = Vec::new();
    let point = |point: Point| IpcPoint {
        x: point.x,
        y: point.y,
    };

    for command in &contour.cmds {
        match command.op {
            PathOp::MoveTo if begin.is_none() => begin = Some(point(command.p0)),
            PathOp::LineTo if begin.is_some() => {
                steps.push(PolyStep::Segment(PolyStepSegment {
                    point: point(command.p0),
                }));
            }
            PathOp::ArcTo if begin.is_some() => {
                steps.push(PolyStep::Curve(PolyStepCurve {
                    point: point(command.p0),
                    center: point(command.p1),
                    clockwise: command.clockwise,
                }));
            }
            PathOp::Close if begin.is_some() => {}
            _ => bail!("generated copper balance polygon contains multiple or missing contours"),
        }
    }

    let begin = begin.context("generated copper balance polygon has no starting point")?;
    if steps.len() < 2 {
        bail!("generated copper balance polygon has fewer than three vertices");
    }
    Ok(Polygon::new(begin, steps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcb_ir::geom::BBox;

    #[test]
    fn shallow_rim_turn_keeps_both_edges_at_half_width() {
        let resolution =
            Resolution::default().with_accuracy(DenseCopperBalanceProfile::V1.accuracy);
        let ring = vec![
            [0., 0.],
            [5., 0.],
            [10., 0.4],
            [10., 5.],
            [0., 5.],
            [0., 0.],
        ];
        let rim = HoneycombPolyline {
            points: ring.iter().map(|&[x, y]| Point::new(x, y)).collect(),
            width_mm: 0.4,
            rim: true,
        };
        let center = ContourSet::from_rings(vec![ring], FillRule::NonZero, resolution)
            .unwrap()
            .prepare_query();
        let band = rim_region(&[rim], resolution).unwrap();
        assert_eq!(band.ring_count(), 2);
        for (a, b) in band.rings.iter().flat_map(pcb_ir::geom::region::ring_edges) {
            for p in [a, (a + b) * 0.5] {
                let distance = center.signed_distance(p).unwrap().mm.abs();
                assert!((distance - 0.2).abs() < 0.001, "{p:?}: {distance}");
            }
        }
    }

    #[test]
    fn converts_perforated_region_to_positive_ipc_contours() {
        let resolution = Resolution::default();
        let safe_region = ContourSet::rectangle(
            BBox::new(Point::new(0.0, 0.0), Point::new(20.0, 10.0)),
            resolution,
        );
        let existing = ContourSet::empty(resolution);
        let layers = [SpatialCopperBalanceLayerRequest {
            safe_region: &safe_region,
            existing_copper: &existing,
            density_domain: &safe_region,
            target_density: 0.75,
            stack_weight_mm2: 0.0,
        }];
        let result = generate_spatial_dense_copper_balance(
            DenseCopperBalanceProfile::V1,
            SpatialCopperBalanceRequest {
                panel_region: &safe_region,
                lattice_origin: Point::new(10.0, 5.0),
                layers: &layers,
            },
        )
        .unwrap()
        .layers
        .pop()
        .unwrap();
        let features = balance_features(&result).unwrap();

        assert!(
            matches!(
                result.solution.mode,
                DenseCopperBalanceMode::Perforated { .. }
            ),
            "{:?}",
            result.solution
        );
        assert!(!result.web.is_empty());
        // Perforated balancing lowers to dark-only round-capped stroked walls
        // and a filled perimeter rim in one positive set — no solid plane,
        // no negative voids.
        assert!(features.plane.is_empty());
        let (strokes, regions): (Vec<_>, Vec<_>) = features
            .web
            .iter()
            .partition(|feature| matches!(feature, SetFeature::Stroke(_)));
        assert_eq!(
            strokes.len(),
            result.web.iter().filter(|polyline| !polyline.rim).count()
        );
        assert!(result.web.iter().any(|polyline| polyline.rim));
        assert!(!regions.is_empty());
        assert!(regions.iter().all(|feature| {
            matches!(feature, SetFeature::UserPrimitive(FeatureUserPrimitive {
                primitive: UserPrimitive::UserSpecial(special), ..
            }) if matches!(special.shapes[..], [UserShape { shape: UserShapeType::Contour(_), .. }]))
        }));
        assert!(strokes.iter().all(|feature| {
            matches!(
                feature,
                SetFeature::Stroke(Stroke {
                    path: StrokePath::Polyline(_),
                    line_desc: Some(LineDescGroup::Inline(LineDesc {
                        line_end: LineEnd::Round,
                        line_width,
                        ..
                    })),
                }) if *line_width + 1e-6 >= DenseCopperBalanceProfile::V1.min_copper_web_mm
            )
        }));
    }

    #[test]
    fn derives_signed_stack_weights_from_physical_layer_centers() {
        let ipc = Ipc2581::parse(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="FABRICATION"/>
    <StepRef name="board"/>
    <LayerRef name="F.Cu"/>
    <LayerRef name="B.Cu"/>
  </Content>
  <Ecad>
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="F.Cu" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="B.Cu" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
      <Stackup name="Primary" overallThickness="1.6">
        <StackupGroup name="Primary_Group">
          <StackupLayer layerOrGroupRef="COATING_TOP" thickness="0" sequence="0"/>
          <StackupLayer layerOrGroupRef="F.Cu" thickness="0.035" sequence="1"/>
          <StackupLayer layerOrGroupRef="CORE" thickness="1.53" sequence="2"/>
          <StackupLayer layerOrGroupRef="B.Cu" thickness="0.035" sequence="3"/>
          <StackupLayer layerOrGroupRef="COATING_BOTTOM" thickness="0" sequence="4"/>
        </StackupGroup>
      </Stackup>
      <Step name="board" type="BOARD"><Datum x="0" y="0"/></Step>
    </CadData>
  </Ecad>
</IPC-2581>"#,
        )
        .unwrap();
        let weights = physical_copper_stack_weights(&ipc).unwrap();

        assert!((weights["F.Cu"] + weights["B.Cu"]).abs() <= 1e-12);
        assert!(weights["F.Cu"] > 0.0);
        assert!(weights["B.Cu"] < 0.0);
    }
}
