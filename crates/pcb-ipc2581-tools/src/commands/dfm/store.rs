use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt::Write;
use std::hash::Hash;

use anyhow::{Context, Result};
use rusqlite::{Connection, Statement, params};
use serde::Serialize;
use serde_json::json;

use super::report::{
    DfmReport, LayerRef, MeasurementKind, REPORT_SCHEMA_VERSION, ReportBBox, ReportPoint, Shape,
    SourceLocator, Subject, to_nanometre,
};
use super::{par_join, par_map};

const APPLICATION_ID: i32 = 0x4446_4d52;

const SCHEMA: &str = "
CREATE TABLE report ( -- report-level metadata; see key 'coordinate_system'
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL -- JSON; key 'frames' lists the Steps that frame columns index
) WITHOUT ROWID;
CREATE TABLE rules (
    id INTEGER PRIMARY KEY, rule_id TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
    finding_title TEXT NOT NULL, severity TEXT NOT NULL, tier TEXT NOT NULL,
    status TEXT NOT NULL, -- pass, warning, fail, not_applicable or incomplete
    comparison TEXT NOT NULL, -- minimum or maximum
    limit_value REAL NOT NULL, -- in limit_unit: mm, layers, diagnostics, nonconforming or ratio
    limit_unit TEXT NOT NULL, limit_pdk_value TEXT NOT NULL, subject TEXT NOT NULL,
    quantity TEXT NOT NULL, method TEXT NOT NULL, checked INTEGER NOT NULL,
    finding_count INTEGER NOT NULL, skip_reason TEXT,
    assumptions TEXT NOT NULL, view TEXT NOT NULL -- JSON
);
CREATE TABLE unresolved ( -- measurements below a limit by less than their uncertainty
    rule INTEGER NOT NULL REFERENCES rules,
    frame INTEGER NOT NULL, -- index into report 'frames'
    actual_mm REAL NOT NULL, uncertainty_mm REAL NOT NULL,
    x INTEGER NOT NULL, y INTEGER NOT NULL, -- nm
    layers TEXT NOT NULL -- JSON array of layer names
);
CREATE TABLE layers (
    id INTEGER PRIMARY KEY, name TEXT NOT NULL,
    function TEXT NOT NULL, -- IPC-2581 layer function
    side TEXT -- top, inner or bottom
);
CREATE TABLE roles (
    id INTEGER PRIMARY KEY, name TEXT NOT NULL -- witness and evidence roles
);
CREATE TABLE notes (id INTEGER PRIMARY KEY, text TEXT NOT NULL);
CREATE TABLE subjects (
    id INTEGER PRIMARY KEY, role TEXT NOT NULL, kind TEXT NOT NULL, name TEXT,
    reference_designator TEXT, pin TEXT, net TEXT, padstack_ref TEXT,
    locator TEXT, drill_span TEXT -- JSON
);
CREATE TABLE shapes ( -- evidence and scene geometry; x/y in nm, in the finding's or draw's frame
    id INTEGER PRIMARY KEY,
    -- circle, segment, bounds, path (open), region (closed rings, filled
    -- nonzero, outlines drawn round to any width_mm) or stroke (round-capped
    -- paths of width_mm)
    kind TEXT NOT NULL,
    center_x INTEGER, center_y INTEGER, diameter REAL, -- diameter in mm
    start_x INTEGER, start_y INTEGER, end_x INTEGER, end_y INTEGER,
    min_x INTEGER, min_y INTEGER, max_x INTEGER, max_y INTEGER,
    -- zigzag LEB128 varints: path count, each path's point count, then every
    -- point's x and y in nm as a delta from the previous (the first from 0)
    paths BLOB,
    width_mm REAL
);
CREATE TABLE findings ( -- one per violation; its sites hold the geometry
    id INTEGER PRIMARY KEY, finding_id TEXT NOT NULL UNIQUE,
    rule INTEGER NOT NULL REFERENCES rules,
    frame INTEGER NOT NULL, -- index into report 'frames'; x/y are in its Step
    -- JSON: actual_mm, required_mm, margin_mm (in mm); or actual_count,
    -- required_count, margin_count; or actual_ratio, maximum_ratio,
    -- margin_ratio. A margin >= 0 satisfies the limit.
    measurement TEXT NOT NULL,
    message TEXT NOT NULL,
    -- integer nm, x right and y up; null when not spatial
    x INTEGER, y INTEGER,
    min_x INTEGER, min_y INTEGER, max_x INTEGER, max_y INTEGER,
    layers TEXT NOT NULL, subjects TEXT NOT NULL -- JSON arrays of ids
);
CREATE INDEX findings_rule ON findings (rule);
CREATE TABLE sites ( -- failing regions or layers of a finding
    finding INTEGER NOT NULL REFERENCES findings, position INTEGER NOT NULL,
    site_id TEXT NOT NULL,
    measurement TEXT NOT NULL, -- JSON, as findings.measurement
    measurement_kind TEXT NOT NULL,
    uncertainty_mm REAL NOT NULL,
    -- nm, in the finding's frame
    min_x INTEGER NOT NULL, min_y INTEGER NOT NULL, max_x INTEGER NOT NULL, max_y INTEGER NOT NULL,
    note INTEGER REFERENCES notes,
    layers TEXT NOT NULL, subjects TEXT NOT NULL, -- JSON arrays of ids
    witnesses TEXT NOT NULL, -- JSON array of [role id, x nm, y nm]
    evidence TEXT NOT NULL, -- JSON array of [role id, shape id]
    PRIMARY KEY (finding, position)
) WITHOUT ROWID;
CREATE TABLE scene ( -- checked material, one row per drawn layer pass
    id INTEGER PRIMARY KEY, label TEXT NOT NULL, feature TEXT NOT NULL, layer TEXT,
    color TEXT NOT NULL
);
CREATE TABLE draws ( -- shapes a scene pass draws, in the frame of the Step that paints them
    pass INTEGER NOT NULL REFERENCES scene,
    frame INTEGER NOT NULL, -- index into report 'frames'
    shape INTEGER NOT NULL REFERENCES shapes, PRIMARY KEY (pass, frame, shape)
) WITHOUT ROWID;
CREATE VIEW finding_summary AS
-- actual, limit_value and margin are in unit. x_mm/y_mm are the finding's
-- point in its frame, x right and y up: KiCad y is -y_mm.
SELECT
    f.id, f.finding_id, r.rule_id, r.severity, r.finding_title AS title, f.message,
    coalesce(json_extract(f.measurement, '$.actual_mm'), json_extract(f.measurement, '$.actual_count'),
        json_extract(f.measurement, '$.actual_ratio')) AS actual,
    r.limit_value AS limit_value, r.limit_unit AS unit,
    coalesce(json_extract(f.measurement, '$.margin_mm'), json_extract(f.measurement, '$.margin_count'),
        json_extract(f.measurement, '$.margin_ratio')) AS margin,
    (SELECT group_concat(l.name, ', ') FROM json_each(f.layers) j JOIN layers l ON l.id = j.value)
        AS layers,
    (SELECT group_concat(DISTINCT s.net) FROM json_each(f.subjects) j JOIN subjects s ON s.id = j.value)
        AS nets,
    (SELECT count(*) FROM sites s WHERE s.finding = f.id) AS sites,
    f.frame, f.x / 1e6 AS x_mm, f.y / 1e6 AS y_mm
FROM findings f JOIN rules r ON r.id = f.rule;
";

pub(super) fn database(report: &DfmReport) -> Result<Vec<u8>> {
    let cap = report
        .scene
        .as_ref()
        .map_or(0, |s| s.passes.iter().map(|p| p.shapes.len()).sum());
    write(|c| Writer::new(c, cap)?.report(c, report))
}

pub(super) fn incomplete_database(report: &serde_json::Value) -> Result<Vec<u8>> {
    write(|c| {
        let mut ins = c.prepare("INSERT INTO report VALUES (?, ?)")?;
        for (k, v) in report.as_object().into_iter().flatten() {
            ins.execute(params![k, text(v)])?;
        }
        Ok(())
    })
}

fn write(fill: impl FnOnce(&Connection) -> Result<()>) -> Result<Vec<u8>> {
    let mut c = Connection::open_in_memory()?;
    c.execute_batch(&format!(
        "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA temp_store=MEMORY; \
         PRAGMA locking_mode=EXCLUSIVE; PRAGMA application_id={APPLICATION_ID}; \
         PRAGMA user_version={REPORT_SCHEMA_VERSION}; {SCHEMA}"
    ))?;
    let tx = c.unchecked_transaction()?;
    fill(&tx)?;
    tx.commit()?;
    Ok(c.serialize("main")?.to_vec())
}

fn prep<'a>(c: &'a Connection, table: &str, cols: usize) -> rusqlite::Result<Statement<'a>> {
    c.prepare(&format!(
        "INSERT INTO {table} VALUES ({})",
        vec!["?"; cols].join(", ")
    ))
}

#[derive(PartialEq, Eq, Hash)]
struct Row {
    kind: &'static str,
    center: Option<[i64; 2]>,
    diameter: Option<u64>,
    start: Option<[i64; 2]>,
    end: Option<[i64; 2]>,
    bounds: Option<[i64; 4]>,
    paths: Option<Vec<u8>>,
    width_mm: Option<u64>,
}

impl Row {
    fn new(s: &Shape) -> Self {
        Self {
            kind: s.kind,
            center: s.center.map(nanometres),
            diameter: s.diameter.map(f64::to_bits),
            start: s.start.map(nanometres),
            end: s.end.map(nanometres),
            bounds: s.bounding_box.map(bounds),
            paths: (!s.paths.is_empty()).then(|| encode(&s.paths)),
            width_mm: s.width_mm.map(f64::to_bits),
        }
    }
}

struct Interned<'a, K>(HashMap<K, i64>, Statement<'a>);

impl<'a, K: Eq + Hash> Interned<'a, K> {
    fn new(c: &'a Connection, table: &str, cols: usize, cap: usize) -> rusqlite::Result<Self> {
        Ok(Self(HashMap::with_capacity(cap), prep(c, table, cols)?))
    }

    fn id(
        &mut self,
        key: K,
        ins: impl FnOnce(&mut Statement<'a>, &K, i64) -> rusqlite::Result<usize>,
    ) -> Result<i64> {
        let next = self.0.len() as i64;
        Ok(match self.0.entry(key) {
            Entry::Occupied(e) => *e.get(),
            Entry::Vacant(e) => {
                ins(&mut self.1, e.key(), next)?;
                *e.insert(next)
            }
        })
    }
}

type SubjectKey<'a> = (
    &'static str,
    &'static str,
    [Option<&'a str>; 5],
    [Option<&'a SourceLocator>; 2],
    Option<(u16, u16, &'static str)>,
);

struct Writer<'a, 'r> {
    layers: Interned<'a, (&'r str, &'r str, Option<&'static str>)>,
    roles: Interned<'a, &'static str>,
    notes: Interned<'a, &'r str>,
    subjects: Interned<'a, SubjectKey<'r>>,
    shapes: Interned<'a, Row>,
}

macro_rules! exec {
    ($st:expr; $($p:expr),+ $(,)?) => { $st.execute(params![$($p),+])? };
}

impl<'a, 'r> Writer<'a, 'r> {
    fn new(c: &'a Connection, shape_cap: usize) -> Result<Self> {
        Ok(Self {
            layers: Interned::new(c, "layers", 4, 0)?,
            roles: Interned::new(c, "roles", 2, 0)?,
            notes: Interned::new(c, "notes", 2, 0)?,
            subjects: Interned::new(c, "subjects", 10, 0)?,
            shapes: Interned::new(c, "shapes", 15, shape_cap)?,
        })
    }

    fn report(&mut self, c: &'a Connection, report: &'r DfmReport) -> Result<()> {
        let scene = report
            .scene
            .as_ref()
            .context("a DFM database needs the report's scene")?;
        let serde_json::Value::Object(printed) = serde_json::to_value(report.summary_record())?
        else {
            unreachable!("a report summary serializes as an object");
        };
        let mut st_report = prep(c, "report", 2)?;
        let saved = [
            ("coordinate_system", json!(report.coordinate_system)),
            ("layout", json!(report.layout)),
            ("frames", json!(report.frames)),
            ("scene", json!({ "bounds": scene.bounds })),
        ];
        for (k, v) in printed
            .into_iter()
            .filter(|(k, _)| k != "rules")
            .chain(saved.map(|(k, v)| (k.to_owned(), v)))
        {
            exec!(st_report; k, text(&v));
        }
        let (mut st_rule, mut st_unres) = (prep(c, "rules", 19)?, prep(c, "unresolved", 7)?);
        let mut rules = HashMap::new();
        for (r, id) in report.rules.iter().zip(0_i64..) {
            exec!(st_rule; id, r.id, r.title, r.finding_title, label(&r.severity), r.tier, label(&r.status), r.comparison, r.limit.normalized_value, r.limit.normalized_unit, r.limit.pdk_value, r.subject, r.quantity, r.method, r.checked as i64, r.finding_count as i64, r.skip_reason, text(&r.assumptions), text(&r.view));
            for u in &r.unresolved {
                let [x, y] = nanometres(u.point);
                exec!(st_unres; id, u.frame, to_nanometre(u.actual_mm), to_nanometre(u.uncertainty_mm), x, y, text(&u.layers));
            }
            rules.insert(r.id.as_str(), id);
        }
        let (finding_pre, pass_rows) = par_join(
            || {
                par_map(&report.findings, |f| {
                    let sites: Vec<_> = f
                        .sites
                        .iter()
                        .map(|s| {
                            let ev: Vec<_> = s
                                .evidence
                                .iter()
                                .map(|it| {
                                    let mut sh = it.shape.clone();
                                    sh.simplify();
                                    Row::new(&sh)
                                })
                                .collect();
                            (text(&s.measurement), ev)
                        })
                        .collect();
                    (text(&f.measurement), sites)
                })
            },
            || {
                par_map(&scene.passes, |p| {
                    par_map(&p.shapes, |(_, sh)| Row::new(sh))
                })
            },
        );
        let (mut st_finding, mut st_site) = (prep(c, "findings", 14)?, prep(c, "sites", 15)?);
        for ((f, (f_meas, site_pre)), id) in report.findings.iter().zip(finding_pre).zip(0_i64..) {
            let rule = rules
                .get(f.rule_id.as_str())
                .expect("checks create every finding from a configured rule");
            let (pt, bb) = (
                f.location.point.map(nanometres),
                f.location.bounding_box.map(bounds),
            );
            let (layers, subjects) = (self.layers(&f.layers)?, self.subjects(&f.subjects)?);
            exec!(st_finding; id, f.id, rule, f.frame, f_meas, f.message, pt.map(|p| p[0]), pt.map(|p| p[1]), bb.map(|b| b[0]), bb.map(|b| b[1]), bb.map(|b| b[2]), bb.map(|b| b[3]), layers, subjects);
            for ((s, (s_meas, rows)), pos) in f.sites.iter().zip(site_pre).zip(0_i64..) {
                let [x0, y0, x1, y1] = bounds(s.bounding_box);
                let (layers, subjects) = (self.layers(&s.layers)?, self.subjects(&s.subjects)?);
                let witnesses = json_array(&s.witnesses, |w, out| {
                    let [x, y] = nanometres(w.point);
                    let role = self
                        .roles
                        .id(w.role, |st, _, id| st.execute(params![id, w.role]))?;
                    let _ = write!(out, "[{role},{x},{y}]");
                    Ok(())
                })?;
                let evidence = json_array(s.evidence.iter().zip(rows), |(it, row), out| {
                    let role = self
                        .roles
                        .id(it.role, |st, _, id| st.execute(params![id, it.role]))?;
                    let shape = self.shape_row(row)?;
                    let _ = write!(out, "[{role},{shape}]");
                    Ok(())
                })?;
                let note = s
                    .note
                    .as_deref()
                    .map(|n| self.notes.id(n, |st, _, id| st.execute(params![id, n])))
                    .transpose()?;
                exec!(st_site; id, pos, s.id, s_meas, measurement_kind_label(s.measurement_kind), to_nanometre(s.uncertainty_mm), x0, y0, x1, y1, note, layers, subjects, witnesses, evidence);
            }
        }
        let (mut st_scene, mut st_draw) = (prep(c, "scene", 5)?, prep(c, "draws", 3)?);
        for ((p, rows), id) in scene.passes.iter().zip(pass_rows).zip(0_i64..) {
            exec!(st_scene; id, p.label, p.feature, p.layer, p.color);
            let mut draws: Vec<_> = p
                .shapes
                .iter()
                .zip(rows)
                .map(|((f, _), r)| Ok((*f, self.shape_row(r)?)))
                .collect::<Result<_>>()?;
            draws.sort_unstable();
            draws.dedup();
            for (frame, shape) in draws {
                exec!(st_draw; id, frame, shape);
            }
        }
        Ok(())
    }

    fn layers(&mut self, layers: &'r [LayerRef]) -> Result<String> {
        json_array(layers, |l, out| {
            let id = self
                .layers
                .id((&l.name, &l.function, l.side), |st, _, id| {
                    st.execute(params![id, l.name, l.function, l.side])
                })?;
            let _ = write!(out, "{id}");
            Ok(())
        })
    }

    fn subjects(&mut self, subjects: &'r [Subject]) -> Result<String> {
        json_array(subjects, |s, out| {
            let key = (
                s.role,
                s.kind,
                [
                    s.name.as_deref(),
                    s.reference_designator.as_deref(),
                    s.pin.as_deref(),
                    s.net.as_deref(),
                    s.padstack_ref.as_deref(),
                ],
                [s.source.as_ref(), s.provenance.as_ref()],
                s.drill_span
                    .as_ref()
                    .map(|d| (d.first_copper_index, d.last_copper_index, d.interpretation)),
            );
            let id = self.subjects.id(key, |st, _, id| {
                Ok(exec!(st; id, s.role, s.kind, s.name, s.reference_designator, s.pin, s.net, s.padstack_ref, s.provenance.as_ref().or(s.source.as_ref()).map(text), s.drill_span.as_ref().map(text)))
            })?;
            let _ = write!(out, "{id}");
            Ok(())
        })
    }

    fn shape_row(&mut self, row: Row) -> Result<i64> {
        self.shapes.id(row, |st, s, id| {
            let xy = |p: Option<[i64; 2]>| (p.map(|p| p[0]), p.map(|p| p[1]));
            let ((cx, cy), (sx, sy), (ex, ey)) = (xy(s.center), xy(s.start), xy(s.end));
            Ok(exec!(st; id, s.kind, cx, cy, s.diameter.map(f64::from_bits), sx, sy, ex, ey, s.bounds.map(|b| b[0]), s.bounds.map(|b| b[1]), s.bounds.map(|b| b[2]), s.bounds.map(|b| b[3]), s.paths, s.width_mm.map(f64::from_bits)))
        })
    }
}

fn json_array<I: IntoIterator>(
    items: I,
    mut fmt: impl FnMut(I::Item, &mut String) -> Result<()>,
) -> Result<String> {
    let mut out = String::from("[");
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        fmt(item, &mut out)?;
    }
    out.push(']');
    Ok(out)
}

fn text(value: &impl Serialize) -> String {
    serde_json::to_string(value).expect("report records serialize")
}
fn label(value: &impl Serialize) -> String {
    text(value).trim_matches('"').to_owned()
}

fn measurement_kind_label(kind: MeasurementKind) -> &'static str {
    match kind {
        MeasurementKind::Diameter => "diameter",
        MeasurementKind::AspectRatio => "aspect_ratio",
        MeasurementKind::NominalWidth => "nominal_width",
        MeasurementKind::InscribedWidth => "inscribed_width",
        MeasurementKind::Clearance => "clearance",
        MeasurementKind::RadialEnclosure => "radial_enclosure",
        MeasurementKind::Overlap => "overlap",
        MeasurementKind::OutsideBoard => "outside_board",
        MeasurementKind::MissingCopper => "missing_copper",
    }
}

fn nanometres(p: ReportPoint) -> [i64; 2] {
    [(p.x * 1e6).round() as i64, (p.y * 1e6).round() as i64]
}
fn bounds(b: ReportBBox) -> [i64; 4] {
    let ([x0, y0], [x1, y1]) = (nanometres(b.min), nanometres(b.max));
    [x0, y0, x1, y1]
}

fn encode(paths: &[Vec<ReportPoint>]) -> Vec<u8> {
    let npts: usize = paths.iter().map(Vec::len).sum();
    let mut bytes = Vec::with_capacity(1 + paths.len() * 2 + npts * 6);
    let push = |bytes: &mut Vec<u8>, v: i64| {
        let mut z = ((v << 1) ^ (v >> 63)) as u64;
        while z >= 0x80 {
            bytes.push(z as u8 | 0x80);
            z >>= 7;
        }
        bytes.push(z as u8);
    };
    push(&mut bytes, paths.len() as i64);
    for p in paths {
        push(&mut bytes, p.len() as i64);
    }
    let mut last = [0, 0];
    for p in paths.iter().flatten() {
        let pt = nanometres(*p);
        push(&mut bytes, pt[0] - last[0]);
        push(&mut bytes, pt[1] - last[1]);
        last = pt;
    }
    bytes
}
