//! Compares three ways to create a worktree that has the source's ignored
//! caches in place:
//!
//! - `worktree`: plain `git worktree add --detach`, the baseline. It has no
//!   ignored files.
//! - `seed`: [`cow::seed_worktree`], which clones the whole worktree and lets
//!   Git fix the tracked files that differ.
//! - `checkout+ignored`: Worktrunk's design. `git worktree add`, then clone
//!   only the entries `git ls-files --others --ignored --directory` lists.
//!
//! Run it on a real repository, on the volume you care about:
//!
//! ```text
//! cargo run --release --example seed_bench -- --repo ~/code/project
//! ```
//!
//! Without `--repo`, it generates a synthetic repository first. Worktrees are
//! created in a scratch directory next to the repository, so they are on the
//! same volume, and removed after each run.

use std::{
    ffi::CString,
    fs,
    os::unix::{ffi::OsStrExt, fs::symlink},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use clap::Parser;
use cow::{CloneOptions, SeedOptions, WorktreeTarget, clone_dir, seed_worktree};

#[derive(Parser)]
struct Args {
    /// Repository worktree to benchmark. Generates a synthetic one if absent.
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Measured runs per method, after one unmeasured warm-up run.
    #[arg(long, default_value_t = 5)]
    runs: usize,
    /// Fail instead of falling back to a physical copy.
    #[arg(long)]
    require_cow: bool,
    /// Synthetic fixture: tracked files.
    #[arg(long, default_value_t = 20_000)]
    tracked: usize,
    /// Synthetic fixture: ignored files under node_modules/ and build/.
    #[arg(long, default_value_t = 40_000)]
    ignored: usize,
    /// Methods to run (comma-separated).
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "worktree,seed,checkout+ignored"
    )]
    methods: Vec<String>,
}

struct Sample {
    time: Duration,
    allocated: i64,
    detail: String,
}

fn main() {
    let args = Args::parse();
    let scratch = match &args.repo {
        Some(repo) => {
            let parent = fs::canonicalize(repo)
                .unwrap()
                .parent()
                .unwrap()
                .to_path_buf();
            unique_dir(&parent, ".cow-bench")
        }
        None => unique_dir(&std::env::current_dir().unwrap(), ".cow-bench"),
    };
    let _cleanup = RemoveOnDrop(scratch.clone());
    let source = match &args.repo {
        Some(repo) => fs::canonicalize(repo).unwrap(),
        None => {
            let source = scratch.join("fixture");
            eprintln!(
                "generating fixture: {} tracked, {} ignored files",
                args.tracked, args.ignored
            );
            generate_fixture(&source, args.tracked, args.ignored);
            source
        }
    };
    let options = if args.require_cow {
        CloneOptions::require_cow()
    } else {
        CloneOptions::default()
    };

    println!("source: {}", source.display());
    println!(
        "tracked files: {}, ignored entries: {}",
        git(&source, &["ls-files", "-z"])
            .split('\0')
            .filter(|s| !s.is_empty())
            .count(),
        ignored_entries(&source).len()
    );
    println!();
    println!(
        "{:<18} {:>9} {:>9} {:>9} {:>12}  detail",
        "method", "median", "min", "max", "allocated"
    );

    for method in &args.methods {
        let mut samples = Vec::new();
        for run in 0..=args.runs {
            let destination = scratch.join(format!("{}-{run}", method.replace('+', "-")));
            let before = used_bytes(&scratch);
            let started = Instant::now();
            let detail = match method.as_str() {
                "worktree" => {
                    worktree_add(&source, &destination);
                    String::from("no ignored files")
                }
                "seed" => {
                    let result = seed_worktree(
                        &source,
                        &destination,
                        SeedOptions {
                            clone: options,
                            ..SeedOptions::new(WorktreeTarget::Detached(None))
                        },
                    )
                    .unwrap();
                    format!(
                        "{:?}, {} venvs removed",
                        result.clone.strategy,
                        result.removed_venvs.len()
                    )
                }
                "checkout+ignored" => {
                    worktree_add(&source, &destination);
                    copy_ignored(&source, &destination, options)
                }
                other => panic!("unknown method {other}"),
            };
            let time = started.elapsed();
            let allocated = used_bytes(&scratch) as i64 - before as i64;
            assert_clean(&destination);
            remove_worktree(&source, &destination);
            if run > 0 {
                samples.push(Sample {
                    time,
                    allocated,
                    detail,
                });
            }
        }
        report(method, &mut samples);
    }
}

fn report(method: &str, samples: &mut [Sample]) {
    let mut times: Vec<Duration> = samples.iter().map(|s| s.time).collect();
    times.sort();
    let mut allocated: Vec<i64> = samples.iter().map(|s| s.allocated).collect();
    allocated.sort();
    let ms = |d: Duration| format!("{:.0} ms", d.as_secs_f64() * 1000.0);
    println!(
        "{:<18} {:>9} {:>9} {:>9} {:>9} MiB  {}",
        method,
        ms(times[times.len() / 2]),
        ms(times[0]),
        ms(times[times.len() - 1]),
        allocated[allocated.len() / 2] / (1024 * 1024),
        samples[0].detail
    );
}

/// Worktrunk's `copy-ignored`: clone each wholly ignored directory as a tree,
/// and each ignored file on its own.
fn copy_ignored(source: &Path, destination: &Path, options: CloneOptions) -> String {
    let mut strategies = std::collections::BTreeMap::new();
    for entry in ignored_entries(source) {
        let from = source.join(&entry);
        let to = destination.join(&entry);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let Ok(metadata) = fs::symlink_metadata(&from) else {
            continue;
        };
        if metadata.is_dir() {
            let result = clone_dir(&from, &to, options).unwrap();
            *strategies
                .entry(format!("{:?}", result.strategy))
                .or_insert(0) += 1;
        } else if metadata.file_type().is_symlink() {
            symlink(fs::read_link(&from).unwrap(), &to).unwrap();
        } else if metadata.is_file() {
            // std::fs::copy clones with fclonefileat on macOS and uses
            // copy_file_range on Linux, which reflinks where supported.
            fs::copy(&from, &to).unwrap();
            *strategies.entry(String::from("file")).or_insert(0) += 1;
        }
    }
    format!("{strategies:?}")
}

fn ignored_entries(source: &Path) -> Vec<String> {
    git(
        source,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )
    .split('\0')
    .filter(|entry| !entry.is_empty())
    .map(|entry| entry.trim_end_matches('/').to_owned())
    .collect()
}

fn worktree_add(source: &Path, destination: &Path) {
    git(
        source,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            destination.to_str().unwrap(),
        ],
    );
}

fn remove_worktree(source: &Path, destination: &Path) {
    git(
        source,
        &[
            "worktree",
            "remove",
            "--force",
            destination.to_str().unwrap(),
        ],
    );
}

fn assert_clean(destination: &Path) {
    let status = git(
        destination,
        &["status", "--porcelain", "--untracked-files=no"],
    );
    assert!(
        status.is_empty(),
        "{} is not clean:\n{status}",
        destination.display()
    );
}

fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args([
            "-c",
            "user.name=bench",
            "-c",
            "user.email=bench@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Bytes in use on the filesystem holding `path`. Approximate: other activity
/// on the volume shows up too.
fn used_bytes(path: &Path) -> u64 {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: statvfs writes into a zeroed struct through a valid pointer.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::statvfs(path.as_ptr(), &mut stat) };
    assert_eq!(result, 0, "statvfs failed");
    (stat.f_blocks as u64 - stat.f_bfree as u64) * stat.f_frsize as u64
}

fn unique_dir(parent: &Path, prefix: &str) -> PathBuf {
    let path = parent.join(format!("{prefix}-{}", std::process::id()));
    fs::create_dir(&path).unwrap();
    path
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Small tracked sources in a package tree, a few larger tracked assets, and
/// ignored dependencies and build outputs.
fn generate_fixture(source: &Path, tracked: usize, ignored: usize) {
    fs::create_dir_all(source).unwrap();
    git(source, &["init", "-q", "-b", "main"]);
    fs::write(source.join(".gitignore"), "node_modules/\nbuild/\n").unwrap();
    let body = "x".repeat(2048);
    for index in 0..tracked {
        let directory = source.join(format!(
            "src/m{:03}/p{:02}",
            index / 1000,
            (index / 50) % 20
        ));
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join(format!("f{index}.rs")),
            format!("// {index}\n{body}"),
        )
        .unwrap();
    }
    let asset = vec![7u8; 256 * 1024];
    fs::create_dir_all(source.join("assets")).unwrap();
    for index in 0..tracked / 100 {
        let mut bytes = asset.clone();
        bytes[..8].copy_from_slice(&(index as u64).to_le_bytes());
        fs::write(source.join(format!("assets/a{index}.bin")), bytes).unwrap();
    }
    git(source, &["add", "-A"]);
    git(source, &["commit", "-q", "-m", "fixture"]);

    let dependency = "y".repeat(4096);
    for index in 0..ignored {
        let directory = if index % 4 == 0 {
            source.join(format!("build/out{}", index / 500))
        } else {
            source.join(format!("node_modules/pkg{}/lib", index / 100))
        };
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(format!("i{index}.js")), &dependency).unwrap();
    }
}
