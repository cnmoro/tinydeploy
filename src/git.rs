//! Calls to the `git` program, including the safe update of a deploy directory.

use crate::config::{Credential, Strategy};
use crate::sys;
use crate::util::{self, Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(900);

/// Builds a `git` command that authenticates without writing anything to disk.
fn command(dir: Option<&Path>, credential: Option<&Credential>) -> Command {
    let mut cmd = Command::new("git");
    let mut config: Vec<(&str, String)> = Vec::new();
    if let Some(dir) = dir {
        cmd.arg("-C").arg(dir);
        // Deploy directories are often owned by another account.
        let mut safe = dir.display().to_string();
        if cfg!(windows) {
            safe = safe.replace('\\', "/");
        }
        config.push(("safe.directory", safe));
    }
    if cfg!(windows) {
        config.push(("core.longpaths", "true".into()));
    }
    if let Some(c) = credential {
        config.push(("credential.helper", String::new()));
        config.push((
            "credential.helper",
            "!f() { echo \"username=$TINYDEPLOY_GIT_USER\"; echo \"password=$TINYDEPLOY_GIT_PASS\"; }; f".into(),
        ));
        cmd.env("TINYDEPLOY_GIT_USER", &c.username)
            .env("TINYDEPLOY_GIT_PASS", &c.password);
    }
    // `-c` rather than GIT_CONFIG_COUNT, which Git before 2.31 ignores. The
    // password is not an argument: the helper reads it from the environment.
    for (key, value) in &config {
        cmd.arg("-c").arg(format!("{key}={value}"));
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    cmd
}

pub fn run(dir: Option<&Path>, credential: Option<&Credential>, args: &[&str]) -> Result<Vec<u8>> {
    let out = util::run_with_timeout(command(dir, credential).args(args), TIMEOUT)?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        let secrets: Vec<String> = credential.iter().map(|c| c.password.clone()).collect();
        let message = String::from_utf8_lossy(&out.stderr);
        Err(format!(
            "git {} failed: {}",
            args.first().unwrap_or(&""),
            util::mask(message.trim(), &secrets)
        ))
    }
}

pub fn text(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&run(Some(dir), None, args)?)
        .trim()
        .to_string())
}

/// Commit id of a branch on the remote, or `None` when the branch does not exist.
pub fn remote_head(
    repo: &str,
    branch: &str,
    credential: Option<&Credential>,
) -> Result<Option<String>> {
    let reference = format!("refs/heads/{branch}");
    let mut cmd = command(None, credential);
    cmd.args(["ls-remote", "--", repo, &reference]);
    let out = util::run_with_timeout(&mut cmd, Duration::from_secs(45))?;
    if !out.status.success() {
        let secrets: Vec<String> = credential.iter().map(|c| c.password.clone()).collect();
        return Err(util::mask(
            String::from_utf8_lossy(&out.stderr).trim(),
            &secrets,
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .find(|(_, r)| *r == reference)
        .map(|(sha, _)| sha.to_string()))
}

/// Creates a repository whose files keep the line endings of the commits.
/// Git for Windows would otherwise write CRLF, which breaks shell scripts.
fn init(dir: &Path) -> Result<()> {
    run(Some(dir), None, &["init", "--quiet"])?;
    if cfg!(windows) {
        run(Some(dir), None, &["config", "core.autocrlf", "false"])?;
    }
    Ok(())
}

fn fetch(dir: &Path, repo: &str, git_ref: &str, credential: Option<&Credential>) -> Result<String> {
    run(
        Some(dir),
        credential,
        &["fetch", "--quiet", "--no-tags", "--", repo, git_ref],
    )?;
    text(dir, &["rev-parse", "FETCH_HEAD"])
}

/// Prepares a clean copy of the repository at `sha` (or at the head of `git_ref`).
pub fn checkout(
    dir: &Path,
    repo: &str,
    git_ref: &str,
    sha: &str,
    credential: Option<&Credential>,
) -> Result<String> {
    if !dir.join(".git").exists() {
        fs::create_dir_all(dir).context("creating workspace")?;
        init(dir)?;
    }
    let head = fetch(dir, repo, git_ref, credential)?;
    let target = if sha.is_empty() {
        head
    } else {
        sha.to_string()
    };
    run(
        Some(dir),
        None,
        &["checkout", "--quiet", "--force", "--detach", &target],
    )?;
    run(Some(dir), None, &["clean", "-ffdxq"])?;
    text(dir, &["rev-parse", "HEAD"])
}

fn paths(bytes: &[u8]) -> BTreeSet<PathBuf> {
    bytes
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(sys::path_from_bytes)
        .collect()
}

/// Files changed between two commits, or `None` when the old one is unknown.
pub fn changed_files(dir: &Path, from: &str, to: &str) -> Option<Vec<String>> {
    if from.is_empty() {
        return None;
    }
    let out = run(
        Some(dir),
        None,
        &["diff", "--name-only", "--no-renames", "-z", from, to, "--"],
    )
    .ok()?;
    Some(
        paths(&out)
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
    )
}

fn copy_entry(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).context("creating directory")?;
    }
    let meta = fs::symlink_metadata(from).context(format!("reading {}", from.display()))?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(from).context("reading link")?;
        let _ = fs::remove_file(to);
        sys::symlink(&target, to).context(format!("restoring {}", to.display()))?;
    } else if meta.is_file() {
        // Writing through the existing file keeps its inode, so single-file
        // bind mounts in containers keep seeing it.
        if fs::symlink_metadata(to).is_ok_and(|m| m.file_type().is_symlink()) {
            fs::remove_file(to).context("replacing link")?;
        }
        let data = fs::read(from).context(format!("reading {}", from.display()))?;
        fs::write(to, data).context(format!("writing {}", to.display()))?;
        fs::set_permissions(to, meta.permissions()).context("restoring permissions")?;
    }
    Ok(())
}

const PENDING: &str = "pending";
const DELETED: &str = "deleted";

/// Puts saved local changes back. Safe to repeat.
fn restore(backup: &Path, dir: &Path) -> Result<()> {
    fn walk(root: &Path, current: &Path, dir: &Path) -> Result<()> {
        for entry in fs::read_dir(current).context("reading backup")? {
            let path = entry.context("reading backup")?.path();
            let meta = fs::symlink_metadata(&path).context("reading backup")?;
            if meta.is_dir() {
                walk(root, &path, dir)?;
            } else {
                copy_entry(
                    &path,
                    &dir.join(path.strip_prefix(root).context("backup path")?),
                )?;
            }
        }
        Ok(())
    }
    let files = backup.join("files");
    if files.exists() {
        walk(&files, &files, dir)?;
    }
    for path in paths(&fs::read(backup.join(DELETED)).unwrap_or_default()) {
        let _ = fs::remove_file(dir.join(path));
    }
    Ok(())
}

/// If a previous update was interrupted, restore the local changes it saved.
fn recover(backups: &Path, dir: &Path, log: &mut dyn FnMut(String)) -> Result<()> {
    let marker = backups.join(PENDING);
    let Ok(name) = fs::read_to_string(&marker) else {
        return Ok(());
    };
    let saved = backups.join(name.trim());
    if saved.is_dir() {
        log(format!(
            "a previous update was interrupted; restoring local changes from {}",
            saved.display()
        ));
        restore(&saved, dir).map_err(|e| {
            format!(
                "{e}. Restore the files from {} by hand, then delete {}",
                saved.display(),
                marker.display()
            )
        })?;
    }
    fs::remove_file(marker).context("removing recovery marker")
}

/// Keeps the five newest backups.
fn prune(backups: &Path) {
    let mut dirs: Vec<PathBuf> = fs::read_dir(backups)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for old in dirs.iter().rev().skip(5) {
        let _ = fs::remove_dir_all(old);
    }
}

pub struct Sync<'a> {
    pub dir: &'a Path,
    pub repo: &'a str,
    pub branch: &'a str,
    pub sha: &'a str,
    pub strategy: Strategy,
    pub credential: Option<&'a Credential>,
    /// Where copies of local changes are kept.
    pub backups: &'a Path,
}

/// Moves a deploy directory to `sha` without losing changes made on the server.
pub fn sync(s: &Sync, log: &mut dyn FnMut(String)) -> Result<Vec<String>> {
    let dir = s.dir;
    let mut warnings = Vec::new();
    if !dir.join(".git").exists() {
        if fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()) {
            return Err(format!("{} exists but is not a Git clone", dir.display()));
        }
        fs::create_dir_all(dir).context("creating deploy directory")?;
        log(format!("cloning into {}", dir.display()));
        init(dir)?;
        run(
            Some(dir),
            None,
            &["symbolic-ref", "HEAD", &format!("refs/heads/{}", s.branch)],
        )?;
        run(
            Some(dir),
            None,
            &[
                "remote",
                "add",
                "origin",
                &util::url_without_credentials(s.repo),
            ],
        )?;
        fetch(dir, s.repo, s.branch, s.credential)?;
        run(Some(dir), None, &["reset", "--quiet", "--hard", s.sha])?;
        track(dir, s.branch, s.sha);
        return Ok(warnings);
    }
    fs::create_dir_all(s.backups).context("creating backup directory")?;
    recover(s.backups, dir, log)?;
    let current = text(dir, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if current != "HEAD" && current != s.branch {
        return Err(format!(
            "{} has branch '{current}' checked out but the job deploys '{}'; switch it first",
            dir.display(),
            s.branch
        ));
    }
    fetch(dir, s.repo, s.branch, s.credential)?;
    let old = text(dir, &["rev-parse", "HEAD"])?;
    let local = paths(&run(
        Some(dir),
        None,
        &["diff", "--name-only", "--no-renames", "-z", "HEAD", "--"],
    )?);
    let incoming: BTreeSet<PathBuf> = changed_files(dir, &old, s.sha)
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .collect();

    match s.strategy {
        Strategy::Reset => {
            if !local.is_empty() {
                warnings.push(format!(
                    "discarded local changes in {} file(s)",
                    local.len()
                ));
            }
            run(Some(dir), None, &["reset", "--quiet", "--hard", s.sha])?;
        }
        Strategy::StashFf => {
            let dirty = !local.is_empty();
            if dirty {
                run(
                    Some(dir),
                    None,
                    &[
                        "-c",
                        "user.name=tinydeploy",
                        "-c",
                        "user.email=tinydeploy@localhost",
                        "stash",
                        "push",
                        "--quiet",
                        "-m",
                        "tinydeploy",
                    ],
                )?;
            }
            let merged = run(Some(dir), None, &["merge", "--quiet", "--ff-only", s.sha]);
            if dirty && let Err(e) = run(Some(dir), None, &["stash", "pop", "--quiet"]) {
                return Err(format!(
                    "local changes conflict with the update; they are kept in 'git stash': {e}"
                ));
            }
            merged.map_err(|e| format!("cannot fast-forward (history diverged?): {e}"))?;
            if text(dir, &["rev-parse", "HEAD"])? != s.sha {
                return Err("'stash-ff' only moves forward; use a reset strategy to go back to an older commit".into());
            }
        }
        Strategy::ResetPreserving => {
            // Untracked files that the new commit would overwrite count too.
            let tree = paths(&run(
                Some(dir),
                None,
                &["ls-tree", "-r", "--name-only", "-z", s.sha],
            )?);
            let untracked = paths(&run(Some(dir), None, &["ls-files", "--others", "-z"])?);
            let keep: BTreeSet<&PathBuf> = local
                .iter()
                .chain(untracked.iter().filter(|p| tree.contains(*p)))
                .collect();
            if keep.is_empty() {
                run(Some(dir), None, &["reset", "--quiet", "--hard", s.sha])?;
            } else {
                let name = format!("{:012}-{}", util::now(), &util::random_token()[..6]);
                let saved = s.backups.join(&name);
                fs::create_dir_all(saved.join("files")).context("creating backup")?;
                let mut deleted = Vec::new();
                for path in &keep {
                    let source = dir.join(path);
                    if fs::symlink_metadata(&source).is_ok() {
                        copy_entry(&source, &saved.join("files").join(path))?;
                    } else {
                        deleted.extend_from_slice(sys::path_bytes(path));
                        deleted.push(0);
                    }
                }
                fs::write(saved.join(DELETED), deleted).context("writing backup")?;
                fs::write(s.backups.join(PENDING), &name).context("writing recovery marker")?;
                log(format!(
                    "preserving {} local file(s); copy in {}",
                    keep.len(),
                    saved.display()
                ));
                let reset = run(Some(dir), None, &["reset", "--quiet", "--hard", s.sha]);
                restore(&saved, dir)?;
                fs::remove_file(s.backups.join(PENDING)).context("removing recovery marker")?;
                prune(s.backups);
                reset?;
                for path in keep.iter().filter(|p| incoming.contains(**p)) {
                    warnings.push(format!(
                        "{} is changed locally and also changed upstream; the local version was kept",
                        path.display()
                    ));
                }
            }
        }
    }
    track(dir, s.branch, s.sha);
    Ok(warnings)
}

/// Keeps `origin/<branch>` in step, so `git status` on the server stays accurate.
fn track(dir: &Path, branch: &str, sha: &str) {
    let reference = format!("refs/remotes/origin/{branch}");
    if run(Some(dir), None, &["remote", "get-url", "origin"]).is_ok() {
        let _ = run(Some(dir), None, &["update-ref", &reference, sha]);
    }
}
