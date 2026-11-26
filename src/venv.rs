//! Python virtual environments are not relocatable. They embed the absolute
//! path they were created at in script shebangs, `activate` scripts,
//! `pyvenv.cfg`, and editable-install `.pth` files. In a clone, those still
//! point at the source: `pip` and `pytest` run from the source's venv, and
//! editable imports load the source's code. Nothing fails loudly, so the clone
//! looks healthy while it silently uses the original directory.
//!
//! This module reports such venvs; it never rewrites them.

use std::{
    fs::{self, File},
    io::Read,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use crate::StaleVenv;

/// The file whose presence marks a directory as a venv root.
pub(crate) const MARKER: &str = "pyvenv.cfg";

/// Every reference seen in real venvs sits near the start of its file
/// (`activate` sets `VIRTUAL_ENV` within its first few KiB), so a bounded
/// read keeps compiled executables in `bin/` cheap to check.
const SCAN_LIMIT: u64 = 64 * 1024;

/// Checks each venv root found during the walk for references to the source.
///
/// `roots` are directories inside `private`, the not-yet-exposed tree that
/// becomes `destination`; reported paths use `destination`. Detection is
/// best-effort: an unreadable file is not a reason to fail a finished clone.
pub(crate) fn find_stale(
    roots: &[PathBuf],
    private: &Path,
    destination: &Path,
    source_paths: &[PathBuf],
) -> Vec<StaleVenv> {
    let needles: Vec<&[u8]> = source_paths
        .iter()
        .map(|path| path.as_os_str().as_bytes())
        .filter(|bytes| bytes.len() > 1)
        .collect();
    let mut stale = Vec::new();
    for root in roots {
        let files: Vec<PathBuf> = candidate_files(root)
            .into_iter()
            .filter(|file| refers_to_any(file, &needles))
            .filter_map(|file| file.strip_prefix(root).ok().map(Path::to_path_buf))
            .collect();
        if files.is_empty() {
            continue;
        }
        let Ok(relative) = root.strip_prefix(private) else {
            continue;
        };
        stale.push(StaleVenv {
            path: destination.join(relative),
            files,
        });
    }
    stale.sort_by(|left, right| left.path.cmp(&right.path));
    stale
}

/// The files where venv tooling writes absolute paths: the marker, everything
/// in `bin/`, and the `.pth` and `direct_url.json` files that editable
/// installs leave in `site-packages`.
fn candidate_files(root: &Path) -> Vec<PathBuf> {
    let mut files = vec![root.join(MARKER)];
    files.extend(entries(&root.join("bin")));
    for python in entries(&root.join("lib")) {
        if !is_real_directory(&python) {
            continue;
        }
        for entry in entries(&python.join("site-packages")) {
            let name = entry
                .file_name()
                .map(OsStrExt::as_bytes)
                .unwrap_or_default();
            if name.ends_with(b".pth") {
                files.push(entry);
            } else if name.ends_with(b".dist-info") && is_real_directory(&entry) {
                files.push(entry.join("direct_url.json"));
            }
        }
    }
    files
}

fn entries(directory: &Path) -> Vec<PathBuf> {
    let Ok(read) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = read.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    paths
}

fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// Symlinks are judged by their target; regular files by their leading bytes.
/// Nothing here follows a symlink, so a link cannot pull in an outside file.
fn refers_to_any(path: &Path, needles: &[&[u8]]) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if metadata.file_type().is_symlink() {
        let Ok(target) = fs::read_link(path) else {
            return false;
        };
        bytes.extend_from_slice(target.as_os_str().as_bytes());
    } else if metadata.is_file() {
        let Ok(file) = File::open(path) else {
            return false;
        };
        if file.take(SCAN_LIMIT).read_to_end(&mut bytes).is_err() {
            return false;
        }
    } else {
        return false;
    }
    needles.iter().any(|needle| contains_path(&bytes, needle))
}

/// Finds `needle` as a whole path: `/a/project` matches `/a/project/.venv`
/// and `'/a/project'`, but not the sibling `/a/project-old`.
fn contains_path(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .enumerate()
        .any(|(start, window)| {
            window == needle
                && haystack
                    .get(start + needle.len())
                    .is_none_or(|next| !continues_component(*next))
        })
}

fn continues_component(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'+' | b'@')
        || byte >= 0x80
}

#[cfg(test)]
mod tests {
    use super::contains_path;

    #[test]
    fn matches_the_source_only_as_a_whole_path() {
        let source = b"/work/project";
        assert!(contains_path(b"#!/work/project/.venv/bin/python\n", source));
        assert!(contains_path(b"VIRTUAL_ENV='/work/project'\n", source));
        assert!(contains_path(b"/work/project", source));
        assert!(contains_path(b"file:///work/project\"", source));
        assert!(!contains_path(b"#!/work/project-old/bin/python", source));
        assert!(!contains_path(b"/work/project2/src", source));
        assert!(!contains_path(b"/work/project.bak", source));
        assert!(!contains_path(b"/work/proj", source));
    }

    #[test]
    fn a_later_whole_match_counts_after_a_prefix_only_match() {
        assert!(contains_path(
            b"/work/project-old:/work/project/src",
            b"/work/project"
        ));
    }
}
