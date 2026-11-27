use std::{path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyPreference {
    #[default]
    Auto,
    Cow,
    Copy,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloneStrategy {
    ApfsClone,
    Reflink,
    Copy,
}

impl CloneStrategy {
    pub const fn is_cow(self) -> bool {
        !matches!(self, Self::Copy)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CowCapability {
    Supported,
    Unavailable,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CloneOptions {
    pub strategy: StrategyPreference,
}

impl CloneOptions {
    pub const fn copy() -> Self {
        Self {
            strategy: StrategyPreference::Copy,
        }
    }

    pub const fn require_cow() -> Self {
        Self {
            strategy: StrategyPreference::Cow,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CloneResult {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub strategy: CloneStrategy,
    pub logical_bytes: u64,
    pub files: u64,
    /// Sockets and FIFOs found in the source and left out of the destination.
    pub skipped: u64,
    /// Python virtualenvs in the destination that still refer to the source
    /// by absolute path. See [`StaleVenv`].
    pub stale_venvs: Vec<StaleVenv>,
    pub duration: Duration,
}

/// A Python virtualenv copied into the destination that still embeds the
/// source's absolute path. Its scripts run from, and its editable installs
/// import, the source directory rather than the clone. Recreate it in the
/// clone before using it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaleVenv {
    /// The venv's root directory in the destination.
    pub path: PathBuf,
    /// Files that refer to the source, relative to `path`.
    pub files: Vec<PathBuf>,
}

/// Which commit a seeded worktree checks out. These map to the forms of
/// `git worktree add`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorktreeTarget {
    /// Create `name` at `start` (default `HEAD`), like `git worktree add -b`.
    NewBranch { name: String, start: Option<String> },
    /// Check out an existing branch that no other worktree has checked out.
    Branch(String),
    /// Detach `HEAD` at a commit (default `HEAD`), like `--detach`.
    Detached(Option<String>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SeedOptions {
    pub target: WorktreeTarget,
    pub clone: CloneOptions,
    /// Keep virtualenvs that refer to the source instead of removing them.
    /// A kept one silently runs the source's code; a removed one fails loudly
    /// until it is recreated, for example with `uv sync`.
    pub keep_stale_venvs: bool,
}

impl SeedOptions {
    /// Seeding requires copy-on-write by default. Without it, every ignored
    /// cache, such as `node_modules`, would be physically copied. Set `clone`
    /// to allow that.
    pub fn new(target: WorktreeTarget) -> Self {
        Self {
            target,
            clone: CloneOptions::require_cow(),
            keep_stale_venvs: false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SeedResult {
    pub source: PathBuf,
    pub destination: PathBuf,
    /// The commit the new worktree has checked out.
    pub head: String,
    /// How the ignored entries were cloned: `None` when there were none,
    /// `Copy` when any of them fell back to a physical copy.
    pub strategy: Option<CloneStrategy>,
    /// The `.worktreeinclude` file that selected the entries, or `None` when
    /// the source has none and every ignored entry was eligible.
    pub include_file: Option<PathBuf>,
    /// Ignored entries carried over from the source, relative to the worktree
    /// root. A wholly ignored directory is one entry.
    pub entries: Vec<PathBuf>,
    /// Ignored entries left out because the include file does not match them.
    pub not_included: u64,
    pub logical_bytes: u64,
    pub files: u64,
    /// Sockets and FIFOs left out of the carried entries.
    pub skipped: u64,
    /// Kept virtualenvs that still refer to the source. Only filled when
    /// [`SeedOptions::keep_stale_venvs`] is set.
    pub stale_venvs: Vec<StaleVenv>,
    /// Virtualenvs that referred to the source and were therefore left out of
    /// the new worktree.
    pub removed_venvs: Vec<StaleVenv>,
    pub duration: Duration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FilesystemInfo {
    pub path: PathBuf,
    pub platform: String,
    pub filesystem: Option<String>,
    pub cow_supported: CowCapability,
    pub preferred_strategy: CloneStrategy,
}
