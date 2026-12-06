use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ariadne::{Label, Report, ReportKind, Source};
use serde::{Deserialize, Serialize};

use crate::FileProvider;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PcbToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board: Option<Board>,
    #[serde(default, skip_serializing_if = "DependencyTable::is_empty")]
    pub dependencies: DependencyTable,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub patch: BTreeMap<String, PatchSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<ManifestPart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<AccessConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyTable {
    #[serde(flatten)]
    pub direct: BTreeMap<String, DependencySpec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub indirect: BTreeMap<String, DependencySpec>,
}

impl DependencyTable {
    pub fn is_empty(&self) -> bool {
        self.direct.is_empty() && self.indirect.is_empty()
    }
}

/// Parse a `pcb-version` string into `(major, minor)`.
pub fn parse_pcb_version(s: &str) -> Option<(u32, u32)> {
    let (major, minor) = s.split_once('.')?;
    (!minor.contains('.'))
        .then(|| Some((major.parse().ok()?, minor.parse().ok()?)))
        .flatten()
}

/// Format the running pcb binary version as `major.minor`.
pub fn pcb_version_from_cargo() -> String {
    let mut parts = env!("CARGO_PKG_VERSION").split('.');
    format!(
        "{}.{}",
        parts.next().expect("CARGO_PKG_VERSION major"),
        parts.next().expect("CARGO_PKG_VERSION minor"),
    )
}

/// Whether `current` is older than `required`, comparing `major.minor`.
pub fn pcb_version_is_older(current: &str, required: &str) -> Option<bool> {
    Some(parse_pcb_version(current)? < parse_pcb_version(required)?)
}

impl PcbToml {
    fn finish_parse(mut self) -> Result<Self> {
        self.dependencies
            .direct
            .retain(|path, _| !crate::is_kicad_library_package(path));
        self.dependencies
            .indirect
            .retain(|key, _| !crate::is_kicad_library_dependency_key(key));
        if let Some(version) = self
            .workspace
            .as_ref()
            .and_then(|w| w.pcb_version.as_deref())
            && parse_pcb_version(version).is_none()
        {
            anyhow::bail!(
                "invalid `pcb-version`: expected \"major.minor\" like \"0.4\", got \"{version}\""
            );
        }
        if self.patch.contains_key(crate::STDLIB_MODULE_PATH) {
            anyhow::bail!(
                "[patch] stdlib is no longer supported; remove it from pcb.toml to use the toolchain stdlib"
            );
        }
        Ok(self)
    }

    pub fn canonicalize_package_references(&mut self) -> Result<()> {
        canonicalize_map_keys(&mut self.dependencies.direct, "direct dependency")?;
        canonicalize_map_keys(&mut self.dependencies.indirect, "indirect dependency")?;
        canonicalize_map_keys(&mut self.patch, "patch")?;
        if let Some(workspace) = &mut self.workspace {
            if let Some(repo) = &mut workspace.repository {
                *repo = crate::package_url::canonicalize_package_reference(repo).into_owned();
            }
            for pattern in &mut workspace.vendor {
                *pattern = crate::package_url::canonicalize_package_reference(pattern).into_owned();
            }
        }
        Ok(())
    }

    pub fn parse(content: &str) -> Result<Self> {
        toml::from_str::<Self>(content)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .finish_parse()
    }

    pub fn from_file(file_provider: &dyn FileProvider, path: &Path) -> Result<Self> {
        let content = file_provider
            .read_file(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        Self::parse_with_path(&content, path)
    }

    pub fn from_path(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        Self::parse_with_path(&content, path)
    }

    pub fn parse_with_path(content: &str, path: &Path) -> Result<Self> {
        let parsed: Self = toml::from_str(content).map_err(|e| {
            let Some(span) = e.span() else {
                return anyhow::anyhow!("failed to parse {}: {e}", path.display());
            };
            let path_str = path.display().to_string();
            let mut buf = Vec::new();
            let _ = Report::<(&str, std::ops::Range<usize>)>::build(
                ReportKind::Error,
                (path_str.as_str(), span.clone()),
            )
            .with_message(format!("failed to parse {}", path.display()))
            .with_label(
                Label::new((path_str.as_str(), span))
                    .with_message(e.message())
                    .with_color(ariadne::Color::Red),
            )
            .finish()
            .write((path_str.as_str(), Source::from(content)), &mut buf);
            anyhow::anyhow!("{}", String::from_utf8_lossy(&buf).trim())
        })?;
        parsed
            .finish_parse()
            .map_err(|e| anyhow::anyhow!("failed to parse {}: {e}", path.display()))
    }

    pub fn from_zen_content(zen_content: &str) -> Option<Result<Self>> {
        extract_inline_manifest(zen_content).map(|toml| Self::parse(&toml))
    }

    pub fn is_workspace(&self) -> bool {
        self.workspace.is_some()
    }

    pub fn is_board(&self) -> bool {
        self.board.is_some()
    }
}

fn canonicalize_map_keys<T: PartialEq>(map: &mut BTreeMap<String, T>, label: &str) -> Result<()> {
    let mut canonical = BTreeMap::new();
    for (raw_key, value) in std::mem::take(map) {
        let key = crate::package_url::canonicalize_package_reference(&raw_key).into_owned();
        if let Some(existing) = canonical.get(&key) {
            if existing != &value {
                anyhow::bail!(
                    "conflicting {label} entries map to the canonical package path '{key}'"
                );
            }
            continue;
        }
        canonical.insert(key, value);
    }
    *map = canonical;
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "pcb-version")]
    pub pcb_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing, deserialize_with = "ignore")]
    pub bom: (),
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_board: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vendor: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preferred: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

fn ignore<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| ())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessConfig {
    #[serde(default)]
    pub allow: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

pub type BoardConfig = Board;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DependencySpec {
    Version(String),
    Detailed(DependencyDetail),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestPart {
    pub mpn: String,
    pub symbol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_name: Option<String>,
    pub manufacturer: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qualifications: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datasheet: Option<String>,
}

/// Extract leading `# ```pcb ... # ``` ` inline manifest from `.zen` content.
pub fn extract_inline_manifest(zen_content: &str) -> Option<String> {
    let mut in_block = false;
    let mut toml_lines = Vec::new();

    for line in zen_content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(after_hash) = trimmed.strip_prefix('#') else {
            break;
        };
        if !in_block {
            if after_hash.trim() == "```pcb" {
                in_block = true;
            }
        } else if after_hash.trim() == "```" {
            return Some(toml_lines.join("\n"));
        } else {
            toml_lines.push(after_hash.strip_prefix(' ').unwrap_or(after_hash));
        }
    }
    None
}

/// Find workspace root walking up from `start` (prefers explicit `[workspace]`, else first `pcb.toml`).
pub fn find_workspace_root(file_provider: &dyn FileProvider, start: &Path) -> Result<PathBuf> {
    let start = start
        .ancestors()
        .find(|p| {
            p.parent().and_then(Path::file_name) == Some(".pcb".as_ref())
                && file_provider.is_symlink(p)
        })
        .and_then(|link| link.parent()?.parent())
        .unwrap_or(start);
    let abs_start = file_provider
        .canonicalize(start)
        .unwrap_or_else(|_| start.to_path_buf());
    let start_dir = if file_provider.is_directory(&abs_start) {
        abs_start
    } else {
        abs_start.parent().unwrap_or(&abs_start).to_path_buf()
    };

    let mut first_toml = None;
    let mut explicit_ws = None;
    for dir in start_dir.ancestors() {
        let pcb_toml = dir.join("pcb.toml");
        if !file_provider.exists(&pcb_toml) {
            continue;
        }
        let config = PcbToml::from_file(file_provider, &pcb_toml).map_err(|error| {
            crate::workspace::DiscoveryError {
                path: pcb_toml,
                error: format!("{error:#}"),
            }
        })?;
        first_toml.get_or_insert_with(|| dir.to_path_buf());
        if config.is_workspace() && explicit_ws.is_none() {
            explicit_ws = Some(dir.to_path_buf());
        }
    }
    Ok(explicit_ws.or(first_toml).unwrap_or(start_dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_rejects_legacy_module_section() {
        let err = PcbToml::parse(
            r#"
[module]
name = "legacy"
"#,
        )
        .expect_err("legacy [module] should not parse");

        assert!(err.to_string().contains("unknown field `module`"));
    }

    #[test]
    fn test_parse_rejects_legacy_packages_section() {
        let err = PcbToml::parse(
            r#"
[packages]
registry = "code.diode.computer/diode/registry"
"#,
        )
        .expect_err("legacy [packages] should not parse");

        assert!(err.to_string().contains("unknown field `packages`"));
    }

    #[test]
    fn test_parse_rejects_legacy_assets_section() {
        let err = PcbToml::parse(
            r#"
[assets]
"github.com/example/assets" = "1.0.0"
"#,
        )
        .expect_err("legacy [assets] should not parse");

        assert!(err.to_string().contains("unknown field `assets`"));
    }

    #[test]
    fn test_parse_rejects_legacy_workspace_resolver() {
        let err = PcbToml::parse(
            r#"
[workspace]
resolver = "2"
"#,
        )
        .expect_err("legacy workspace resolver should not parse");

        assert!(err.to_string().contains("unknown field `resolver`"));
    }

    #[test]
    fn test_parse_rejects_workspace_members() {
        let err = PcbToml::parse(
            r#"
[workspace]
members = ["boards/*"]
"#,
        )
        .expect_err("workspace.members should not parse");

        assert!(err.to_string().contains("unknown field `members`"));
    }

    #[test]
    fn test_obsolete_workspace_bom_is_ignored() {
        let config = PcbToml::parse("[workspace.bom]\nstrict = false\n").unwrap();

        assert!(!toml::to_string(&config).unwrap().contains("bom"));
    }

    #[test]
    fn test_parse_v2_package() {
        let content = r#"
[workspace]
pcb-version = "0.4"

[board]
name = "WV0002"
path = "WV0002.zen"
description = "Power Regulator Board"
"#;

        let config = PcbToml::parse(content).unwrap();

        let workspace = config.workspace.as_ref().unwrap();
        assert_eq!(workspace.pcb_version.as_deref(), Some("0.4"));

        let board = config.board.as_ref().unwrap();
        assert_eq!(board.name, "WV0002");
        assert_eq!(board.path, Some("WV0002.zen".to_string()));
        assert_eq!(board.description, "Power Regulator Board");
    }

    #[test]
    fn test_parse_v2_workspace() {
        let content = r#"
[workspace]
pcb-version = "0.4"

[access]
allow = ["*@weaverobots.com"]
"#;

        let config = PcbToml::parse(content).unwrap();
        assert!(config.is_workspace());

        let workspace = config.workspace.as_ref().unwrap();
        assert_eq!(workspace.pcb_version.as_deref(), Some("0.4"));

        let access = config.access.as_ref().unwrap();
        assert_eq!(access.allow, vec!["*@weaverobots.com"]);
    }

    #[test]
    fn test_parse_v2_dependencies() {
        let content = r#"
[workspace]
pcb-version = "0.4"

[board]
name = "Test"
path = "test.zen"

[dependencies]
"github.com/diodeinc/stdlib" = "0.3.2"
"code.diode.computer/diode/registry/reference/ti/tps54331" = { version = "^1.0.0" }
"github.com/user/custom" = { branch = "main" }
"github.com/user/local" = { path = "../local" }
"#;

        let config = PcbToml::parse(content).unwrap();
        assert_eq!(config.dependencies.direct.len(), 4);

        // Test simple version string
        match config
            .dependencies
            .direct
            .get("github.com/diodeinc/stdlib")
            .unwrap()
        {
            DependencySpec::Version(v) => assert_eq!(v, "0.3.2"),
            _ => panic!("Expected Version variant"),
        }

        // Test detailed spec with version
        match config
            .dependencies
            .direct
            .get("code.diode.computer/diode/registry/reference/ti/tps54331")
            .unwrap()
        {
            DependencySpec::Detailed(d) => {
                assert_eq!(d.version, Some("^1.0.0".to_string()));
            }
            _ => panic!("Expected Detailed variant"),
        }

        // Test branch spec
        match config
            .dependencies
            .direct
            .get("github.com/user/custom")
            .unwrap()
        {
            DependencySpec::Detailed(d) => {
                assert_eq!(d.branch, Some("main".to_string()));
            }
            _ => panic!("Expected Detailed variant"),
        }
    }

    #[test]
    fn test_parse_indirect_dependencies() {
        let content = r#"
[dependencies]
"github.com/example/direct" = "1.2.3"

[dependencies.indirect]
"github.com/example/indirect@0.8" = "4.5.6"
"github.com/example/other@1" = "7.8.9"
"#;

        let config = PcbToml::parse(content).unwrap();
        assert_eq!(config.dependencies.direct.len(), 1);
        assert_eq!(config.dependencies.indirect.len(), 2);
        match config
            .dependencies
            .indirect
            .get("github.com/example/indirect@0.8")
        {
            Some(DependencySpec::Version(v)) => assert_eq!(v, "4.5.6"),
            other => panic!("expected Version variant, got {other:?}"),
        }
    }

    #[test]
    fn test_serialize_indirect_dependencies_as_nested_table() {
        let config = PcbToml {
            dependencies: DependencyTable {
                direct: BTreeMap::from([(
                    "github.com/example/direct".to_string(),
                    DependencySpec::Version("1.2.3".to_string()),
                )]),
                indirect: BTreeMap::from([(
                    "github.com/example/indirect@0.8".to_string(),
                    DependencySpec::Version("4.5.6".to_string()),
                )]),
            },
            ..PcbToml::default()
        };

        let toml = toml::to_string_pretty(&config).unwrap();
        assert!(toml.contains("[dependencies]"));
        assert!(toml.contains("[dependencies.indirect]"));
        assert!(toml.contains("\"github.com/example/indirect@0.8\" = \"4.5.6\""));
    }

    #[test]
    fn test_parse_v2_patch() {
        let content = r#"
[workspace]
pcb-version = "0.4"

[board]
name = "Test"
path = "test.zen"

[patch]
"github.com/diodeinc/stdlib" = { path = "../stdlib" }
"#;

        let config = PcbToml::parse(content).unwrap();
        assert_eq!(config.patch.len(), 1);

        let patch = config.patch.get("github.com/diodeinc/stdlib").unwrap();
        assert_eq!(patch.path.as_deref(), Some("../stdlib"));
    }

    #[test]
    fn test_workspace_no_pcb_version_parses() {
        let content = r#"
[workspace]

[board]
name = "TestBoard"
"#;

        let config = PcbToml::parse(content).unwrap();
        assert_eq!(
            config
                .workspace
                .as_ref()
                .and_then(|w| w.pcb_version.as_deref()),
            None
        );
    }

    #[test]
    fn test_workspace_old_pcb_version_parses() {
        let content = r#"
[workspace]
pcb-version = "0.2"

[board]
name = "TestBoard"
"#;

        let config = PcbToml::parse(content).unwrap();
        assert_eq!(
            config
                .workspace
                .as_ref()
                .and_then(|w| w.pcb_version.as_deref()),
            Some("0.2")
        );
    }

    #[test]
    fn test_parse_rejects_patch_pcb_version() {
        let err = PcbToml::parse(
            r#"
[workspace]
pcb-version = "0.4.1"
"#,
        )
        .expect_err("expected patch pcb-version to be rejected at parse time");

        assert!(err.to_string().contains("expected \"major.minor\""));
    }

    #[test]
    fn test_empty_manifest_parses() {
        let config = PcbToml::parse("").unwrap();
        assert!(config.workspace.is_none());
        assert!(config.board.is_none());
    }

    #[test]
    fn test_extract_inline_manifest_basic() {
        let zen_content = r#"#!/usr/bin/env pcb build
#
# ```pcb
# [workspace]
# pcb-version = "0.4"
#
# [dependencies]
# ```

load("@stdlib/units.zen", "Voltage")
"#;

        let result = extract_inline_manifest(zen_content);
        assert!(result.is_some());
        let toml = result.unwrap();
        assert!(toml.contains("[workspace]"));
        assert!(toml.contains("pcb-version = \"0.4\""));
        assert!(toml.contains("[dependencies]"));
    }

    #[test]
    fn test_extract_inline_manifest_no_shebang() {
        let zen_content = r#"# ```pcb
# [workspace]
# pcb-version = "0.4"
# ```

load("foo.zen", "Bar")
"#;

        let result = extract_inline_manifest(zen_content);
        assert!(result.is_some());
    }

    #[test]
    fn test_extract_inline_manifest_missing() {
        let zen_content = r#"# Just a regular comment
load("foo.zen", "Bar")
"#;

        let result = extract_inline_manifest(zen_content);
        assert!(result.is_none());
    }

    #[test]
    fn test_extract_inline_manifest_unclosed() {
        let zen_content = r#"# ```pcb
# [workspace]
# pcb-version = "0.4"
# Missing closing marker

load("foo.zen", "Bar")
"#;

        let result = extract_inline_manifest(zen_content);
        // Unclosed block should return None
        assert!(result.is_none());
    }

    #[test]
    fn test_from_zen_content() {
        let zen_content = r#"# ```pcb
# [workspace]
# pcb-version = "0.4"
# ```

load("foo.zen", "Bar")
"#;

        let result = PcbToml::from_zen_content(zen_content);
        assert!(result.is_some());
        let config = result.unwrap().unwrap();
        assert!(config.workspace.is_some());
    }

    #[test]
    fn test_from_zen_content_rejects_legacy_packages() {
        let zen_content = r#"# ```pcb
# [packages]
# stdlib = "@github/diodeinc/stdlib:v0.3.2"
# ```

load("@stdlib/foo.zen", "Bar")
"#;

        let result = PcbToml::from_zen_content(zen_content);
        assert!(result.is_some());
        let err = result
            .unwrap()
            .expect_err("legacy [packages] should not parse");
        assert!(err.to_string().contains("unknown field `packages`"));
    }

    #[test]
    #[cfg(all(unix, feature = "native"))]
    fn find_workspace_root_keeps_pcb_links_in_their_workspace() -> Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let workspace = root.join("board");
        let toolchain = root.join("toolchain");
        let home_cache = root.join("home/.pcb/cache/pkg");
        let staged = workspace.join(".pcb/releases/v1");
        for (package, manifest) in [
            (&workspace, "[workspace]\n"),
            (&toolchain, "[workspace]\n"),
            (&toolchain.join("std"), ""),
            (&home_cache, ""),
            (&staged, "[workspace]\n"),
        ] {
            std::fs::create_dir_all(package)?;
            std::fs::write(package.join("pcb.toml"), manifest)?;
        }
        std::fs::write(toolchain.join("std/interfaces.zen"), "")?;
        std::fs::write(home_cache.join("part.zen"), "")?;
        symlink(toolchain.join("std"), workspace.join(".pcb/stdlib"))?;
        symlink(root.join("home/.pcb/cache"), workspace.join(".pcb/cache"))?;

        let provider = crate::DefaultFileProvider::new();
        let find = |path: &str| find_workspace_root(&provider, &root.join(path));
        assert_eq!(find("board/.pcb/stdlib/interfaces.zen")?, workspace);
        assert_eq!(find("board/.pcb/cache/pkg/part.zen")?, workspace);
        // Only links in `.pcb` belong to the workspace around it.
        assert_eq!(find("home/.pcb/cache/pkg/part.zen")?, home_cache);
        assert_eq!(find("toolchain/std/interfaces.zen")?, toolchain);
        assert_eq!(find("board/.pcb/releases/v1/board.zen")?, staged);
        Ok(())
    }
}
