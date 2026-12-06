use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::{git, tags};
use anyhow::{Context, Result, bail};
use pcb_zen_core::config::DependencySpec;
use pcb_zen_core::initial_package_version;
use semver::Version;

#[derive(Default)]
pub struct SpecVersionResolver {
    source_repos: BTreeMap<String, PathBuf>,
    base_versions: BTreeMap<String, BTreeMap<String, Version>>,
}

impl SpecVersionResolver {
    pub(crate) fn resolve_spec(
        &mut self,
        module_path: &str,
        spec: &DependencySpec,
    ) -> Result<Version> {
        match spec {
            DependencySpec::Version(v) => parse_version_string(v),
            DependencySpec::Detailed(d) => {
                if let Some(v) = &d.version {
                    parse_version_string(v)
                } else if let Some(sel) = d.rev.as_deref().or(d.branch.as_deref()) {
                    self.resolve_ref_or_branch(module_path, sel)
                } else if d.path.is_some() {
                    bail!(
                        "Path dependency in remote MVS state is not supported yet for {module_path}"
                    )
                } else {
                    bail!("Dependency has no version, rev, or branch for {module_path}")
                }
            }
        }
    }

    pub fn resolve_ref_or_branch(&mut self, module_path: &str, selector: &str) -> Result<Version> {
        self.generate_pseudo_version(module_path, selector)
            .or_else(|rev_err| {
                let commit =
                    git::resolve_branch_head(module_path, selector).map_err(|branch_err| {
                        anyhow::anyhow!(
                            "Failed to resolve '{selector}' as a rev or branch for {module_path}: {rev_err}; {branch_err}"
                        )
                    })?;
                self.generate_pseudo_version(module_path, &commit)
            })
    }

    fn generate_pseudo_version(&mut self, module_path: &str, commit: &str) -> Result<Version> {
        let (repo_url, subpath) = git::split_repo_and_subpath(module_path)?;
        let source_dir = if let Some(p) = self.source_repos.get(&repo_url) {
            p.clone()
        } else {
            let p = crate::cache_index::ensure_source_repo(&repo_url)?;
            self.source_repos.insert(repo_url.clone(), p.clone());
            p
        };
        let commit_full = git::rev_parse(&source_dir, commit).with_context(|| {
            format!(
                "Failed to resolve rev '{}' in {repo_url}",
                &commit[..commit.len().min(12)]
            )
        })?;
        let timestamp = git::show_commit_timestamp(&source_dir, &commit_full)
            .with_context(|| format!("Failed to read timestamp for {commit_full}"))?;
        let versions = self.base_versions.entry(repo_url).or_insert_with(|| {
            let mut map = BTreeMap::<String, Version>::new();
            for tag in git::list_all_tags(&source_dir).unwrap_or_default() {
                if let Some((pkg_path, version)) = tags::parse_tag(&tag) {
                    map.entry(pkg_path)
                        .and_modify(|cur| *cur = cur.clone().max(version.clone()))
                        .or_insert(version);
                }
            }
            map
        });
        let base = versions
            .get(&subpath)
            .cloned()
            .unwrap_or_else(initial_package_version);
        let dt = jiff::Timestamp::from_second(timestamp)?;
        let pseudo = format!(
            "{}.{}.{}-0.{}-{commit_full}",
            base.major,
            base.minor,
            base.patch + 1,
            dt.strftime("%Y%m%d%H%M%S"),
        );
        Version::parse(&pseudo)
            .map_err(|e| anyhow::anyhow!("Failed to parse pseudo-version {pseudo}: {e}"))
    }
}

pub(crate) fn parse_version_string(raw: &str) -> Result<Version> {
    pcb_zen_core::parse_relaxed_version(raw)
        .with_context(|| format!("Invalid version string '{raw}'"))
}
