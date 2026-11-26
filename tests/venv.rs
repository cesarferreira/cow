use std::{fs, os::unix::fs::symlink, path::Path};

use assert_cmd::Command;
use cow::{CloneOptions, clone_dir};

/// Lays out a venv the way `python -m venv` and an editable install do, with
/// the absolute path of `project` embedded where real tools embed it.
fn write_venv(project: &Path, name: &str) {
    let venv = project.join(name);
    let site = venv.join("lib/python3.13/site-packages");
    fs::create_dir_all(venv.join("bin")).unwrap();
    fs::create_dir_all(site.join("demo-0.1.dist-info")).unwrap();
    let root = project.display();
    fs::write(
        venv.join("pyvenv.cfg"),
        format!("home = /usr/bin\ncommand = /usr/bin/python3 -m venv {root}/{name}\n"),
    )
    .unwrap();
    fs::write(
        venv.join("bin/pip"),
        format!("#!{root}/{name}/bin/python\nimport pip\n"),
    )
    .unwrap();
    fs::write(
        venv.join("bin/activate"),
        format!("deactivate () {{ :; }}\nVIRTUAL_ENV='{root}/{name}'\nexport VIRTUAL_ENV\n"),
    )
    .unwrap();
    symlink("/usr/bin/python3", venv.join("bin/python")).unwrap();
    symlink("lib", venv.join("lib64")).unwrap();
    fs::write(
        site.join("__editable__.demo-0.1.pth"),
        format!("{root}/src\n"),
    )
    .unwrap();
    fs::write(
        site.join("demo-0.1.dist-info/direct_url.json"),
        format!("{{\"url\": \"file://{root}/src\", \"dir_info\": {{\"editable\": true}}}}"),
    )
    .unwrap();
    fs::write(site.join("distutils-precedence.pth"), "import os\n").unwrap();
}

#[test]
fn clone_reports_venvs_that_still_refer_to_the_source() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("project");
    let destination = root.path().join("experiment");
    fs::create_dir(&source).unwrap();
    write_venv(&source, ".venv");

    let result = clone_dir(&source, &destination, CloneOptions::default()).unwrap();

    assert_eq!(result.stale_venvs.len(), 1);
    let venv = &result.stale_venvs[0];
    assert_eq!(venv.path, destination.canonicalize().unwrap().join(".venv"));
    let mut files: Vec<_> = venv
        .files
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert_eq!(
        files,
        [
            "bin/activate",
            "bin/pip",
            "lib/python3.13/site-packages/__editable__.demo-0.1.pth",
            "lib/python3.13/site-packages/demo-0.1.dist-info/direct_url.json",
            "pyvenv.cfg",
        ]
    );
}

#[test]
fn clone_finds_nested_venvs_and_ignores_clean_ones() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("project");
    let destination = root.path().join("experiment");
    fs::create_dir_all(source.join("services/api")).unwrap();
    write_venv(&source.join("services/api"), "env");

    // A relocatable venv that never mentions the source is fine.
    let clean = source.join("tools/venv");
    fs::create_dir_all(clean.join("bin")).unwrap();
    fs::write(clean.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
    fs::write(clean.join("bin/tool"), "#!/usr/bin/env python3\n").unwrap();

    // A directory named like the marker is not a venv.
    fs::create_dir_all(source.join("docs/pyvenv.cfg")).unwrap();

    let result = clone_dir(&source, &destination, CloneOptions::copy()).unwrap();

    let paths: Vec<_> = result.stale_venvs.iter().map(|venv| &venv.path).collect();
    assert_eq!(
        paths,
        [&destination.canonicalize().unwrap().join("services/api/env")]
    );
}

#[test]
fn a_sibling_path_sharing_the_source_prefix_is_not_a_reference() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("project");
    let destination = root.path().join("experiment");
    let venv = source.join(".venv");
    fs::create_dir_all(venv.join("bin")).unwrap();
    fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
    // `/…/project-old` starts with `/…/project` but is a different directory.
    fs::write(
        venv.join("bin/pip"),
        format!("#!{}-old/.venv/bin/python\n", source.display()),
    )
    .unwrap();

    let result = clone_dir(&source, &destination, CloneOptions::default()).unwrap();
    assert!(result.stale_venvs.is_empty());
}

#[test]
fn cli_warns_about_stale_venvs_and_reports_them_in_json() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("project");
    fs::create_dir(&source).unwrap();
    write_venv(&source, ".venv");

    let output = Command::cargo_bin("cow")
        .unwrap()
        .current_dir(root.path())
        .args(["clone", "project", "plain"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("virtualenv"), "stderr: {stderr}");
    assert!(stderr.contains(".venv"), "stderr: {stderr}");

    let output = Command::cargo_bin("cow")
        .unwrap()
        .current_dir(root.path())
        .args(["clone", "project", "machine", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let venvs = value["stale_venvs"].as_array().unwrap();
    assert_eq!(venvs.len(), 1);
    assert!(
        venvs[0]["path"]
            .as_str()
            .unwrap()
            .ends_with("machine/.venv")
    );
    assert_eq!(venvs[0]["files"].as_array().unwrap().len(), 5);
}

#[test]
fn json_always_includes_the_stale_venv_list() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("project")).unwrap();

    let output = Command::cargo_bin("cow")
        .unwrap()
        .current_dir(root.path())
        .args(["clone", "project", "experiment", "--json"])
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["stale_venvs"], serde_json::json!([]));
}
