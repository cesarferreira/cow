use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Command,
};

use cow::{CloneOptions, CowError, SeedOptions, WorktreeTarget, seed_worktree};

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

const GITIGNORE: &str = "cache/\n.venv/\n.env\n*.generated\nlanes/\n.worktrees/\n.jj/\n";

/// A repository on `main` (commit A) with a `feature` branch (commit B) that
/// changes, deletes, and adds a file. The worktree also holds ignored caches,
/// an untracked file, and an uncommitted edit.
fn repository(root: &Path) -> PathBuf {
    let source = root.join("project");
    fs::create_dir_all(source.join("src")).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    fs::write(source.join(".gitignore"), GITIGNORE).unwrap();
    fs::write(source.join("src/lib.rs"), "lib\n").unwrap();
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
    fs::write(source.join(".env"), "SECRET=1\n").unwrap();
    fs::write(source.join("src/schema.generated"), "generated\n").unwrap();
    fs::write(source.join("wip.txt"), "work in progress\n").unwrap();
    fs::write(source.join("changes.txt"), "a\nuncommitted\n").unwrap();
    source
}

fn leftovers(parent: &Path) -> Vec<String> {
    fs::read_dir(parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".cow-"))
        .collect()
}

fn sorted(paths: &[PathBuf]) -> Vec<String> {
    let mut names: Vec<String> = paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn seeded_worktree_checks_out_the_target_and_carries_ignored_files() {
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
    assert_eq!(result.destination, destination);
    assert_eq!(result.source, source.canonicalize().unwrap());
    assert_eq!(result.head, git(&source, &["rev-parse", "feature"]).trim());
    assert_eq!(
        git(&destination, &["branch", "--show-current"]).trim(),
        "seeded"
    );
    assert_eq!(git(&destination, &["status", "--porcelain"]), "");
    assert_eq!(
        sorted(&result.entries),
        [".env", "cache", "src/schema.generated"]
    );
    assert_eq!(result.files, 3);
    assert!(result.strategy.is_some());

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
    assert!(destination.join(".env").is_file());
    assert!(destination.join("src/schema.generated").is_file());

    assert_eq!(
        fs::read_to_string(source.join("changes.txt")).unwrap(),
        "a\nuncommitted\n"
    );
    assert!(git(&source, &["worktree", "list"]).contains("[seeded]"));
    assert!(leftovers(root.path()).is_empty());
    assert!(leftovers(&destination).is_empty());
}

#[test]
fn carried_files_are_independent_of_the_source() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    let destination = root.path().join("seeded");
    seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap();

    fs::write(destination.join("cache/blob"), "changed\n").unwrap();
    assert_eq!(
        fs::read_to_string(source.join("cache/blob")).unwrap(),
        "expensive\n"
    );
}

#[test]
fn ignored_symlinks_are_recreated_verbatim() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    symlink("cache/blob", source.join("link.generated")).unwrap();

    let destination = root.path().join("seeded");
    seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap();

    assert_eq!(
        fs::read_link(destination.join("link.generated")).unwrap(),
        Path::new("cache/blob")
    );
}

#[test]
fn entries_below_a_checked_out_symlink_are_skipped() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    // On `linked`, `src` is a symlink out of the worktree. The source's
    // ignored `src/schema.generated` must not be written through it.
    git(&source, &["switch", "-q", "-c", "linked"]);
    git(&source, &["rm", "-q", "-r", "--cached", "src"]);
    let moved = root.path().join("src-moved");
    fs::rename(source.join("src"), &moved).unwrap();
    symlink(&outside, source.join("src")).unwrap();
    git(&source, &["add", "src"]);
    git(&source, &["commit", "-q", "-m", "symlinked src"]);
    fs::remove_file(source.join("src")).unwrap();
    git(&source, &["switch", "-q", "-f", "main"]);
    fs::write(source.join("src/schema.generated"), "generated\n").unwrap();

    let destination = root.path().join("seeded");
    let result = seed_worktree(
        &source,
        &destination,
        options(WorktreeTarget::Branch("linked".into())),
    )
    .unwrap();

    assert!(destination.join("src").is_symlink());
    assert!(!outside.join("schema.generated").exists());
    assert!(!sorted(&result.entries).contains(&"src/schema.generated".into()));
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
    assert!(existing.join("cache/blob").is_file());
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
}

#[test]
fn ignored_directories_holding_other_worktrees_are_left_out() {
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

    assert!(!destination.join("lanes").exists());
    assert!(destination.join("cache/blob").is_file());
}

#[test]
fn a_destination_inside_an_ignored_directory_of_the_source_does_not_recurse() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    fs::create_dir(source.join(".worktrees")).unwrap();
    let destination = source.join(".worktrees/lane");

    seed_worktree(&source, &destination, options(new_branch("lane", None))).unwrap();

    assert!(!destination.join(".worktrees").exists());
    assert!(destination.join("cache/blob").is_file());
}

#[test]
fn a_failed_worktree_add_leaves_nothing_behind() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    let destination = root.path().join("seeded");
    let before = git(&source, &["worktree", "list", "--porcelain"]);

    // `main` already exists, so `git worktree add -b main` fails.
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
fn a_failure_after_the_checkout_removes_the_worktree_and_new_branch() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    let destination = root.path().join("seeded");
    let before = git(&source, &["worktree", "list", "--porcelain"]);

    // This test filesystem is not guaranteed to support CoW. Where it does,
    // the seed succeeds and there is nothing to clean up.
    let result = seed_worktree(
        &source,
        &destination,
        SeedOptions::new(new_branch("seeded", None)),
    );
    if let Err(error) = result {
        assert!(matches!(error, CowError::CowUnsupported { .. }), "{error}");
        assert!(!destination.exists());
        assert_eq!(git(&source, &["worktree", "list", "--porcelain"]), before);
        assert_eq!(git(&source, &["branch", "--list", "seeded"]), "");
    } else {
        eprintln!("skipped: this filesystem supports CoW");
    }
}

#[test]
fn rejects_paths_that_are_not_a_worktree_top_level() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    let plain = root.path().join("plain");
    fs::create_dir(&plain).unwrap();

    for path in [source.join("src"), plain] {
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
    assert!(result.stale_venvs.is_empty());
    assert_eq!(result.removed_venvs.len(), 1);
    assert_eq!(result.removed_venvs[0].path, destination.join(".venv"));
    assert!(destination.join("cache/blob").is_file());
}

#[test]
fn venvs_inside_an_ignored_directory_are_matched_against_the_worktree_root() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    // An editable install records the project's source directory, not the
    // venv's own path.
    let site = source.join("cache/env/lib/python3.13/site-packages");
    fs::create_dir_all(&site).unwrap();
    fs::write(source.join("cache/env/pyvenv.cfg"), "home = /usr/bin\n").unwrap();
    fs::write(
        site.join("__editable__.demo.pth"),
        format!("{}/src\n", source.display()),
    )
    .unwrap();

    let destination = root.path().join("seeded");
    let result = seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap();

    assert_eq!(result.removed_venvs.len(), 1);
    assert!(!destination.join("cache/env").exists());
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
    assert_eq!(result.stale_venvs.len(), 1);
    assert_eq!(result.stale_venvs[0].path, destination.join(".venv"));
}

#[test]
fn other_version_control_directories_are_left_out() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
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

#[test]
fn a_worktreeinclude_file_selects_the_carried_entries() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    fs::create_dir_all(source.join("cache/nested")).unwrap();
    fs::write(source.join("cache/nested/deep"), "deep\n").unwrap();
    // `cache/` matches the directory, `*.generated` a file in a subdirectory,
    // `wip.txt` an untracked file that is not ignored, and `!.env` nothing,
    // because `.env` is not otherwise included.
    fs::write(
        source.join(".worktreeinclude"),
        "# caches only\ncache/\n*.generated\nwip.txt\n!.env\n",
    )
    .unwrap();
    let destination = root.path().join("seeded");

    let result = seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap();

    assert_eq!(sorted(&result.entries), ["cache", "src/schema.generated"]);
    assert_eq!(
        result.include_file,
        Some(source.canonicalize().unwrap().join(".worktreeinclude"))
    );
    assert_eq!(result.not_included, 1);
    assert!(destination.join("cache/nested/deep").is_file());
    assert!(!destination.join(".env").exists());
    assert!(!destination.join("wip.txt").exists());
}

#[test]
fn a_negated_include_pattern_leaves_an_entry_out() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    fs::write(source.join(".worktreeinclude"), "*\n!cache/\n").unwrap();
    let destination = root.path().join("seeded");

    let result = seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap();

    assert_eq!(sorted(&result.entries), [".env", "src/schema.generated"]);
    assert!(!destination.join("cache").exists());
}

#[test]
fn an_include_pattern_matches_through_a_parent_directory() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    fs::write(source.join(".worktreeinclude"), "src/\n").unwrap();
    let destination = root.path().join("seeded");

    let result = seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap();

    assert_eq!(sorted(&result.entries), ["src/schema.generated"]);
    assert_eq!(result.not_included, 2);
}

#[test]
fn without_a_worktreeinclude_file_every_ignored_entry_is_eligible() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    let destination = root.path().join("seeded");

    let result = seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap();

    assert_eq!(result.include_file, None);
    assert_eq!(result.not_included, 0);
}

#[test]
fn an_include_path_that_is_not_a_file_is_rejected_before_the_checkout() {
    let root = tempfile::tempdir().unwrap();
    let source = repository(root.path());
    fs::create_dir(source.join(".worktreeinclude")).unwrap();
    let destination = root.path().join("seeded");

    let error =
        seed_worktree(&source, &destination, options(new_branch("seeded", None))).unwrap_err();

    assert!(matches!(error, CowError::Io { .. }), "{error:?}");
    assert!(!destination.exists());
    assert_eq!(git(&source, &["branch", "--list", "seeded"]), "");
}
