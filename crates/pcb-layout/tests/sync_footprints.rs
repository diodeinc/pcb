use anyhow::{Context, Result};
use assert_fs::TempDir;
use assert_fs::prelude::*;
use base64::Engine;
use pcb_kicad::footprint::embed_step_in_footprint;
use pcb_layout::{LayoutOptions, process_layout};
use pcb_sexpr::kicad::decode_embedded_payload;
use pcb_sexpr::kicad::footprint::embedded_file_checksum;
use pcb_zen_core::{DefaultFileProvider, Diagnostics};

use crate::helpers::*;

fn prepare_simple_workspace() -> Result<(TempDir, pcb_zen_core::resolution::ResolutionResult)> {
    let temp = TempDir::new()?;
    temp.copy_from(get_resource_path("simple"), &["**/*", "!.pcb/cache/**/*"])?;
    let workspace_info = pcb_zen::get_workspace_info(&DefaultFileProvider::new(), temp.path())?;
    let resolution = pcb_zen::resolve_workspace_dependencies(workspace_info, temp.path(), false)?;
    Ok((temp, resolution))
}

fn evaluate_board(
    zen_file: &std::path::Path,
    resolution: pcb_zen_core::resolution::ResolutionResult,
) -> Result<pcb_sch::Schematic> {
    let (output, diagnostics) = pcb_zen::run(zen_file, resolution, Default::default()).unpack();
    if !diagnostics.is_empty() {
        for diagnostic in diagnostics {
            eprintln!("{diagnostic:?}");
        }
    }
    output.context("Zen evaluation should produce a schematic")
}

/// UUIDs of a footprint and its pads, which KiCad DRC exclusions reference.
fn footprint_and_pad_uuids(board: &str, reference: &str) -> Result<Vec<String>> {
    let placed = footprint(board, reference)?;
    let pads = placed.pads.into_iter().map(|pad| pad.uuid);
    Ok(std::iter::once(placed.uuid).chain(pads).collect())
}

/// What the designer decides about a footprint.
fn placement_state(placed: &Placed) -> (String, Option<String>) {
    (placed.placement.clone(), placed.group.clone())
}

fn add_test_track(pcb_file: &std::path::Path) -> Result<()> {
    let mut board = std::fs::read_to_string(pcb_file)?;
    let end = board
        .rfind(')')
        .context("missing board closing parenthesis")?;
    board.insert_str(
        end,
        r#"
	(segment
		(start 148.5 105)
		(end 149.5 105)
		(width 0.2)
		(layer "F.Cu")
		(net "GND")
		(uuid "35c6dc7d-77c1-44a1-a273-0e27aa0dbf50")
	)
"#,
    );
    std::fs::write(pcb_file, board)?;
    Ok(())
}

#[test]
fn colon_paths_preserve_existing_board_and_repeat_sync() -> Result<()> {
    use pcb_sch::kicad_identity::footprint_kiid_path;
    use pcb_sexpr::board::{is_footprint_kiid_path, is_footprint_path_property, is_group_name};
    use std::collections::HashMap;

    let (temp, resolution) = prepare_simple_workspace()?;
    let zen_file = temp.path().join("MyBoard.zen");
    let source =
        std::fs::read_to_string(&zen_file)?.replace("name=\"BMI270\"", "name=\"Block:BMI270\"");
    std::fs::write(&zen_file, source)?;
    let module_file = temp.path().join("BMI270.zen");
    let source = std::fs::read_to_string(&module_file)?.replace("name=\"IC\"", "name=\"Chip:IC\"");
    std::fs::write(module_file, source)?;
    let schematic = evaluate_board(&zen_file, resolution)?;
    let mut diagnostics = Diagnostics::default();
    let layout = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?.unwrap();
    add_test_track(&layout.pcb_file)?;
    process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
    let original = std::fs::read_to_string(&layout.pcb_file)?;
    let project_file = layout.pcb_file.with_extension("kicad_pro");
    let project = std::fs::read(&project_file)?;

    let mut checked = Diagnostics::default();
    pcb_layout::check_layout_sync(&schematic, &mut checked)?;
    assert!(checked.diagnostics.is_empty(), "{checked:?}");

    // Rewrite the board the way older syncs stored it: paths truncated after their last colon.
    let arena = pcb_sexpr::Arena::new();
    let board = arena.parse(&original)?;
    let mut patches = pcb_sexpr::PatchSet::default();
    let mut links = HashMap::new();
    board.walk_strings(|value, span, ctx| {
        if (is_footprint_path_property(&ctx) || is_group_name(&ctx))
            && let Some((_, truncated)) = value.rsplit_once(':')
        {
            patches.replace_string(span, truncated);
            links.insert(footprint_kiid_path(value), footprint_kiid_path(truncated));
        }
    });
    board.walk_strings(|value, span, ctx| {
        if is_footprint_kiid_path(&ctx)
            && let Some(link) = links.get(value)
        {
            patches.replace_string(span, link);
        }
    });
    let mut legacy = Vec::new();
    patches.write_to(&original, &mut legacy)?;
    assert_ne!(original.as_bytes(), legacy);
    std::fs::write(&layout.pcb_file, &legacy)?;

    // Sync restores the full paths in place, and syncing again changes nothing.
    for _ in 0..2 {
        process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
        assert_eq!(std::fs::read_to_string(&layout.pcb_file)?, original);
        assert_eq!(std::fs::read(&project_file)?, project);
        let mut checked = Diagnostics::default();
        pcb_layout::check_layout_sync(&schematic, &mut checked)?;
        assert!(checked.diagnostics.is_empty(), "{checked:?}");
    }
    Ok(())
}

#[test]
fn sync_footprints_reloads_same_fpid_models_and_preserves_board_state() -> Result<()> {
    let (temp, resolution) = prepare_simple_workspace()?;
    let zen_file = temp.path().join("MyBoard.zen");
    let footprint_file = temp.path().join("eda/BMI270.kicad_mod");
    let old_step = b"ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('old model'),'2;1');\nENDSEC;\nDATA;\nENDSEC;\nEND-ISO-10303-21;\n";
    let new_step = b"ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('new model'),'2;1');\nENDSEC;\nDATA;\nENDSEC;\nEND-ISO-10303-21;\n";
    let old_checksum = embedded_file_checksum(old_step);
    let new_checksum = embedded_file_checksum(new_step);

    let source = std::fs::read_to_string(&footprint_file)?;
    let source = embed_step_in_footprint(&source, old_step, "BMI270.step")?;
    std::fs::write(&footprint_file, source)?;

    let schematic = evaluate_board(&zen_file, resolution.clone())?;
    let mut diagnostics = Diagnostics::default();
    let initial = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?
        .context("initial layout was not generated")?;
    let initial_board = std::fs::read_to_string(&initial.pcb_file)?;
    let initial_ic1 = footprint(&initial_board, "IC1")?;
    assert!(initial_board.contains("(xyz -90 0 0)"));
    assert!(initial_board.contains(&old_checksum));
    add_test_track(&initial.pcb_file)?;

    let source = std::fs::read_to_string(&footprint_file)?;
    let updated_source = source.replace("(xyz -90 0 0)", "(xyz -45 0 0)");
    assert_ne!(
        source, updated_source,
        "test fixture model transform was not found"
    );
    let updated_source = embed_step_in_footprint(&updated_source, new_step, "BMI270.step")?;
    std::fs::write(&footprint_file, updated_source)?;

    let schematic = evaluate_board(&zen_file, resolution.clone())?;
    let mut diagnostics = Diagnostics::default();
    let unchanged = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?
        .context("unchanged layout was not generated")?;
    let unchanged_board = std::fs::read_to_string(&unchanged.pcb_file)?;
    assert!(unchanged_board.contains("(xyz -90 0 0)"));
    assert!(!unchanged_board.contains("(xyz -45 0 0)"));
    assert!(unchanged_board.contains(&old_checksum));
    assert!(!unchanged_board.contains(&new_checksum));
    let unchanged_tracks = tracks(&unchanged_board);
    assert_eq!(unchanged_tracks.len(), 1);
    // The library's model changed under a footprint that keeps its board copy.
    let stale = diagnostics
        .diagnostics
        .iter()
        .filter(|d| d.body.contains("keeps its board copy"));
    assert_eq!(stale.count(), 1, "{diagnostics:?}");

    let schematic = evaluate_board(&zen_file, resolution.clone())?;
    let mut diagnostics = Diagnostics::default();
    let synced = process_layout(
        &schematic,
        LayoutOptions {
            sync_footprints: true,
            ..Default::default()
        },
        &mut diagnostics,
    )?
    .context("synced layout was not generated")?;

    let synced_board = std::fs::read_to_string(&synced.pcb_file)?;
    assert!(synced_board.contains("(xyz -45 0 0)"));
    assert!(!synced_board.contains("(xyz -90 0 0)"));
    assert!(synced_board.contains(&new_checksum));
    assert!(!synced_board.contains(&old_checksum));
    let synced_ic1 = footprint(&synced_board, "IC1")?;
    assert_eq!(placement_state(&synced_ic1), placement_state(&initial_ic1));
    assert_eq!(synced_ic1.pads, initial_ic1.pads);
    assert_eq!(tracks(&synced_board), unchanged_tracks);
    assert_eq!(
        footprint_and_pad_uuids(&synced_board, "IC1")?,
        footprint_and_pad_uuids(&unchanged_board, "IC1")?
    );

    let schematic = evaluate_board(&zen_file, resolution)?;
    let mut diagnostics = Diagnostics::default();
    let reloaded = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?
        .context("reloaded layout was not generated")?;
    let reloaded_board = std::fs::read_to_string(&reloaded.pcb_file)?;
    assert!(
        reloaded_board == synced_board,
        "the synced board is in sync"
    );
    assert_eq!(std::fs::read_to_string(&reloaded.log_file)?, "");

    Ok(())
}

/// The symbol says nothing about jumpers, so the board has what the library footprint says.
#[test]
fn jumper_pads_of_the_library_footprint_reach_the_board_and_stay() -> Result<()> {
    const DUPLICATES: &str = "(duplicate_pad_numbers_are_jumpers yes)";
    const GROUPS: &str = r#"(jumper_pad_groups ("2" "7"))"#;
    let temp = fixture("simple")?;
    let library = temp.path().join("eda/BMI270.kicad_mod");
    let source = std::fs::read_to_string(&library)?;
    let jumpered = source.replace("(attr smd)", &format!("(attr smd) {DUPLICATES} {GROUPS}"));
    assert_ne!(source, jumpered);
    std::fs::write(&library, jumpered)?;

    let result = layout(temp.path(), "MyBoard")?;
    let initial = std::fs::read_to_string(&result.pcb_file)?;
    assert!(initial.contains(DUPLICATES), "{initial}");
    let compact: String = initial.split_whitespace().collect();
    assert!(compact.contains(&GROUPS.replace(' ', "")), "{initial}");
    layout(temp.path(), "MyBoard")?;
    assert!(std::fs::read_to_string(&result.pcb_file)? == initial);

    // A board that an older sync cleared gets them back from the library.
    std::fs::write(
        &result.pcb_file,
        initial.replace(DUPLICATES, "(duplicate_pad_numbers_are_jumpers no)"),
    )?;
    let options = LayoutOptions {
        sync_footprints: true,
        ..Default::default()
    };
    layout_with(temp.path(), "MyBoard", options)?;
    assert!(std::fs::read_to_string(&result.pcb_file)? == initial);
    Ok(())
}

/// A library footprint saved by KiCad 9 carries a SHA-256 checksum, while the board KiCad 10
/// saves carries KiCad 10's own checksum for the same file. Only the payload tells them apart.
#[test]
fn kept_footprint_with_kicad9_checksum_is_not_stale() -> Result<()> {
    let (temp, resolution) = prepare_simple_workspace()?;
    let zen_file = temp.path().join("MyBoard.zen");
    let footprint_file = temp.path().join("eda/BMI270.kicad_mod");
    let source = std::fs::read_to_string(&footprint_file)?;
    std::fs::write(
        &footprint_file,
        embed_step_in_footprint(&source, OLD_STEP, "BMI270.step")?,
    )?;

    let schematic = evaluate_board(&zen_file, resolution.clone())?;
    let mut diagnostics = Diagnostics::default();
    let layout = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?
        .context("initial layout was not generated")?;
    let board = std::fs::read_to_string(&layout.pcb_file)?;

    // Rewrite the library file as KiCad 9 would: a SHA-256 checksum, and the same payload
    // wrapped at another width. Otherwise compressed, the payload holds the same file in
    // different bytes, as another compressor would produce.
    let resave_as_kicad9 = |step: &[u8], recompress: bool| -> Result<()> {
        let embedded = embed_step_in_footprint(&source, step, "BMI270.step")?;
        let checksum = embedded_file_checksum(step);
        let start = embedded.find("(data |").context("missing data")? + "(data |".len();
        let end = start + embedded[start..].find('|').context("unterminated data")?;
        let payload: String = if !recompress {
            embedded[start..end].split_whitespace().collect()
        } else {
            let mut encoder = zstd::Encoder::new(Vec::new(), 3)?;
            encoder.include_checksum(true)?;
            std::io::Write::write_all(&mut encoder, step)?;
            base64::engine::general_purpose::STANDARD.encode(encoder.finish()?)
        };
        let rewrapped = payload
            .as_bytes()
            .chunks(20)
            .map(|line| std::str::from_utf8(line).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        let resaved = format!("{}{rewrapped}{}", &embedded[..start], &embedded[end..]).replace(
            &checksum,
            &hex::encode(<sha2::Sha256 as sha2::Digest>::digest(step)),
        );
        std::fs::write(&footprint_file, resaved)?;
        Ok(())
    };
    let stale = |diagnostics: &Diagnostics| {
        diagnostics
            .diagnostics
            .iter()
            .any(|d| d.body.contains("keeps its board copy"))
    };

    for recompress in [false, true] {
        resave_as_kicad9(OLD_STEP, recompress)?;
        let schematic = evaluate_board(&zen_file, resolution.clone())?;
        let mut diagnostics = Diagnostics::default();
        process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
        assert!(!stale(&diagnostics), "{diagnostics:?}");
        assert_eq!(std::fs::read_to_string(&layout.pcb_file)?, board);
    }

    // A real model change under a KiCad 9 checksum still warns.
    resave_as_kicad9(NEW_STEP, false)?;
    let schematic = evaluate_board(&zen_file, resolution)?;
    let mut diagnostics = Diagnostics::default();
    process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
    assert!(stale(&diagnostics), "{diagnostics:?}");
    Ok(())
}

const OLD_STEP: &[u8] = b"ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('old model'),'2;1');\nENDSEC;\nDATA;\nENDSEC;\nEND-ISO-10303-21;\n";
const NEW_STEP: &[u8] = b"ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('new model'),'2;1');\nENDSEC;\nDATA;\nENDSEC;\nEND-ISO-10303-21;\n";

/// Embed the old model in the fixture footprint, and write a new version of it under another
/// FPID that carries different model data under the same STEP filename.
fn write_footprint_versions(temp: &TempDir) -> Result<()> {
    let footprint_file = temp.path().join("eda/BMI270.kicad_mod");
    let source = std::fs::read_to_string(&footprint_file)?;
    std::fs::write(
        &footprint_file,
        embed_step_in_footprint(&source, OLD_STEP, "BMI270.step")?,
    )?;
    let new_source = source.replace("(xyz -90 0 0)", "(xyz -45 0 0)");
    assert_ne!(
        source, new_source,
        "test fixture model transform was not found"
    );
    std::fs::write(
        temp.path().join("eda/BMI270_v2.kicad_mod"),
        embed_step_in_footprint(&new_source, NEW_STEP, "BMI270.step")?,
    )?;
    Ok(())
}

fn use_new_footprint_version(module_file: &std::path::Path) -> Result<()> {
    let source = std::fs::read_to_string(module_file)?;
    let updated = source.replace("eda/BMI270.kicad_mod", "eda/BMI270_v2.kicad_mod");
    assert_ne!(source, updated, "footprint reference was not found");
    std::fs::write(module_file, updated)?;
    Ok(())
}

#[test]
fn fpid_change_takes_new_embedded_model_without_flag() -> Result<()> {
    let (temp, resolution) = prepare_simple_workspace()?;
    let zen_file = temp.path().join("MyBoard.zen");
    write_footprint_versions(&temp)?;
    let old_checksum = embedded_file_checksum(OLD_STEP);
    let new_checksum = embedded_file_checksum(NEW_STEP);

    let schematic = evaluate_board(&zen_file, resolution.clone())?;
    let mut diagnostics = Diagnostics::default();
    let initial = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?
        .context("initial layout was not generated")?;
    assert!(std::fs::read_to_string(&initial.pcb_file)?.contains(&old_checksum));
    add_test_track(&initial.pcb_file)?;
    process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
    let before = std::fs::read_to_string(&initial.pcb_file)?;
    let before_ic1 = footprint(&before, "IC1")?;
    assert_eq!(tracks(&before).len(), 1);

    use_new_footprint_version(&temp.path().join("BMI270.zen"))?;
    let schematic = evaluate_board(&zen_file, resolution)?;
    let mut diagnostics = Diagnostics::default();
    let updated = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?
        .context("updated layout was not generated")?;

    let board = std::fs::read_to_string(&updated.pcb_file)?;
    assert!(board.contains("BMI270_v2"));
    assert!(board.contains("(xyz -45 0 0)"));
    assert!(!board.contains("(xyz -90 0 0)"));
    assert!(board.contains(&new_checksum));
    assert!(!board.contains(&old_checksum));
    let ic1 = footprint(&board, "IC1")?;
    assert_eq!(placement_state(&ic1), placement_state(&before_ic1));
    assert_eq!(tracks(&board), tracks(&before));
    Ok(())
}

/// The name and contents of the file the model of footprint `reference` shows, which the
/// footprint lists and the board holds.
fn shown_model(board: &str, reference: &str) -> Result<(String, Vec<u8>)> {
    use pcb_sexpr::{Sexpr, find_all_child_lists, find_child_list};
    fn file<'a>(items: &'a [Sexpr], name: &str) -> Option<&'a [Sexpr]> {
        let files = find_child_list(items, "embedded_files")?;
        find_all_child_lists(files, "file")
            .into_iter()
            .find(|file| find_child_list(file, "name").and_then(|n| n[1].as_atom()) == Some(name))
    }
    let root = pcb_sexpr::parse(board)?;
    let top = root.as_list().context("board is not a list")?;
    let placed = find_all_child_lists(top, "footprint")
        .into_iter()
        .find(|items| {
            find_all_child_lists(items, "property")
                .iter()
                .any(|p| p[1].as_atom() == Some("Reference") && p[2].as_atom() == Some(reference))
        })
        .with_context(|| format!("{reference} not found"))?;
    let name = find_child_list(placed, "model")
        .and_then(|model| model[1].as_atom()?.strip_prefix("kicad-embed://"))
        .with_context(|| format!("{reference} shows no embedded model"))?;
    file(placed, name).with_context(|| format!("{reference} does not list {name}"))?;
    let held = file(top, name).with_context(|| format!("the board does not hold {name}"))?;
    let data = find_child_list(held, "data").context("file has no data")?;
    let payload: String = data[1..].iter().filter_map(Sexpr::as_atom).collect();
    let bytes = decode_embedded_payload(payload.trim_matches('|').as_bytes());
    Ok((name.to_string(), bytes.map_err(anyhow::Error::msg)?))
}

/// Syncing `board` again changes nothing, whether or not it replaces footprints.
fn assert_in_sync(schematic: &pcb_sch::Schematic, pcb_file: &std::path::Path) -> Result<()> {
    let board = std::fs::read_to_string(pcb_file)?;
    for sync_footprints in [false, true] {
        let options = LayoutOptions {
            sync_footprints,
            ..Default::default()
        };
        let mut diagnostics = Diagnostics::default();
        process_layout(schematic, options, &mut diagnostics)?;
        assert!(diagnostics.diagnostics.is_empty(), "{diagnostics:?}");
        assert!(
            std::fs::read_to_string(pcb_file)? == board,
            "sync_footprints={sync_footprints} changed a board in sync"
        );
    }
    Ok(())
}

/// Put a second sensor on the board, in its own module so it can change footprint alone.
fn add_second_sensor(temp: &TempDir) -> Result<()> {
    let zen_file = temp.path().join("MyBoard.zen");
    std::fs::copy(
        temp.path().join("BMI270.zen"),
        temp.path().join("BMI270B.zen"),
    )?;
    let board_source = std::fs::read_to_string(&zen_file)?.replace(
        "Layout(",
        "BMI270B = Module(\"BMI270B.zen\")\n\nBMI270B(\n    name=\"BMI270B\",\n    POWER=power,\n    GND=gnd,\n    I2C=i2c,\n)\n\nLayout(",
    );
    std::fs::write(&zen_file, board_source)?;
    Ok(())
}

#[test]
fn footprints_with_different_models_of_one_name_each_keep_their_own() -> Result<()> {
    let (temp, resolution) = prepare_simple_workspace()?;
    let zen_file = temp.path().join("MyBoard.zen");
    write_footprint_versions(&temp)?;
    let one = std::fs::read_to_string(&zen_file)?;
    add_second_sensor(&temp)?;
    let both = std::fs::read_to_string(&zen_file)?;
    // The footprint that sorts last is on the board first, and keeps the name.
    use_new_footprint_version(&temp.path().join("BMI270.zen"))?;
    std::fs::write(&zen_file, one)?;
    let schematic = evaluate_board(&zen_file, resolution.clone())?;
    let mut diagnostics = Diagnostics::default();
    let layout = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?
        .context("layout was not generated")?;
    let first = shown_model(&std::fs::read_to_string(&layout.pcb_file)?, "IC1")?;
    assert_eq!(first, ("BMI270.step".to_string(), NEW_STEP.to_vec()));

    std::fs::write(&zen_file, both)?;
    let schematic = evaluate_board(&zen_file, resolution.clone())?;
    process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
    let board = std::fs::read_to_string(&layout.pcb_file)?;
    assert_eq!(shown_model(&board, "IC1")?, first);
    let (name, model) = shown_model(&board, "IC2")?;
    assert_ne!(name, "BMI270.step");
    assert_eq!(model, OLD_STEP);
    assert_in_sync(&schematic, &layout.pcb_file)?;

    // The same board made in one sync.
    std::fs::remove_file(&layout.pcb_file)?;
    process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
    let board = std::fs::read_to_string(&layout.pcb_file)?;
    assert_eq!(shown_model(&board, "IC1")?.1, NEW_STEP);
    assert_eq!(shown_model(&board, "IC2")?.1, OLD_STEP);
    assert_in_sync(&schematic, &layout.pcb_file)
}

#[test]
fn fpid_change_leaves_model_of_kept_footprint() -> Result<()> {
    let (temp, resolution) = prepare_simple_workspace()?;
    let zen_file = temp.path().join("MyBoard.zen");
    write_footprint_versions(&temp)?;
    add_second_sensor(&temp)?;

    let schematic = evaluate_board(&zen_file, resolution.clone())?;
    let mut diagnostics = Diagnostics::default();
    let layout = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?
        .context("initial layout was not generated")?;
    let before = std::fs::read_to_string(&layout.pcb_file)?;
    let old = shown_model(&before, "IC1")?;
    assert_eq!(shown_model(&before, "IC2")?, old, "one model is held once");

    use_new_footprint_version(&temp.path().join("BMI270B.zen"))?;
    let schematic = evaluate_board(&zen_file, resolution)?;
    process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
    let board = std::fs::read_to_string(&layout.pcb_file)?;
    assert_eq!(shown_model(&board, "IC1")?, old);
    assert_eq!(shown_model(&board, "IC2")?.1, NEW_STEP);
    assert_in_sync(&schematic, &layout.pcb_file)?;

    // A model held under another name is still compared with the library's.
    let footprint_file = temp.path().join("eda/BMI270_v2.kicad_mod");
    let source = std::fs::read_to_string(&footprint_file)?;
    let newer = NEW_STEP.to_ascii_uppercase();
    std::fs::write(
        &footprint_file,
        embed_step_in_footprint(&source, &newer, "BMI270.step")?,
    )?;
    let mut diagnostics = Diagnostics::default();
    process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
    let stale: Vec<_> = diagnostics.diagnostics.iter().map(|d| &d.body).collect();
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert!(
        stale[0].starts_with("IC2 keeps its board copy"),
        "{stale:?}"
    );
    let options = LayoutOptions {
        sync_footprints: true,
        ..Default::default()
    };
    process_layout(&schematic, options, &mut diagnostics)?;
    let board = std::fs::read_to_string(&layout.pcb_file)?;
    assert_eq!(shown_model(&board, "IC1")?, old);
    assert_eq!(shown_model(&board, "IC2")?.1, newer);
    assert_in_sync(&schematic, &layout.pcb_file)
}

#[test]
fn a_model_whose_other_name_is_taken_gets_another() -> Result<()> {
    let (temp, resolution) = prepare_simple_workspace()?;
    let zen_file = temp.path().join("MyBoard.zen");
    write_footprint_versions(&temp)?;
    add_second_sensor(&temp)?;
    use_new_footprint_version(&temp.path().join("BMI270B.zen"))?;
    let schematic = evaluate_board(&zen_file, resolution)?;
    let mut diagnostics = Diagnostics::default();
    let layout = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?
        .context("layout was not generated")?;
    let (taken, _) = shown_model(&std::fs::read_to_string(&layout.pcb_file)?, "IC2")?;

    // IC1 also embeds a third file, under the name that IC2's model got.
    let footprint_file = temp.path().join("eda/BMI270.kicad_mod");
    let source = std::fs::read_to_string(&footprint_file)?;
    let third = embed_step_in_footprint(&source, b"a third file", &taken)?
        .replace("(type model)", "(type other)")
        .replace("kicad-embed://", "");
    std::fs::write(
        &footprint_file,
        embed_step_in_footprint(&third, OLD_STEP, "BMI270.step")?,
    )?;
    std::fs::remove_file(&layout.pcb_file)?;
    process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
    let board = std::fs::read_to_string(&layout.pcb_file)?;
    assert!(board.contains(&embedded_file_checksum(b"a third file")));
    assert_eq!(shown_model(&board, "IC1")?.1, OLD_STEP);
    let (name, model) = shown_model(&board, "IC2")?;
    assert_ne!(name, taken);
    assert_eq!(model, NEW_STEP);
    assert_in_sync(&schematic, &layout.pcb_file)?;

    // The warning for a changed model finds it under that name too.
    let footprint_file = temp.path().join("eda/BMI270_v2.kicad_mod");
    let source = std::fs::read_to_string(&footprint_file)?;
    let newer = NEW_STEP.to_ascii_uppercase();
    std::fs::write(
        &footprint_file,
        embed_step_in_footprint(&source, &newer, "BMI270.step")?,
    )?;
    let mut diagnostics = Diagnostics::default();
    process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
    let stale: Vec<_> = diagnostics.diagnostics.iter().map(|d| &d.body).collect();
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert!(
        stale[0].starts_with("IC2 keeps its board copy"),
        "{stale:?}"
    );
    Ok(())
}

/// Only a model is sure to be referred to by the footprint alone: the netlist can link to a
/// datasheet, and would link to the wrong one.
#[test]
fn different_datasheets_of_one_name_are_refused() -> Result<()> {
    let (temp, resolution) = prepare_simple_workspace()?;
    let zen_file = temp.path().join("MyBoard.zen");
    write_footprint_versions(&temp)?;
    add_second_sensor(&temp)?;
    let schematic = evaluate_board(&zen_file, resolution.clone())?;
    let mut diagnostics = Diagnostics::default();
    for name in ["BMI270", "BMI270_v2"] {
        let file = temp.path().join(format!("eda/{name}.kicad_mod"));
        let source = std::fs::read_to_string(&file)?;
        std::fs::write(file, source.replace("(type model)", "(type datasheet)"))?;
    }
    let layout = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?
        .context("layout was not generated")?;
    let before = std::fs::read_to_string(&layout.pcb_file)?;

    use_new_footprint_version(&temp.path().join("BMI270B.zen"))?;
    let schematic = evaluate_board(&zen_file, resolution)?;
    let error = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)
        .expect_err("two datasheets of one name should be refused");
    assert!(format!("{error:#}").contains("BMI270.step"), "{error:#}");
    assert_eq!(std::fs::read_to_string(&layout.pcb_file)?, before);
    Ok(())
}

/// Add J1, a copy of IC1 that sync does not manage. Without its Path property and KIID path it
/// stays on the board; with its Path property and a different KIID path, sync deletes it.
fn add_unmanaged_copy_of_ic1(
    pcb_file: &std::path::Path,
    keep_path_property: bool,
) -> Result<String> {
    let board = std::fs::read_to_string(pcb_file)?;
    let root = pcb_sexpr::parse(&board)?;
    let ic1 = root
        .as_list()
        .context("board is not a list")?
        .iter()
        .find(|node| {
            node.as_list().is_some_and(|items| {
                items.first().and_then(pcb_sexpr::Sexpr::as_sym) == Some("footprint")
                    && board[node.span.start..node.span.end].contains("\"IC1\"")
            })
        })
        .context("IC1 not found")?;
    let mut patches = pcb_sexpr::PatchSet::default();
    for item in ic1.as_list().context("IC1 is not a list")? {
        let Some(list) = item.as_list() else { continue };
        let tag = list.first().and_then(pcb_sexpr::Sexpr::as_sym);
        let span = pcb_sexpr::Span::new(
            item.span.start - ic1.span.start,
            item.span.end - ic1.span.start,
        );
        if tag == Some("path") {
            let replacement = if keep_path_property {
                "(path \"/00000000-0000-0000-0000-000000000001\")"
            } else {
                ""
            };
            patches.replace_raw(span, replacement.to_string());
        } else if !keep_path_property
            && tag == Some("property")
            && list.get(1).and_then(pcb_sexpr::Sexpr::as_atom) == Some("Path")
        {
            patches.replace_raw(span, String::new());
        }
    }
    let mut copy = Vec::new();
    patches.write_to(&board[ic1.span.start..ic1.span.end], &mut copy)?;
    let copy = String::from_utf8(copy)?.replace("\"IC1\"", "\"J1\"");
    let end = board
        .rfind(')')
        .context("missing board closing parenthesis")?;
    let mut board = board;
    board.insert_str(end, &format!("\t{copy}\n"));
    std::fs::write(pcb_file, &board)?;
    Ok(board)
}

#[test]
fn fpid_change_leaves_models_of_unmanaged_footprints_that_stay() -> Result<()> {
    for keep_path_property in [false, true] {
        let (temp, resolution) = prepare_simple_workspace()?;
        let zen_file = temp.path().join("MyBoard.zen");
        write_footprint_versions(&temp)?;

        let schematic = evaluate_board(&zen_file, resolution.clone())?;
        let mut diagnostics = Diagnostics::default();
        let initial = process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?
            .context("initial layout was not generated")?;
        let board = add_unmanaged_copy_of_ic1(&initial.pcb_file, keep_path_property)?;

        use_new_footprint_version(&temp.path().join("BMI270.zen"))?;
        let schematic = evaluate_board(&zen_file, resolution)?;
        let mut diagnostics = Diagnostics::default();
        process_layout(&schematic, LayoutOptions::default(), &mut diagnostics)?;
        let synced = std::fs::read_to_string(&initial.pcb_file)?;
        assert_eq!(shown_model(&synced, "IC1")?.1, NEW_STEP);
        if keep_path_property {
            // Sync deletes the copy, so nothing keeps the old model.
            assert!(!synced.contains("\"J1\""));
            assert!(!synced.contains(&embedded_file_checksum(OLD_STEP)));
        } else {
            assert_eq!(shown_model(&synced, "J1")?, shown_model(&board, "J1")?);
        }
    }
    Ok(())
}
