use pcb_ir::geom::region::ContourSet;
use pcb_ir::geom::{BBox, Point, dist};
use serde::{Serialize, Serializer};

use super::pdk::{
    self, Pdk, ProfileDefaults, ProfileSupport, SourceReference, StackupBuild, StackupTemplate,
};
use super::rules::{LimitValue, Rule, RuleKind};

pub const REPORT_SCHEMA_VERSION: u32 = 3;

macro_rules! dto {
    ($($(#[$m:meta])* pub struct $name:ident { $($(#[$fm:meta])* pub $f:ident : $t:ty),* $(,)? })+) => {
        $(#[derive(Debug, Serialize)] $(#[$m])* pub struct $name { $($(#[$fm])* pub $f: $t),* })+
    };
}

macro_rules! record {
    ($($(#[$m:meta])* pub struct $name:ident { $($(#[$fm:meta])* pub $f:ident : $t:ty),* $(,)? })+) => {
        $(#[derive(Debug)] $(#[$m])* pub struct $name { $($(#[$fm])* pub $f: $t),* })+
    };
}

macro_rules! str_enum {
    ($($(#[$m:meta])* pub enum $name:ident { $($var:ident),+ $(,)? })+) => {
        $(#[derive(Debug, Serialize)] #[serde(rename_all = "snake_case")] $(#[$m])* pub enum $name { $($var),+ })+
    };
}

dto! {
    pub struct DfmReport {
        pub schema_version: u32, pub generated_at: String, pub verdict: Verdict, pub tool: ToolIdentity,
        pub input: FileIdentity, pub pdk: PdkIdentity, pub layout_target: &'static str,
        #[serde(skip)] pub coordinate_system: CoordinateSystem, #[serde(skip)] pub layout: LayoutContext,
        pub summary: Summary, pub rules: Vec<RuleResult>, pub stackup_template: Option<ReportStackupTemplate>,
        #[serde(skip)] pub frames: Vec<Frame>, #[serde(skip)] pub findings: Vec<Finding>, #[serde(skip)] pub scene: Option<Scene>,
    }
    #[derive(Clone, PartialEq)] pub struct ReportStackupTemplate { #[serde(flatten)] pub template: StackupTemplate, pub board_thickness_mm: f64, pub outer_copper_oz: f64, pub inner_copper_oz: f64 }
    pub struct ToolIdentity { pub name: &'static str, pub version: &'static str }
    #[derive(Clone)] pub struct FileIdentity { pub path: String, pub sha256: String, pub size_bytes: u64 }
    pub struct PdkIdentity {
        #[serde(flatten)] pub pdk: pdk::PdkIdentity, pub profile: String, pub profile_name: String,
        pub profile_description: Option<String>, pub profile_status: &'static str, pub performance_class: Option<u8>,
        pub producibility_level: Option<&'static str>, pub technologies: Vec<&'static str>, pub coverage: Vec<String>,
        pub profile_selection: ProfileSelection, pub support: ProfileSupport, pub defaults: ProfileDefaults,
        pub profile_source: Option<PdkSourceReference>, pub path: String, pub sha256: String, pub source: String,
    }
    pub struct ProfileSelection { pub profile: String, pub mode: &'static str, pub rejected: Vec<RejectedProfile> }
    pub struct RejectedProfile { pub profile: String, pub reasons: Vec<String> }
    pub struct PdkSourceReference { pub id: String, #[serde(flatten)] pub source: SourceReference }
    pub struct CoordinateSystem { pub unit: &'static str, pub axes: &'static str, pub origin: &'static str }
    #[derive(Clone)] pub struct LayoutContext { pub kind: &'static str, pub selected_step: Option<String>, pub coordinate_frame: &'static str, pub bounding_box: Option<ReportBBox>, pub instances: Vec<LayoutOccurrence> }
    #[derive(Clone)] pub struct Frame { pub step: String, pub placements: Vec<Placement> }
    #[derive(Clone)] pub struct Placement { pub instance: Option<u32>, pub transform: [f64; 6] }
    #[derive(Clone)] pub struct LayoutOccurrence { pub index: u32, pub parent_index: Option<u32>, pub step: String, pub kind: &'static str, pub purpose: &'static str, pub transform: [f64; 6], pub bounding_box: Option<ReportBBox>, pub repeat_index_x: u32, pub repeat_index_y: u32 }
    #[derive(Clone)] pub struct ViewRecipe { pub kind: &'static str, pub title: &'static str, pub spatial: bool, pub features: Vec<&'static str> }
    pub struct Summary { pub rules_configured: usize, pub rules_passed: usize, pub rules_warned: usize, pub rules_failed: usize, pub rules_not_applicable: usize, pub rules_incomplete: usize, pub findings: usize, pub errors: usize, pub warnings: usize, pub unresolved: usize }
    pub struct RuleResult {
        pub id: String, pub title: String, pub finding_title: String, pub severity: Severity, pub status: RuleStatus,
        pub limit: RuleLimit, pub comparison: &'static str, pub subject: &'static str, pub quantity: &'static str,
        pub method: &'static str, pub checked: usize, pub finding_count: usize, #[serde(skip)] pub unresolved: Vec<Unresolved>,
        pub skip_reason: Option<String>, pub assumptions: Vec<String>, pub view: ViewRecipe, pub tier: &'static str,
    }
    pub struct RuleLimit { pub pdk_value: String, pub normalized_value: f64, pub normalized_unit: &'static str }
    #[derive(Clone, Copy)] pub struct ReportBBox { pub min: ReportPoint, pub max: ReportPoint }
    #[derive(Clone)] pub struct LayerRef { pub name: String, pub function: String, pub side: Option<&'static str> }
    #[derive(Clone, Default)] pub struct Subject {
        pub role: &'static str, pub kind: &'static str, pub name: Option<String>, pub reference_designator: Option<String>,
        pub pin: Option<String>, pub net: Option<String>, pub padstack_ref: Option<String>,
        pub source: Option<SourceLocator>, pub provenance: Option<SourceLocator>, pub drill_span: Option<DrillSpan>,
        #[serde(skip)] pub anchor: Option<ReportPoint>,
    }
    #[derive(Clone)] pub struct DrillSpan { pub first_copper_index: u16, pub last_copper_index: u16, pub interpretation: &'static str, #[serde(skip)] pub partial_depth: Option<pdk::PartialDepth> }
    #[derive(Clone, Default, PartialEq, Eq, Hash)] pub struct SourceLocator {
        #[serde(skip_serializing_if = "Option::is_none")] pub step: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")] pub layer: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")] pub set_index: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")] pub feature_index: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")] pub instance_index: Option<u32>,
    }
    #[derive(Clone, Copy, PartialEq)] pub struct ReportPoint { #[serde(serialize_with = "nanometres")] pub x: f64, #[serde(serialize_with = "nanometres")] pub y: f64 }
}

record! {
    pub struct Scene { pub bounds: ReportBBox, pub passes: Vec<ScenePass> }
    pub struct ScenePass { pub label: String, pub feature: &'static str, pub layer: Option<String>, pub color: &'static str, pub shapes: Vec<(u32, Shape)> }
    pub struct Unresolved { pub frame: u32, pub actual_mm: f64, pub uncertainty_mm: f64, pub point: ReportPoint, pub layers: Vec<String> }
    pub struct Finding { pub id: String, pub rule_id: String, pub severity: Severity, pub message: String, pub measurement: Measurement, pub location: Location, pub layers: Vec<LayerRef>, pub subjects: Vec<Subject>, pub sites: Vec<Site>, pub frame: u32 }
    #[derive(Clone)] pub struct Site { pub id: String, pub measurement: Measurement, pub measurement_kind: MeasurementKind, pub uncertainty_mm: f64, pub witnesses: Vec<Witness>, pub bounding_box: ReportBBox, pub layers: Vec<LayerRef>, pub subjects: Vec<Subject>, pub evidence: Vec<Evidence>, pub note: Option<String> }
    #[derive(Default)] pub struct Location { pub point: Option<ReportPoint>, pub bounding_box: Option<ReportBBox> }
    #[derive(Clone, Copy)] pub struct Witness { pub role: &'static str, pub point: ReportPoint }
    #[derive(Clone, Default)] pub struct Shape { pub kind: &'static str, pub center: Option<ReportPoint>, pub diameter: Option<f64>, pub start: Option<ReportPoint>, pub end: Option<ReportPoint>, pub bounding_box: Option<ReportBBox>, pub paths: Vec<Vec<ReportPoint>>, pub width_mm: Option<f64> }
    #[derive(Clone)] pub struct Evidence { pub role: &'static str, pub shape: Shape }
}

str_enum! {
    pub enum Verdict { Pass, Fail }
    #[derive(PartialEq, Eq)] pub enum RuleStatus { Pass, Warning, Fail, NotApplicable, Incomplete }
    #[derive(Clone, Copy, PartialEq, Eq)] pub enum MeasurementKind { Diameter, AspectRatio, NominalWidth, InscribedWidth, Clearance, RadialEnclosure, Overlap, OutsideBoard, MissingCopper }
    #[derive(Clone, Copy, PartialEq, Eq)] pub enum Severity { Error, Warning }
}

impl DfmReport {
    pub fn summary_record(&self) -> &Self {
        self
    }
}

impl Subject {
    pub(super) fn named(role: &'static str, kind: &'static str, name: impl Into<String>) -> Self {
        Self {
            role,
            kind,
            name: Some(name.into()),
            ..Self::default()
        }
    }
}

impl ReportStackupTemplate {
    pub fn new(build: &StackupBuild, template: &StackupTemplate) -> Self {
        Self {
            template: template.clone(),
            board_thickness_mm: build.board_thickness.millimeters(),
            outer_copper_oz: build.outer_copper_weight.ounces(),
            inner_copper_oz: build.inner_copper_weight.ounces(),
        }
    }
}

impl ToolIdentity {
    pub const PCB: Self = Self {
        name: "pcb",
        version: env!("CARGO_PKG_VERSION"),
    };
}

impl FileIdentity {
    pub fn new(path: impl Into<String>, bytes: &[u8]) -> Self {
        Self {
            path: path.into(),
            sha256: super::sha256(bytes),
            size_bytes: bytes.len() as u64,
        }
    }
}

impl ProfileSelection {
    pub(super) fn explicit(profile: &str) -> Self {
        Self {
            profile: profile.into(),
            mode: "explicit",
            rejected: Vec::new(),
        }
    }
    pub(super) fn automatic(profile: &str, rejected: Vec<RejectedProfile>) -> Self {
        Self {
            profile: profile.into(),
            mode: "automatic",
            rejected,
        }
    }
}

impl PdkIdentity {
    pub(super) fn from_pdk(
        pdk: &Pdk,
        profile_selection: ProfileSelection,
        path: String,
        sha256: String,
        source: String,
    ) -> Self {
        let (profile, def) = pdk
            .selected_profile(Some(&profile_selection.profile))
            .expect("selected profile was validated while lowering rules");
        Self {
            pdk: pdk.pdk.clone(),
            profile: profile.to_owned(),
            profile_name: def.name.clone(),
            profile_description: def.description.clone(),
            profile_status: def.status.label(),
            performance_class: def.performance_class,
            producibility_level: def.producibility_level.map(|l| l.label()),
            technologies: def.technologies.iter().map(|t| t.label()).collect(),
            coverage: def.coverage.clone(),
            profile_selection,
            support: def.support.clone(),
            defaults: def.defaults.clone(),
            profile_source: def.source.as_ref().and_then(|id| {
                pdk.sources.get(id).map(|src| PdkSourceReference {
                    id: id.clone(),
                    source: src.clone(),
                })
            }),
            path,
            sha256,
            source,
        }
    }
}

impl RuleResult {
    pub(super) fn new(rule: &Rule) -> Self {
        let sem = rule.kind.semantics();
        Self {
            id: rule.id.clone(),
            title: rule.title.clone(),
            finding_title: rule.finding_title(),
            severity: rule.severity,
            status: RuleStatus::Pass,
            limit: RuleLimit::from_rule(rule),
            comparison: rule.comparison.label(),
            subject: sem.subject,
            quantity: sem.quantity,
            method: sem.method,
            checked: 0,
            finding_count: 0,
            unresolved: Vec::new(),
            skip_reason: None,
            assumptions: Vec::new(),
            view: sem.view,
            tier: if rule.severity == Severity::Warning {
                "preferred"
            } else {
                "required"
            },
        }
    }

    pub fn finish(&mut self, violations: usize, finding_count: usize) {
        self.finding_count = finding_count;
        if self.evaluated() {
            self.status = match (violations, self.severity) {
                (0, _) => RuleStatus::Pass,
                (_, Severity::Warning) => RuleStatus::Warning,
                _ => RuleStatus::Fail,
            };
        }
    }

    pub fn evaluated(&self) -> bool {
        !matches!(
            self.status,
            RuleStatus::NotApplicable | RuleStatus::Incomplete
        )
    }

    pub fn blocks_verdict(&self) -> bool {
        self.status == RuleStatus::Incomplete && self.severity == Severity::Error
    }

    pub fn leave_unevaluated(&mut self, status: RuleStatus, reason: impl Into<String>) {
        self.status = status;
        self.skip_reason = Some(reason.into());
    }
}

impl RuleLimit {
    fn from_rule(rule: &Rule) -> Self {
        let (pdk_value, normalized_value, normalized_unit) = match &rule.limit {
            LimitValue::Length(l) => (l.original().to_owned(), l.millimeters(), "mm"),
            LimitValue::Count(c) => (
                c.to_string(),
                f64::from(*c),
                if matches!(rule.kind, RuleKind::AssemblyDiagnostic(_)) {
                    "diagnostics"
                } else {
                    "layers"
                },
            ),
            LimitValue::Ratio(r) => (r.value().to_string(), r.value(), "ratio"),
            LimitValue::Allowed(a) => (a.describe(), 0.0, "nonconforming"),
        };
        Self {
            pdk_value,
            normalized_value,
            normalized_unit,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Measurement {
    Distance {
        #[serde(serialize_with = "nanometres")]
        actual_mm: f64,
        required_mm: f64,
        #[serde(serialize_with = "nanometres")]
        margin_mm: f64,
    },
    Count {
        actual_count: u32,
        required_count: u32,
        margin_count: i64,
    },
    Ratio {
        actual_ratio: f64,
        maximum_ratio: f64,
        margin_ratio: f64,
        drilled_span_thickness_mm: f64,
        finished_hole_diameter_mm: f64,
        thickness_source: &'static str,
    },
}

impl Measurement {
    pub fn minimum_distance(actual_mm: f64, required_mm: f64) -> Self {
        Self::Distance {
            actual_mm,
            required_mm,
            margin_mm: to_nanometre(actual_mm) - to_nanometre(required_mm),
        }
    }
    pub fn minimum_count(actual_count: u32, required_count: u32) -> Self {
        Self::Count {
            actual_count,
            required_count,
            margin_count: i64::from(actual_count) - i64::from(required_count),
        }
    }
    pub fn maximum_count(actual_count: u32, required_count: u32) -> Self {
        Self::Count {
            actual_count,
            required_count,
            margin_count: i64::from(required_count) - i64::from(actual_count),
        }
    }
    pub fn maximum_ratio(
        actual_ratio: f64,
        maximum_ratio: f64,
        drilled_span_thickness_mm: f64,
        finished_hole_diameter_mm: f64,
        thickness_source: &'static str,
    ) -> Self {
        Self::Ratio {
            actual_ratio,
            maximum_ratio,
            margin_ratio: maximum_ratio - actual_ratio,
            drilled_span_thickness_mm,
            finished_hole_diameter_mm,
            thickness_source,
        }
    }
    #[cfg(test)]
    pub fn actual_mm(&self) -> Option<f64> {
        match self {
            Self::Distance { actual_mm, .. } => Some(*actual_mm),
            _ => None,
        }
    }
}

impl Witness {
    pub fn new(role: &'static str, point: Point) -> Self {
        Self {
            role,
            point: point.into(),
        }
    }
}

pub(super) fn to_nanometre(mm: f64) -> f64 {
    (mm * 1e6).round() / 1e6 + 0.0
}

fn nanometres<S: Serializer>(mm: &f64, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_f64(to_nanometre(*mm))
}

impl From<Point> for ReportPoint {
    fn from(p: Point) -> Self {
        Self { x: p.x, y: p.y }
    }
}

impl ReportBBox {
    pub fn as_bbox(self) -> BBox {
        BBox::new(
            Point::new(self.min.x, self.min.y),
            Point::new(self.max.x, self.max.y),
        )
    }
}

impl From<BBox> for ReportBBox {
    fn from(b: BBox) -> Self {
        Self {
            min: b.min.into(),
            max: b.max.into(),
        }
    }
}

impl DrillSpan {
    pub(super) fn contains_copper(&self, ci: usize) -> bool {
        (usize::from(self.first_copper_index)..=usize::from(self.last_copper_index)).contains(&ci)
    }
    pub(super) fn overlaps(&self, other: &Self) -> bool {
        let (lo, hi) = (
            self.first_copper_index.max(other.first_copper_index),
            self.last_copper_index.min(other.last_copper_index),
        );
        let single = |s: &Self| s.first_copper_index == s.last_copper_index;
        lo < hi || (lo == hi && (single(self) || single(other)))
    }
    pub(super) fn terminates_on(&self, ci: usize) -> bool {
        ci == usize::from(self.first_copper_index) || ci == usize::from(self.last_copper_index)
    }
}

impl Evidence {
    pub fn circle(role: &'static str, c: Point, d: f64) -> Self {
        Self {
            role,
            shape: Shape::circle(c, d),
        }
    }
    pub fn segment(role: &'static str, s: Point, e: Point) -> Self {
        Self {
            role,
            shape: Shape::segment(s, e),
        }
    }
    pub fn bounds(role: &'static str, b: BBox) -> Self {
        Self {
            role,
            shape: Shape {
                kind: "bounds",
                bounding_box: Some(b.into()),
                ..Shape::default()
            },
        }
    }
    pub fn path(role: &'static str, p: Vec<Vec<ReportPoint>>) -> Self {
        Self {
            role,
            shape: Shape::path(p),
        }
    }
    pub fn region(role: &'static str, r: &ContourSet) -> Self {
        Self {
            role,
            shape: Shape::region(r),
        }
    }
    pub fn stroke(role: &'static str, p: Vec<Vec<ReportPoint>>, w: f64) -> Self {
        Self {
            role,
            shape: Shape::stroke(p, w),
        }
    }
}

impl Shape {
    pub fn circle(c: Point, d: f64) -> Self {
        Self {
            kind: "circle",
            center: Some(c.into()),
            diameter: Some(d),
            ..Self::default()
        }
    }
    pub fn segment(s: Point, e: Point) -> Self {
        Self {
            kind: "segment",
            start: Some(s.into()),
            end: Some(e.into()),
            ..Self::default()
        }
    }
    pub fn path(paths: Vec<Vec<ReportPoint>>) -> Self {
        Self {
            kind: "path",
            paths,
            ..Self::default()
        }
    }
    pub fn polygon(ring: Vec<ReportPoint>) -> Self {
        Self {
            kind: "region",
            paths: vec![ring],
            ..Self::default()
        }
    }
    pub fn rounded(ring: Vec<ReportPoint>, w: f64) -> Self {
        Self {
            width_mm: Some(w),
            ..Self::polygon(ring)
        }
    }
    pub fn stroke(paths: Vec<Vec<ReportPoint>>, w: f64) -> Self {
        Self {
            kind: "stroke",
            paths,
            width_mm: Some(w),
            ..Self::default()
        }
    }
    pub fn region(r: &ContourSet) -> Self {
        Self {
            kind: "region",
            bounding_box: (!r.is_empty()).then(|| r.bbox.into()),
            paths: r
                .rings
                .iter()
                .map(|ring| ring.iter().map(|&[x, y]| ReportPoint { x, y }).collect())
                .collect(),
            ..Self::default()
        }
    }
    pub(super) fn simplify(&mut self) {
        let closed = self.kind == "region";
        for p in &mut self.paths {
            *p = simplified(p, closed);
        }
    }
}

fn simplified(path: &[ReportPoint], closed: bool) -> Vec<ReportPoint> {
    if path.len() < 3 {
        return path.to_vec();
    }
    let pts: Vec<_> = path
        .iter()
        .chain(path.first().filter(|_| closed))
        .map(|p| Point::new(p.x, p.y))
        .collect();
    let (mut keep, mut spans) = (vec![false; pts.len()], vec![(0, pts.len() - 1)]);
    while let Some((s, e)) = spans.pop() {
        (keep[s], keep[e]) = (true, true);
        if let Some((i, d)) = (s + 1..e)
            .map(|i| (i, dist::point_segment(pts[i], pts[s], pts[e]).0))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            && d > 1e-4
        {
            spans.extend([(s, i), (i, e)]);
        }
    }
    let kept: Vec<_> = path
        .iter()
        .zip(keep)
        .filter_map(|(p, k)| k.then_some(*p))
        .collect();
    if kept.len() < 3 && closed {
        path.to_vec()
    } else {
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simplification_drops_only_insignificant_vertices() {
        let path = |coordinates: &[(f64, f64)]| {
            coordinates
                .iter()
                .map(|&(x, y)| ReportPoint { x, y })
                .collect::<Vec<_>>()
        };
        let open = path(&[(0.0, 0.0), (1.0, 4e-5), (2.0, 0.0), (2.0, 1.0)]);
        assert_eq!(
            simplified(&open, false),
            path(&[(0.0, 0.0), (2.0, 0.0), (2.0, 1.0)])
        );
        let square = path(&[(0.0, 0.0), (0.5, 1e-7), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]);
        assert_eq!(
            simplified(&square, true),
            path(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)])
        );
        let sliver = path(&[(0.0, 0.0), (1.0, 0.0), (1.0, 5e-5), (0.0, 5e-5)]);
        assert_eq!(simplified(&sliver, true), sliver);
    }
}
