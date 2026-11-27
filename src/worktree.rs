//! Seeds a new Git worktree with the ignored files of an existing one.
//!
//! A plain `git worktree add` starts with no ignored files, so dependencies
//! and build outputs must be rebuilt in every worktree. Seeding runs a normal
//! `git worktree add` and then clones each ignored entry of the source into
//! the new worktree with copy-on-write, so caches such as `node_modules` or
//! `target/` are in place at almost no disk cost.
//!
//! This follows Worktrunk's `wt step copy-ignored`. Cloning the tracked files
//! too was measured and rejected: a clone is a new inode, so Git's first index
//! refresh reads every tracked file from disk, which cost more than writing a
//! fresh checkout (`examples/seed_bench.rs`, Worktrunk issue #3150).
//!
//! The steps are:
//!
//! 1. `git worktree add`, a normal checkout, so hooks, filters such as Git
//!    LFS, and sparse checkout behave as usual.
//! 2. List the source's ignored entries with
//!    `git ls-files --others --ignored --exclude-standard --directory`, where a
//!    wholly ignored directory is one entry.
//! 3. If the source has a `.worktreeinclude` file, keep only the entries it
//!    matches.
//! 4. Clone each entry that does not already exist in the new worktree.
//! 5. Remove cloned virtualenvs that still refer to the source.
//!
//! If a step fails, the worktree and a branch created by this call are
//! removed.

use std::{
    ffi::OsStr,
    fs,
    os::unix::fs::symlink,
    path::{Component, Path, PathBuf},
    process::Command,
    time::Instant,
};

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::{
    CloneStrategy, CowError, SeedOptions, SeedResult, StaleVenv, WorktreeTarget, transaction,
};

/// Variables that would point Git at another repository than the `-C` path.
/// They are set, for example, when this runs inside a Git hook.
const REPOSITORY_ENV: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
    "GIT_OBJECT_DIRECTORY",
    "GIT_NAMESPACE",
];

/// State of other version control systems. A copy would be a second
/// repository that shares history with the source but is not linked to it.
/// Worktrunk leaves out the same names.
const OTHER_VCS_DIRECTORIES: [&str; 6] = [".jj", ".hg", ".sl", ".svn", ".pijul", ".bzr"];

/// Lists, in `.gitignore` syntax, the ignored entries to carry over. Worktrunk
/// and Claude Code read the same file.
const INCLUDE_FILE: &str = ".worktreeinclude";

/// Creates a Git worktree at `destination` with `git worktree add`, then
/// clones the ignored files of the worktree at `source` into it.
///
/// `source` must be the top level of a worktree, either the main one or a
/// linked one. `destination` must not exist. Tracked files come from the
/// normal checkout. Untracked files that are not ignored are not carried
/// over. An ignored entry that the checkout already created is left alone.
///
/// If the source has a `.worktreeinclude` file, only the ignored entries it
/// matches are carried over. It uses `.gitignore` syntax, and an entry also
/// matches when one of its parent directories does. Patterns are matched
/// against the listed entries, so a pattern for a path inside a wholly
/// ignored directory, such as `node_modules/.cache/`, matches nothing; name
/// the directory itself instead.
///
/// Left out of the carried entries:
///
/// - virtualenvs that record the source's absolute path, listed in
///   [`SeedResult::removed_venvs`] unless [`SeedOptions::keep_stale_venvs`]
///   is set;
/// - entries that are, contain, or sit inside another worktree;
/// - `.jj`, `.hg`, `.sl`, `.svn`, `.pijul`, and `.bzr` directories;
/// - entries whose parent in the new worktree is a symlink, so a cloned entry
///   can never land outside it.
///
/// Other caches that record the source's absolute path, for example CMake
/// build directories, are carried over unchanged and keep pointing at it.
pub fn seed_worktree(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    options: SeedOptions,
) -> Result<SeedResult, CowError> {
    let started = Instant::now();
    let requested_source = std::path::absolute(source.as_ref())
        .map(|path| path.components().collect::<PathBuf>())
        .unwrap_or_else(|_| source.as_ref().to_path_buf());
    let source = worktree_root(source.as_ref())?;
    let destination = new_destination(destination.as_ref())?;
    let mut aliases = vec![source.clone()];
    if requested_source != source {
        aliases.push(requested_source);
    }

    // Read before the checkout, which can take minutes in a large repository.
    let include = include_matcher(&source)?;

    git(&source, worktree_add_args(&destination, &options.target))?;
    let mut cleanup = Cleanup {
        source: source.clone(),
        worktree: Some(destination.clone()),
        branch: match &options.target {
            WorktreeTarget::NewBranch { name, .. } => Some(name.clone()),
            _ => None,
        },
    };

    let worktrees = worktree_paths(&source)?;
    let mut result = SeedResult {
        source: source.clone(),
        destination: destination.clone(),
        head: git(&destination, ["rev-parse", "HEAD"])?.trim().to_owned(),
        strategy: None,
        include_file: include.as_ref().map(|_| source.join(INCLUDE_FILE)),
        entries: Vec::new(),
        not_included: 0,
        logical_bytes: 0,
        files: 0,
        skipped: 0,
        stale_venvs: Vec::new(),
        removed_venvs: Vec::new(),
        duration: Default::default(),
    };
    for entry in ignored_entries(&source)? {
        if is_excluded(&entry) || touches_worktree(&source.join(&entry), &worktrees) {
            continue;
        }
        if let Some(include) = &include
            && !is_included(include, &source, &entry)
        {
            result.not_included += 1;
            continue;
        }
        let from = source.join(&entry);
        let to = destination.join(&entry);
        // An entry that vanished since the listing, for example a build output
        // a running build replaced, is not a reason to fail.
        let Ok(metadata) = fs::symlink_metadata(&from) else {
            continue;
        };
        if fs::symlink_metadata(&to).is_ok() || !prepare_parent(&destination, &entry)? {
            continue;
        }
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&from)
                .map_err(|error| CowError::from_io("reading ignored symlink", &from, error))?;
            symlink(&target, &to)
                .map_err(|error| CowError::from_io("creating ignored symlink", &to, error))?;
        } else if metadata.is_dir() || metadata.is_file() {
            let clone = crate::clone_entry(&from, &to, options.clone, &aliases)?;
            result.strategy = Some(match result.strategy {
                Some(CloneStrategy::Copy) => CloneStrategy::Copy,
                _ => clone.strategy,
            });
            result.logical_bytes += clone.logical_bytes;
            result.files += clone.files;
            result.skipped += clone.skipped;
            result.stale_venvs.extend(clone.stale_venvs);
        } else {
            result.skipped += 1;
            continue;
        }
        result.entries.push(entry);
    }

    if !options.keep_stale_venvs {
        for venv in &result.stale_venvs {
            transaction::remove_private(&venv.path)?;
        }
        result.removed_venvs = std::mem::take(&mut result.stale_venvs);
    }
    sort_venvs(&mut result.stale_venvs);
    sort_venvs(&mut result.removed_venvs);

    cleanup.disarm();
    result.duration = started.elapsed();
    Ok(result)
}

fn sort_venvs(venvs: &mut [StaleVenv]) {
    venvs.sort_by(|left, right| left.path.cmp(&right.path));
}

/// Resolves `path` to the canonical top level of the worktree it names, and
/// rejects paths below the top level.
fn worktree_root(path: &Path) -> Result<PathBuf, CowError> {
    let canonical = fs::canonicalize(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            CowError::InvalidSource {
                path: path.to_path_buf(),
            }
        } else {
            CowError::from_io("canonicalizing source", path, error)
        }
    })?;
    if !canonical.is_dir() {
        return Err(CowError::SourceNotDirectory {
            path: path.to_path_buf(),
        });
    }
    let top_level = git(&canonical, ["rev-parse", "--show-toplevel"])
        .ok()
        .and_then(|output| fs::canonicalize(output.trim_end_matches('\n')).ok());
    match top_level {
        Some(top_level) if top_level == canonical => Ok(canonical),
        _ => Err(CowError::NotAWorktree {
            path: path.to_path_buf(),
        }),
    }
}

/// Makes `path` absolute through its canonical parent, and rejects a path
/// that already exists.
fn new_destination(path: &Path) -> Result<PathBuf, CowError> {
    if fs::symlink_metadata(path).is_ok() {
        return Err(CowError::DestinationExists {
            path: path.to_path_buf(),
        });
    }
    let name = path
        .file_name()
        .ok_or_else(|| CowError::DestinationExists {
            path: path.to_path_buf(),
        })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent)
        .map_err(|error| CowError::from_io("canonicalizing destination parent", parent, error))?;
    Ok(parent.join(name))
}

/// Ignored entries of `source`, relative to it. `-z` keeps unusual names
/// intact, and `--directory` reports a wholly ignored directory once.
fn ignored_entries(source: &Path) -> Result<Vec<PathBuf>, CowError> {
    let listing = git(
        source,
        [
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )?;
    Ok(listing
        .split('\0')
        .map(|entry| entry.trim_end_matches('/'))
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from)
        .collect())
}

/// Reads `source/.worktreeinclude`. Returns `None` when there is no such file,
/// so every ignored entry is carried over.
fn include_matcher(source: &Path) -> Result<Option<Gitignore>, CowError> {
    let path = source.join(INCLUDE_FILE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(CowError::from_io(
                "reading include file",
                &path,
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(CowError::from_io("reading include file", &path, error)),
    }
    let mut builder = GitignoreBuilder::new(source);
    if let Some(error) = builder.add(&path) {
        return Err(include_error(&path, error));
    }
    builder
        .build()
        .map(Some)
        .map_err(|error| include_error(&path, error))
}

fn include_error(path: &Path, error: ignore::Error) -> CowError {
    CowError::from_io(
        "reading include file",
        path,
        std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()),
    )
}

/// True when `entry` or one of its parent directories matches a pattern of
/// the include file, and the last matching pattern is not negated.
fn is_included(include: &Gitignore, source: &Path, entry: &Path) -> bool {
    let is_dir = fs::symlink_metadata(source.join(entry)).is_ok_and(|metadata| metadata.is_dir());
    include
        .matched_path_or_any_parents(entry, is_dir)
        .is_ignore()
}

/// Every worktree of the repository except `source`, including the one just
/// added.
fn worktree_paths(source: &Path) -> Result<Vec<PathBuf>, CowError> {
    let listing = git(source, ["worktree", "list", "--porcelain", "-z"])?;
    Ok(listing
        .split('\0')
        .filter_map(|field| field.strip_prefix("worktree "))
        .filter_map(|path| fs::canonicalize(path).ok())
        .filter(|path| path != source)
        .collect())
}

fn is_excluded(entry: &Path) -> bool {
    entry.components().any(|component| match component {
        Component::Normal(name) => OTHER_VCS_DIRECTORIES
            .iter()
            .any(|excluded| name == OsStr::new(excluded)),
        _ => true,
    })
}

/// A copy of another worktree, or of a directory holding one, would carry its
/// `.git` file, letting commands in the copy change that worktree's index and
/// `HEAD`. Copying a directory that holds the new worktree would recurse.
fn touches_worktree(entry: &Path, worktrees: &[PathBuf]) -> bool {
    worktrees
        .iter()
        .any(|worktree| worktree.starts_with(entry) || entry.starts_with(worktree))
}

/// Creates the parent directories of `entry` inside `root`. Returns false,
/// so the entry is skipped, when an existing parent is not a real directory:
/// the checkout may have put a symlink there that points outside the worktree.
fn prepare_parent(root: &Path, entry: &Path) -> Result<bool, CowError> {
    let mut current = root.to_path_buf();
    let Some(parent) = entry.parent() else {
        return Ok(true);
    };
    for component in parent.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|error| {
                    CowError::from_io("creating parent of ignored entry", &current, error)
                })?;
            }
            Err(error) => {
                return Err(CowError::from_io(
                    "reading parent of ignored entry",
                    &current,
                    error,
                ));
            }
        }
    }
    Ok(true)
}

fn worktree_add_args<'a>(destination: &'a Path, target: &'a WorktreeTarget) -> Vec<&'a OsStr> {
    let mut args: Vec<&OsStr> = ["worktree", "add", "--quiet"]
        .into_iter()
        .map(OsStr::new)
        .collect();
    match target {
        WorktreeTarget::NewBranch { name, start } => {
            args.extend([OsStr::new("-b"), OsStr::new(name), destination.as_os_str()]);
            args.extend(start.as_deref().map(OsStr::new));
        }
        WorktreeTarget::Branch(name) => {
            args.extend([destination.as_os_str(), OsStr::new(name)]);
        }
        WorktreeTarget::Detached(commit) => {
            args.extend([OsStr::new("--detach"), destination.as_os_str()]);
            args.extend(commit.as_deref().map(OsStr::new));
        }
    }
    args
}

fn command<I, S>(directory: &Path, args: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new("git");
    command.arg("-C").arg(directory).args(args);
    for name in REPOSITORY_ENV {
        command.env_remove(name);
    }
    command
}

fn describe<I, S>(args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    args.into_iter()
        .map(|arg| arg.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Runs Git and returns its standard output, or its standard error as a
/// [`CowError::Git`].
fn git<I, S>(directory: &Path, args: I) -> Result<String, CowError>
where
    I: IntoIterator<Item = S> + Clone,
    S: AsRef<OsStr>,
{
    let output = command(directory, args.clone())
        .output()
        .map_err(|error| CowError::from_io("running git", directory, error))?;
    if !output.status.success() {
        return Err(CowError::Git {
            command: describe(args),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git_best_effort<I, S>(directory: &Path, args: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let _ = command(directory, args).output();
}

/// Undoes a partly finished seed. Each step is best-effort, because cleanup
/// runs while an earlier error is already being returned.
struct Cleanup {
    source: PathBuf,
    worktree: Option<PathBuf>,
    branch: Option<String>,
}

impl Cleanup {
    fn disarm(&mut self) {
        self.worktree = None;
        self.branch = None;
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(worktree) = self.worktree.take() {
            git_best_effort(
                &self.source,
                [
                    OsStr::new("worktree"),
                    OsStr::new("remove"),
                    OsStr::new("--force"),
                    worktree.as_os_str(),
                ],
            );
            let _ = transaction::remove_private(&worktree);
            git_best_effort(&self.source, ["worktree", "prune"]);
        }
        if let Some(branch) = self.branch.take() {
            git_best_effort(&self.source, ["branch", "-q", "-D", branch.as_str()]);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{is_excluded, touches_worktree};

    #[test]
    fn other_vcs_directories_are_excluded_at_any_depth() {
        assert!(is_excluded(Path::new(".jj")));
        assert!(is_excluded(Path::new("vendor/lib/.hg")));
        assert!(!is_excluded(Path::new("node_modules")));
        assert!(!is_excluded(Path::new("build/.jjx")));
    }

    #[test]
    fn entries_overlapping_a_worktree_are_detected() {
        let worktrees = [PathBuf::from("/repo/.worktrees/lane")];
        assert!(touches_worktree(Path::new("/repo/.worktrees"), &worktrees));
        assert!(touches_worktree(
            Path::new("/repo/.worktrees/lane"),
            &worktrees
        ));
        assert!(touches_worktree(
            Path::new("/repo/.worktrees/lane/target"),
            &worktrees
        ));
        assert!(!touches_worktree(Path::new("/repo/target"), &worktrees));
    }
}
