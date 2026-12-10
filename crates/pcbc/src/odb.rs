use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use odbpp::to_artwork::{Matrix, layer_artwork};
use odbpp::{Diagnostic, Job, Report, Severity};
use pcb_ipc2581_tools::commands::render::{RenderTarget, render_artwork};
use pcb_ipc2581_tools::geometry::composite::odb::odb_composite;
use pcb_ipc2581_tools::{BoardSide, RenderFormat};
use pcb_ir::geom::Resolution;

#[derive(Args)]
pub struct OdbArgs {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Check ODB++ product models against the ODB++Design 8.1 specification
    Validate {
        /// Product model directories, or .tgz, .tar or .zip archives
        #[arg(required = true, value_hint = clap::ValueHint::AnyPath)]
        paths: Vec<PathBuf>,
        /// Print every finding instead of one line per rule
        #[arg(long)]
        all: bool,
    },
    /// Render the finished board an ODB++ product model describes, or one of
    /// its layers, to SVG, PNG, or terminal graphics
    Render {
        /// Product model directory, or .tgz, .tar or .zip archive
        #[arg(value_hint = clap::ValueHint::AnyPath)]
        path: PathBuf,
        /// Step to render; defaults to the step no other step places
        #[arg(long)]
        step: Option<String>,
        /// Render only this matrix layer's features
        #[arg(long, conflicts_with = "side")]
        layer: Option<String>,
        /// Render only this side of the finished board
        #[arg(long)]
        side: Option<BoardSide>,
        /// Output file path. If omitted, auto renders to the terminal when possible.
        #[arg(short, long, value_hint = clap::ValueHint::FilePath)]
        output: Option<PathBuf>,
        /// Render format. Auto infers SVG/PNG from output extension or uses terminal graphics.
        #[arg(short, long, default_value = "auto")]
        format: RenderFormat,
    },
}

pub fn execute(args: OdbArgs, resolution: Resolution) -> Result<()> {
    match args.command {
        Commands::Validate { paths, all } => validate(&paths, all),
        Commands::Render {
            path,
            step,
            layer,
            side,
            output,
            format,
        } => render(
            &path,
            step.as_deref(),
            layer.as_deref(),
            side,
            output.as_deref(),
            format,
            resolution,
        ),
    }
}

fn render(
    path: &Path,
    step: Option<&str>,
    layer: Option<&str>,
    side: Option<BoardSide>,
    output: Option<&Path>,
    format: RenderFormat,
    resolution: Resolution,
) -> Result<()> {
    let sides = side.map_or(vec![BoardSide::Top, BoardSide::Bottom], |side| vec![side]);
    let subject = match layer {
        Some(layer) => format!("ODB++ layer {layer}"),
        None => format!(
            "ODB++ {} view",
            sides
                .iter()
                .map(BoardSide::to_string)
                .collect::<Vec<_>>()
                .join(" and ")
        ),
    };
    let target = RenderTarget::resolve(output, format, &subject)?;
    let jobs = Job::load(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let [job] = jobs.as_slice() else {
        bail!(
            "{} holds {} product models; render one at a time",
            path.display(),
            jobs.len()
        );
    };
    let step = match step {
        Some(step) => step.to_ascii_lowercase(),
        None => Matrix::read(job)?.root_step(job)?,
    };
    let options = pcb_ir::render::RenderOptions::default().with_accuracy(resolution.accuracy);
    if let Some(layer) = layer {
        let artwork = layer_artwork(job, &step, layer)?;
        drop(jobs);
        return render_artwork(&artwork, target, output, &subject, &options);
    }
    let composite = odb_composite(job, &step, &sides)
        .with_context(|| format!("Failed to render {}", path.display()))?;
    drop(jobs);
    let options = options
        .with_styles(composite.styles)
        .with_viewport(composite.viewport);
    render_artwork(&composite.artwork, target, output, &subject, &options)
}

fn validate(paths: &[PathBuf], all: bool) -> Result<()> {
    let mut total = 0;
    let mut failed = 0;
    for path in paths {
        let jobs = match Job::load(path) {
            Ok(jobs) => jobs,
            Err(err) => {
                println!("{}: cannot read: {err:#}", path.display());
                total += 1;
                failed += 1;
                continue;
            }
        };
        for job in jobs {
            total += 1;
            let report = odbpp::validate(&job);
            print_report(&report, all);
            if report.errors() > 0 {
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!("{failed} of {total} inputs failed validation");
    }
    Ok(())
}

fn print_report(report: &Report, all: bool) {
    println!(
        "{}: {} errors, {} warnings",
        report.source,
        report.errors(),
        report.warnings()
    );
    if all {
        for d in &report.diagnostics {
            println!("  {}", format_diagnostic(d));
        }
        return;
    }
    let mut groups: BTreeMap<(Severity, &str), Vec<&Diagnostic>> = BTreeMap::new();
    for d in &report.diagnostics {
        groups.entry((d.severity, d.code)).or_default().push(d);
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|((severity, _), list)| (*severity, std::cmp::Reverse(list.len())));
    for (_, list) in groups {
        let first = list[0];
        let count = if list.len() > 1 {
            format!(" (×{})", list.len())
        } else {
            String::new()
        };
        println!("  {}{count}", format_diagnostic(first));
    }
}

fn format_diagnostic(d: &Diagnostic) -> String {
    let severity = match d.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    };
    let location = match (d.path.is_empty(), d.line) {
        (true, _) => String::new(),
        (false, Some(line)) => format!(" {}:{line}", d.path),
        (false, None) => format!(" {}", d.path),
    };
    format!("{severity}[{}]{location}: {}", d.code, d.message)
}
