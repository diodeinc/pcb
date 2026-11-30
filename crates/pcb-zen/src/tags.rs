//! Unified tag and version parsing/creation utilities (`{path}/v{version}`).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use path_slash::PathExt;
use semver::Version;

use crate::cache_index::ensure_source_repo;
use crate::git;

/// Parse a version string, with or without 'v' prefix.
pub fn parse_version(s: &str) -> Option<Version> {
    Version::parse(s.trim_prefix('v')).ok()
}

/// Parse a tag like `path/to/pkg/v1.2.3` into `(package_path, Version)`.
pub fn parse_tag(tag: &str) -> Option<(String, Version)> {
    let (pkg_path, version_str) = tag.rsplit_once('/')?;
    Some((pkg_path.to_string(), parse_version(version_str)?))
}

/// Parse a root package tag like `v1.2.3` (no slashes).
pub fn parse_root_tag(tag: &str) -> Option<Version> {
    (!tag.contains('/')).then(|| parse_version(tag)).flatten()
}

/// Compute the git tag prefix (ending with `v`) for a package.
pub fn compute_tag_prefix(rel_path: Option<&Path>, ws_path: Option<&str>) -> String {
    let rel_str = rel_path
        .map(|p| p.to_slash_lossy().into_owned())
        .unwrap_or_default();
    match (ws_path, rel_str.is_empty()) {
        (Some(p), true) => format!("{p}/v"),
        (Some(p), false) => format!("{p}/{rel_str}/v"),
        (None, true) => "v".to_string(),
        (None, false) => format!("{rel_str}/v"),
    }
}

pub fn build_tag_name(prefix: &str, version: &Version) -> String {
    format!("{prefix}{version}")
}

pub fn find_latest_version(tags: &[String], prefix: &str) -> Option<Version> {
    tags.iter()
        .filter_map(|tag| parse_version(tag.strip_prefix(prefix)?))
        .max()
}

pub fn find_latest_tag(tags: &[String], prefix: &str) -> Option<String> {
    tags.iter()
        .filter_map(|tag| Some((tag.clone(), parse_version(tag.strip_prefix(prefix)?)?)))
        .max_by(|a, b| a.1.cmp(&b.1))
        .map(|(tag, _)| tag)
}

/// Get all available versions for packages in a repository, sorted descending.
pub fn get_all_versions_for_repo(repo_url: &str) -> Result<BTreeMap<String, Vec<Version>>> {
    let source_dir = ensure_source_repo(repo_url)?;
    let mut packages: BTreeMap<String, Vec<Version>> = BTreeMap::new();
    for tag in git::list_all_tags(&source_dir)? {
        if let Some((pkg_path, version)) = parse_tag(&tag) {
            packages.entry(pkg_path).or_default().push(version);
        } else if let Some(version) = parse_root_tag(&tag) {
            packages.entry(String::new()).or_default().push(version);
        }
    }
    for versions in packages.values_mut() {
        versions.sort_by(|a, b| b.cmp(a));
    }
    Ok(packages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_version() {
        assert_eq!(parse_version("1.2.3"), Some(Version::new(1, 2, 3)));
        assert_eq!(parse_version("v1.2.3"), Some(Version::new(1, 2, 3)));
        assert_eq!(parse_version("0.1.0"), Some(Version::new(0, 1, 0)));
        assert_eq!(parse_version("v0.1.0"), Some(Version::new(0, 1, 0)));
        assert_eq!(parse_version("invalid"), None);
        assert_eq!(parse_version("vv1.0.0"), None);
    }

    #[test]
    fn test_parse_tag() {
        let (path, ver) = parse_tag("components/LED/v1.2.3").unwrap();
        assert_eq!(path, "components/LED");
        assert_eq!(ver, Version::new(1, 2, 3));

        let (path, ver) = parse_tag("foo/1.0.0").unwrap();
        assert_eq!(path, "foo");
        assert_eq!(ver, Version::new(1, 0, 0));

        assert!(parse_tag("v1.2.3").is_none()); // No path component
        assert!(parse_tag("invalid").is_none());
    }

    #[test]
    fn test_parse_root_tag() {
        assert_eq!(parse_root_tag("v1.2.3"), Some(Version::new(1, 2, 3)));
        assert_eq!(parse_root_tag("1.2.3"), Some(Version::new(1, 2, 3)));
        assert_eq!(parse_root_tag("path/v1.2.3"), None); // Has path
        assert_eq!(parse_root_tag("invalid"), None);
    }

    #[test]
    fn test_compute_tag_prefix() {
        assert_eq!(compute_tag_prefix(None, None), "v");
        assert_eq!(compute_tag_prefix(Some(Path::new("foo")), None), "foo/v");
        assert_eq!(compute_tag_prefix(None, Some("pkg")), "pkg/v");
        assert_eq!(
            compute_tag_prefix(Some(Path::new("foo/bar")), Some("pkg")),
            "pkg/foo/bar/v"
        );
    }

    #[test]
    fn test_build_tag_name() {
        assert_eq!(
            build_tag_name("foo/v", &Version::new(1, 2, 3)),
            "foo/v1.2.3"
        );
        assert_eq!(build_tag_name("v", &Version::new(0, 1, 0)), "v0.1.0");
    }

    #[test]
    fn test_find_latest_version() {
        let tags = vec![
            "foo/v1.0.0".to_string(),
            "foo/v1.2.0".to_string(),
            "foo/v1.1.0".to_string(),
            "bar/v2.0.0".to_string(),
        ];
        assert_eq!(
            find_latest_version(&tags, "foo/v"),
            Some(Version::new(1, 2, 0))
        );
        assert_eq!(
            find_latest_version(&tags, "bar/v"),
            Some(Version::new(2, 0, 0))
        );
        assert_eq!(find_latest_version(&tags, "baz/v"), None);
    }

    #[test]
    fn test_find_latest_tag() {
        let tags = vec![
            "foo/v1.0.0".to_string(),
            "foo/v1.2.0".to_string(),
            "foo/v1.1.0".to_string(),
        ];
        assert_eq!(
            find_latest_tag(&tags, "foo/v"),
            Some("foo/v1.2.0".to_string())
        );
    }

    #[test]
    fn test_semver_family() {
        use pcb_zen_core::resolution::semver_family;
        assert_eq!(semver_family(&Version::new(0, 1, 0)), "v0.1");
        assert_eq!(semver_family(&Version::new(0, 2, 5)), "v0.2");
        assert_eq!(semver_family(&Version::new(1, 0, 0)), "v1");
        assert_eq!(semver_family(&Version::new(2, 5, 3)), "v2");
    }
}
