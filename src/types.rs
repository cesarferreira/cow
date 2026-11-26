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
    /// Seeding requires copy-on-write by default. Without it, the seed would be
    /// a full physical copy of the source, `.git` included, which is slower and
    /// larger than a plain `git worktree add`. Set `clone` to allow a copy.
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
    /// The clone of the source worktree. `destination` and stale venv paths
    /// refer to the new worktree.
    pub clone: CloneResult,
    /// The commit the new worktree has checked out.
    pub head: String,
    /// Virtualenvs that referred to the source and were therefore left out of
    /// the new worktree. Empty when `keep_stale_venvs` is set; kept venvs are
    /// then in `clone.stale_venvs`.
    pub removed_venvs: Vec<StaleVenv>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FilesystemInfo {
    pub path: PathBuf,
    pub platform: String,
    pub filesystem: Option<String>,
    pub cow_supported: CowCapability,
    pub preferred_strategy: CloneStrategy,
}
