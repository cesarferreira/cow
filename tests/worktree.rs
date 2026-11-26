use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use cow::{CloneOptions, CowError, SeedOptions, WorktreeTarget, seed_worktree};
use filetime::FileTime;

fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args([
            "-c",
            "user.name=cow",
            "-c",
            "user.email=cow@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Tests run without assuming a CoW filesystem.
fn options(target: WorktreeTarget) -> SeedOptions {
    SeedOptions {
        clone: CloneOptions::default(),
        ..SeedOptions::new(target)
    }
}

fn new_branch(name: &str, start: Option<&str>) -> WorktreeTarget {
    WorktreeTarget::NewBranch {
        name: name.into(),
        start: start.map(Into::into),
    }
}

/// A repository on `main` (commit A) with a `feature` branch (commit B) that
/// changes, deletes, and adds a file. The worktree also holds an ignored
/// cache, an untracked file, and an uncommitted edit.
fn repository(root: &Path) -> PathBuf {
    let source = root.join("project");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    fs::write(source.join(".gitignore"), "cache/\n.venv/\n").unwrap();
    fs::write(source.join("keep.txt"), "same\n").unwrap();
    fs::write(source.join("changes.txt"), "a\n").unwrap();
    fs::write(source.join("gone.txt"), "gone\n").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-q", "-m", "A"]);
    git(&source, &["switch", "-q", "-c", "feature"]);
    fs::write(source.join("changes.txt"), "b\n").unwrap();
    fs::write(source.join("added.txt"), "added\n").unwrap();
    git(&source, &["rm", "-q", "gone.txt"]);
    git(&source, &["add", "."]);
    git(&source, &["commit", "-q", "-m", "B"]);
    git(&source, &["switch", "-q", "main"]);

    fs::create_dir(source.join("cache")).unwrap();
    fs::write(source.join("cache/blob"), "expensive\n").unwrap();
    fs::write(source.join("wip.txt"), "work in progress\n").unwrap();
    fs::write(source.join("changes.txt"), "a\nuncommitted\n").unwrap();
    let old = FileTime::from_unix_time(1_000_000_000, 0);
    filetime::set_file_mtime(source.join("keep.txt"), old).unwrap();
    source
}

fn leftovers(parent: &Path) -> Vec<String> {
    fs::read_dir(parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".cow-"))
        .collect()
}

#[test]
fn seeded_worktree_matches_the_target_commit_and_keeps_ignored_files() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    let destination = root.path().join("seeded");

    let result = seed_worktree(
        &source,
        &destination,
        options(new_branch("seeded", Some("feature"))),
    )
    .unwrap();

    let destination = destination.canonicalize().unwrap();
    assert_eq!(result.clone.destination, destination);
    assert_eq!(result.head, git(&source, &["rev-parse", "feature"]).trim());
    assert_eq!(
        git(&destination, &["branch", "--show-current"]).trim(),
        "seeded"
    );
    assert_eq!(git(&destination, &["status", "--porcelain"]), "");

    assert_eq!(
        fs::read_to_string(destination.join("changes.txt")).unwrap(),
        "b\n"
    );
    assert!(destination.join("added.txt").is_file());
    assert!(!destination.join("gone.txt").exists());
    assert!(!destination.join("wip.txt").exists());
    assert_eq!(
        fs::read_to_string(destination.join("cache/blob")).unwrap(),
        "expensive\n"
    );
    assert!(destination.join(".git").is_file());

    assert_eq!(
        fs::read_to_string(source.join("changes.txt")).unwrap(),
        "a\nuncommitted\n"
    );
    assert!(source.join("wip.txt").is_file());
    assert!(git(&source, &["worktree", "list"]).contains("[seeded]"));
    assert!(leftovers(root.path()).is_empty());
}

#[test]
fn files_that_already_match_the_target_are_not_rewritten() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    let destination = root.path().join("seeded");

    seed_worktree(
        &source,
        &destination,
        options(new_branch("seeded", Some("feature"))),
    )
    .unwrap();

    // Git would give a rewritten file a new modification time; a kept clone
    // still has the source's old one.
    let mtime = |path: &Path| FileTime::from_last_modification_time(&fs::metadata(path).unwrap());
    assert_eq!(
        mtime(&destination.join("keep.txt")),
        FileTime::from_unix_time(1_000_000_000, 0)
    );
    assert_ne!(
        mtime(&destination.join("changes.txt")),
        mtime(&source.join("changes.txt"))
    );
}

#[test]
fn detached_and_existing_branch_targets() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());

    let detached = root.path().join("detached");
    let result =
        seed_worktree(&source, &detached, options(WorktreeTarget::Detached(None))).unwrap();
    assert_eq!(result.head, git(&source, &["rev-parse", "HEAD"]).trim());
    assert_eq!(git(&detached, &["branch", "--show-current"]).trim(), "");
    assert_eq!(
        fs::read_to_string(detached.join("changes.txt")).unwrap(),
        "a\n"
    );

    let existing = root.path().join("existing");
    seed_worktree(
        &source,
        &existing,
        options(WorktreeTarget::Branch("feature".into())),
    )
    .unwrap();
    assert_eq!(
        git(&existing, &["branch", "--show-current"]).trim(),
        "feature"
    );
    assert_eq!(git(&existing, &["status", "--porcelain"]), "");
}

#[test]
fn a_linked_worktree_can_be_the_source() {
    let root = tempfile::tempdir().unwrap();
    let main = repository(root.path());
    let linked = root.path().join("linked");
    seed_worktree(&main, &linked, options(new_branch("linked", None))).unwrap();

    let second = root.path().join("second");
    seed_worktree(
        &linked,
        &second,
        options(new_branch("second", Some("feature"))),
    )
    .unwrap();

    assert!(second.join("cache/blob").is_file());
    assert_eq!(git(&second, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(second.join("changes.txt")).unwrap(),
        "b\n"
    );
}

#[test]
fn linked_worktrees_nested_in_the_source_are_left_out() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    let nested = source.join("lanes/nested");
    git(
        &source,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "nested",
            nested.to_str().unwrap(),
        ],
    );

    let destination = root.path().join("seeded");
    seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap();

    assert!(!destination.join("lanes/nested").exists());
    assert!(nested.join(".git").is_file());
}

#[test]
fn a_failed_worktree_add_leaves_nothing_behind() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    let destination = root.path().join("seeded");
    let before = git(&source, &["worktree", "list", "--porcelain"]);

    // `main` already exists, so `git worktree add -b main` fails after the
    // clone has been staged.
    let error =
        seed_worktree(&source, &destination, options(new_branch("main", None))).unwrap_err();

    assert!(matches!(error, CowError::Git { .. }), "{error}");
    assert!(!destination.exists());
    assert!(leftovers(root.path()).is_empty());
    assert_eq!(git(&source, &["worktree", "list", "--porcelain"]), before);
    assert_eq!(
        git(&source, &["rev-parse", "--verify", "-q", "main"]).len(),
        41
    );
}

#[test]
fn rejects_paths_that_are_not_a_worktree_top_level() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    fs::create_dir(source.join("sub")).unwrap();
    let plain = root.path().join("plain");
    fs::create_dir(&plain).unwrap();

    for path in [source.join("sub"), plain] {
        let error = seed_worktree(
            &path,
            root.path().join("seeded"),
            options(new_branch("seeded", None)),
        )
        .unwrap_err();
        assert!(matches!(error, CowError::NotAWorktree { .. }), "{error}");
    }
}

#[test]
fn rejects_repositories_with_submodules() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    fs::write(source.join(".gitmodules"), "").unwrap();

    let error = seed_worktree(
        &source,
        root.path().join("seeded"),
        options(new_branch("seeded", None)),
    )
    .unwrap_err();
    assert!(matches!(error, CowError::SubmodulesUnsupported { .. }));
    assert!(leftovers(root.path()).is_empty());
}

#[test]
fn rejects_an_existing_destination() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    let destination = root.path().join("seeded");
    fs::create_dir(&destination).unwrap();

    let error =
        seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap_err();
    assert!(matches!(error, CowError::DestinationExists { .. }));
    assert_eq!(git(&source, &["branch", "--list", "seeded"]), "");
}

fn write_stale_venv(source: &Path) {
    fs::create_dir_all(source.join(".venv/bin")).unwrap();
    fs::write(
        source.join(".venv/pyvenv.cfg"),
        format!(
            "home = /usr/bin\ncommand = python -m venv {}/.venv\n",
            source.display()
        ),
    )
    .unwrap();
}

#[test]
fn stale_venvs_are_left_out_and_reported() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    write_stale_venv(&source);

    let destination = root.path().join("seeded");
    let result = seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap();

    let destination = destination.canonicalize().unwrap();
    assert!(!destination.join(".venv").exists());
    assert!(source.join(".venv/pyvenv.cfg").is_file());
    assert!(result.clone.stale_venvs.is_empty());
    assert_eq!(result.removed_venvs.len(), 1);
    assert_eq!(result.removed_venvs[0].path, destination.join(".venv"));
    assert!(destination.join("cache/blob").is_file());
}

#[test]
fn stale_venvs_can_be_kept() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    write_stale_venv(&source);

    let destination = root.path().join("seeded");
    let result = seed_worktree(
        &source,
        &destination,
        SeedOptions {
            keep_stale_venvs: true,
            ..options(new_branch("seeded", None))
        },
    )
    .unwrap();

    let destination = destination.canonicalize().unwrap();
    assert!(destination.join(".venv/pyvenv.cfg").is_file());
    assert!(result.removed_venvs.is_empty());
    assert_eq!(result.clone.stale_venvs.len(), 1);
    assert_eq!(result.clone.stale_venvs[0].path, destination.join(".venv"));
}

#[test]
fn other_version_control_directories_are_left_out() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    fs::write(source.join(".gitignore"), "cache/\n.venv/\n.jj/\n").unwrap();
    git(&source, &["commit", "-q", "-am", "ignore jj"]);
    fs::create_dir_all(source.join(".jj/repo")).unwrap();
    fs::write(source.join(".jj/repo/store"), "jj").unwrap();

    let destination = root.path().join("seeded");
    seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap();

    assert!(!destination.join(".jj").exists());
    assert!(source.join(".jj/repo/store").is_file());
}

#[test]
fn seeding_requires_cow_by_default() {
    let options = SeedOptions::new(new_branch("seeded", None));
    assert_eq!(options.clone, CloneOptions::require_cow());
}
