//! Place distribution resources next to Cargo's binaries for local builds and tests.
use std::{
    collections::BTreeSet,
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) fn stage() -> io::Result<()> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/bundled");
    println!("cargo::rerun-if-changed={}", source.display());
    let install = artifact_directory()?;
    fs::create_dir_all(&install)?;
    // Both application build scripts may target the same profile at once.
    let lock = fs::File::create(install.join(".ene-plugin-build.lock"))?;
    lock.lock()?;
    let root = install.join("plugins");
    fs::create_dir_all(&root)?;
    if !fs::symlink_metadata(&root)?.is_dir() {
        return Err(io::Error::other("invalid distribution directory"));
    }
    let files = package_files(&source)?;
    for name in &files {
        copy_file(&source, &root, Path::new(name))?;
    }
    let inventory = install.join("ene-bundled-files.txt");
    if let Ok(previous) = fs::read_to_string(&inventory) {
        let canonical_root = root.canonicalize()?;
        for name in previous.lines().filter(|name| !files.contains(*name)) {
            let relative = Path::new(name);
            if relative
                .components()
                .all(|p| matches!(p, std::path::Component::Normal(_)))
            {
                let old = root.join(relative);
                if let Some(parent) = old.parent()
                    && parent
                        .canonicalize()
                        .is_ok_and(|path| path.starts_with(&canonical_root))
                {
                    match fs::remove_file(&old) {
                        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                        _ => {}
                    }
                    let _empty = fs::remove_dir(parent);
                }
            }
        }
    }
    fs::write(inventory, files.into_iter().collect::<Vec<_>>().join("\n"))?;
    println!("cargo::rustc-env=ENE_CARGO_PLUGIN_DIR={}", root.display());
    Ok(())
}

fn artifact_directory() -> io::Result<PathBuf> {
    // Cargo can place intermediate and final artifacts on different volumes.
    let metadata =
        Command::new(env::var_os("CARGO").ok_or_else(|| io::Error::other("missing Cargo"))?)
            .args(["metadata", "--format-version=1", "--no-deps", "--offline"])
            .output()?;
    if !metadata.status.success() {
        return Err(io::Error::other("cannot locate Cargo artifact directory"));
    }
    let layout: serde_json::Value = serde_json::from_slice(&metadata.stdout)?;
    let directory = |key: &str| {
        layout[key]
            .as_str()
            .map(Path::new)
            .ok_or_else(|| io::Error::other("missing Cargo directory"))
    };
    let out =
        PathBuf::from(env::var_os("OUT_DIR").ok_or_else(|| io::Error::other("missing OUT_DIR"))?);
    let profile = out
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other("unknown Cargo build layout"))?;
    let build = directory("build_directory")?;
    let target = directory("target_directory")?;
    // An explicit --target-dir need not be inherited by the metadata subprocess.
    if build == target {
        return Ok(profile.to_owned());
    }
    Ok(target.join(profile.strip_prefix(build).map_err(io::Error::other)?))
}

#[derive(serde::Deserialize)]
struct Manifest {
    id: String,
    entrypoints: Vec<EntryPoint>,
}

#[derive(serde::Deserialize)]
struct EntryPoint {
    #[serde(default)]
    file: String,
}

fn package_files(source: &Path) -> io::Result<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    for entry in source.read_dir()? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let manifest: Manifest =
            serde_json::from_slice(&read_file(&entry.path().join("manifest.json"))?)?;
        if entry.file_name() != manifest.id.as_str() {
            return Err(io::Error::other("bundled plugin directory and ID differ"));
        }
        files.insert(format!("{}/manifest.json", manifest.id));
        for entrypoint in manifest
            .entrypoints
            .into_iter()
            .filter(|e| !e.file.is_empty())
        {
            let path = Path::new(&entrypoint.file);
            if entrypoint.file.contains(['\\', ':'])
                || !path
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
            {
                return Err(io::Error::other("invalid plugin entrypoint path"));
            }
            files.insert(format!("{}/{}", manifest.id, entrypoint.file));
        }
    }
    Ok(files)
}

fn copy_file(source: &Path, root: &Path, relative: &Path) -> io::Result<()> {
    let mut source_folder = source.to_owned();
    let mut folder = root.to_owned();
    for component in relative.parent().unwrap_or(Path::new("")).components() {
        source_folder.push(component);
        folder.push(component);
        fs::create_dir_all(&folder)?;
        if !fs::symlink_metadata(&folder)?.is_dir()
            || !fs::symlink_metadata(&source_folder)?.is_dir()
        {
            return Err(io::Error::other("invalid distribution directory"));
        }
    }
    let source = source.join(relative);
    let target = root.join(relative);
    let bytes = read_file(&source)?;
    if fs::symlink_metadata(&target).is_ok_and(|m| m.is_file())
        && fs::read(&target).is_ok_and(|old| old == bytes)
    {
        return Ok(());
    }
    let tmp = tempfile::NamedTempFile::new_in(folder)?;
    fs::copy(source, tmp.path())?;
    tmp.persist(&target)?;
    Ok(())
}

fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("expected a regular plugin file"));
    }
    fs::read(path)
}
