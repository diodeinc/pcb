use std::path::PathBuf;

use crate::build::create_diagnostics_passes;
use crate::config_input::{CONFIG_ARG_HELP, parse_config_overrides};
use anyhow::{Context, Result};
use clap::{Args, ValueEnum};
use pcb_ui::prelude::*;

#[derive(ValueEnum, Debug, Clone, Default)]
pub enum BomFormat {
    #[default]
    Table,
    Json,
}

impl std::fmt::Display for BomFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BomFormat::Table => write!(f, "table"),
            BomFormat::Json => write!(f, "json"),
        }
    }
}

#[derive(Args, Debug, Clone)]
#[command(about = "Generate Bill of Materials (BOM) from PCB projects")]
pub struct BomArgs {
    /// .zen file to process
    #[arg(value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
    pub file: PathBuf,

    /// Number of boards to source and price
    #[arg(
        short,
        long,
        value_name = "N",
        default_value_t = pcb_sch::bom::BOARD_QUANTITY,
        value_parser = clap::value_parser!(i32).range(1..)
    )]
    pub quantity: i32,

    #[arg(long = "config", value_name = "KEY=VALUE", help = CONFIG_ARG_HELP)]
    pub config: Vec<String>,

    /// Output format
    #[arg(short, long, default_value_t = BomFormat::Table)]
    pub format: BomFormat,

    /// Disable network access (offline mode) - only use vendored dependencies
    #[arg(long = "offline")]
    pub offline: bool,
}

pub fn execute(args: BomArgs) -> Result<()> {
    crate::file_walker::require_zen_file(&args.file)?;
    let config_inputs = parse_config_overrides(&args.config)?;

    // Resolve dependencies before evaluation
    let resolution_result = crate::resolve::resolve(Some(&args.file), args.offline)?;
    let workspace = crate::publish::release_workspace_name(&resolution_result.workspace_info).ok();

    let file_name = args.file.file_name().unwrap().to_string_lossy();

    // Show spinner while processing
    let spinner = Spinner::builder(format!("{file_name}: Building")).start();

    // Evaluate the design
    let eval_result = pcb_zen::eval(&args.file, resolution_result, config_inputs);
    let eval_output = eval_result.output_result().map_err(|mut diagnostics| {
        // Apply passes and render diagnostics if there are errors
        diagnostics.apply_passes(&create_diagnostics_passes(&[], &[]));
        anyhow::anyhow!("Failed to build {} - cannot generate BOM", file_name)
    })?;

    // Generate BOM entries
    spinner.set_message(format!("{file_name}: Generating BOM"));
    let schematic = eval_output
        .to_schematic()
        .context("Failed to convert to schematic")?;

    // Filter out components marked as skip_bom
    let mut bom = schematic.bom().filter_excluded();

    if !args.offline {
        spinner.set_message(format!("{file_name}: Fetching availability"));
        let ctx = pcb_diode_api::WorkspaceContext::from_path(&args.file);
        // Signed-in members also see their workspace's own stock.
        let token = pcb_diode_api::auth::get_api_token_with_context(&ctx)
            .ok()
            .flatten();
        // A BOM without sourcing data must not pass for a successful lookup.
        pcb_diode_api::match_bom_with_context(
            &ctx,
            token.as_deref(),
            workspace.as_deref(),
            &mut bom,
            args.quantity,
        )
        .context(
            "Failed to fetch availability data (use --offline for a BOM without sourcing data)",
        )?;
    }
    spinner.finish();

    pcb_ui::write_stdout(|writer| match args.format {
        BomFormat::Json => write!(writer, "{}", bom.grouped_json(args.quantity)),
        BomFormat::Table => bom.write_table(writer, args.quantity),
    })?;

    Ok(())
}
