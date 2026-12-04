use super::*;
use std::fs;

fn fixture(path: &Path, id: &str, entry: &[u8]) -> Result<()> {
    fs::create_dir_all(path.join("code"))?;
    let manifest = serde_json::json!({
        "contract_version": ene_plugin::CONTRACT_VERSION,
        "id": id, "name":"Sample", "version":"1.0.0",
        "entrypoints":[{"id":"avatar","target":"client","file":"code/avatar.wasm","provides":["character"]}]
    });
    fs::write(path.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    fs::write(path.join("code/avatar.wasm"), entry)?;
    Ok(())
}

fn roots(path: &Path) -> PluginRoots {
    PluginRoots {
        bundled: path.join("install/plugins"),
        user: path.join("data/plugins"),
    }
}

#[test]
fn discovery_reads_only_complete_direct_packages_in_the_two_roots() -> Result<()> {
    let work = tempfile::tempdir()?;
    let roots = roots(work.path());
    assert!(roots.discover()?.is_empty());
    fixture(&roots.bundled.join("sample"), "sample", b"bundled")?;
    fixture(&roots.user.join("sample"), "sample", b"local")?;
    fixture(&roots.bundled.join("wrong"), "elsewhere", b"x")?;
    fixture(&roots.user.join(".staging"), "staging", b"x")?;
    let download = work.path().join("download");
    fixture(&download, "sample", b"updated")?;
    assert!(roots.load(&download).is_err());
    assert!(roots.load(&roots.user.join("../plugins/sample")).is_err());
    // A directory named by a UUID gets no exception from the ID check.
    let old = roots.user.join("1374b0ba-236c-4202-b77c-4a5664ac564b");
    fixture(&old, "legacy", b"x")?;
    assert!(roots.load(&old).is_err());

    let installed = roots.import(&download)?;
    assert_eq!(
        installed.root,
        roots.user.join("sample").join(&installed.revision)
    );
    assert_eq!(roots.import(&download)?.root, installed.root);
    fs::remove_dir_all(download)?;
    installed.verify()?;
    assert_eq!(installed.code("code/avatar.wasm")?, b"updated");
    let found = roots.discover()?;
    assert_eq!(found.len(), 2);
    assert!(found.iter().any(|p| p.root == roots.bundled.join("sample")));
    assert!(found.iter().any(|p| p.root == roots.user.join("sample")));
    Ok(())
}

#[test]
fn concurrent_import_publishes_one_complete_revision() -> Result<()> {
    let work = tempfile::tempdir()?;
    let roots = roots(work.path());
    let source = work.path().join("download");
    fixture(&source, "sample", b"guest")?;
    let gate = std::sync::Barrier::new(3);
    let expected = std::thread::scope(|scope| -> Result<Package> {
        let run = || {
            gate.wait();
            roots.import(&source)
        };
        let first = scope.spawn(run);
        let second = scope.spawn(run);
        gate.wait();
        let first = first.join().unwrap()?;
        let second = second.join().unwrap()?;
        assert_eq!(first.revision, second.revision);
        Ok(first)
    })?;
    assert_eq!(fs::read_dir(roots.user.join("sample"))?.count(), 1);
    roots.load(&expected.root)?.verify()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn links_cannot_redirect_a_root_or_a_managed_revision_after_verification() -> Result<()> {
    use std::os::unix::fs::symlink;
    let work = tempfile::tempdir()?;
    let roots = roots(work.path());
    let source = work.path().join("source");
    fixture(&source, "sample", b"guest")?;
    let installed = roots.import(&source)?;
    let original = roots.user.join("sample");
    let moved = work.path().join("moved");
    fs::rename(&original, &moved)?;
    symlink(&moved, &original)?;
    assert!(roots.load(&installed.root).is_err());
    assert!(installed.verify().is_err());
    assert!(roots.import(&source).is_err());
    fs::remove_file(&original)?;
    fs::rename(&moved, &original)?;

    fs::rename(&roots.user, &moved)?;
    symlink(&moved, &roots.user)?;
    assert!(roots.load(&installed.root).is_err());
    assert!(installed.verify().is_err());
    assert!(roots.import(&source).is_err());
    Ok(())
}

#[test]
fn altered_content_under_a_managed_digest_cannot_be_reused() -> Result<()> {
    let work = tempfile::tempdir()?;
    let roots = roots(work.path());
    let source = work.path().join("source");
    fixture(&source, "sample", b"guest")?;
    let installed = roots.import(&source)?;
    fs::write(installed.root.join("code/avatar.wasm"), b"changed")?;
    assert!(roots.load(&installed.root).is_err());
    assert!(roots.import(&source).is_err());
    assert_eq!(fs::read_dir(roots.user.join("sample"))?.count(), 1);
    Ok(())
}

#[test]
fn overlapping_roots_cannot_write_into_the_installation() -> Result<()> {
    let work = tempfile::tempdir()?;
    let base = work.path().join("install/plugins");
    let source = work.path().join("source");
    fixture(&source, "sample", b"guest")?;
    for user in [
        &base,
        &base.join("nested/plugins"),
        &work.path().join("install"),
    ] {
        let roots = PluginRoots {
            bundled: base.clone(),
            user: user.clone(),
        };
        assert!(roots.import(&source).is_err());
        assert!(roots.discover().is_err());
    }
    assert!(!base.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn importing_cannot_create_a_data_directory_through_a_redirected_parent() -> Result<()> {
    let work = tempfile::tempdir()?;
    let mut roots = roots(work.path());
    let outside = work.path().join("outside");
    fs::create_dir(&outside)?;
    let alias = work.path().join("alias");
    std::os::unix::fs::symlink(&outside, &alias)?;
    roots.user = alias.join("new/plugins");
    let source = work.path().join("download");
    fixture(&source, "sample", b"guest")?;
    assert!(roots.import(&source).is_err());
    assert!(!outside.join("new").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_writable_hard_link_is_never_bundled_code() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let work = tempfile::tempdir()?;
    let roots = roots(work.path());
    let shipped = roots.bundled.join("sample");
    fixture(&shipped, "sample", b"bundled")?;
    let code = shipped.join("code/avatar.wasm");
    let other = work.path().join("shared.wasm");
    fs::hard_link(&code, &other)?;
    assert!(roots.load(&shipped).is_err());
    fs::set_permissions(&code, fs::Permissions::from_mode(0o444))?;
    assert_eq!(
        roots.load(&shipped).is_ok(),
        rustix::process::geteuid().is_root()
    );
    assert!(Package::load(&shipped).is_err());
    Ok(())
}

#[test]
fn discovery_preserves_healthy_siblings_and_the_other_origin() -> Result<()> {
    for broken_user in [true, false] {
        let work = tempfile::tempdir()?;
        let roots = roots(work.path());
        let (invalid, usable) = if broken_user {
            (&roots.user, &roots.bundled)
        } else {
            (&roots.bundled, &roots.user)
        };
        fs::create_dir_all(invalid.parent().unwrap())?;
        fs::write(invalid, b"not a directory")?;
        fixture(&usable.join("valid"), "valid", b"guest")?;
        fixture(&usable.join("mismatched"), "other", b"invalid")?;
        fs::create_dir(usable.join("malformed"))?;
        fs::write(usable.join("malformed/manifest.json"), b"{")?;
        let found = roots.discover()?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].manifest.id, "valid");
        assert!(roots.load(&invalid.join("valid")).is_err());
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_loop_in_the_user_root_preserves_bundled_discovery() -> Result<()> {
    let work = tempfile::tempdir()?;
    let roots = roots(work.path());
    fixture(&roots.bundled.join("valid"), "valid", b"shipped")?;
    fs::create_dir_all(roots.user.parent().unwrap())?;
    std::os::unix::fs::symlink(&roots.user, &roots.user)?;
    assert_eq!(roots.discover()?.len(), 1);
    assert!(roots.import(&roots.bundled.join("valid")).is_err());
    Ok(())
}
