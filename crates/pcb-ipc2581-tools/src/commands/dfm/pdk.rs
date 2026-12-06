use std::collections::{BTreeMap, HashSet};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize, Serializer};

use crate::accessors::nominal_copper_weight;

pub const BOARD_OUTLINE_RULE_ID: &str = "board.outline";

pub const RESERVED_RULE_IDS: &[&str] = &[
    BOARD_OUTLINE_RULE_ID,
    "profile.support.copper_layers.minimum",
    "profile.support.copper_layers.maximum",
    "profile.support.even_copper_layers",
    "profile.support.outer_copper_weight",
    "profile.support.inner_copper_weight",
    "profile.support.board_thickness",
    "profile.support.surface_finish",
    "profile.support.soldermask_color",
];

macro_rules! toml_struct {
    ($($(#[$m:meta])* pub struct $name:ident { $($(#[$fm:meta])* pub $f:ident : $t:ty),* $(,)? })+) => {
        $(#[derive(Debug, Clone, Deserialize)] #[serde(deny_unknown_fields)] $(#[$m])* pub struct $name { $($(#[$fm])* pub $f: $t),* })+
    };
}

macro_rules! toml_default_struct {
    ($($(#[$m:meta])* pub struct $name:ident { $($(#[$fm:meta])* pub $f:ident : $t:ty),* $(,)? })+) => {
        $(#[derive(Debug, Clone, Default, Deserialize)] #[serde(default, deny_unknown_fields)] $(#[$m])* pub struct $name { $($(#[$fm])* pub $f: $t),* })+
    };
}

macro_rules! serde_enum {
    ($($(#[$m:meta])* pub enum $name:ident { $($var:ident),+ $(,)? })+) => {
        $(#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)] #[serde(rename_all = "snake_case")] $(#[$m])* pub enum $name { $($var),+ })+
    };
}

macro_rules! labeled_enum {
    ($($(#[$m:meta])* pub enum $name:ident { $($(#[$vm:meta])* $var:ident => $label:literal),+ $(,)? })+) => {
        $(
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
            $(#[$m])*
            pub enum $name { $($(#[$vm])* $var),+ }
            impl $name {
                pub fn label(self) -> &'static str { match self { $(Self::$var => $label),+ } }
            }
        )+
    };
}

toml_struct! {
    pub struct Pdk {
        pub schema_version: u32,
        pub pdk: PdkIdentity,
        pub default_profile: String,
        pub profiles: BTreeMap<String, Profile>,
        #[serde(default)] pub sources: BTreeMap<String, SourceReference>,
        #[serde(default)] pub rules: Rules,
        #[serde(default)] pub stackup_builds: Vec<StackupBuild>,
    }
}

pub(super) type RuleParts<'a, L> = (&'a RuleMetadata, Option<&'a L>, &'a [Case<L>]);

pub(super) trait RuleEntry {
    type Limit;
    fn parts(&self) -> RuleParts<'_, Self::Limit>;
}

impl<L> RuleEntry for PropertyRule<L> {
    type Limit = L;
    fn parts(&self) -> RuleParts<'_, L> {
        (&self.metadata, self.limit.as_ref(), &self.cases)
    }
}

impl<S, L> RuleEntry for SelectingRule<S, L> {
    type Limit = L;
    fn parts(&self) -> RuleParts<'_, L> {
        (&self.metadata, self.limit.as_ref(), &self.cases)
    }
}

impl Pdk {
    pub fn parse(source: &str) -> Result<Self> {
        let pdk: Self = toml::from_str(source)?;
        ensure!(
            pdk.schema_version == 2,
            "unsupported PDK schema_version {}; expected 2",
            pdk.schema_version
        );
        ensure!(
            pdk.profiles.contains_key(&pdk.default_profile),
            "default_profile '{}' does not name a profile in [profiles]",
            pdk.default_profile
        );
        for (name, p) in &pdk.profiles {
            ensure!(
                !p.name.trim().is_empty(),
                "profile '{name}' must have a non-empty name"
            );
            ensure!(
                p.performance_class.is_none_or(|c| (1..=3).contains(&c)),
                "profile '{name}' performance_class must be 1, 2, or 3"
            );
            if let Some(src) = p.source.as_deref() {
                ensure!(
                    pdk.sources.contains_key(src),
                    "profile '{name}' cites unknown source '{src}'"
                );
            }
            p.support.validate(name)?;
        }
        for (id, src) in &pdk.sources {
            ensure!(
                !src.title.trim().is_empty() && !src.url.trim().is_empty(),
                "source '{id}' requires a non-empty title and URL"
            );
        }
        for b in &pdk.stackup_builds {
            let gaps = b.copper_layers.saturating_sub(1) as usize;
            let ok = |t: &StackupTemplate| {
                t.dielectric_gaps_mm.len() == gaps
                    && t.dielectric_gaps_mm
                        .iter()
                        .all(|g| g.is_finite() && *g > 0.0)
            };
            ensure!(
                b.copper_layers >= 3 && !b.templates.is_empty() && b.templates.iter().all(ok),
                "{}-layer stackup build: builds need inner layers and templates of {gaps} positive dielectric gaps",
                b.copper_layers
            );
        }
        ensure!(
            pdk.rules.stackup.dielectric_gaps.is_empty() || !pdk.stackup_builds.is_empty(),
            "rules.stackup.dielectric_gaps requires [[stackup_builds]] to match against"
        );
        Ok(pdk)
    }

    pub fn selected_profile(&self, profile: Option<&str>) -> Result<(&str, &Profile)> {
        let name = profile.unwrap_or(&self.default_profile);
        let (k, v) = self
            .profiles
            .get_key_value(name)
            .ok_or_else(|| anyhow::anyhow!("PDK has no profile '{name}'"))?;
        Ok((k.as_str(), v))
    }

    pub fn validate_rule_references(&self) -> Result<()> {
        let mut v = RuleValidator {
            pdk: self,
            authored_ids: HashSet::new(),
            configured_ids: RESERVED_RULE_IDS.iter().map(|&id| id.to_owned()).collect(),
        };
        let r = &self.rules;
        for rule in &r.assembly.diagnostic {
            v.check_meta(&rule.metadata)?;
            v.check_id(rule.metadata.id.clone())?;
        }
        macro_rules! check_lens {
            ($c:expr; $($e:expr),+) => { $(v.check_lengths(&$e, $c)?;)+ };
        }
        check_lens!(false; r.drilling.hole_diameter, r.drilling.slot_width, r.drilling.hole_to_hole_clearance, r.drilling.hole_to_board_edge_clearance, r.drilling.slot_to_board_edge_clearance, r.soldermask.web, r.panelization.board_spacing);
        check_lens!(true; r.copper.plated_slot_enclosure, r.copper.annular_ring, r.copper.hole_clearance, r.copper.slot_clearance, r.copper.feature_width, r.copper.clearance, r.copper.board_edge_clearance, r.copper.vscore_clearance);
        v.check_single(&r.drilling.hole_aspect_ratio, |_, _| Ok(()))?;
        v.check_single(&r.stackup.board_thickness, |l, id| {
            l.validate(&format!("rule '{id}' limit"))
        })?;
        v.check_single(&r.stackup.copper_weight, |l, id| {
            validate_copper_weights(&l.allowed, &format!("rule '{id}' limit.allowed"))
        })?;
        v.check_single(&r.stackup.dielectric_gaps, |_, _| Ok(()))?;
        v.check_single(&r.board.surface_finish, allowed)?;
        v.check_single(&r.board.soldermask_color, allowed)?;
        v.check_single(&r.board.size, SizeLimit::validate)?;
        Ok(())
    }
}

struct RuleValidator<'a> {
    pdk: &'a Pdk,
    authored_ids: HashSet<String>,
    configured_ids: HashSet<String>,
}

impl RuleValidator<'_> {
    fn check_meta(&mut self, m: &RuleMetadata) -> Result<()> {
        ensure!(!m.id.trim().is_empty(), "PDK rule ids must not be empty");
        ensure!(
            self.authored_ids.insert(m.id.clone()),
            "duplicate PDK rule id '{}'",
            m.id
        );
        for p in &m.profiles {
            ensure!(
                self.pdk.profiles.contains_key(p),
                "rule '{}' selects unknown profile '{p}'",
                m.id
            );
        }
        if let Some(s) = m.source.as_deref() {
            ensure!(
                self.pdk.sources.contains_key(s),
                "rule '{}' cites unknown source '{s}'",
                m.id
            );
        }
        Ok(())
    }

    fn check_id(&mut self, id: String) -> Result<()> {
        ensure!(
            self.configured_ids.insert(id.clone()),
            "duplicate lowered PDK rule id '{id}'"
        );
        Ok(())
    }

    fn check_entries<E: RuleEntry>(
        &mut self,
        entries: &[E],
        copper: bool,
        validate: impl Fn(&E::Limit, &str) -> Result<()>,
        ids_for: impl Fn(&E::Limit, &str) -> Vec<String>,
    ) -> Result<()> {
        for entry in entries {
            let (meta, limit, cases) = entry.parts();
            self.check_meta(meta)?;
            match (limit, cases.is_empty()) {
                (Some(l), true) => {
                    validate(l, &meta.id)?;
                    for id in ids_for(l, &meta.id) {
                        self.check_id(id)?;
                    }
                }
                (None, false) => {
                    let mut ids = HashSet::new();
                    for (i, c) in cases.iter().enumerate() {
                        let cid = format!("{}.{}", meta.id, c.id);
                        validate(&c.limit, &cid)?;
                        ensure!(
                            !c.id.trim().is_empty(),
                            "rule '{}': case ids must not be empty",
                            meta.id
                        );
                        ensure!(
                            ids.insert(&c.id),
                            "rule '{}': duplicate case id '{}'",
                            meta.id,
                            c.id
                        );
                        if let Some(r) = &c.when.copper_layers {
                            r.validate(&format!("rule '{cid}' when.copper_layers"))?;
                        }
                        ensure!(
                            copper || c.when.copper.is_none(),
                            "rule '{cid}': when.copper is supported only for copper rules"
                        );
                        for r in &cases[i + 1..] {
                            ensure!(
                                !c.when.overlaps(&r.when),
                                "rule '{}': cases '{}' and '{}' overlap",
                                meta.id,
                                c.id,
                                r.id
                            );
                        }
                        for id in ids_for(&c.limit, &cid) {
                            self.check_id(id)?;
                        }
                    }
                }
                (Some(_), false) => {
                    bail!("rule '{}': limit and cases are mutually exclusive", meta.id)
                }
                (None, true) => bail!("rule '{}': requires limit or cases", meta.id),
            }
        }
        Ok(())
    }

    fn check_lengths<E: RuleEntry<Limit = LengthLimit>>(
        &mut self,
        entries: &[E],
        copper: bool,
    ) -> Result<()> {
        self.check_entries(entries, copper, LengthLimit::validate, LengthLimit::ids)
    }

    fn check_single<E: RuleEntry>(
        &mut self,
        entries: &[E],
        validate: impl Fn(&E::Limit, &str) -> Result<()>,
    ) -> Result<()> {
        self.check_entries(entries, false, validate, |_, id| vec![id.to_owned()])
    }
}

toml_struct! {
    #[derive(Serialize)]
    pub struct PdkIdentity { pub id: String, pub name: String, pub revision: String, #[serde(default)] pub manufacturer: Option<String>, #[serde(default)] pub process: Option<String> }
    pub struct Profile {
        pub name: String, #[serde(default)] pub description: Option<String>, #[serde(default)] pub status: ProfileStatus,
        #[serde(default)] pub performance_class: Option<u8>, #[serde(default)] pub producibility_level: Option<ProducibilityLevel>,
        #[serde(default)] pub technologies: Vec<Technology>, #[serde(default)] pub coverage: Vec<String>,
        #[serde(default)] pub support: ProfileSupport, #[serde(default)] pub defaults: ProfileDefaults, #[serde(default)] pub source: Option<String>,
    }
    #[derive(PartialEq)] pub struct ThicknessLimit { pub nominal: Vec<Length>, #[serde(default)] pub tolerance: Option<Length>, #[serde(default)] pub tolerance_percent: Option<f64> }
    #[derive(PartialEq)] pub struct DielectricGapLimit { pub tolerance: Length }
    #[derive(PartialEq)] pub struct StackupBuild { pub copper_layers: u32, pub board_thickness: Length, pub outer_copper_weight: CopperWeight, pub inner_copper_weight: CopperWeight, pub templates: Vec<StackupTemplate> }
    #[derive(PartialEq, Serialize)] pub struct StackupTemplate { pub name: String, #[serde(default, skip_serializing_if = "Option::is_none")] pub code: Option<String>, #[serde(default)] pub default: bool, #[serde(default)] pub lamination_fee: bool, pub dielectric_gaps_mm: Vec<f64> }
    #[derive(PartialEq)] pub struct SizeLimit { #[serde(default)] pub minimum: Option<[Length; 2]>, #[serde(default)] pub maximum: Option<[Length; 2]> }
    #[derive(Serialize)] pub struct SourceReference { pub title: String, pub url: String, #[serde(default)] pub revision: Option<String>, #[serde(default)] pub accessed: Option<String>, #[serde(default)] pub note: Option<String> }
    pub struct AssemblyDiagnosticRule { #[serde(flatten)] pub metadata: RuleMetadata, pub select: AssemblyDiagnosticSelector }
    pub struct AssemblyDiagnosticSelector { pub diagnostic: AssemblyDiagnostic }
    pub struct PositionSelector { pub position: LayerPosition }
    pub struct RuleMetadata { pub id: String, #[serde(default)] pub profiles: Vec<String>, #[serde(default)] pub source: Option<String> }
    pub struct CopperCondition { pub position: LayerPosition, #[serde(default)] pub weight: Option<CopperWeight> }
    pub struct RatioLimit { pub maximum: Ratio }
    pub struct SlotSelector { pub plating: SlotPlating }
    pub struct HolePairSelector { pub first_hole: HoleKind, pub second_hole: HoleKind }
}

toml_default_struct! {
    #[derive(Serialize)]
    pub struct ProfileSupport {
        pub copper_layers: Option<CountRange>, pub even_copper_layers: bool,
        pub outer_copper_weight: Option<Vec<CopperWeight>>, pub inner_copper_weight: Option<Vec<CopperWeight>>,
        pub board_thickness: Option<ThicknessLimit>, pub surface_finish: Option<Vec<SurfaceFinish>>,
        pub soldermask_color: Option<Vec<SoldermaskColor>>, #[serde(skip_serializing)] pub drill_spans: Vec<PartialDepth>,
    }
    #[derive(Serialize)] pub struct CountRange { pub exact: Option<u32>, pub minimum: Option<u32>, pub maximum: Option<u32> }
    #[derive(Serialize)] pub struct ProfileDefaults { pub material: Option<String>, pub board_thickness: Option<Length>, pub outer_copper_weight: Option<CopperWeight>, pub inner_copper_weight: Option<CopperWeight>, pub soldermask_color: Option<String> }
    pub struct Rules { pub assembly: AssemblyRules, pub drilling: DrillingRules, pub copper: CopperRules, pub soldermask: SoldermaskRules, pub panelization: PanelizationRules, pub stackup: StackupRules, pub board: BoardRules }
    pub struct AssemblyRules { pub diagnostic: Vec<AssemblyDiagnosticRule> }
    pub struct DrillingRules {
        pub hole_diameter: Vec<SelectingRule<HoleSelector<DrilledHoleKind>>>,
        pub hole_aspect_ratio: Vec<SelectingRule<HoleSelector<PlatedHoleKind>, RatioLimit>>,
        pub slot_width: Vec<SelectingRule<SlotSelector>>,
        pub hole_to_hole_clearance: Vec<SelectingRule<HolePairSelector>>,
        pub hole_to_board_edge_clearance: Vec<SelectingRule<HoleSelector>>,
        pub slot_to_board_edge_clearance: Vec<SelectingRule<SlotSelector>>,
    }
    pub struct CopperRules {
        pub plated_slot_enclosure: Vec<LengthRule>, pub annular_ring: Vec<SelectingRule<HoleSelector>>,
        pub hole_clearance: Vec<SelectingRule<HoleSelector>>, pub slot_clearance: Vec<SelectingRule<SlotSelector>>,
        pub feature_width: Vec<LengthRule>, pub clearance: Vec<LengthRule>,
        pub board_edge_clearance: Vec<LengthRule>, pub vscore_clearance: Vec<LengthRule>,
    }
    pub struct SoldermaskRules { pub web: Vec<LengthRule> }
    pub struct PanelizationRules { pub board_spacing: Vec<LengthRule> }
    pub struct StackupRules { pub board_thickness: Vec<PropertyRule<ThicknessLimit>>, pub copper_weight: Vec<SelectingRule<PositionSelector, AllowedLimit<CopperWeight>>>, pub dielectric_gaps: Vec<PropertyRule<DielectricGapLimit>> }
    pub struct BoardRules { pub surface_finish: Vec<PropertyRule<AllowedLimit<SurfaceFinish>>>, pub soldermask_color: Vec<PropertyRule<AllowedLimit<SoldermaskColor>>>, pub size: Vec<PropertyRule<SizeLimit>> }
    pub struct RuleConditions { pub copper_layers: Option<CountRange>, pub copper: Option<CopperCondition> }
    pub struct LengthLimit { pub minimum: Option<Length>, pub preferred: Option<Length> }
}

impl ProfileSupport {
    fn validate(&self, profile: &str) -> Result<()> {
        let ctx = |f: &str| format!("profile '{profile}' support.{f}");
        if let Some(r) = &self.copper_layers {
            r.validate(&ctx("copper_layers"))?;
        }
        for (f, ws) in [
            ("outer_copper_weight", &self.outer_copper_weight),
            ("inner_copper_weight", &self.inner_copper_weight),
        ] {
            if let Some(ws) = ws {
                validate_copper_weights(ws, &ctx(f))?;
            }
        }
        if let Some(t) = &self.board_thickness {
            t.validate(&ctx("board_thickness"))?;
        }
        if let Some(fs) = &self.surface_finish {
            validate_allowed(fs, &ctx("surface_finish"))?;
        }
        if let Some(cs) = &self.soldermask_color {
            validate_allowed(cs, &ctx("soldermask_color"))?;
        }
        Ok(())
    }
}

impl ThicknessLimit {
    fn validate(&self, ctx: &str) -> Result<()> {
        validate_allowed(&self.nominal, ctx)?;
        ensure!(
            self.tolerance_percent
                .is_none_or(|p| p.is_finite() && p > 0.0 && p < 100.0),
            "{ctx}: tolerance_percent must be a positive number below 100"
        );
        Ok(())
    }

    pub fn tolerance_mm(&self, nominal_mm: f64) -> f64 {
        let abs = self.tolerance.as_ref().map_or(0.0, Length::millimeters);
        abs.max(self.tolerance_percent.unwrap_or(0.0) / 100.0 * nominal_mm)
    }

    pub fn describe(&self) -> String {
        let nom = self
            .nominal
            .iter()
            .map(Length::original)
            .collect::<Vec<_>>()
            .join(", ");
        let tol = match (&self.tolerance, self.tolerance_percent) {
            (Some(a), Some(p)) => format!(" ± the larger of {} and {p}%", a.original()),
            (Some(a), None) => format!(" ± {}", a.original()),
            (None, Some(p)) => format!(" ± {p}%"),
            (None, None) => String::new(),
        };
        format!("{nom}{tol}")
    }
}

impl Serialize for ThicknessLimit {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.describe())
    }
}

impl SizeLimit {
    fn validate(&self, id: &str) -> Result<()> {
        ensure!(
            self.minimum.is_some() || self.maximum.is_some(),
            "rule '{id}': size limit requires a minimum, maximum, or both"
        );
        if let (Some(lo), Some(hi)) = (self.minimum(), self.maximum()) {
            ensure!(
                lo[0] <= hi[0] && lo[1] <= hi[1],
                "rule '{id}': minimum size must not exceed maximum size"
            );
        }
        Ok(())
    }

    fn ordered(ext: &Option<[Length; 2]>) -> Option<[f64; 2]> {
        let [a, b] = ext.as_ref()?;
        let (a, b) = (a.millimeters(), b.millimeters());
        Some([a.max(b), a.min(b)])
    }

    pub fn minimum(&self) -> Option<[f64; 2]> {
        Self::ordered(&self.minimum)
    }
    pub fn maximum(&self) -> Option<[f64; 2]> {
        Self::ordered(&self.maximum)
    }

    pub fn describe(&self) -> String {
        [("minimum", &self.minimum), ("maximum", &self.maximum)]
            .into_iter()
            .filter_map(|(k, e)| {
                e.as_ref()
                    .map(|[a, b]| format!("{k} {} × {}", a.original(), b.original()))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "T: Deserialize<'de>"))]
pub struct AllowedLimit<T> {
    pub allowed: Vec<T>,
}

labeled_enum! {
    #[derive(Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum SurfaceFinish {
        Hasl => "hasl", LeadFreeHasl => "lead_free_hasl", Enig => "enig", Enepig => "enepig",
        ImmersionGold => "immersion_gold", ImmersionSilver => "immersion_silver",
        ImmersionTin => "immersion_tin", Osp => "osp", HardGold => "hard_gold",
        Nickel => "nickel", BareCopper => "bare_copper",
    }
    #[derive(Default)] #[serde(rename_all = "snake_case")] pub enum ProfileStatus { #[default] Executable => "executable", MetadataOnly => "metadata_only" }
    pub enum ProducibilityLevel { A => "A", B => "B", C => "C" }
    #[serde(rename_all = "snake_case")] pub enum Technology { Rigid => "rigid", Flex => "flex", RigidFlex => "rigid_flex", Hdi => "hdi" }
    #[serde(rename_all = "snake_case")] pub enum PartialDepth { Blind => "blind", Buried => "buried" }
}

impl SurfaceFinish {
    pub fn from_ipc(finish: ipc2581::types::FinishType) -> Option<Self> {
        use ipc2581::types::FinishType as F;
        Some(match finish {
            F::S | F::Other => return None,
            F::T | F::X | F::TLU => Self::Hasl,
            F::EnigN | F::EnigG => Self::Enig,
            F::EnepigN | F::EnepigG | F::EnepigP => Self::Enepig,
            F::Dig => Self::ImmersionGold,
            F::IAg => Self::ImmersionSilver,
            F::ISn => Self::ImmersionTin,
            F::Osp | F::HtOsp => Self::Osp,
            F::G | F::GS | F::GwbOneG | F::GwbOneN | F::GwbTwoG | F::GwbTwoN => Self::HardGold,
            F::N | F::NB => Self::Nickel,
            F::C => Self::BareCopper,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct SoldermaskColor(String);

impl SoldermaskColor {
    pub fn new(name: &str) -> Self {
        Self(
            name.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase(),
        )
    }
    pub fn name(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SoldermaskColor {
    type Error = String;
    fn try_from(value: String) -> std::result::Result<Self, String> {
        let c = Self::new(&value);
        if c.0.is_empty() {
            Err("soldermask colour must not be empty".into())
        } else {
            Ok(c)
        }
    }
}

fn validate_allowed<T: PartialEq>(values: &[T], ctx: &str) -> Result<()> {
    ensure!(!values.is_empty(), "{ctx} must list at least one value");
    for (i, v) in values.iter().enumerate() {
        ensure!(
            !values[..i].contains(v),
            "{ctx} lists a value more than once"
        );
    }
    Ok(())
}

fn allowed<T: PartialEq>(limit: &AllowedLimit<T>, id: &str) -> Result<()> {
    validate_allowed(&limit.allowed, &format!("rule '{id}' limit.allowed"))
}

fn validate_copper_weights(weights: &[CopperWeight], ctx: &str) -> Result<()> {
    validate_allowed(
        &weights.iter().map(CopperWeight::ounces).collect::<Vec<_>>(),
        ctx,
    )
}

impl CountRange {
    fn validate(&self, ctx: &str) -> Result<()> {
        ensure!(
            self.exact.is_some() || self.minimum.is_some() || self.maximum.is_some(),
            "{ctx} requires exact, minimum, or maximum"
        );
        ensure!(
            self.exact.is_none() || (self.minimum.is_none() && self.maximum.is_none()),
            "{ctx} exact cannot be combined with minimum or maximum"
        );
        for (k, v) in [
            ("exact", self.exact),
            ("minimum", self.minimum),
            ("maximum", self.maximum),
        ] {
            ensure!(v != Some(0), "{ctx} {k} must be a positive integer");
        }
        if let (Some(lo), Some(hi)) = (self.minimum, self.maximum) {
            ensure!(
                lo <= hi,
                "{ctx} minimum ({lo}) must not exceed maximum ({hi})"
            );
        }
        Ok(())
    }
    pub fn minimum(&self) -> Option<u32> {
        self.exact.or(self.minimum)
    }
    pub fn maximum(&self) -> Option<u32> {
        self.exact.or(self.maximum)
    }
    fn overlaps(&self, other: &Self) -> bool {
        self.minimum().unwrap_or(1) <= other.maximum().unwrap_or(u32::MAX)
            && other.minimum().unwrap_or(1) <= self.maximum().unwrap_or(u32::MAX)
    }
}

serde_enum! {
    pub enum AssemblyDiagnostic { MissingPopulation, ConflictingPopulation, MissingReferenceDesignator, MissingPackage, MissingPhysicalTerminations, NonstandardBottomRotation }
    pub enum LayerPosition { Outer, Inner }
    pub enum HoleKind { Via, Pth, Npth }
    pub enum DrilledHoleKind { Via, Pth, Npth, MouseBite }
    pub enum PlatedHoleKind { Via, Pth }
    pub enum SlotPlating { Plated, Nonplated }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "Limit: Deserialize<'de>"))]
pub struct PropertyRule<Limit> {
    #[serde(flatten)]
    pub metadata: RuleMetadata,
    #[serde(default)]
    pub limit: Option<Limit>,
    #[serde(default)]
    pub cases: Vec<Case<Limit>>,
}

pub type LengthRule = PropertyRule<LengthLimit>;

impl RuleMetadata {
    pub fn applies_to(&self, profile: &str) -> bool {
        self.profiles.is_empty() || self.profiles.iter().any(|p| p == profile)
    }
}

impl RuleConditions {
    fn overlaps(&self, other: &Self) -> bool {
        self.copper_layers
            .as_ref()
            .zip(other.copper_layers.as_ref())
            .is_none_or(|(l, r)| l.overlaps(r))
            && self
                .copper
                .as_ref()
                .zip(other.copper.as_ref())
                .is_none_or(|(l, r)| l.overlaps(r))
    }
}

impl CopperCondition {
    fn overlaps(&self, other: &Self) -> bool {
        self.position == other.position
            && self
                .weight
                .as_ref()
                .zip(other.weight.as_ref())
                .is_none_or(|(a, b)| a.ounces() == b.ounces())
    }
}

impl LengthLimit {
    fn validate(&self, id: &str) -> Result<()> {
        ensure!(
            self.minimum.is_some() || self.preferred.is_some(),
            "rule '{id}': limit requires a minimum, preferred, or both"
        );
        if let (Some(min), Some(pref)) = (&self.minimum, &self.preferred) {
            ensure!(
                pref.millimeters() > min.millimeters(),
                "rule '{id}': preferred limit {} must exceed the minimum {}",
                pref.original(),
                min.original()
            );
        }
        Ok(())
    }

    fn ids(&self, id: &str) -> Vec<String> {
        self.minimum
            .iter()
            .map(|_| id.to_owned())
            .chain(self.preferred.as_ref().map(|_| format!("{id}.preferred")))
            .collect()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case<Limit> {
    pub id: String,
    #[serde(default)]
    pub when: RuleConditions,
    pub limit: Limit,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "Select: Deserialize<'de>, Limit: Deserialize<'de>")
)]
pub struct SelectingRule<Select, Limit = LengthLimit> {
    #[serde(flatten)]
    pub metadata: RuleMetadata,
    pub select: Select,
    #[serde(default)]
    pub limit: Option<Limit>,
    #[serde(default)]
    pub cases: Vec<Case<Limit>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoleSelector<Kind = HoleKind> {
    pub hole: Kind,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "f64")]
pub struct Ratio(f64);

impl Ratio {
    pub fn value(&self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for Ratio {
    type Error = String;
    fn try_from(v: f64) -> std::result::Result<Self, String> {
        if v.is_finite() && v > 0.0 {
            Ok(Self(v))
        } else {
            Err("ratio must be a positive finite unitless number".into())
        }
    }
}

fn parse_quantity(value: &str) -> Option<(f64, String)> {
    let mut it = value.split_whitespace();
    let n: f64 = it.next()?.parse().ok()?;
    let u = it.next()?;
    (it.next().is_none() && n.is_finite() && n > 0.0).then(|| (n, u.to_ascii_lowercase()))
}

macro_rules! quantity_type {
    ($name:ident, $getter:ident, |$v:ident, $n:ident, $u:ident| $parse:expr) => {
        #[derive(Debug, Clone, PartialEq, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $name {
            original: String,
            value: f64,
        }
        impl $name {
            pub fn original(&self) -> &str {
                &self.original
            }
            pub fn $getter(&self) -> f64 {
                self.value
            }
        }
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
                s.serialize_str(&self.original)
            }
        }
        impl TryFrom<String> for $name {
            type Error = String;
            fn try_from($v: String) -> std::result::Result<Self, String> {
                let value = (|$n: f64, $u: &str| -> std::result::Result<f64, String> { $parse });
                let (n, u) = parse_quantity(&$v).ok_or_else(|| value(0.0, "").unwrap_err())?;
                Ok(Self {
                    original: $v.trim().to_owned(),
                    value: value(n, &u)?,
                })
            }
        }
    };
}

quantity_type!(Length, millimeters, |v, n, u| match u {
    "mm" => Ok(n),
    "mil" | "mils" => Ok(n * pcb_ir::geom::Unit::MM_PER_INCH / 1000.0),
    "um" => Ok(n * 0.001),
    _ => Err(format!(
        "length '{v}' must be a positive '<number> mm', '<number> mil', or '<number> um' value"
    )),
});

quantity_type!(CopperWeight, ounces, |v, n, u| match u {
    "oz" | "oz/ft2" | "oz/ft²" => nominal_copper_weight(n, false)
        .ok_or_else(|| format!("copper weight '{v}' names no standard weight")),
    _ => Err(format!(
        "copper weight '{v}' must be a positive '<number> oz' value"
    )),
});

#[cfg(test)]
mod tests {
    use super::*;

    const MIXED_UNIT_PDK: &str = r#"
schema_version = 2
default_profile = "standard"

[pdk]
id = "example"
name = "Example process"
revision = "1"

[profiles.standard]
name = "Standard"
technologies = ["rigid"]

[profiles.standard.support]
copper_layers = { minimum = 2, maximum = 10 }

[profiles.standard.defaults]
outer_copper_weight = "1 oz"

[sources.example]
title = "Example source"
url = "https://example.com/pdk"

[[rules.drilling.hole_diameter]]
id = "via-hole"
select = { hole = "via" }
limit = { minimum = "0.2 mm" }

[[rules.drilling.hole_aspect_ratio]]
id = "via-aspect-ratio"
select = { hole = "via" }
limit = { maximum = 8.0 }

[[rules.drilling.hole_to_hole_clearance]]
id = "via-spacing"
select = { first_hole = "via", second_hole = "via" }
limit = { minimum = "10 mil" }

[[rules.drilling.hole_to_board_edge_clearance]]
id = "npth-edge"
profiles = ["standard"]
source = "example"
select = { hole = "npth" }
cases = [
  { id = "2-to-8-layer", when = { copper_layers = { minimum = 2, maximum = 8 } }, limit = { minimum = "0.3 mm", preferred = "0.4 mm" } },
]

[[rules.drilling.slot_to_board_edge_clearance]]
id = "nonplated-slot-edge"
profiles = ["standard"]
source = "example"
select = { plating = "nonplated" }
limit = { minimum = "15 mil" }

[[rules.copper.annular_ring]]
id = "via-ring"
select = { hole = "via" }
limit = { minimum = "100 um", preferred = "0.125 mm" }

[[rules.copper.feature_width]]
id = "copper-width"
cases = [
  { id = "2-layer-outer", when = { copper_layers = { exact = 2 }, copper = { position = "outer", weight = "1 oz" } }, limit = { minimum = "0.1 mm" } },
  { id = "multilayer", when = { copper_layers = { minimum = 3, maximum = 10 } }, limit = { minimum = "0.09 mm" } },
]

[[rules.copper.hole_clearance]]
id = "via-copper-clearance"
select = { hole = "via" }
limit = { minimum = "0.2 mm", preferred = "0.25 mm" }

[[rules.panelization.board_spacing]]
id = "array-spacing"
limit = { minimum = "300 mil" }
"#;

    #[test]
    fn parses_mixed_units_and_validates_references() {
        let pdk = Pdk::parse(MIXED_UNIT_PDK).unwrap();
        pdk.validate_rule_references().unwrap();
        let minimum = |limit: &Option<LengthLimit>| {
            let minimum = limit.as_ref().unwrap().minimum.as_ref();
            minimum.unwrap().millimeters()
        };
        let (drilling, copper) = (&pdk.rules.drilling, &pdk.rules.copper);
        assert_eq!(minimum(&drilling.hole_diameter[0].limit), 0.2);
        assert!((minimum(&drilling.hole_to_hole_clearance[0].limit) - 0.254).abs() < 1e-12);
        assert!((minimum(&copper.annular_ring[0].limit) - 0.1).abs() < 1e-12);
        let ratio = drilling.hole_aspect_ratio[0].limit.as_ref().unwrap();
        assert_eq!(ratio.maximum.value(), 8.0);
        let exact = copper.feature_width[0].cases[0].when.copper_layers.as_ref();
        assert_eq!(exact.unwrap().minimum(), Some(2));
        assert_eq!(exact.unwrap().maximum(), Some(2));
    }

    #[test]
    fn rejects_malformed_pdks() {
        const VIA_HOLE: &str = "limit = { minimum = \"0.2 mm\" }";
        const VIA_COPPER: &str = "select = { hole = \"via\" }\nlimit = { minimum = \"0.2 mm\", preferred = \"0.25 mm\" }";
        const VIA_RATIO: &str = "select = { hole = \"via\" }\nlimit = { maximum = 8.0 }";
        const MULTILAYER: &str =
            "{ id = \"multilayer\", when = { copper_layers = { minimum = 3, maximum = 10 } }";
        // What to replace, with what, and why that is rejected where it matters.
        let cases = [
            (
                "default_profile = \"standard\"",
                "default_profile = \"missing\"",
                "",
            ),
            (
                "id = \"via-hole\"",
                "id = \"via-hole\"\nprofiles = [\"missing\"]",
                "unknown profile",
            ),
            (
                "id = \"via-spacing\"",
                "id = \"via-hole\"",
                "duplicate PDK rule id",
            ),
            (
                "id = \"via-hole\"",
                "id = \"profile.support.copper_layers.minimum\"",
                "duplicate lowered PDK rule id",
            ),
            (
                "schema_version = 2",
                "schema_version = 1",
                "unsupported PDK schema_version",
            ),
            (
                "copper_layers = { minimum = 2, maximum = 10 }",
                "copper_layers = { minimum = 2, maximum = 10 }\nouter_copper_weight = [\"1 oz\", \"1.1 oz\"]",
                "more than once",
            ),
            (
                "copper_layers = { minimum = 2, maximum = 10 }",
                "board_thickness = { nominal = [\"1.6 mm\"], tolerance_percent = 0 }",
                "tolerance_percent",
            ),
            ("\"0.2 mm\"", "0.2", ""),
            (
                VIA_HOLE,
                "cases = [{ id = \"bad\", when = { copper_layers = { minimum = 4, maximum = 2 } }, limit = { minimum = \"0.2 mm\" } }]",
                "must not exceed maximum",
            ),
            (
                VIA_HOLE,
                "cases = [{ id = \"bad\", when = { copper = { position = \"outer\" } }, limit = { minimum = \"0.2 mm\" } }]",
                "supported only for copper rules",
            ),
            (
                VIA_HOLE,
                "limit = {}",
                "requires a minimum, preferred, or both",
            ),
            (
                MULTILAYER,
                "{ id = \"overlap\", when = { copper_layers = { minimum = 2, maximum = 10 } }",
                "overlap",
            ),
            (
                VIA_COPPER,
                "select = { hole = \"slot\" }\nlimit = { minimum = \"0.2 mm\" }",
                "",
            ),
            (
                VIA_COPPER,
                "hole = \"via\"\nminimum = \"0.2 mm\"\npreferred = \"0.25 mm\"",
                "",
            ),
            (
                "preferred = \"0.25 mm\"",
                "preferred = \"0.15 mm\"",
                "preferred limit",
            ),
            (
                "select = { hole = \"npth\" }",
                "select = { hole = \"pad\" }",
                "",
            ),
            (
                "select = { hole = \"npth\" }",
                "select = { plating = \"nonplated\" }",
                "",
            ),
            (
                "select = { plating = \"nonplated\" }",
                "select = { plating = \"unplated\" }",
                "",
            ),
            (
                "cases = [\n  { id = \"2-to-8-layer\"",
                "limit = { minimum = \"0.3 mm\" }\ncases = [\n  { id = \"2-to-8-layer\"",
                "mutually exclusive",
            ),
            (
                VIA_RATIO,
                "select = { hole = \"npth\" }\nlimit = { maximum = 8.0 }",
                "",
            ),
            (VIA_RATIO, "hole = \"via\"\nmaximum = 8.0", ""),
            // Only a hole-diameter rule selects mouse bites.
            (
                "select = { hole = \"npth\" }",
                "select = { hole = \"mouse_bite\" }",
                "",
            ),
            (
                VIA_COPPER,
                "select = { hole = \"mouse_bite\" }\nlimit = { minimum = \"0.2 mm\" }",
                "",
            ),
            ("second_hole = \"via\"", "second_hole = \"mouse_bite\"", ""),
            ("maximum = 8.0", "maximum = 0.0", ""),
            ("maximum = 8.0", "maximum = -1.0", ""),
            ("maximum = 8.0", "maximum = inf", ""),
            ("maximum = 8.0", "maximum = nan", ""),
            ("maximum = 8.0", "maximum = \"8.0\"", ""),
        ];
        for (from, to, why) in cases {
            assert!(MIXED_UNIT_PDK.contains(from), "fixture lacks {from}");
            let rejection = match Pdk::parse(&MIXED_UNIT_PDK.replace(from, to)) {
                Ok(pdk) => pdk.validate_rule_references().err(),
                Err(error) => Some(error),
            };
            let rejection = rejection.unwrap_or_else(|| panic!("accepted {to}"));
            assert!(rejection.to_string().contains(why), "{to}: {rejection:#}");
        }
    }

    #[test]
    fn weight_cases_overlap_when_they_name_the_same_standard_weight() {
        let outer = |weight: &str| CopperCondition {
            position: LayerPosition::Outer,
            weight: Some(CopperWeight::try_from(weight.to_owned()).unwrap()),
        };
        // A layer belongs to exactly one standard weight, so two cases naming
        // the same one would both apply to it.
        assert!(outer("1 oz").overlaps(&outer("1.05 oz")));
        assert!(!outer("1 oz").overlaps(&outer("2 oz")));
        assert!(!outer("0.5 oz").overlaps(&outer("1 oz")));
        assert!(CopperWeight::try_from("1.5 oz".to_owned()).is_err());
    }

    #[test]
    fn validates_named_hole_aspect_ratio_cases() {
        let pdk = MIXED_UNIT_PDK.replace(
            "limit = { maximum = 8.0 }",
            "cases = [\n  { id = \"2-layer\", when = { copper_layers = { exact = 2 } }, limit = { maximum = 8.0 } },\n  { id = \"multilayer\", when = { copper_layers = { minimum = 3 } }, limit = { maximum = 10.0 } },\n]",
        );
        Pdk::parse(&pdk)
            .unwrap()
            .validate_rule_references()
            .unwrap();
    }
}
