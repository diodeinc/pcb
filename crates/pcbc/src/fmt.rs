use anyhow::{Context, Result};
use clap::{Args, ValueEnum};
use ignore::WalkBuilder;
use log::debug;
use pcb_fmt::RuffFormatter;
use pcb_sexpr::formatter::{FormatMode, prettify};
use pcb_ui::prelude::*;
use pcb_zen::file_extensions;
use similar::TextDiff;
use std::collections::HashSet;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

#[derive(Args, Debug, Default, Clone)]
#[command(about = "Format .zen files")]
pub struct FmtArgs {
    /// .zen files, KiCad S-expression files, or directories to format. Defaults to current directory.
    #[arg(value_name = "PATH", value_hint = clap::ValueHint::AnyPath)]
    pub paths: Vec<PathBuf>,

    /// When formatting directories, include which file types to format.
    #[arg(long, value_enum, default_value_t = FmtInclude::Zen)]
    pub include: FmtInclude,

    /// Check if files are formatted correctly without modifying them.
    /// Exit with non-zero code if any file needs formatting.
    #[arg(long)]
    pub check: bool,

    /// Show diffs instead of writing files
    #[arg(long)]
    pub diff: bool,
}

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum FmtInclude {
    #[default]
    Zen,
    KicadSym,
    All,
}

impl FmtInclude {
    fn includes_zen(self) -> bool {
        matches!(self, Self::Zen | Self::All)
    }

    fn includes_kicad_sym(self) -> bool {
        matches!(self, Self::KicadSym | Self::All)
    }

    fn file_description(self) -> &'static str {
        match self {
            Self::Zen => ".zen files",
            Self::KicadSym => ".kicad_sym files",
            Self::All => ".zen or .kicad_sym files",
        }
    }
}

/// Infer KiCad prettifier mode from file type.
fn infer_kicad_mode(file_path: &Path) -> Option<FormatMode> {
    let file_name = file_path
        .file_name()?
        .to_string_lossy()
        .to_ascii_lowercase();

    if file_name == "fp-lib-table" || file_name == "sym-lib-table" {
        return Some(FormatMode::LibraryTable);
    }

    let ext = file_path
        .extension()?
        .to_string_lossy()
        .to_ascii_lowercase();
    match ext.as_str() {
        "kicad_pcb" | "kicad_sch" | "kicad_sym" | "kicad_mod" | "kicad_wks" | "kicad_dru" => {
            Some(FormatMode::Normal)
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
enum FmtTarget {
    Zen(PathBuf),
    Kicad { path: PathBuf, mode: FormatMode },
}

impl FmtTarget {
    fn path(&self) -> &Path {
        match self {
            Self::Zen(path) => path.as_path(),
            Self::Kicad { path, .. } => path.as_path(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FmtOp {
    Check,
    Diff,
    Write,
}

impl FmtOp {
    fn from_args(args: &FmtArgs) -> Self {
        if args.check {
            Self::Check
        } else if args.diff {
            Self::Diff
        } else {
            Self::Write
        }
    }

    fn spinner_suffix(self) -> &'static str {
        match self {
            Self::Check => "Checking format",
            Self::Diff => "Checking diff",
            Self::Write => "Formatting",
        }
    }

    fn is_check(self) -> bool {
        matches!(self, Self::Check)
    }
}

fn formatted_source(formatter: &RuffFormatter, target: &FmtTarget, source: &str) -> Result<String> {
    match target {
        FmtTarget::Zen(path) => formatter
            .format_source(source)
            .with_context(|| format!("Failed to format {}", path.display())),
        FmtTarget::Kicad { path, mode } => {
            pcb_sexpr::parse(source)
                .map_err(|e| anyhow::anyhow!(e))
                .with_context(|| {
                    format!("Failed to parse KiCad S-expression file {}", path.display())
                })?;
            Ok(prettify(source, *mode))
        }
    }
}

fn write_text_buffered(path: &Path, text: &str) -> std::io::Result<()> {
    let file = fs::File::create(path)?;
    let mut writer = BufWriter::new(file);
    writer.write_all(text.as_bytes())?;
    writer.flush()
}

/// Format one file. Returns `true` in `--check` when the file needs formatting.
fn format_target_file(formatter: &RuffFormatter, target: &FmtTarget, op: FmtOp) -> Result<bool> {
    let path = target.path();
    debug!("Formatting file: {}", path.display());
    let source =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let formatted = formatted_source(formatter, target, &source)?;
    let changed = source != formatted;

    match op {
        FmtOp::Check => Ok(changed),
        FmtOp::Diff => {
            if changed {
                let diff = TextDiff::from_lines(source.as_str(), formatted.as_str());
                pcb_ui::write_stdout(|stdout| {
                    write!(
                        stdout,
                        "{}",
                        diff.unified_diff().context_radius(3).header(
                            &format!("old/{}", path.display()),
                            &format!("new/{}", path.display())
                        )
                    )
                })?;
            }
            Ok(false)
        }
        FmtOp::Write => {
            if changed {
                write_text_buffered(path, &formatted)
                    .with_context(|| format!("Failed to write {}", path.display()))?;
            }
            Ok(false)
        }
    }
}

fn explicit_fmt_target(path: &Path) -> Option<FmtTarget> {
    if let Some(mode) = infer_kicad_mode(path) {
        return Some(FmtTarget::Kicad {
            path: path.to_path_buf(),
            mode,
        });
    }

    if file_extensions::is_starlark_file(path.extension()) {
        return Some(FmtTarget::Zen(path.to_path_buf()));
    }

    None
}

fn walked_fmt_target(path: &Path, include: FmtInclude) -> Option<FmtTarget> {
    if include.includes_zen() && file_extensions::is_starlark_file(path.extension()) {
        return Some(FmtTarget::Zen(path.to_path_buf()));
    }

    if include.includes_kicad_sym() && file_extensions::is_kicad_symbol_file(path.extension()) {
        return Some(FmtTarget::Kicad {
            path: path.to_path_buf(),
            mode: FormatMode::Normal,
        });
    }

    None
}

fn collect_fmt_targets(paths: &[PathBuf], include: FmtInclude) -> Result<Vec<FmtTarget>> {
    let Some((first, rest)) = paths.split_first() else {
        return Ok(vec![]);
    };

    let mut builder = WalkBuilder::new(first);
    for path in rest {
        builder.add(path);
    }
    builder
        .hidden(true)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(true)
        .filter_entry(pcb_zen::ast_utils::skip_vendor);

    let mut targets = Vec::new();
    for result in builder.build() {
        let entry = result?;
        let path = entry.path();
        if path.is_file()
            && let Some(target) = walked_fmt_target(path, include)
        {
            targets.push(target);
        }
    }

    Ok(targets)
}

fn resolve_fmt_targets(args: &FmtArgs) -> Result<Vec<FmtTarget>> {
    let mut targets = Vec::new();
    let mut walk_paths = Vec::new();

    if args.paths.is_empty() {
        walk_paths.push(std::env::current_dir()?);
    } else {
        for path in &args.paths {
            if !path.exists() {
                anyhow::bail!("File not found: {}", path.display());
            }
            if path.is_dir() {
                walk_paths.push(path.clone());
            } else if let Some(target) = explicit_fmt_target(path) {
                targets.push(target);
            } else {
                anyhow::bail!("Unsupported path for formatting: {}", path.display());
            }
        }
    }

    targets.extend(collect_fmt_targets(&walk_paths, args.include)?);

    let mut seen = HashSet::new();
    targets.retain(|target| {
        let key = target
            .path()
            .canonicalize()
            .unwrap_or_else(|_| target.path().to_path_buf());
        seen.insert(key)
    });
    targets.sort_by(|a, b| a.path().cmp(b.path()));

    if targets.is_empty() {
        let root_display = walk_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "No {} found in {}",
            args.include.file_description(),
            root_display
        );
    }

    Ok(targets)
}

fn process_targets(
    formatter: &RuffFormatter,
    targets: &[FmtTarget],
    op: FmtOp,
) -> (Vec<PathBuf>, usize) {
    let mut files_needing_format = Vec::new();
    let mut failed_count = 0usize;

    for target in targets {
        let path = target.path();
        let file_name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        let spinner = Spinner::builder(format!("{}: {}", file_name, op.spinner_suffix())).start();

        match format_target_file(formatter, target, op) {
            Ok(needs_formatting) => {
                spinner.finish();
                if needs_formatting {
                    println!(
                        "{} {} (needs formatting)",
                        pcb_ui::icons::warning(),
                        file_name.with_style(Style::Yellow).bold()
                    );
                    files_needing_format.push(path.to_path_buf());
                } else {
                    println!(
                        "{} {}",
                        pcb_ui::icons::success(),
                        file_name.with_style(Style::Green).bold()
                    );
                }
            }
            Err(e) => {
                spinner.error(format!("{file_name}: Format failed"));
                eprintln!("Error: {e}");
                failed_count += 1;
            }
        }
    }

    (files_needing_format, failed_count)
}

pub fn execute(args: FmtArgs) -> Result<()> {
    let formatter = RuffFormatter::default();
    let op = FmtOp::from_args(&args);
    debug!("Using ruff formatter");

    let targets = resolve_fmt_targets(&args)?;
    let (files_needing_format, failed_count) = process_targets(&formatter, &targets, op);

    if !files_needing_format.is_empty() {
        eprintln!("\n{} files need formatting.", files_needing_format.len());
        eprintln!(
            "\nRun 'pcb fmt {}' to format these files.",
            files_needing_format
                .iter()
                .map(|p| p.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    if failed_count > 0 {
        eprintln!("\n{failed_count} files failed to format.");
        anyhow::bail!("Failed to format some files");
    }
    if op.is_check() && !files_needing_format.is_empty() {
        anyhow::bail!("Some files are not formatted correctly");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{FmtArgs, FmtInclude, FormatMode, execute, infer_kicad_mode, resolve_fmt_targets};
    use clap::Parser;
    use std::fs;
    use std::path::Path;
    use tempfile::tempdir;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        fmt: FmtArgs,
    }

    #[test]
    fn infer_kicad_mode_for_library_table_files() {
        assert_eq!(
            infer_kicad_mode(Path::new("fp-lib-table")),
            Some(FormatMode::LibraryTable)
        );
        assert_eq!(
            infer_kicad_mode(Path::new("sym-lib-table")),
            Some(FormatMode::LibraryTable)
        );
    }

    #[test]
    fn infer_kicad_mode_for_known_kicad_sexpr_extensions() {
        assert_eq!(
            infer_kicad_mode(Path::new("board.kicad_pcb")),
            Some(FormatMode::Normal)
        );
        assert_eq!(
            infer_kicad_mode(Path::new("sheet.kicad_sch")),
            Some(FormatMode::Normal)
        );
        assert_eq!(
            infer_kicad_mode(Path::new("symbol.kicad_sym")),
            Some(FormatMode::Normal)
        );
        assert_eq!(
            infer_kicad_mode(Path::new("footprint.kicad_mod")),
            Some(FormatMode::Normal)
        );
    }

    #[test]
    fn infer_kicad_mode_rejects_non_sexpr_files() {
        assert_eq!(infer_kicad_mode(Path::new("layout.kicad_pro")), None);
        assert_eq!(infer_kicad_mode(Path::new("layout.kicad_prl")), None);
        assert_eq!(infer_kicad_mode(Path::new("main.zen")), None);
    }

    #[test]
    fn cli_parses_multiple_paths() {
        let parsed = TestCli::try_parse_from(["fmt", "a.zen", "b.zen", "board.kicad_pcb"]).unwrap();
        assert_eq!(
            parsed.fmt.paths,
            vec![
                Path::new("a.zen").to_path_buf(),
                Path::new("b.zen").to_path_buf(),
                Path::new("board.kicad_pcb").to_path_buf(),
            ]
        );
    }

    #[test]
    fn resolve_and_execute_multiple_paths_deduplicates_and_rejects_missing() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.zen");
        let b = dir.path().join("b.zen");
        let pcb = dir.path().join("board.kicad_pcb");
        fs::write(&a, "x=1\n").unwrap();
        fs::write(&b, "y=2\n").unwrap();
        fs::write(&pcb, "(kicad_pcb (version 20240108))\n").unwrap();

        // Overlapping directory + explicit file + duplicate explicit file deduplicates cleanly.
        let targets = resolve_fmt_targets(&FmtArgs {
            paths: vec![dir.path().to_path_buf(), a.clone(), a.clone(), pcb.clone()],
            include: FmtInclude::Zen,
            check: false,
            diff: false,
        })
        .unwrap();
        let resolved: Vec<_> = targets.iter().map(|t| t.path().to_path_buf()).collect();
        assert_eq!(resolved, vec![a.clone(), b.clone(), pcb.clone()]);

        // --check fails before formatting and write mode formats both .zen files.
        let check_args = FmtArgs {
            paths: vec![a.clone(), b.clone()],
            include: FmtInclude::Zen,
            check: true,
            diff: false,
        };
        assert!(execute(check_args.clone()).is_err());

        execute(FmtArgs {
            paths: vec![a.clone(), b.clone()],
            include: FmtInclude::Zen,
            check: false,
            diff: false,
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&a).unwrap(), "x = 1\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "y = 2\n");
        execute(check_args).unwrap();

        // Missing or unsupported explicit paths error before formatting any file.
        let missing = dir.path().join("nope.zen");
        let err = resolve_fmt_targets(&FmtArgs {
            paths: vec![a.clone(), missing],
            include: FmtInclude::Zen,
            check: false,
            diff: false,
        })
        .unwrap_err();
        assert!(err.to_string().contains("File not found"));

        let unsupported = dir.path().join("layout.kicad_pro");
        fs::write(&unsupported, "{}\n").unwrap();
        let unformatted = dir.path().join("dirty.zen");
        fs::write(&unformatted, "z=3\n").unwrap();
        let err = execute(FmtArgs {
            paths: vec![unformatted.clone(), unsupported],
            include: FmtInclude::Zen,
            check: false,
            diff: false,
        })
        .unwrap_err();
        assert!(err.to_string().contains("Unsupported path for formatting"));
        assert_eq!(fs::read_to_string(&unformatted).unwrap(), "z=3\n");
    }
}
