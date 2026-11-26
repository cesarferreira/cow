//! Seeds a new Git worktree from an existing one.
//!
//! A plain `git worktree add` writes every tracked file and starts with no
//! ignored files, so dependencies and build outputs must be rebuilt. Seeding
//! instead clones the whole source worktree, ignored caches included, and then
//! lets Git correct only the tracked files that differ from the target commit.
//! Unchanged files keep sharing blocks with the source.
//!
//! The sequence is:
//!
//! 1. Clone the source worktree into a private staging directory and remove
//!    the clone's `.git`, any linked worktrees nested inside it, other VCS
//!    directories, and virtualenvs that refer to the source.
//! 2. Run `git worktree add --no-checkout`, which registers the worktree and
//!    creates only its `.git` file.
//! 3. Move that `.git` file into the staging directory and rename the staging
//!    directory to the destination.
//! 4. Run `git reset --mixed` and `git update-index --refresh`, so the index
//!    matches the target commit and records the stat data of files that
//!    already match it. Then `git reset --hard` rewrites only the files that
//!    differ, and `git clean -fd` removes untracked files copied from the
//!    source. Ignored files stay.
//!
//! If any step fails, the staging directory, the worktree registration, and a
//! branch created by this call are removed.

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use crate::{CowError, SeedOptions, SeedResult, WorktreeTarget, transaction};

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

/// Top-level state of other version control systems. A copy would be a second
/// repository that shares history with the source but is not linked to it.
/// Worktrunk leaves out the same names.
const OTHER_VCS_DIRECTORIES: [&str; 6] = [".jj", ".hg", ".sl", ".svn", ".pijul", ".bzr"];

/// Creates a Git worktree at `destination` that starts as a copy-on-write
/// clone of the worktree at `source`, including its ignored files.
///
/// `source` must be the top level of a worktree, either the main one or a
/// linked one. `destination` must not exist. Tracked files end up exactly as
/// in the target commit, and untracked files that are not ignored are not
/// carried over. Ignored files, such as `node_modules`, `target/`, or
/// `.venv`, are carried over as they are in the source.
///
/// Unlike `git worktree add`, this does not run the `post-checkout` hook.
///
/// Caches that record the source's absolute path would keep pointing at the
/// source. Python virtualenvs of this kind are left out and listed in
/// [`SeedResult::removed_venvs`], unless
/// [`SeedOptions::keep_stale_venvs`] is set. Other such caches, for example
/// CMake build directories, are carried over unchanged.
///
/// Also left out: the source's linked worktrees nested inside it, and the
/// top-level directories of other version control systems such as `.jj`.
pub fn seed_worktree(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    options: SeedOptions,
) -> Result<SeedResult, CowError> {
    let source = worktree_root(source.as_ref())?;
    if fs::symlink_metadata(source.join(".gitmodules")).is_ok() {
        return Err(CowError::SubmodulesUnsupported { path: source });
    }
    let destination = new_destination(destination.as_ref())?;
    let parent = destination
        .parent()
        .expect("new_destination returns a path with a parent");
    let staging = parent.join(format!(".cow-seed-{:016x}", rand::random::<u64>()));

    let mut cleanup = Cleanup {
        source: source.clone(),
        staging: Some(staging.clone()),
        worktree: None,
        branch: None,
    };

    let mut clone = crate::clone_dir(&source, &staging, options.clone)?;
    transaction::remove_private(&staging.join(".git"))?;
    for name in OTHER_VCS_DIRECTORIES {
        transaction::remove_private(&staging.join(name))?;
    }
    for nested in nested_worktrees(&source)? {
        transaction::remove_private(&staging.join(nested))?;
    }
    let mut removed_venvs = if options.keep_stale_venvs {
        Vec::new()
    } else {
        std::mem::take(&mut clone.stale_venvs)
    };
    for venv in &removed_venvs {
        transaction::remove_private(&venv.path)?;
    }

    git(&source, worktree_add_args(&destination, &options.target))?;
    cleanup.worktree = Some(destination.clone());
    if let WorktreeTarget::NewBranch { name, .. } = &options.target {
        cleanup.branch = Some(name.clone());
    }

    move_into_place(&staging, &destination)?;
    cleanup.staging = None;

    git(&destination, ["reset", "-q", "--mixed"])?;
    // Exits non-zero when files differ from the index; `reset --hard` handles
    // those next, so only a failure to run at all matters here.
    git_allow_failure(&destination, ["update-index", "-q", "--refresh"])?;
    git(&destination, ["reset", "-q", "--hard"])?;
    git(&destination, ["clean", "-q", "-f", "-d"])?;
    let head = git(&destination, ["rev-parse", "HEAD"])?.trim().to_owned();

    cleanup.disarm();

    clone.destination = destination.clone();
    for venv in clone.stale_venvs.iter_mut().chain(&mut removed_venvs) {
        if let Ok(relative) = venv.path.strip_prefix(&staging) {
            venv.path = destination.join(relative);
        }
    }
    Ok(SeedResult {
        clone,
        head,
        removed_venvs,
    })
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

/// Linked worktrees inside `source`, relative to it. Their `.git` files point
/// at the source repository's per-worktree state, so a copy would let Git
/// commands in the clone change another worktree's index and `HEAD`.
fn nested_worktrees(source: &Path) -> Result<Vec<PathBuf>, CowError> {
    let listing = git(source, ["worktree", "list", "--porcelain", "-z"])?;
    Ok(listing
        .split('\0')
        .filter_map(|field| field.strip_prefix("worktree "))
        .filter_map(|path| fs::canonicalize(path).ok())
        .filter(|path| path != source)
        .filter_map(|path| path.strip_prefix(source).ok().map(Path::to_path_buf))
        .collect())
}

fn worktree_add_args<'a>(destination: &'a Path, target: &'a WorktreeTarget) -> Vec<&'a OsStr> {
    let mut args: Vec<&OsStr> = ["worktree", "add", "--quiet", "--no-checkout"]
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

/// Replaces the `.git`-only directory Git created with the staged clone.
fn move_into_place(staging: &Path, destination: &Path) -> Result<(), CowError> {
    let git_file = destination.join(".git");
    fs::rename(&git_file, staging.join(".git"))
        .map_err(|error| CowError::from_io("moving worktree .git file", &git_file, error))?;
    fs::remove_dir(destination).map_err(|error| {
        CowError::from_io(
            "removing placeholder worktree directory",
            destination,
            error,
        )
    })?;
    transaction::rename_noreplace(staging, destination).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            CowError::DestinationExists {
                path: destination.to_path_buf(),
            }
        } else {
            CowError::from_io("exposing seeded worktree", destination, error)
        }
    })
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

fn git_allow_failure<I, S>(directory: &Path, args: I) -> Result<(), CowError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    command(directory, args)
        .output()
        .map(drop)
        .map_err(|error| CowError::from_io("running git", directory, error))
}

/// Undoes a partly finished seed. Each step is best-effort, because cleanup
/// runs while an earlier error is already being returned.
struct Cleanup {
    source: PathBuf,
    staging: Option<PathBuf>,
    worktree: Option<PathBuf>,
    branch: Option<String>,
}

impl Cleanup {
    fn disarm(&mut self) {
        self.staging = None;
        self.worktree = None;
        self.branch = None;
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(staging) = self.staging.take() {
            let _ = transaction::remove_private(&staging);
        }
        if let Some(worktree) = self.worktree.take() {
            let mut remove = vec![
                OsStr::new("worktree"),
                OsStr::new("remove"),
                "--force".as_ref(),
            ];
            remove.push(worktree.as_os_str());
            let _ = git_allow_failure(&self.source, remove);
            let _ = transaction::remove_private(&worktree);
            let _ = git_allow_failure(&self.source, ["worktree", "prune"]);
        }
        if let Some(branch) = self.branch.take() {
            let _ = git_allow_failure(&self.source, ["branch", "-q", "-D", branch.as_str()]);
        }
    }
}
