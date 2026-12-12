//! A small hand-written product model that follows the ODB++Design 8.1
//! specification validates clean, and each single violation of a rule
//! reports that rule.

use odbpp::{Diagnostic, Job, Severity, validate};

const BASE: &[(&str, &str)] = &[
    (
        "misc/info",
        "UNITS=MM\nPRODUCT_MODEL_NAME=fixture\nODB_VERSION_MAJOR=8\nODB_VERSION_MINOR=1\nCREATION_DATE=20261209.120000\n",
    ),
    (
        "fonts/standard",
        "XSIZE 0.302000\nYSIZE 0.302000\nOFFSET 0.0\n",
    ),
    (
        "matrix/matrix",
        "STEP {\nCOL=1\nNAME=PCB\n}\n\
         LAYER {\nROW=1\nCONTEXT=BOARD\nTYPE=COMPONENT\nNAME=COMP_+_TOP\nPOLARITY=POSITIVE\n}\n\
         LAYER {\nROW=2\nCONTEXT=BOARD\nTYPE=SIGNAL\nNAME=TOP\nPOLARITY=POSITIVE\n}\n\
         LAYER {\nROW=3\nCONTEXT=BOARD\nTYPE=SIGNAL\nNAME=BOTTOM\nID=2\nPOLARITY=POSITIVE\n}\n\
         LAYER {\nROW=4\nCONTEXT=BOARD\nTYPE=DRILL\nNAME=DRILL\nPOLARITY=POSITIVE\nSTART_NAME=TOP\nEND_NAME=BOTTOM\n}\n",
    ),
    ("steps/pcb/stephdr", "UNITS=MM\nX_DATUM=0\nY_DATUM=0\n"),
    (
        "steps/pcb/profile",
        "UNITS=MM\nF 1\nS P 0\nOB 0 0 I\nOS 0 10\nOS 10 10\nOS 10 0\nOS 0 0\nOE\nSE\n",
    ),
    (
        "steps/pcb/layers/top/features",
        "UNITS=MM\nF 5\n$0 r500\n$1 rect1000x600\n@0 .smd\n@1 .pad_usage\n@2 .string\n&0 hello\n\
         P 2 2 1 P 0 0;0,1=0\n\
         P 8 2 1 P 0 8 45;0,1=0\n\
         L 2 2 8 2 0 P 0\n\
         A 5 5 6 5 5.5 5 0 P 0 Y\n\
         S P 0;2=0\nOB 1 6 I\nOS 1 9\nOS 4 9\nOS 4 6\nOS 1 6\nOE\nOB 2 7 H\nOS 3 7\nOS 3 8\nOS 2 8\nOS 2 7\nOE\nSE\n",
    ),
    ("steps/pcb/layers/bottom/features", "UNITS=MM\n"),
    (
        "steps/pcb/layers/drill/features",
        "UNITS=MM\n$0 r300\n@0 .drill\nP 5 8 0 P 0 0;0=0\n",
    ),
    (
        "steps/pcb/layers/drill/tools",
        "UNITS=MM\nTOOLS {\nNUM=1\nTYPE=PLATED\nTYPE2=STANDARD\nMIN_TOL=0\nMAX_TOL=0\nBIT=\nFINISH_SIZE=300\nDRILL_SIZE=350\n}\n",
    ),
    (
        "steps/pcb/layers/comp_+_top/components",
        "UNITS=MM\nCMP 0 5 2 0 N R1 RES\nTOP 0 2 2 0 N 0 0 1\nTOP 1 8 2 0 N 1 0 2\n",
    ),
    (
        "steps/pcb/eda/data",
        "HDR fixture\nUNITS=MM\nLYR top\n#@0 .critical_net\n\
         NET n1;0\nSNT TOP T 0 0\nFID C 0 0\n\
         NET n2\nSNT TOP T 0 1\nFID C 0 1\n\
         PKG R0603 6 -3.5 -0.3 3.5 0.3\nRC -3.5 -0.3 7 0.6\n\
         PIN 1 S -3 0 0 E S\nRC -3.5 -0.3 1 0.6\n\
         PIN 2 S 3 0 0 E S\nCR 3 0 0.3\n",
    ),
    (
        "steps/pcb/netlists/cadnet/netlist",
        "UNITS=MM\nH optimize N staggered N\n$0 n1\n$1 n2\n0 0.002 2 2 T e e\n1 0.002 8 2 T e e\n",
    ),
];

type Edit<'a> = (&'a str, Option<(&'a str, &'a str)>);

/// The base model inside an archive root directory, with `edits` applied:
/// `(path, Some((from, to)))` replaces text in a file, `(path, None)`
/// removes it.
fn diagnostics(edits: &[Edit]) -> Vec<Diagnostic> {
    let files = BASE.iter().filter_map(|&(path, text)| {
        let mut text = text.to_string();
        for (edit_path, edit) in edits {
            if *edit_path != path {
                continue;
            }
            let (from, to) = (*edit)?;
            assert!(text.contains(from), "{path} has no `{from}`");
            text = text.replacen(from, to, 1);
        }
        Some((format!("job/{path}"), text.into_bytes()))
    });
    let jobs = Job::from_files("fixture", files);
    assert_eq!(jobs.len(), 1);
    validate(&jobs[0]).diagnostics
}

fn codes(edits: &[(&str, Option<(&str, &str)>)]) -> Vec<(Severity, &'static str)> {
    diagnostics(edits)
        .into_iter()
        .map(|d| (d.severity, d.code))
        .collect()
}

#[test]
fn compliant_model_is_clean() {
    let found = diagnostics(&[]);
    assert!(found.is_empty(), "{found:#?}");
    // A full-circle hole touching its island at its start point.
    let tangent = diagnostics(&[(
        "steps/pcb/layers/top/features",
        Some((
            "OB 2 7 H\nOS 3 7\nOS 3 8\nOS 2 8\nOS 2 7",
            "OB 4 7.5 H\nOC 4 7.5 3.5 7.5 N",
        )),
    )]);
    assert!(tangent.is_empty(), "{tangent:#?}");
    // A hole hugging a curved island, 0.1 µm inside it.
    let curved = diagnostics(&[(
        "steps/pcb/layers/top/features",
        Some((
            "OB 1 6 I\nOS 1 9\nOS 4 9\nOS 4 6\nOS 1 6\nOE\nOB 2 7 H\nOS 3 7\nOS 3 8\nOS 2 8\nOS 2 7",
            "OB 5 8 I\nOC 5 8 5 5 Y\nOE\nOB 7.9999 5 H\nOC 2.0201 5 5.01 5 N\nOC 7.9999 5 5.01 5 N",
        )),
    )]);
    assert!(curved.is_empty(), "{curved:#?}");
    // A negative resize factor shrinks the pad.
    let shrunk = diagnostics(&[(
        "steps/pcb/layers/drill/features",
        Some(("P 5 8 0 P 0 0", "P 5 8 -1 0 -50 P 0 0")),
    )]);
    assert!(shrunk.is_empty(), "{shrunk:#?}");
    // Every island first, then the holes: the hole belongs to the first island.
    let islands_first = diagnostics(&[(
        "steps/pcb/layers/top/features",
        Some((
            "OE\nOB 2 7 H",
            "OE\nOB 5 6 I\nOS 5 9\nOS 8 9\nOS 8 6\nOS 5 6\nOE\nOB 2 7 H",
        )),
    )]);
    assert!(islands_first.is_empty(), "{islands_first:#?}");
    // A both-side point with an unknown ld= falls back to TOP and BOTTOM.
    let both = diagnostics(&[(
        "steps/pcb/netlists/cadnet/netlist",
        Some(("0 0.002 2 2 T e e", "0 0.002 2 2 B e e ld=99")),
    )]);
    assert!(both.is_empty(), "{both:#?}");
    // Staggered drill point with full trailing flags and attributes.
    let attrs = diagnostics(&[(
        "steps/pcb/netlists/cadnet/netlist",
        Some((
            "0 0.002 2 2 T e e",
            "0 0.15 2 2 B e e staggered 0 0 0 v f t by=c arsize_top=0.1 arsize_bot=0.1 is_shrink=n",
        )),
    )]);
    assert!(attrs.is_empty(), "{attrs:#?}");
}

#[test]
fn compressed_members_are_read() {
    // `UNITS=MM`, `F 2`, `$0 r100` and two pads, UNIX compressed.
    const FEATURES_Z: &[u8] = &[
        0x1f, 0x9d, 0x90, 0x55, 0x9c, 0x24, 0xa1, 0x32, 0xa5, 0x47, 0x93, 0x26, 0x0a, 0x8c, 0x80,
        0x90, 0xa1, 0x80, 0x04, 0x0c, 0x10, 0x72, 0x62, 0xc0, 0x80, 0xa1, 0x00, 0x0a, 0x88, 0x18,
        0x17, 0x41, 0x3c, 0xb4, 0xf8, 0x90, 0xa2, 0x45, 0x8c, 0x18, 0x37, 0x6a, 0xd4, 0xa8, 0x00,
    ];
    // Writers use either case for the suffix.
    for suffix in [".Z", ".z"] {
        let files = BASE
            .iter()
            .filter(|(path, _)| *path != "steps/pcb/layers/bottom/features")
            .map(|(path, text)| (path.to_string(), text.as_bytes().to_vec()))
            .chain([(
                format!("steps/pcb/layers/bottom/features{suffix}"),
                FEATURES_Z.to_vec(),
            )]);
        let job = &Job::from_files("fixture", files)[0];
        let features = job.file("steps/pcb/layers/bottom/features").unwrap();
        assert!(features.compressed);
        assert!(features.data.ends_with(b"P 1 1 0 P 0 0\nP 1 1 0 P 0 0\n"));
        let found = validate(job).diagnostics;
        assert!(found.is_empty(), "{suffix}: {found:#?}");
    }
}

#[test]
fn each_violation_reports_its_rule() {
    use Severity::{Error, Warning};
    let top = "steps/pcb/layers/top/features";
    let cases: &[(&str, &[Edit], (Severity, &str))] = &[
        (
            "island wound counterclockwise",
            &[(
                "steps/pcb/profile",
                Some(("OS 0 10\nOS 10 10\nOS 10 0", "OS 10 0\nOS 10 10\nOS 0 10")),
            )],
            (Error, "polygon-orientation"),
        ),
        (
            "hole wound clockwise",
            &[(
                top,
                Some(("OS 3 7\nOS 3 8\nOS 2 8", "OS 2 8\nOS 3 8\nOS 3 7")),
            )],
            (Error, "polygon-orientation"),
        ),
        (
            "bow tie island",
            &[(
                top,
                Some(("OS 1 9\nOS 4 9\nOS 4 6", "OS 4 9\nOS 1 9\nOS 4 6")),
            )],
            (Error, "polygon-self-intersection"),
        ),
        (
            "island whose vertex touches another edge",
            &[(top, Some(("OS 4 9\nOS 4 6", "OS 4 9\nOS 2.5 9\nOS 4 6")))],
            (Error, "polygon-self-intersection"),
        ),
        (
            "repeated first point",
            &[(top, Some(("OB 1 6 I\n", "OB 1 6 I\nOS 1 6\n")))],
            (Warning, "polygon-zero-length-edge"),
        ),
        (
            "unclosed polygon",
            &[(top, Some(("OS 4 6\nOS 1 6\nOE", "OS 4 6\nOE")))],
            (Error, "polygon-not-closed"),
        ),
        (
            "arc ends off its circle",
            &[(top, Some(("A 5 5 6 5 5.5 5", "A 5 5 6.2 5 5.5 5")))],
            (Warning, "arc-inconsistent"),
        ),
        (
            "arc drawn with a rectangle",
            &[(top, Some(("A 5 5 6 5 5.5 5 0", "A 5 5 6 5 5.5 5 1")))],
            (Error, "arc-symbol"),
        ),
        (
            "number in exponent notation",
            &[(top, Some(("P 2 2 1", "P 2e0 2 1")))],
            (Error, "number-syntax"),
        ),
        (
            "malformed standard symbol",
            &[(top, Some(("$1 rect1000x600", "$1 rect1000")))],
            (Error, "symbol-malformed"),
        ),
        (
            "user symbol without a definition",
            &[(top, Some(("$1 rect1000x600", "$1 my_pad")))],
            (Error, "symbol-missing"),
        ),
        (
            "TEXT attribute value outside the & table",
            &[(top, Some(("S P 0;2=0", "S P 0;2=1")))],
            (Error, "attribute-value"),
        ),
        (
            "feature count that does not match",
            &[(top, Some(("F 5", "F 4")))],
            (Warning, "feature-count"),
        ),
        (
            "drill sizes written in mm",
            &[(
                "steps/pcb/layers/drill/tools",
                Some((
                    "FINISH_SIZE=300\nDRILL_SIZE=350",
                    "FINISH_SIZE=0.3\nDRILL_SIZE=0.35",
                )),
            )],
            (Warning, "tools-size-units"),
        ),
        (
            "illegal tool TYPE2",
            &[(
                "steps/pcb/layers/drill/tools",
                Some(("TYPE2=STANDARD", "TYPE2=BLIND")),
            )],
            (Error, "tools-type2"),
        ),
        (
            "FID past the end of its layer",
            &[("steps/pcb/eda/data", Some(("FID C 0 1", "FID C 0 5")))],
            (Error, "fid-ref"),
        ),
        (
            "toeprint pointing at another pin's subnet",
            &[(
                "steps/pcb/layers/comp_+_top/components",
                Some(("TOP 1 8 2 0 N 1 0 2", "TOP 1 8 2 0 N 0 0 2")),
            )],
            (Error, "toeprint-net-ref"),
        ),
        (
            "component referring to a missing package",
            &[(
                "steps/pcb/layers/comp_+_top/components",
                Some(("CMP 0", "CMP 1")),
            )],
            (Error, "component-package-ref"),
        ),
        (
            "package without an outline",
            &[("steps/pcb/eda/data", Some(("RC -3.5 -0.3 7 0.6\n", "")))],
            (Error, "pkg-outline"),
        ),
        (
            "missing standard font",
            &[("fonts/standard", None)],
            (Error, "missing-file"),
        ),
        (
            "matrix layer without features",
            &[("steps/pcb/layers/bottom/features", None)],
            (Error, "missing-file"),
        ),
        (
            "empty component layer without a components file",
            &[
                ("steps/pcb/layers/comp_+_top/components", None),
                ("steps/pcb/eda/data", Some(("SNT TOP T 0 0", "SNT TRC"))),
                ("steps/pcb/eda/data", Some(("SNT TOP T 0 1", "SNT TRC"))),
            ],
            (Error, "missing-file"),
        ),
        (
            "file without UNITS",
            &[("steps/pcb/stephdr", Some(("UNITS=MM\n", "")))],
            (Error, "units-missing"),
        ),
        (
            "drill span upside down",
            &[(
                "matrix/matrix",
                Some((
                    "START_NAME=TOP\nEND_NAME=BOTTOM",
                    "START_NAME=BOTTOM\nEND_NAME=TOP",
                )),
            )],
            (Error, "matrix-span"),
        ),
        (
            "illegal product model name",
            &[(
                "misc/info",
                Some(("PRODUCT_MODEL_NAME=fixture", "PRODUCT_MODEL_NAME=fix ture")),
            )],
            (Error, "illegal-name"),
        ),
        (
            "step repeating an unknown step",
            &[(
                "steps/pcb/stephdr",
                Some((
                    "Y_DATUM=0\n",
                    "Y_DATUM=0\nSTEP-REPEAT {\nNAME=board\nX=0\nY=0\nDX=1\nDY=1\nNX=2\nNY=1\nANGLE=0\nFLIP=NO\nMIRROR=NO\n}\n",
                )),
            )],
            (Error, "step-repeat"),
        ),
        (
            "netlist point on an unknown net",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some(("1 0.002 8 2", "2 0.002 8 2")),
            )],
            (Error, "netlist-point"),
        ),
        (
            "info without PRODUCT_MODEL_NAME",
            &[(
                "misc/info",
                Some(("PRODUCT_MODEL_NAME=fixture", "JOB_NAME=fixture")),
            )],
            (Warning, "info-product-model-name"),
        ),
        (
            "hole outside its island",
            &[(
                top,
                Some((
                    "OB 2 7 H\nOS 3 7\nOS 3 8\nOS 2 8\nOS 2 7",
                    "OB 12 7 H\nOS 13 7\nOS 13 8\nOS 12 8\nOS 12 7",
                )),
            )],
            (Error, "surface-hole-outside"),
        ),
        (
            "hole crossing its island's edge",
            &[(
                top,
                Some((
                    "OB 2 7 H\nOS 3 7\nOS 3 8\nOS 2 8\nOS 2 7",
                    "OB 4.1 8 H\nOC 4.1 8 4.1 7.5 N",
                )),
            )],
            (Error, "surface-hole-outside"),
        ),
        (
            "two subnets claim one toeprint",
            &[(
                "steps/pcb/eda/data",
                Some(("FID C 0 1\n", "FID C 0 1\nSNT TOP T 0 0\n")),
            )],
            (Error, "subnet-toeprint-ref"),
        ),
        (
            "last package without outline",
            &[(
                "steps/pcb/eda/data",
                Some(("CR 3 0 0.3\n", "CR 3 0 0.3\nPKG C0402 1 -1 -1 1 1\n")),
            )],
            (Error, "pkg-outline"),
        ),
        (
            "netlist without header",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some((
                    "H optimize N staggered N\n$0 n1\n$1 n2\n0 0.002 2 2 T e e\n1 0.002 8 2 T e e\n",
                    "",
                )),
            )],
            (Error, "netlist-header"),
        ),
        (
            "netlist point with a non-numeric height",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some(("0 0.002 2 2 T e e", "0 0.002 2 2 T 1 x e e")),
            )],
            (Error, "netlist-point"),
        ),
        (
            "UNITS directive after symbol table",
            &[(
                top,
                Some(("UNITS=MM\nF 5\n$0 r500\n", "F 5\n$0 r500\nUNITS=MM\n")),
            )],
            (Error, "units-order"),
        ),
        (
            "coordinate outside ±2540 mm",
            &[(top, Some(("L 2 2 8 2 0 P 0", "L 2 2 3000 2 0 P 0")))],
            (Error, "coord-range"),
        ),
        (
            "degenerate single-point arc",
            &[(
                top,
                Some(("A 5 5 6 5 5.5 5 0 P 0 Y", "A 5 5 5 5 5 5 0 P 0 Y")),
            )],
            (Error, "arc-degenerate"),
        ),
        (
            "obsolete hole standard symbol",
            &[(
                "steps/pcb/layers/bottom/features",
                Some(("UNITS=MM\n", "UNITS=MM\n$0 hole20xpx1x1\n")),
            )],
            (Warning, "symbol-hole"),
        ),
        (
            "symbol table entry after features",
            &[(top, Some(("SE\n", "SE\n$2 r100\n")))],
            (Error, "symbol-table"),
        ),
        (
            "duplicate attribute table index",
            &[(top, Some(("@0 .smd\n", "@0 .smd\n@0 .smd\n")))],
            (Error, "attribute-table"),
        ),
        (
            "non-numeric feature count",
            &[(top, Some(("F 5\n", "F five\n")))],
            (Error, "record-fields"),
        ),
        (
            "non-numeric line dcode",
            &[(top, Some(("L 2 2 8 2 0 P 0", "L 2 2 8 2 0 P bad")))],
            (Error, "record-fields"),
        ),
        (
            "invalid barcode type",
            &[(
                "steps/pcb/layers/bottom/features",
                Some((
                    "UNITS=MM\n",
                    "UNITS=MM\nB 1 1 CODE128 standard P 0 E 0.1 1 N N N N T 'ABC'\n",
                )),
            )],
            (Error, "record-fields"),
        ),
        (
            "legacy U units in version 8 file",
            &[(
                "steps/pcb/layers/bottom/features",
                Some(("UNITS=MM", "U MM")),
            )],
            (Error, "units-legacy"),
        ),
        (
            "angle outside [0, 360)",
            &[(
                top,
                Some(("P 8 2 1 P 0 8 45;0,1=0", "P 8 2 1 P 0 8 360;0,1=0")),
            )],
            (Error, "angle-range"),
        ),
        (
            "duplicate attribute table index",
            &[(top, Some(("@0 .smd\n", "@0 .smd\n@0 .smd\n")))],
            (Error, "attribute-table"),
        ),
        (
            "negative option attribute index",
            &[(top, Some((";0,1=0", ";0,1=-1")))],
            (Error, "attribute-value"),
        ),
        (
            "non-numeric MAX_UID",
            &[("misc/info", Some(("UNITS=MM\n", "UNITS=MM\nMAX_UID=abc\n")))],
            (Error, "max-uid"),
        ),
        (
            "out-of-range timestamp month",
            &[(
                "misc/info",
                Some((
                    "CREATION_DATE=20261209.120000",
                    "CREATION_DATE=20261309.120000",
                )),
            )],
            (Warning, "info-date"),
        ),
        (
            "matrix layer COLOR above 999999",
            &[(
                "matrix/matrix",
                Some(("NAME=TOP\n", "NAME=TOP\nCOLOR=1000000\n")),
            )],
            (Error, "matrix-color"),
        ),
        (
            "matrix REF on a SIGNAL layer",
            &[(
                "matrix/matrix",
                Some((
                    "NAME=TOP\nPOLARITY=POSITIVE\n",
                    "NAME=TOP\nID=1\nPOLARITY=POSITIVE\nREF=1\n",
                )),
            )],
            (Error, "matrix-ref"),
        ),
        (
            "stephdr AFFECTING_BOM_CHANGED outside 0|1",
            &[(
                "steps/pcb/stephdr",
                Some(("Y_DATUM=0\n", "Y_DATUM=0\nAFFECTING_BOM_CHANGED=2\n")),
            )],
            (Error, "stephdr-field"),
        ),
        (
            "negative tool FINISH_SIZE other than -1",
            &[(
                "steps/pcb/layers/drill/tools",
                Some(("FINISH_SIZE=300", "FINISH_SIZE=-2")),
            )],
            (Error, "tools-size"),
        ),
        (
            "CMP missing part_name field",
            &[(
                "steps/pcb/layers/comp_+_top/components",
                Some((
                    "TOP 1 8 2 0 N 1 0 2\n",
                    "TOP 1 8 2 0 N 1 0 2\nCMP 0 5 2 0 N R2\n",
                )),
            )],
            (Error, "record-fields"),
        ),
        (
            "non-positive text character width",
            &[(
                "steps/pcb/layers/bottom/features",
                Some(("UNITS=MM\n", "UNITS=MM\nT 1 1 standard P 0 0 1 1 'HI' 1\n")),
            )],
            (Error, "record-fields"),
        ),
        (
            "TOP pin index past package pin count",
            &[(
                "steps/pcb/layers/comp_+_top/components",
                Some(("TOP 1 8 2 0 N 1 0 2", "TOP 2 8 2 0 N 1 0 2")),
            )],
            (Error, "toeprint-pin-ref"),
        ),
        (
            "FID directly under NET without SNT",
            &[(
                "steps/pcb/eda/data",
                Some(("NET n2\n", "NET n2\nFID C 0 1\n")),
            )],
            (Error, "record-order"),
        ),
        (
            "FGR with non-TEXT type",
            &[(
                "steps/pcb/eda/data",
                Some(("PKG R0603", "FGR OTHER\nPKG R0603")),
            )],
            (Error, "record-fields"),
        ),
        (
            "negative standard symbol parameter",
            &[(
                "steps/pcb/layers/bottom/features",
                Some(("UNITS=MM\n", "UNITS=MM\n$0 r-13.1234\n")),
            )],
            (Error, "symbol-malformed"),
        ),
        (
            "corner radius exceeds half of rectangle height",
            &[(top, Some(("$1 rect1000x600", "$1 rect1000x600xr400")))],
            (Error, "symbol-malformed"),
        ),
        (
            "PIN without an outline record",
            &[("steps/pcb/eda/data", Some(("CR 3 0 0.3\n", "")))],
            (Error, "pin-outline"),
        ),
        (
            "hole-first CT contour in eda/data",
            &[(
                "steps/pcb/eda/data",
                Some((
                    "CR 3 0 0.3\n",
                    "CT\nOB 0 0 H\nOS 1 0\nOS 1 1\nOS 0 1\nOS 0 0\nOE\nCE\n",
                )),
            )],
            (Error, "surface-order"),
        ),
        (
            "non-numeric netlist serial",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some(("$1 n2\n", "$1 n2\n$abc n3\n")),
            )],
            (Error, "netlist-net-serial"),
        ),
        (
            "inner-layer netlist point missing ld=",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some(("0 0.002 2 2 T e e", "0 0.002 2 2 I e e")),
            )],
            (Error, "netlist-point"),
        ),
        (
            "line thermal with three spokes",
            &[(
                "steps/pcb/layers/bottom/features",
                Some(("UNITS=MM\n", "UNITS=MM\n$0 s_thr100x60x45x3x10\n")),
            )],
            (Error, "symbol-malformed"),
        ),
        (
            "top net point naming an unknown layer",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some(("0 0.002 2 2 T e e", "0 0.002 2 2 T e e ld=99")),
            )],
            (Error, "netlist-point"),
        ),
        (
            "package contour hole outside its island",
            &[(
                "steps/pcb/eda/data",
                Some((
                    "CR 3 0 0.3\n",
                    "CT\nOB 0 0 I\nOS 0 1\nOS 1 1\nOS 1 0\nOS 0 0\nOE\nOB 5 5 H\nOS 6 5\nOS 6 6\nOS 5 6\nOS 5 5\nOE\nCE\n",
                )),
            )],
            (Error, "surface-hole-outside"),
        ),
        (
            "FID H targeting a non-drill copper layer",
            &[("steps/pcb/eda/data", Some(("FID C 0 0", "FID H 0 0")))],
            (Error, "fid-ref"),
        ),
        (
            "FID C targeting a drill layer",
            &[(
                "steps/pcb/eda/data",
                Some((
                    "LYR top\n#@0 .critical_net\nNET n1;0\nSNT TOP T 0 0\nFID C 0 0",
                    "LYR top drill\n#@0 .critical_net\nNET n1;0\nSNT TOP T 0 0\nFID C 1 0",
                )),
            )],
            (Error, "fid-ref"),
        ),
        (
            "SNT TRC with extra parameters",
            &[(
                "steps/pcb/eda/data",
                Some(("FID C 0 1\n", "FID C 0 1\nSNT TRC extra\n")),
            )],
            (Error, "record-fields"),
        ),
        (
            "SNT PLN with negative fill size",
            &[(
                "steps/pcb/eda/data",
                Some(("FID C 0 1\n", "FID C 0 1\nSNT PLN S E -1\n")),
            )],
            (Error, "record-fields"),
        ),
        (
            "duplicate NET name in eda/data",
            &[(
                "steps/pcb/eda/data",
                Some(("FID C 0 1\n", "FID C 0 1\nNET n2\n")),
            )],
            (Warning, "eda-duplicate-net"),
        ),
        (
            "netlist declaration after net points",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some(("1 0.002 8 2 T e e\n", "1 0.002 8 2 T e e\n$2 n3\n")),
            )],
            (Error, "netlist-order"),
        ),
        (
            "duplicate netlist serial",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some(("$1 n2\n", "$1 n2\n$1 n3\n")),
            )],
            (Error, "netlist-net-serial"),
        ),
        (
            "duplicate netlist net name",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some(("$1 n2\n", "$1 n2\n$2 n2\n")),
            )],
            (Warning, "netlist-duplicate-net"),
        ),
        (
            "negative netlist point radius",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some(("0 0.002 2 2 T e e", "0 -0.1 2 2 T e e")),
            )],
            (Error, "netlist-point"),
        ),
        (
            "unknown netlist point attribute",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some(("0 0.002 2 2 T e e", "0 0.002 2 2 T e e bogus")),
            )],
            (Error, "netlist-point"),
        ),
        (
            "malformed staggered parameters",
            &[(
                "steps/pcb/netlists/cadnet/netlist",
                Some(("0 0.002 2 2 T e e", "0 0.002 2 2 T e e staggered 0 0 -1")),
            )],
            (Error, "netlist-point"),
        ),
    ];
    for (name, edits, expected) in cases {
        let found = codes(edits);
        assert!(
            found.contains(expected),
            "{name}: expected {expected:?}, found {found:?}"
        );
        assert!(
            found.iter().all(|c| c.1 == expected.1),
            "{name}: expected only {expected:?}, found {found:?}"
        );
    }
}

#[test]
fn sized_smd_points_are_not_drills() {
    let point = |radius| {
        codes(&[(
            "steps/pcb/netlists/cadnet/netlist",
            Some(("0 0.002 2 2 T e e", &format!("0 {radius} 2 2 T 1 2 e e"))),
        )])
    };
    assert!(point("0").is_empty());
    assert!(point("0.002").is_empty());
    assert_eq!(point("0.5"), [(Severity::Error, "netlist-point")]);
}

#[test]
fn hexagon_corners_fit_the_cut_axis() {
    let symbol = |name| {
        codes(&[(
            "steps/pcb/layers/top/features",
            Some(("rect1000x600", name)),
        )])
    };
    for (ok, bad) in [
        ("hex_l1000x500x500", "hex_l1000x500x750"),
        ("hex_s500x1000x500", "hex_s500x1000x501"),
    ] {
        assert!(symbol(ok).is_empty());
        assert_eq!(symbol(bad), [(Severity::Error, "symbol-malformed")]);
    }
}

#[test]
fn asymmetric_flip_is_an_error() {
    let repeat = "STEP-REPEAT {\nNAME=PCB\nX=0\nY=0\nDX=0\nDY=0\nNX=1\nNY=1\nANGLE=0\nFLIP=YES\nMIRROR=NO\n}\n";
    let files = BASE
        .iter()
        .map(|&(path, text)| {
            let data = if path == "matrix/matrix" {
                format!("{text}STEP {{\nCOL=2\nNAME=PANEL\n}}\n")
            } else {
                text.to_owned()
            };
            (path.to_string(), data.into_bytes())
        })
        .chain([("steps/panel/stephdr".into(), repeat.as_bytes().to_vec())]);
    let report = validate(&Job::from_files("fixture", files)[0]);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == "step-repeat-flip" && d.severity == Severity::Error)
    );
}

#[test]
fn island_contacts_between_arc_samples() {
    let circles = |x| {
        codes(&[(
            "steps/pcb/layers/bottom/features",
            Some((
                "UNITS=MM\n",
                &format!(
                    "UNITS=MM\nS P 0\nOB 0 1 I\nOC 0 1 0 0 Y\nOE\nOB {x} 1 I\nOC {x} 1 {x} 0 Y\nOE\nSE\n"
                ),
            )),
        )])
    };
    assert!(circles("2.0001").is_empty());
    assert_eq!(circles("2"), [(Severity::Error, "surface-overlap")]);
    let semicircle = |x| {
        codes(&[(
            "steps/pcb/layers/bottom/features",
            Some((
                "UNITS=MM\n",
                &format!(
                    "UNITS=MM\nS P 0\nOB 0 1 I\nOC 0 -1 0 0 Y\nOS 0 1\nOE\nOB {x} -1 I\nOS {x} 1\nOS 2 1\nOS 2 -1\nOS {x} -1\nOE\nSE\n"
                ),
            )),
        )])
    };
    assert!(semicircle("1.0001").is_empty());
    assert_eq!(semicircle("1"), [(Severity::Error, "surface-overlap")]);

    // The recorded endpoint extends 0.5 µm beyond the start-radius circle.
    let rounded = |y| {
        codes(&[(
            "steps/pcb/layers/bottom/features",
            Some((
                "UNITS=MM\n",
                &format!(
                    "UNITS=MM\nS P 0\nOB 0 1 I\nOC 0 -1.0005 0 0 Y\nOS 0 1\nOE\nOB 0.0001 -1.1 I\nOS 0.0001 {y}\nOS 0.1 {y}\nOS 0.1 -1.1\nOS 0.0001 -1.1\nOE\nSE\n"
                ),
            )),
        )])
    };
    assert!(rounded("-1.0006").is_empty());
    assert_eq!(rounded("-1.0001"), [(Severity::Error, "surface-overlap")]);
}

#[test]
fn hole_crosses_at_notch_vertices() {
    let notch = |depth| {
        codes(&[(
            "steps/pcb/layers/top/features",
            Some((
                "OS 1 9\nOS 4 9",
                &format!("OS 1 9\nOS 2.2 8\nOS 2.2 {depth}\nOS 2.4 {depth}\nOS 2.4 8\nOS 4 9"),
            )),
        )])
    };
    assert!(notch("8.2").is_empty());
    assert_eq!(notch("7.5"), [(Severity::Error, "surface-hole-outside")]);
}

#[test]
fn surface_boundaries_and_containment_alternate() {
    let outer = "OB 0 0 I\nOS 0 6\nOS 6 6\nOS 6 0\nOS 0 0\nOE\n";
    let hole = "OB 1 1 H\nOS 5 1\nOS 5 5\nOS 1 5\nOS 1 1\nOE\n";
    let inner = "OB 2 2 I\nOS 2 4\nOS 4 4\nOS 4 2\nOS 2 2\nOE\n";
    let surface = |rings: &str| {
        codes(&[(
            "steps/pcb/layers/bottom/features",
            Some((
                "UNITS=MM\n",
                &format!("UNITS=MM\nS P 0\n{outer}{rings}SE\n"),
            )),
        )])
    };
    assert!(surface(&format!("{hole}{inner}")).is_empty());
    assert_eq!(
        surface(&format!("{inner}{hole}")),
        [(Severity::Error, "surface-order")]
    );
    // The notch crosses two edges of the hole without containing a vertex.
    assert_eq!(
        codes(&[(
            "steps/pcb/layers/top/features",
            Some((
                "OS 1 9\nOS 4 9",
                "OS 1 9\nOS 2.4 9\nOS 2.4 6.5\nOS 2.6 6.5\nOS 2.6 9\nOS 4 9"
            )),
        )]),
        [(Severity::Error, "surface-hole-outside")]
    );
    for rings in [
        inner,
        "OB 5 2 I\nOS 5 4\nOS 8 4\nOS 8 2\nOS 5 2\nOE\n",
        "OB 6 6 I\nOS 6 8\nOS 8 8\nOS 8 6\nOS 6 6\nOE\n",
    ] {
        assert_eq!(surface(rings), [(Severity::Error, "surface-overlap")]);
    }
    assert_eq!(
        surface(&format!("{hole}{hole}")),
        [(Severity::Error, "surface-overlap")]
    );
}

#[test]
fn features_and_symbols_edge_cases() {
    use Severity::Error;
    let run = |extra: &[(&str, &str)]| {
        let files = BASE
            .iter()
            .filter(|(p, _)| !extra.iter().any(|(ep, _)| ep == p))
            .chain(extra.iter())
            .map(|(p, t)| (format!("job/{p}"), t.as_bytes().to_vec()));
        validate(&Job::from_files("fixture", files)[0]).diagnostics
    };

    // Circular user-defined symbols report `symbol-cycle`.
    let diags = run(&[
        ("Symbols/a/features", "UNITS=MM\n$0 b\nP 0 0 0 P 0 0\n"),
        ("symbols/b/features", "UNITS=MM\n$0 a\nP 0 0 0 P 0 0\n"),
    ]);
    assert!(
        diags
            .iter()
            .all(|d| (d.severity, d.code) == (Error, "symbol-cycle"))
            && !diags.is_empty(),
        "expected symbol-cycle: {diags:#?}"
    );

    // User symbol with reserved standard prefix is an Error.
    let diags = run(&[
        (
            "symbols/r043x075s/features",
            "UNITS=MM\n$0 r10\nP 0 0 0 P 0 0\n",
        ),
        (
            "steps/pcb/layers/bottom/features",
            "UNITS=MM\n$0 r043x075s\nP 0 0 0 P 0 0\n",
        ),
    ]);
    assert_eq!(
        diags
            .iter()
            .map(|d| (d.severity, d.code))
            .collect::<Vec<_>>(),
        vec![(Error, "symbol-reserved-prefix")]
    );

    // Layer profile with two surfaces reports `profile-shape`.
    let surf = "S P 0\nOB 0 0 I\nOS 0 5\nOS 5 5\nOS 5 0\nOS 0 0\nOE\nSE\n";
    let diags = run(&[(
        "steps/pcb/layers/top/profile",
        &format!("UNITS=MM\n{surf}{surf}"),
    )]);
    assert_eq!(
        diags
            .iter()
            .map(|d| (d.severity, d.code))
            .collect::<Vec<_>>(),
        vec![(Error, "profile-shape")]
    );

    // Valid T/B quoting & orientations and Appendix A families validate clean.
    let diags = run(&[(
        "steps/pcb/layers/bottom/features",
        "UNITS=MM\n\
         $0 oblong_ths100x60x45x4x10x15xr\n\
         $1 dogbone100x80x20x20x10xr\n\
         $2 dogbone100x80x20x20x10xsx5\n\
         $3 cross100x100x20x20x50x50xs5\n\
         $4 null0\n\
         @0 .string\n&0 ok\n\
         T 1 1 standard P 8 45 1 1 1 'BOARD ID=42' 1;0=0;ID=99\n\
         T 1 2 standard P 0 1 1 1 'Don't;cut' 0;0=0\n\
         B 1 3 UPC39 standard P 8 45 E 0.1 1 Y N N Y T 'BAR;ID=1';0=0\n",
    )]);
    assert!(diags.is_empty(), "expected clean: {diags:#?}");
}

#[test]
fn non_ascii_sibling_of_a_root_is_ignored() {
    // "aéé" is longer than the root "job/" but byte 4 falls inside an "é".
    let files = [("job/matrix/matrix", ""), ("aéé", "")];
    let jobs = Job::from_files("fixture", files.map(|(p, t)| (p.to_string(), t.into())));
    assert_eq!(jobs.len(), 1);
}

#[test]
fn extra_files_sysattr_zones_boms_and_cross_side_names() {
    use Severity::{Error, Warning};
    let with_extra = |extra: &[(&str, &str)]| {
        let files = BASE
            .iter()
            .chain(extra.iter())
            .map(|&(p, t)| (format!("job/{p}"), t.as_bytes().to_vec()));
        let jobs = Job::from_files("fixture", files);
        validate(&jobs[0])
            .diagnostics
            .into_iter()
            .map(|d| (d.severity, d.code))
            .collect::<Vec<_>>()
    };

    // Vendor sysattr definitions and unlimited .desc<N>/.part_desc<N> are accepted.
    assert!(
        with_extra(&[
            ("misc/sysattr.vendor", "BOOLEAN {\nNAME=.vendor_flag\n}\n",),
            (
                "misc/attrlist",
                "UNITS=MM\n.vendor_flag = yes\n.desc12 = twelve\n.part_desc10 = ten\n",
            ),
        ])
        .is_empty()
    );
    assert_eq!(
        with_extra(&[("misc/sysattr.bad", "BOGUS {\nNAME=.x\n}\n")]),
        vec![(Error, "attr-def")]
    );

    // Valid zones and BOM files validate clean; defects report their rules.
    assert!(
        with_extra(&[(
            "steps/pcb/zones",
            "UNITS=MM\nZONE z1\nLYR 2\nS P 0\nOB 0 0 I\nOS 0 5\nOS 5 5\nOS 5 0\nOS 0 0\nOE\nSE\n",
        )])
        .is_empty()
    );
    assert_eq!(
        with_extra(&[(
            "steps/pcb/zones",
            "UNITS=MM\nZONE z1\nLYR 2\nS P 0\nOB 0 0 I\nOS 0 5\nOS 5 5\nOS 5 0\nOS 0 0\nOE\nSE\nZONE z1\nLYR 2\nS P 0\nOB 0 0 I\nOS 0 5\nOS 5 5\nOS 5 0\nOS 0 0\nOE\nSE\n",
        )]),
        vec![(Error, "zone-duplicate")]
    );
    assert!(
        with_extra(&[
            ("steps/pcb/boms/bom/files/src.txt", "line1\n"),
            (
                "steps/pcb/boms/bom/bom",
                "HEADER\nHEADER_END\nCPN_MPN\nQLF 1\nLNFILE 1 src.txt\nCPN_MPN_END\nFILE_END\n",
            ),
        ])
        .is_empty()
    );
    assert_eq!(
        with_extra(&[(
            "steps/pcb/boms/bom/bom",
            "HEADER\nHEADER_END\nLNFILE 1 missing.txt\nFILE_END\n",
        )]),
        vec![(Warning, "bom-lnfile")]
    );
    assert_eq!(
        with_extra(&[(
            "steps/pcb/boms/bom/bom",
            "HEADER\nHEADER_END\nFILE_END\nCP\nCP_END\n",
        )]),
        vec![(Error, "bom-section")]
    );
    // A zone is exactly one surface, and its holes lie inside its islands.
    assert_eq!(
        with_extra(&[("steps/pcb/zones", "UNITS=MM\nZONE z1\nLYR 2\n")]),
        vec![(Error, "zone-surface")]
    );
    assert_eq!(
        with_extra(&[(
            "steps/pcb/zones",
            "UNITS=MM\nZONE z1\nLYR 2\nS P 0\nOB 0 0 I\nOS 0 5\nOS 5 5\nOS 5 0\nOS 0 0\nOE\n\
             OB 6 6 H\nOS 7 6\nOS 7 7\nOS 6 7\nOS 6 6\nOE\nSE\n",
        )]),
        vec![(Error, "surface-hole-outside")]
    );

    // Cross-side duplicate component reference designator.
    let mut files: Vec<(String, Vec<u8>)> = BASE
        .iter()
        .map(|&(p, t)| {
            let text = if p == "matrix/matrix" {
                format!(
                    "{t}LAYER {{\nROW=5\nCONTEXT=BOARD\nTYPE=COMPONENT\nNAME=COMP_+_BOT\nPOLARITY=POSITIVE\n}}\n"
                )
            } else {
                t.to_string()
            };
            (format!("job/{p}"), text.into_bytes())
        })
        .collect();
    files.push((
        "job/steps/pcb/layers/comp_+_bot/components".into(),
        b"UNITS=MM\nCMP 0 5 2 0 N R1 RES\n".to_vec(),
    ));
    let jobs = Job::from_files("fixture", files);
    let codes: Vec<_> = validate(&jobs[0])
        .diagnostics
        .into_iter()
        .map(|d| (d.severity, d.code))
        .collect();
    assert_eq!(codes, vec![(Error, "component-duplicate-name")]);
}

#[test]
fn validates_dielectric_name_option_attributes_and_metadata_xml() {
    use Severity::*;
    let with_extra = |extra: &[(&str, &str)]| {
        let files = BASE
            .iter()
            .chain(extra.iter())
            .map(|&(p, t)| (format!("job/{p}"), t.as_bytes().to_vec()));
        let jobs = Job::from_files("fixture", files);
        validate(&jobs[0])
            .diagnostics
            .into_iter()
            .map(|d| (d.severity, d.code))
            .collect::<Vec<_>>()
    };

    // Valid metadata.xml and known option attributes validate clean.
    assert!(
        with_extra(&[
            (
                "misc/metadata.xml",
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<metadata version=\"1.0\">\n</metadata>\n",
            ),
            (
                "steps/pcb/layers/drill/attrlist",
                "UNITS=MM\n.drill_layer_direction = bottom2top\n",
            ),
        ])
        .is_empty()
    );

    // Malformed metadata.xml errors.
    assert_eq!(
        with_extra(&[("misc/metadata.xml", "<wrong/>\n")]),
        vec![(Error, "metadata-syntax")]
    );

    // Invalid option string in attrlist errors.
    assert_eq!(
        with_extra(&[(
            "steps/pcb/layers/drill/attrlist",
            "UNITS=MM\n.drill_layer_direction = sideways\n",
        )]),
        vec![(Error, "attribute-value")]
    );

    // Out-of-range option index on a feature record errors.
    let files: Vec<(String, Vec<u8>)> = BASE
        .iter()
        .map(|&(p, t)| {
            let text = if p == "steps/pcb/layers/top/features" {
                t.replacen(";0,1=0", ";0,1=99", 1)
            } else {
                t.to_string()
            };
            (format!("job/{p}"), text.into_bytes())
        })
        .collect();
    let jobs = Job::from_files("fixture", files);
    let codes: Vec<_> = validate(&jobs[0])
        .diagnostics
        .into_iter()
        .map(|d| (d.severity, d.code))
        .collect();
    assert_eq!(codes, vec![(Error, "attribute-value")]);

    // DIELECTRIC_NAME on a non-DIELECTRIC layer warns.
    let files: Vec<(String, Vec<u8>)> = BASE
        .iter()
        .map(|&(p, t)| {
            let text = if p == "matrix/matrix" {
                t.replacen("TYPE=SIGNAL\n", "TYPE=SIGNAL\nDIELECTRIC_NAME=FR4\n", 1)
            } else {
                t.to_string()
            };
            (format!("job/{p}"), text.into_bytes())
        })
        .collect();
    let jobs = Job::from_files("fixture", files);
    let codes: Vec<_> = validate(&jobs[0])
        .diagnostics
        .into_iter()
        .map(|d| (d.severity, d.code))
        .collect();
    assert_eq!(codes, vec![(Warning, "matrix-dielectric")]);
}

#[test]
fn multi_step_repeat_hierarchy_and_cycles() {
    use odbpp::write::{
        Features, Layer, LayerType, Metadata, MetadataNode, Model, Repeat, Step, StepMetadata,
    };
    use pcb_ir::geom::{Point, Polarity};

    let square = |w: f64, h: f64| {
        vec![(
            vec![
                Point::new(0.0, 0.0),
                Point::new(w, 0.0),
                Point::new(w, h),
                Point::new(0.0, h),
            ],
            false,
        )]
    };
    let mut top = Features::default();
    top.pad(Point::new(2.0, 3.0), "r1000", Polarity::Dark, &[]);

    let model = Model {
        name: "panel".into(),
        layers: vec![Layer {
            name: "F.Cu".into(),
            kind: LayerType::Signal,
            dielectric_name: None,
            span: None,
            attrs: Vec::new(),
        }],
        steps: vec![
            Step {
                name: "Board A".into(),
                datum: Point::new(1.0, 2.0),
                profile: square(10.0, 8.0),
                features: vec![top],
                ..Step::default()
            },
            Step {
                name: "Board_A".into(),
                profile: square(40.0, 20.0),
                repeats: vec![Repeat {
                    step: "Board A".into(),
                    at: Point::new(5.0, 5.0),
                    dx: 12.0,
                    dy: 0.0,
                    nx: 2,
                    ny: 1,
                    angle: 90.0,
                    mirror: true,
                }],
                ..Step::default()
            },
        ],
        attrs: Vec::new(),
        metadata: Metadata {
            steps: ["Board A", "Board_A"]
                .map(|step| StepMetadata {
                    step: step.into(),
                    header: vec![MetadataNode {
                        name: "board_thickness",
                        display: "Board Thickness",
                        value: "1.6".into(),
                        units: Some("MM"),
                    }],
                    ..StepMetadata::default()
                })
                .into(),
            ..Metadata::default()
        },
        user_attrs: Vec::new(),
        source: "test".into(),
        date: "20260101.000000".into(),
    };
    let dir = std::env::temp_dir().join(format!("odbpp-multi-step-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let report = model.write(&dir).unwrap();
    assert_eq!(report.errors(), 0);
    assert_eq!(report.warnings(), 0);
    // Steps that collide after legalizing stay distinct and STEP-REPEAT targets
    // the exact legalized child step.
    assert!(dir.join("steps/board_a/stephdr").is_file());
    assert!(dir.join("steps/board_a_2/stephdr").is_file());
    let child_hdr = std::fs::read_to_string(dir.join("steps/board_a/stephdr")).unwrap();
    assert!(child_hdr.contains("X_DATUM=1\nY_DATUM=2\n"));
    let metadata = std::fs::read_to_string(dir.join("misc/metadata.xml")).unwrap();
    assert!(metadata.contains("<Step name=\"board_a\">"), "{metadata}");
    assert!(metadata.contains("<Step name=\"board_a_2\">"), "{metadata}");
    // A second export into the same directory would mix two models' files.
    assert!(model.write(&dir).is_err());
    let _ = std::fs::remove_dir_all(&dir);

    // A two-step cycle is rejected by the validator.
    let mut cycle = model.clone();
    cycle.steps[0].repeats.push(Repeat {
        step: "Board_A".into(),
        at: Point::ZERO,
        dx: 0.0,
        dy: 0.0,
        nx: 1,
        ny: 1,
        angle: 0.0,
        mirror: false,
    });
    let dir2 = std::env::temp_dir().join(format!("odbpp-multi-cycle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir2);
    let err = cycle.write(&dir2).unwrap_err().to_string();
    assert!(err.contains("step and repeat nesting is circular"), "{err}");
    let _ = std::fs::remove_dir_all(&dir2);
}
