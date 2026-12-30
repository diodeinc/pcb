use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{LazyLock, Mutex};

use anyhow::{Context, bail};
use jiff::{
    Timestamp,
    tz::{Offset, TimeZone},
};
use tar::Archive;
use tempfile::Builder;
use url::Url;

const DIODEHUB_CREDENTIAL_CACHE_TIMEOUT_SECONDS: u64 = 55 * 60;
const DEFAULT_DIODEHUB_HOST: &str = "code.diode.computer";
const LEGACY_DIODEHUB_CREDENTIAL_HELPER: &str = "!pcb auth git";
const DIODEHUB_CREDENTIAL_HELPER_CONFIG: &str = "credential.https://code.diode.computer.helper";
const DIODEHUB_CREDENTIAL_USE_HTTP_PATH_CONFIG: &str =
    "credential.https://code.diode.computer.useHttpPath";
const PCB_GIT_CONFIG_INCLUDE: &str = "include.path";
const GIT_CONFIG_NOT_FOUND: i32 = 5;

static KNOWN_REPOS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

#[derive(Debug, Clone)]
pub struct TagMetadata {
    pub timestamp: String,
}

/// A tag, the object it names and the commit that object peels to.
#[derive(Debug, Clone)]
pub struct Tag {
    pub name: String,
    pub object: String,
    pub commit: String,
}

fn git_global() -> Command {
    Command::new("git")
}

fn git(repo_root: &Path) -> Command {
    let mut cmd = git_global();
    cmd.arg("-C").arg(repo_root);
    cmd
}

fn git_global_network(interactive: bool) -> anyhow::Result<Command> {
    let mut cmd = git_global();
    add_default_diodehub_https_auth_config(&mut cmd, &credential_cache_socket()?)?;
    if !interactive {
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never");
    }
    Ok(cmd)
}

fn git_network(repo_root: &Path) -> anyhow::Result<Command> {
    let mut cmd = git_global_network(false)?;
    cmd.arg("-C").arg(repo_root);
    Ok(cmd)
}

fn pcb_config_dir() -> anyhow::Result<PathBuf> {
    let dir = match std::env::var("PCB_CONFIG_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => dirs::home_dir()
            .context("Failed to get home directory")?
            .join(".pcb"),
    };
    Ok(if dir.is_absolute() {
        dir
    } else {
        std::env::current_dir()
            .context("Failed to resolve PCB config directory")?
            .join(dir)
    })
}

fn credential_cache_socket() -> anyhow::Result<PathBuf> {
    Ok(pcb_config_dir()?
        .join("git-credential-cache")
        .join("socket"))
}

fn credential_cache_helper(socket: &Path) -> anyhow::Result<String> {
    let socket = socket
        .to_str()
        .context("PCB config directory is not valid UTF-8")?;
    Ok(format!(
        "cache --timeout={DIODEHUB_CREDENTIAL_CACHE_TIMEOUT_SECONDS} --socket={}",
        shell_quote(socket)
    ))
}

fn diodehub_credential_helper(host: &str) -> String {
    format!("!pcb auth git --host={}", shell_quote(host))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// Preserve automatic authentication for existing Commercial users.
fn add_default_diodehub_https_auth_config(
    cmd: &mut Command,
    cache_socket: &Path,
) -> anyhow::Result<()> {
    let cache = credential_cache_helper(cache_socket)?;
    let helper = diodehub_credential_helper(DEFAULT_DIODEHUB_HOST);
    for (k, v) in [
        (DIODEHUB_CREDENTIAL_HELPER_CONFIG, ""),
        (DIODEHUB_CREDENTIAL_HELPER_CONFIG, cache.as_str()),
        (DIODEHUB_CREDENTIAL_HELPER_CONFIG, helper.as_str()),
        (DIODEHUB_CREDENTIAL_USE_HTTP_PATH_CONFIG, "true"),
    ] {
        cmd.arg("-c").arg(format!("{k}={v}"));
    }
    Ok(())
}

fn check_output(out: Output) -> anyhow::Result<Output> {
    if out.status.success() {
        Ok(out)
    } else {
        bail!(
            "git command failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
    }
}

fn run_silent(mut cmd: Command) -> anyhow::Result<()> {
    check_output(cmd.output()?).map(drop)
}

fn run_stdout(mut cmd: Command) -> anyhow::Result<String> {
    let out = check_output(cmd.output()?)?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run_stdout_opt(cmd: Command) -> Option<String> {
    run_stdout(cmd).ok().filter(|s| !s.is_empty())
}

fn run_lines(cmd: Command) -> Vec<String> {
    run_stdout_opt(cmd)
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn run_with_input(mut cmd: Command, input: &str) -> anyhow::Result<Vec<u8>> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take();
    let output = std::thread::scope(|scope| {
        scope.spawn(move || stdin.map(|mut s| s.write_all(input.as_bytes())));
        child.wait_with_output()
    })?;
    Ok(check_output(output)?.stdout)
}

pub fn run_in(repo_root: &Path, args: &[&str]) -> anyhow::Result<()> {
    let mut cmd = git(repo_root);
    cmd.args(args);
    run_silent(cmd)
}

fn run_network_in(repo_root: &Path, args: &[&str]) -> anyhow::Result<()> {
    let mut cmd = git_network(repo_root)?;
    cmd.args(args);
    run_silent(cmd)
}

pub fn run_output(repo_root: &Path, args: &[&str]) -> anyhow::Result<String> {
    let mut cmd = git(repo_root);
    cmd.args(args);
    run_stdout(cmd)
}

/// Read local Git data without fetching missing objects in partial clones.
pub(crate) fn run_local_output(repo_root: &Path, args: &[&str]) -> anyhow::Result<String> {
    let mut cmd = git(repo_root);
    cmd.env("GIT_NO_LAZY_FETCH", "1").args(args);
    run_stdout(cmd)
}

pub fn run_output_opt(repo_root: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = git(repo_root);
    cmd.args(args);
    run_stdout_opt(cmd)
}

pub fn init(repo_root: &Path) -> anyhow::Result<()> {
    if repo_root.join(".git").exists() {
        return Ok(());
    }
    let status = git(repo_root)
        .args(["init", "-b", "main"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("Failed to run `git init`")?;
    anyhow::ensure!(status.success(), "`git init` failed with {status}");
    Ok(())
}

pub fn configure_diodehub_credentials_globally(repository_url: &str) -> anyhow::Result<()> {
    let url = Url::parse(repository_url).context("Invalid DiodeHub repository URL")?;
    anyhow::ensure!(
        url.scheme() == "https",
        "DiodeHub repository URL must use HTTPS"
    );
    let credential_host = url
        .host_str()
        .context("DiodeHub repository URL must include a host")?;
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "DiodeHub repository URL must not include credentials"
    );
    let config_path = pcb_config_dir()?.join("gitconfig");
    let cache_helper = credential_cache_helper(&credential_cache_socket()?)?;
    write_pcb_git_config(
        &config_path,
        &url.origin().ascii_serialization(),
        credential_host,
        &cache_helper,
    )?;
    let path_str = config_path
        .to_str()
        .context("PCB config directory is not valid UTF-8")?;
    unset_git_config_value(PCB_GIT_CONFIG_INCLUDE, path_str)?;
    let mut cmd = git_global();
    cmd.args([
        "config",
        "--global",
        "--add",
        PCB_GIT_CONFIG_INCLUDE,
        path_str,
    ]);
    run_silent(cmd)?;
    remove_legacy_diodehub_config()
}

pub fn unconfigure_diodehub_credentials_globally() -> anyhow::Result<()> {
    clear_diodehub_credential_cache();
    let config_path = pcb_config_dir()?.join("gitconfig");
    let path_str = config_path
        .to_str()
        .context("PCB config directory is not valid UTF-8")?;
    unset_git_config_value(PCB_GIT_CONFIG_INCLUDE, path_str)?;
    if let Err(e) = std::fs::remove_file(&config_path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e).context("Failed to remove PCB Git configuration");
    }
    remove_legacy_diodehub_config()
}

fn write_pcb_git_config(
    config_path: &Path,
    credential_origin: &str,
    credential_host: &str,
    cache_helper: &str,
) -> anyhow::Result<()> {
    let config_dir = config_path
        .parent()
        .context("PCB Git configuration must have a parent directory")?;
    std::fs::create_dir_all(config_dir).context("Failed to create PCB config directory")?;
    let temp_path = Builder::new()
        .prefix(".gitconfig.")
        .tempfile_in(config_dir)
        .context("Failed to create temporary PCB Git configuration")?
        .into_temp_path();
    let helper_key = format!("credential.{credential_origin}.helper");
    let use_http_path_key = format!("credential.{credential_origin}.useHttpPath");
    let credential_helper = diodehub_credential_helper(credential_host);

    for (key, value) in [
        (helper_key.as_str(), ""),
        (helper_key.as_str(), cache_helper),
        (helper_key.as_str(), credential_helper.as_str()),
        (use_http_path_key.as_str(), "true"),
    ] {
        let mut cmd = git_global();
        cmd.args(["config", "--file"])
            .arg(&temp_path)
            .args(["--add", key, value]);
        run_silent(cmd)?;
    }
    temp_path
        .persist(config_path)
        .map_err(|e| anyhow::anyhow!(e))
        .context("Failed to persist PCB Git configuration")?;
    Ok(())
}

fn remove_legacy_diodehub_config() -> anyhow::Result<()> {
    let cache_helper = credential_cache_helper(&credential_cache_socket()?)?;
    for value in ["", cache_helper.as_str(), LEGACY_DIODEHUB_CREDENTIAL_HELPER] {
        unset_git_config_value(DIODEHUB_CREDENTIAL_HELPER_CONFIG, value)?;
    }
    unset_git_config_value(DIODEHUB_CREDENTIAL_USE_HTTP_PATH_CONFIG, "true")
}

pub fn clear_diodehub_credential_cache() {
    if let Ok(socket) = credential_cache_socket() {
        let mut arg = OsString::from("--socket=");
        arg.push(socket);
        let _ = git_global()
            .args(["credential-cache"])
            .arg(arg)
            .arg("exit")
            .output();
    }
}

fn unset_git_config_value(key: &str, value: &str) -> anyhow::Result<()> {
    let status = git_global()
        .args([
            "config",
            "--global",
            "--fixed-value",
            "--unset-all",
            key,
            value,
        ])
        .status()
        .context("Failed to run `git config`")?;
    anyhow::ensure!(
        status.success() || status.code() == Some(GIT_CONFIG_NOT_FOUND),
        "`git config --global --unset-all {key}` failed with {status}"
    );
    Ok(())
}

pub fn rev_parse(repo_root: &Path, ref_name: &str) -> Option<String> {
    run_output_opt(repo_root, &["rev-parse", ref_name])
        .filter(|s| s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit()))
}

pub fn rev_parse_head(repo_root: &Path) -> Option<String> {
    rev_parse(repo_root, "HEAD")
}

pub fn rev_parse_short_head(repo_root: &Path) -> Option<String> {
    run_output_opt(repo_root, &["rev-parse", "--short", "HEAD"])
}

pub fn symbolic_ref_short_head(repo_root: &Path) -> Option<String> {
    run_output_opt(repo_root, &["symbolic-ref", "-q", "--short", "HEAD"])
}

pub fn rev_parse_abbrev_ref_head(repo_root: &Path) -> Option<String> {
    run_output_opt(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"]).filter(|b| b != "HEAD")
}

pub fn tag_exists(repo_root: &Path, tag_name: &str) -> bool {
    run_output_opt(repo_root, &["tag", "-l", tag_name]).as_deref() == Some(tag_name)
}

pub fn list_tags(repo_root: &Path, pattern: &str) -> anyhow::Result<Vec<String>> {
    run_output(repo_root, &["tag", "-l", pattern]).map(|s| {
        s.lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    })
}

pub fn list_all_tags(repo_root: &Path) -> anyhow::Result<Vec<String>> {
    list_tags(repo_root, "*")
}

pub fn list_all_tags_vec(repo_root: &Path) -> Vec<String> {
    let mut cmd = git(repo_root);
    cmd.args(["tag", "-l"]);
    run_lines(cmd)
}

/// Every tag with the commit it peels to.
pub fn list_peeled_tags(repo_root: &Path) -> Vec<Tag> {
    let mut cmd = git(repo_root);
    cmd.args(["show-ref", "--tags", "--dereference"]);
    let lines = run_lines(cmd);
    parse_peeled_tags(lines.iter().map(String::as_str))
}

/// Strict counterpart for consumers that cannot accept a partial inventory.
pub(crate) fn try_list_peeled_tags(repo_root: &Path) -> anyhow::Result<Vec<Tag>> {
    let output = git(repo_root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["show-ref", "--tags", "--dereference"])
        .output()?;
    // show-ref exits 1 (without diagnostics) when there are no tags.
    anyhow::ensure!(
        output.status.success()
            || (output.status.code() == Some(1)
                && output.stdout.is_empty()
                && output.stderr.is_empty()),
        "Cannot list local tags: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(parse_peeled_tags(
        std::str::from_utf8(&output.stdout)?.lines(),
    ))
}

fn parse_peeled_tags<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<Tag> {
    let mut tags: Vec<Tag> = Vec::new();
    for line in lines {
        let Some((object, name)) = line.split_once(" refs/tags/") else {
            continue;
        };
        match tags.last_mut() {
            Some(tag) if name.ends_with("^{}") => tag.commit = object.into(),
            _ => tags.push(Tag {
                name: name.into(),
                object: object.into(),
                commit: object.into(),
            }),
        }
    }
    tags
}

pub fn rev_list(repo_root: &Path, commit: &str) -> Vec<String> {
    let mut cmd = git(repo_root);
    cmd.args(["rev-list", commit]);
    run_lines(cmd)
}

pub fn log_subjects(repo_root: &Path, range: Option<&str>, pathspec: Option<&Path>) -> Vec<String> {
    let mut cmd = git(repo_root);
    cmd.args(["log", "--format=%s"]);
    if let Some(range) = range {
        cmd.arg(range);
    }
    if let Some(pathspec) = pathspec.filter(|p| !p.as_os_str().is_empty()) {
        cmd.arg("--").arg(pathspec);
    }
    run_lines(cmd)
}

pub fn changed_paths_since_in_repo(repo_root: &Path, base: &str) -> Vec<PathBuf> {
    let mut cmd = git(repo_root);
    cmd.args([
        "diff",
        "--name-only",
        "--no-renames",
        &format!("{base}..HEAD"),
    ]);
    run_lines(cmd).into_iter().map(PathBuf::from).collect()
}

pub fn status_paths_in_repo(repo_root: &Path) -> Vec<PathBuf> {
    let Ok(out) = git(repo_root)
        .args(["status", "--porcelain", "-z", "--no-renames"])
        .output()
        .and_then(|o| {
            o.status
                .success()
                .then_some(o)
                .ok_or_else(|| std::io::Error::other("git status failed"))
        })
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|r| r.len() >= 4)
        .map(|r| PathBuf::from(&r[3..]))
        .collect()
}

pub fn create_tag(repo_root: &Path, tag_name: &str, message: &str) -> anyhow::Result<()> {
    run_in(repo_root, &["tag", "-a", tag_name, "-m", message])
}

pub fn delete_tags(repo_root: &Path, tag_names: &[&str]) -> anyhow::Result<()> {
    if tag_names.is_empty() {
        return Ok(());
    }
    let mut args = vec!["tag", "-d"];
    args.extend(tag_names);
    run_in(repo_root, &args)
}

pub fn get_tag_metadata(repo_root: &Path, tags: &[Tag]) -> HashMap<String, TagMetadata> {
    if tags.is_empty() {
        return HashMap::new();
    }
    let mut cmd = git(repo_root);
    cmd.args(["cat-file", "--batch", "--buffer"]);
    let input: String = tags.iter().map(|t| format!("{}\n", t.object)).collect();
    let Ok(stdout) = run_with_input(cmd, &input) else {
        return HashMap::new();
    };
    parse_cat_file_tag_metadata(&stdout, tags)
}

fn parse_cat_file_tag_metadata(mut bytes: &[u8], tags: &[Tag]) -> HashMap<String, TagMetadata> {
    let mut metadata = HashMap::new();
    let mut input_tags = tags.iter();

    while !bytes.is_empty() {
        let input_tag = input_tags.next();
        let Some(header_end) = bytes.iter().position(|&b| b == b'\n') else {
            break;
        };
        let header = String::from_utf8_lossy(&bytes[..header_end]);
        let mut fields = header.split_whitespace();
        let object_type = fields.nth(1);
        let size = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);

        bytes = &bytes[header_end + 1..];
        if bytes.len() < size {
            break;
        }
        let object = &bytes[..size];
        bytes = bytes[size..].strip_prefix(b"\n").unwrap_or(&bytes[size..]);

        let object_text = String::from_utf8_lossy(object);
        let mut tag_name = input_tag.map(|t| t.name.clone());
        let mut timestamp = None;
        for line in object_text.lines() {
            if object_type == Some("tag") {
                if let Some(tag) = line.strip_prefix("tag ") {
                    tag_name = Some(tag.to_string());
                } else if let Some(tagger) = line.strip_prefix("tagger ") {
                    timestamp = parse_git_person_timestamp(tagger);
                }
            } else if let Some(committer) = line.strip_prefix("committer ") {
                timestamp = parse_git_person_timestamp(committer);
            }
            if tag_name.is_some() && timestamp.is_some() {
                break;
            }
        }
        if let (Some(tag), Some(timestamp)) = (tag_name, timestamp) {
            metadata.insert(tag, TagMetadata { timestamp });
        }
    }
    metadata
}

fn parse_git_person_timestamp(line: &str) -> Option<String> {
    let mut fields = line.rsplitn(3, ' ');
    let offset = fields.next()?;
    let timestamp = Timestamp::from_second(fields.next()?.parse().ok()?).ok()?;
    let b = offset.as_bytes();
    if b.len() != 5 {
        return None;
    }
    let sign = match b[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let offset_secs =
        sign * (offset[1..3].parse::<i32>().ok()? * 3600 + offset[3..5].parse::<i32>().ok()? * 60);
    if offset_secs == 0 {
        return Some(timestamp.strftime("%Y-%m-%dT%H:%M:%SZ").to_string());
    }
    let zoned = timestamp.to_zoned(TimeZone::fixed(Offset::from_seconds(offset_secs).ok()?));
    Some(zoned.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string())
}

pub fn fetch_in_source_repo(source_repo: &Path) -> anyhow::Result<()> {
    // Interrupted fetches leave tmp_pack files behind. Keep recent ones: another
    // process may be fetching into this repo. `git prune` would also delete
    // pinned commits that no ref reaches.
    let pack_dir = source_repo.join(".git/objects/pack");
    for entry in std::fs::read_dir(pack_dir).into_iter().flatten().flatten() {
        let stale = entry.file_name().to_string_lossy().starts_with("tmp_")
            && entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| {
                    modified
                        .elapsed()
                        .is_ok_and(|age| age > std::time::Duration::from_hours(1))
                });
        if stale && let Err(err) = std::fs::remove_file(entry.path()) {
            log::warn!("Failed to remove {}: {err}", entry.path().display());
        }
    }
    run_network_in(
        source_repo,
        &[
            "fetch",
            "origin",
            "--tags",
            "--force",
            "--prune",
            "--prune-tags",
            "--quiet",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    )
}

pub fn ensure_rev_in_source_repo(source_repo: &Path, rev: &str) -> anyhow::Result<()> {
    if rev_parse(source_repo, rev).is_some() {
        return Ok(());
    }
    run_network_in(source_repo, &["fetch", "origin", "--quiet", rev])
}

pub fn archive_to_dir(repo_root: &Path, treeish: &str, dest_dir: &Path) -> anyhow::Result<()> {
    let mut cmd = git_network(repo_root)?;
    cmd.args(["archive", "--format=tar", treeish])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .context("Failed to capture git archive stdout")?;
    let mut archive = Archive::new(stdout);
    let unpack_result = archive.unpack(dest_dir);
    // Drain trailing tar padding so git does not die of SIGPIPE.
    std::io::copy(&mut archive.into_inner(), &mut std::io::sink())?;
    check_output(child.wait_with_output()?)?;
    unpack_result?;
    Ok(())
}

/// Download the missing file contents under `treeishes` in one fetch.
pub fn fetch_missing_blobs(repo_root: &Path, treeishes: &[String]) -> anyhow::Result<()> {
    let mut cmd = git(repo_root);
    cmd.args([
        "rev-list",
        "--objects",
        "--missing=print",
        "--ignore-missing",
        "--stdin",
    ]);
    let listing = run_with_input(cmd, &format!("{}\n", treeishes.join("\n")))?;
    let missing: String = String::from_utf8_lossy(&listing)
        .lines()
        .filter_map(|l| l.strip_prefix('?'))
        .map(|oid| format!("{oid}\n"))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }

    let mut cmd = git_network(repo_root)?;
    cmd.args([
        "-c",
        "fetch.negotiationAlgorithm=noop",
        "fetch",
        "origin",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--recurse-submodules=no",
        "--filter=blob:none",
        "--stdin",
    ]);
    run_with_input(cmd, &missing).map(drop)
}

pub fn fetch_branch(repo_root: &Path, remote: &str, branch: &str) -> anyhow::Result<()> {
    run_network_in(repo_root, &["fetch", remote, branch, "--quiet"])
}

pub fn fetch_tags(repo_root: &Path, remote: &str) -> anyhow::Result<()> {
    run_network_in(
        repo_root,
        &[
            "fetch",
            remote,
            "--prune-tags",
            "--tags",
            "--force",
            "--quiet",
        ],
    )
}

pub fn list_remote_tags(repo_root: &Path, remote: &str) -> anyhow::Result<Vec<String>> {
    let mut cmd = git_network(repo_root)?;
    cmd.args(["ls-remote", "--tags", "--refs", remote]);
    Ok(run_stdout(cmd)?
        .lines()
        .filter_map(|l| l.split_once("refs/tags/").map(|(_, tag)| tag.to_string()))
        .collect())
}

pub fn fetch_tags_without_pruning(repo_root: &Path, remote: &str) -> anyhow::Result<()> {
    run_network_in(
        repo_root,
        &["fetch", remote, "--tags", "--force", "--quiet"],
    )
}

pub fn push_tag(repo_root: &Path, tag_name: &str, remote: &str) -> anyhow::Result<()> {
    run_network_in(repo_root, &["push", remote, tag_name])
}

pub fn push_tags(repo_root: &Path, tag_names: &[&str], remote: &str) -> anyhow::Result<()> {
    let mut args = vec!["push", remote];
    args.extend(tag_names);
    run_network_in(repo_root, &args)
}

pub fn push_branch(repo_root: &Path, branch: &str, remote: &str) -> anyhow::Result<()> {
    run_network_in(repo_root, &["push", remote, branch])
}

pub fn clone_with_fallback(repo_url: &str, dest: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dest.parent().unwrap_or(dest))?;
    with_remote_fallback(repo_url, |url, prompt| {
        let mut cmd = git_global_network(prompt)?;
        cmd.args([
            "clone",
            "--quiet",
            "--no-checkout",
            "--filter=blob:none",
            url,
        ])
        .arg(dest);
        run_silent(cmd)
    })
    .map(drop)
}

pub fn fetch(repo_root: &Path, remote: &str) -> anyhow::Result<()> {
    run_network_in(repo_root, &["fetch", remote, "--quiet"])
}

pub fn get_remote_url_for(repo_root: &Path, remote: &str) -> anyhow::Result<String> {
    run_output(repo_root, &["remote", "get-url", remote])
}

pub fn get_branch_remote(repo_root: &Path, branch: &str) -> Option<String> {
    run_output_opt(
        repo_root,
        &["config", "--get", &format!("branch.{branch}.remote")],
    )
}

pub fn get_repo_subpath(workspace_root: &Path) -> anyhow::Result<Option<PathBuf>> {
    let prefix = run_output(workspace_root, &["rev-parse", "--show-prefix"])?;
    let prefix = prefix.trim_end_matches('/');
    Ok((!prefix.is_empty()).then(|| PathBuf::from(prefix)))
}

pub fn has_uncommitted_changes(repo_root: &Path) -> anyhow::Result<bool> {
    let out = git(repo_root).args(["status", "--porcelain"]).output()?;
    anyhow::ensure!(out.status.success(), "Failed to check git status");
    Ok(!out.stdout.is_empty())
}

fn commit_args(repo_root: &Path, args: &[&str]) -> anyhow::Result<String> {
    run_in(repo_root, &["add", "-A"])?;
    run_in(repo_root, args)?;
    rev_parse(repo_root, "HEAD").context("Failed to get commit SHA")
}

pub fn commit(repo_root: &Path, message: &str) -> anyhow::Result<String> {
    commit_args(repo_root, &["commit", "-m", message])
}

pub fn commit_with_trailers(repo_root: &Path, message: &str) -> anyhow::Result<String> {
    commit_args(
        repo_root,
        &[
            "commit",
            "-m",
            message,
            "--trailer",
            "Generated-by: pcb publish",
        ],
    )
}

pub fn reset_hard(repo_root: &Path, commit: &str) -> anyhow::Result<()> {
    run_in(repo_root, &["reset", "--hard", commit])
}

pub fn show_commit_timestamp(repo_root: &Path, commit: &str) -> Option<i64> {
    run_output_opt(repo_root, &["show", "-s", "--format=%ct", commit]).and_then(|s| s.parse().ok())
}

pub fn format_ssh_url(module_path: &str) -> String {
    match module_path.split_once('/') {
        Some((host, path)) => format!("git@{host}:{path}.git"),
        None => format!("https://{module_path}.git"),
    }
}

/// Split a module path into `(repo_url, subpath)`.
pub fn split_repo_and_subpath(module_path: &str) -> anyhow::Result<(String, String)> {
    if let Some(split) = repo_prefixes(module_path)
        .into_iter()
        .find(|(repo_url, _)| is_known_repo(repo_url))
    {
        return Ok(split);
    }
    resolve_repo_and_subpath_with(module_path, |repo_url| {
        let accessible = remote_is_accessible(repo_url, |url, interactive| {
            ls_remote(url, "HEAD", interactive).map(drop)
        });
        if accessible {
            KNOWN_REPOS.lock().unwrap().insert(repo_url.to_string());
        }
        Ok(accessible)
    })
}

fn is_known_repo(repo_url: &str) -> bool {
    KNOWN_REPOS.lock().unwrap().contains(repo_url)
        || crate::cache_index::source_repo_dir(repo_url).is_ok_and(|dir| dir.join(".git").exists())
}

fn resolve_repo_and_subpath_with(
    module_path: &str,
    mut is_accessible: impl FnMut(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<(String, String)> {
    for (repo_url, subpath) in repo_prefixes(module_path) {
        if is_accessible(&repo_url)? {
            return Ok((repo_url, subpath));
        }
    }
    Ok((module_path.to_string(), String::new()))
}

pub(crate) fn repo_prefixes(module_path: &str) -> Vec<(String, String)> {
    let parts: Vec<&str> = module_path.split('/').collect();
    [4usize, 3]
        .into_iter()
        .filter(|&n| parts.len() >= n)
        .map(|n| (parts[..n].join("/"), parts[n..].join("/")))
        .collect()
}

fn remote_is_accessible(
    repo_url: &str,
    probe: impl FnMut(&str, bool) -> anyhow::Result<()>,
) -> bool {
    with_remote_fallback(repo_url, probe).is_ok()
}

fn with_remote_fallback<T>(
    repo_url: &str,
    mut operation: impl FnMut(&str, bool) -> anyhow::Result<T>,
) -> anyhow::Result<(T, String)> {
    let https_url = format!("https://{repo_url}.git");
    let https_err = match operation(&https_url, false) {
        Ok(value) => return Ok((value, https_url)),
        Err(err) => err,
    };
    let ssh_url = format_ssh_url(repo_url);
    match operation(&ssh_url, true) {
        Ok(value) => Ok((value, ssh_url)),
        Err(ssh_err) => bail!("{https_url}: {https_err:#}; {ssh_url}: {ssh_err:#}"),
    }
}

pub fn parse_remote_url(url: &str) -> anyhow::Result<String> {
    if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("ssh://git@"))
    {
        return Ok(rest.trim_suffix(".git").to_string());
    }
    if let Some(rest) = url.strip_prefix("git@") {
        return Ok(rest.replace(':', "/").trim_suffix(".git").to_string());
    }
    bail!("Unsupported git URL format: {url}")
}

pub fn ls_remote_with_fallback(
    module_path: &str,
    refspec: &str,
) -> anyhow::Result<(String, String)> {
    let (repo_url, _) = split_repo_and_subpath(module_path)?;
    let (commit, url) = with_remote_fallback(&repo_url, |url, interactive| {
        ls_remote(url, refspec, interactive)
    })
    .with_context(|| format!("Failed to ls-remote {refspec} for {module_path}"))?;
    let commit = commit.with_context(|| format!("No matching ref {refspec} for {module_path}"))?;
    Ok((commit, url))
}

fn ls_remote(url: &str, refspec: &str, interactive: bool) -> anyhow::Result<Option<String>> {
    let mut cmd = git_global_network(interactive)?;
    cmd.args(["ls-remote", url, refspec]);
    Ok(run_stdout(cmd)?
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().next())
        .map(str::to_string))
}

pub fn resolve_branch_head(module_path: &str, branch: &str) -> anyhow::Result<String> {
    Ok(ls_remote_with_fallback(module_path, &format!("refs/heads/{branch}"))?.0)
}

/// Acquire a file lock for a directory to prevent concurrent access.
pub fn lock_dir(dir: &Path) -> anyhow::Result<fslock::LockFile> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut lock_path = dir.as_os_str().to_os_string();
    lock_path.push(".lock");
    let mut lock = fslock::LockFile::open(&PathBuf::from(lock_path))?;
    lock.lock()?;
    Ok(lock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_remote_url_https() {
        assert_eq!(
            parse_remote_url("https://github.com/diodeinc/stdlib.git").unwrap(),
            "github.com/diodeinc/stdlib"
        );
        assert_eq!(
            parse_remote_url("https://github.com/diodeinc/stdlib").unwrap(),
            "github.com/diodeinc/stdlib"
        );
    }

    #[test]
    fn test_parse_remote_url_ssh() {
        assert_eq!(
            parse_remote_url("git@github.com:diodeinc/stdlib.git").unwrap(),
            "github.com/diodeinc/stdlib"
        );
        assert_eq!(
            parse_remote_url("git@github.com:diodeinc/stdlib").unwrap(),
            "github.com/diodeinc/stdlib"
        );
        assert_eq!(
            parse_remote_url("ssh://git@code.diode.computer/demo/b/DM0001").unwrap(),
            "code.diode.computer/demo/b/DM0001"
        );
    }

    #[test]
    fn test_format_ssh_url() {
        assert_eq!(
            format_ssh_url("github.com/user/repo"),
            "git@github.com:user/repo.git"
        );
        assert_eq!(
            format_ssh_url("gitlab.com/group/project"),
            "git@gitlab.com:group/project.git"
        );
    }

    #[test]
    fn repo_resolution_continues_to_shorter_accessible_prefix() {
        let module_path =
            "code.diode.computer/diode/registry/modules/UsbCSource16P/UsbCSource16P.zen";
        let mut probed = Vec::new();

        let resolved = resolve_repo_and_subpath_with(module_path, |repo_url| {
            probed.push(repo_url.to_string());
            Ok(repo_url == "code.diode.computer/diode/registry")
        })
        .unwrap();

        assert_eq!(
            resolved,
            (
                "code.diode.computer/diode/registry".to_string(),
                "modules/UsbCSource16P/UsbCSource16P.zen".to_string(),
            )
        );
        assert_eq!(
            probed,
            [
                "code.diode.computer/diode/registry/modules",
                "code.diode.computer/diode/registry",
            ]
        );
    }

    #[test]
    fn inaccessible_remote_probe_does_not_depend_on_error_text() {
        let mut attempts = Vec::new();

        let accessible = remote_is_accessible(
            "code.diode.computer/diode/registry/modules",
            |url, interactive| {
                attempts.push((url.to_string(), interactive));
                if url.starts_with("https://") {
                    anyhow::bail!("404 Not Found");
                }
                anyhow::bail!("Error: invalid repo");
            },
        );

        assert!(!accessible);
        assert_eq!(
            attempts,
            [
                (
                    "https://code.diode.computer/diode/registry/modules.git".to_string(),
                    false,
                ),
                (
                    "git@code.diode.computer:diode/registry/modules.git".to_string(),
                    true,
                ),
            ]
        );
    }

    #[test]
    fn remote_fallback_uses_ssh_after_https_failure() {
        let mut attempts = Vec::new();
        let (value, url) =
            with_remote_fallback("code.diode.computer/diode/registry", |url, interactive| {
                attempts.push((url.to_string(), interactive));
                if url.starts_with("https://") {
                    anyhow::bail!("HTTPS unavailable");
                }
                Ok("fetched")
            })
            .unwrap();

        assert_eq!(value, "fetched");
        assert_eq!(url, "git@code.diode.computer:diode/registry.git");
        assert_eq!(
            attempts,
            [
                (
                    "https://code.diode.computer/diode/registry.git".to_string(),
                    false
                ),
                (
                    "git@code.diode.computer:diode/registry.git".to_string(),
                    true
                ),
            ]
        );
    }

    #[test]
    fn remote_fallback_reports_both_errors_https_first() {
        let err = with_remote_fallback::<()>("code.diode.computer/diode/registry", |url, _| {
            if url.starts_with("https://") {
                anyhow::bail!("transport 'https' not allowed");
            }
            anyhow::bail!("transport 'ssh' not allowed")
        })
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "https://code.diode.computer/diode/registry.git: transport 'https' not allowed; \
             git@code.diode.computer:diode/registry.git: transport 'ssh' not allowed"
        );
    }

    #[test]
    fn remote_fallback_stops_after_https_success() {
        let mut attempts = Vec::new();
        let (value, _) = with_remote_fallback("code.diode.computer/diode/registry", |_, prompt| {
            attempts.push(prompt);
            Ok(None::<String>)
        })
        .unwrap();

        assert_eq!(value, None);
        assert_eq!(attempts, [false]);
    }

    #[test]
    fn source_repo_fetch_removes_only_stale_temporary_packs() {
        let temp = tempfile::tempdir().unwrap();
        let (upstream, source) = (temp.path().join("upstream"), temp.path().join("source"));
        for repo in [&upstream, &source] {
            std::fs::create_dir(repo).unwrap();
            run_in(repo, &["init", "--quiet"]).unwrap();
        }
        run_in(
            &source,
            &["remote", "add", "origin", upstream.to_str().unwrap()],
        )
        .unwrap();
        let pack_dir = source.join(".git/objects/pack");
        let [stale, active] = [90, 30].map(|minutes| {
            let path = pack_dir.join(format!("tmp_pack_{minutes}"));
            let modified = std::time::SystemTime::now() - std::time::Duration::from_mins(minutes);
            std::fs::File::create(&path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            path
        });

        fetch_in_source_repo(&source).unwrap();

        assert!(!stale.exists());
        assert!(active.exists());
    }

    #[test]
    fn quotes_credential_cache_socket_for_the_shell() {
        assert_eq!(
            shell_quote("/tmp/PCB's cache/socket"),
            "'/tmp/PCB'\\''s cache/socket'"
        );
    }

    #[test]
    fn repository_network_commands_are_noninteractive() {
        let command = git_network(Path::new(".")).unwrap();
        let env = |key| {
            command
                .get_envs()
                .find(|(name, _)| name == &key)
                .and_then(|(_, value)| value)
        };

        assert_eq!(
            env(std::ffi::OsStr::new("GIT_TERMINAL_PROMPT")),
            Some(std::ffi::OsStr::new("0"))
        );
        assert_eq!(
            env(std::ffi::OsStr::new("GCM_INTERACTIVE")),
            Some(std::ffi::OsStr::new("never"))
        );
    }

    #[test]
    fn process_local_auth_preserves_the_commercial_default() {
        let mut command = git_global();
        add_default_diodehub_https_auth_config(&mut command, Path::new("/tmp/pcb-cache")).unwrap();
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert!(args.iter().any(|arg| {
            arg == "credential.https://code.diode.computer.helper=!pcb auth git --host='code.diode.computer'"
        }));
    }
}
