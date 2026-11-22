use std::fs;
use std::os::unix::net::UnixListener;

use cow::{CloneOptions, CloneStrategy, CowError, clone_dir};

#[test]
fn required_cow_never_silently_copies() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("data"), "original").unwrap();

    match clone_dir(&source, &destination, CloneOptions::require_cow()) {
        Ok(result) => {
            assert!(result.strategy.is_cow());
            assert_ne!(result.strategy, CloneStrategy::Copy);
            fs::write(destination.join("data"), "changed").unwrap();
            assert_eq!(fs::read_to_string(source.join("data")).unwrap(), "original");
        }
        Err(error) => {
            eprintln!("skipped native CoW verification: {error}");
            assert!(matches!(error, CowError::CowUnsupported { .. }));
        }
    }
}

#[test]
fn automatic_strategy_always_produces_an_independent_clone() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::write(source.join("nested/data"), "original").unwrap();

    let result = clone_dir(&source, &destination, CloneOptions::default()).unwrap();
    assert_eq!(
        fs::read_to_string(destination.join("nested/data")).unwrap(),
        "original"
    );
    fs::write(source.join("nested/data"), "changed").unwrap();
    assert_eq!(
        fs::read_to_string(destination.join("nested/data")).unwrap(),
        "original"
    );
    assert!(matches!(
        result.strategy,
        CloneStrategy::ApfsClone | CloneStrategy::Reflink | CloneStrategy::Copy
    ));
}

#[test]
fn native_clone_skips_sockets_instead_of_failing() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("data"), "kept").unwrap();
    let _socket = UnixListener::bind(source.join("socket")).unwrap();

    match clone_dir(&source, &destination, CloneOptions::require_cow()) {
        Ok(result) => {
            assert_eq!(result.skipped, 1);
            assert_eq!(result.files, 1);
            assert_eq!(
                fs::read_to_string(destination.join("data")).unwrap(),
                "kept"
            );
            assert!(!destination.join("socket").exists());
        }
        Err(error) => {
            // Filesystems without reflink fail the CoW probe before the walk.
            eprintln!("skipped native CoW verification: {error}");
            assert!(matches!(error, CowError::CowUnsupported { .. }));
            assert!(!destination.exists());
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn empty_tree_reports_reflink_only_after_a_real_probe() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    fs::create_dir(&source).unwrap();

    match clone_dir(&source, &destination, CloneOptions::require_cow()) {
        Ok(result) => assert_eq!(result.strategy, CloneStrategy::Reflink),
        Err(error) => assert!(matches!(error, CowError::CowUnsupported { .. })),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_uses_reflink_when_the_workspace_filesystem_supports_it() {
    let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    std::fs::create_dir_all(&target).unwrap();
    let root = tempfile::TempDir::new_in(&target).unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("data"), "workspace-fs").unwrap();

    match clone_dir(&source, &destination, CloneOptions::require_cow()) {
        Ok(result) => {
            assert_eq!(result.strategy, CloneStrategy::Reflink);
            assert_eq!(
                fs::read_to_string(destination.join("data")).unwrap(),
                "workspace-fs"
            );
            fs::write(destination.join("data"), "changed").unwrap();
            assert_eq!(
                fs::read_to_string(source.join("data")).unwrap(),
                "workspace-fs"
            );
        }
        Err(error) => {
            eprintln!("workspace filesystem has no reflink: {error}");
            assert!(matches!(error, CowError::CowUnsupported { .. }));
        }
    }
}

/// Returns whether any extent of `path` is shared with another file, or `None`
/// when the filesystem does not report extents.
#[cfg(target_os = "linux")]
fn has_shared_extents(path: &std::path::Path) -> Option<bool> {
    use std::os::fd::AsRawFd;

    const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
    const FIEMAP_FLAG_SYNC: u32 = 0x1;
    const FIEMAP_EXTENT_SHARED: u32 = 0x2000;
    const EXTENTS: usize = 64;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Extent {
        logical: u64,
        physical: u64,
        length: u64,
        reserved64: [u64; 2],
        flags: u32,
        reserved: [u32; 3],
    }

    #[repr(C)]
    struct Fiemap {
        start: u64,
        length: u64,
        flags: u32,
        mapped_extents: u32,
        extent_count: u32,
        reserved: u32,
        extents: [Extent; EXTENTS],
    }

    let file = fs::File::open(path).unwrap();
    let mut map = Fiemap {
        start: 0,
        length: u64::MAX,
        flags: FIEMAP_FLAG_SYNC,
        mapped_extents: 0,
        extent_count: EXTENTS as u32,
        reserved: 0,
        extents: [Extent::default(); EXTENTS],
    };
    // SAFETY: `map` is a correctly sized fiemap buffer for EXTENTS extents.
    let result = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &mut map) };
    if result != 0 {
        return None;
    }
    Some(
        map.extents[..map.mapped_extents as usize]
            .iter()
            .any(|extent| extent.flags & FIEMAP_EXTENT_SHARED != 0),
    )
}

/// `--strategy copy` promises physical copies. On XFS and Btrfs,
/// `copy_file_range` silently reflinks within one filesystem, so the copy
/// path must not hand same-filesystem copies to it.
#[cfg(target_os = "linux")]
#[test]
fn copy_strategy_never_shares_blocks_on_a_reflink_filesystem() {
    let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    std::fs::create_dir_all(&target).unwrap();
    let root = tempfile::TempDir::new_in(&target).unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("data"), vec![7_u8; 1 << 20]).unwrap();
    fs::File::open(source.join("data"))
        .unwrap()
        .sync_all()
        .unwrap();

    // Prove the filesystem reflinks at all, or this test would prove nothing.
    let reflinked = root.path().join("reflinked");
    match clone_dir(&source, &reflinked, CloneOptions::require_cow()) {
        Ok(_) => {}
        Err(error) => {
            eprintln!("skipped: workspace filesystem has no reflink: {error}");
            return;
        }
    }
    if has_shared_extents(&reflinked.join("data")) != Some(true) {
        eprintln!("skipped: filesystem does not report shared extents");
        return;
    }
    fs::remove_dir_all(&reflinked).unwrap();

    let copied = root.path().join("copied");
    let result = clone_dir(
        &source,
        &copied,
        CloneOptions {
            strategy: cow::StrategyPreference::Copy,
        },
    )
    .unwrap();
    assert_eq!(result.strategy, CloneStrategy::Copy);
    assert_eq!(fs::read(copied.join("data")).unwrap(), vec![7_u8; 1 << 20]);
    assert_eq!(has_shared_extents(&copied.join("data")), Some(false));
    assert_eq!(has_shared_extents(&source.join("data")), Some(false));
}
