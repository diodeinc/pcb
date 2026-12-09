use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use odbpp::{Diagnostic, Job, Report, Severity};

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
}

pub fn execute(args: OdbArgs) -> Result<()> {
    match args.command {
        Commands::Validate { paths, all } => validate(&paths, all),
    }
}

fn validate(paths: &[PathBuf], all: bool) -> Result<()> {
    let mut models = 0;
    let mut failed = 0;
    for path in paths {
        let jobs = match Job::load(path) {
            Ok(jobs) => jobs,
            Err(err) => {
                println!("{}: cannot read: {err:#}", path.display());
                failed += 1;
                continue;
            }
        };
        for job in jobs {
            models += 1;
            let report = odbpp::validate(&job);
            print_report(&report, all);
            if report.errors() > 0 {
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!(
            "{failed} of {} inputs failed validation",
            models.max(failed)
        );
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
