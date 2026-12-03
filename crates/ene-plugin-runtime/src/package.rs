//! Packages are read without executing code. Executable files are captured and installed
//! in memory; plugins receive no filesystem access to the code.
mod paths;
mod read;
mod roots;

pub use roots::PluginRoots;

use paths::{identifier, portable_name, relative};
use read::{Source, Stamp, read};

use crate::{Result, limits::MAX_CODE};
use ene_plugin::*;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Longest display name and release version one manifest may declare.
const MAX_NAME: usize = 128;
/// Longest operator-facing summary one manifest may declare.
const MAX_DESCRIPTION: usize = 1024;

/// Whether `value` is non-empty, within `limit` and free of control characters.
fn text(value: &str, limit: usize) -> bool {
    !value.is_empty() && value.len() <= limit && !value.chars().any(char::is_control)
}

/// Whether an optional summary fits its bound; empty means "no summary".
fn summary(value: &str) -> bool {
    value.is_empty() || text(value, MAX_DESCRIPTION)
}

/// Whether every item of `values` appears once, compared in place.
fn unique<T: PartialEq>(values: &[T]) -> bool {
    values
        .iter()
        .enumerate()
        .all(|(index, value)| !values[..index].contains(value))
}

/// The distinct non-empty code files the manifest names, in manifest order.
fn code_files(manifest: &Manifest) -> Vec<&str> {
    let mut files = Vec::<&str>::with_capacity(manifest.entrypoints.len());
    for file in manifest
        .entrypoints
        .iter()
        .map(|entry| entry.file.as_str())
        .filter(|file| !file.is_empty())
    {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    files
}

/// Normalize the modalities first so discovery, grants and execution agree on this entry.
fn validate_provider(entry: &mut EntryPoint) -> Result<()> {
    let Some(provider) = &mut entry.provider else {
        if entry.provides.iter().any(|ext| ext.serves_provider()) {
            return Err(anyhow::anyhow!("invalid_package"));
        }
        return Ok(());
    };
    if provider.extensions.is_empty() {
        provider.extensions.extend(
            entry
                .provides
                .iter()
                .copied()
                .filter(|ext| ext.serves_provider()),
        );
    }
    if !identifier(&provider.id)
        || provider.extensions.is_empty()
        || !unique(&provider.extensions)
        || provider
            .extensions
            .iter()
            .any(|ext| !ext.serves_provider() || !entry.provides.contains(ext))
    {
        return Err(anyhow::anyhow!("invalid_package"));
    }
    for (kind, operation) in &provider.operations {
        let route_valid = match &operation.route {
            ProviderRoute::Rig(adapter) => {
                !adapter.is_empty()
                    && adapter.len() <= 80
                    && adapter.bytes().all(|b| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || matches!(b, b'-' | b'.' | b'_')
                    })
            }
            ProviderRoute::Wasm => !entry.file.is_empty(),
        };
        let path_valid = operation.path.as_ref().is_none_or(|path| {
            path.starts_with('/') && !path.starts_with("//") && !path.contains(['?', '#', '\\'])
        });
        if !provider.extensions.contains(kind) || !route_valid || !path_valid {
            return Err(anyhow::anyhow!("invalid_package"));
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Package {
    pub root: PathBuf,
    pub manifest: Manifest,
    pub revision: String,
    files: Arc<BTreeMap<String, (Vec<u8>, Stamp)>>,
    source: Source,
}
impl Package {
    pub fn load(root: &Path) -> Result<Self> {
        Self::load_from(root, Source::Import)
    }

    fn load_from(root: &Path, source: Source) -> Result<Self> {
        let directory = source.open(root)?;
        let (raw, manifest_stamp) = read(&directory, "manifest.json", 65536, source.bundled())?;
        let mut manifest: Manifest = serde_json::from_slice(&raw)?;
        if manifest.contract_version != CONTRACT_VERSION
            || !identifier(&manifest.id)
            || manifest.name.trim().is_empty()
            || !text(&manifest.name, MAX_NAME)
            || !text(&manifest.version, MAX_NAME)
            || !summary(&manifest.description)
            || manifest.entrypoints.is_empty()
            || manifest.entrypoints.len() > 32
        {
            return Err(anyhow::anyhow!("invalid_package"));
        }
        let mut ids = Vec::<&str>::with_capacity(manifest.entrypoints.len());
        let mut providers = Vec::<&str>::new();
        for e in &manifest.entrypoints {
            let target_valid = match e.target {
                Target::Acp => {
                    e.file.is_empty()
                        && !e.command.is_empty()
                        && e.command.len() <= 64
                        && e.command.iter().all(|part| {
                            !part.is_empty()
                                && part.len() <= 4096
                                && !part.chars().any(char::is_control)
                        })
                        && e.provides == [Extension::Harness]
                        && e.uses.is_empty()
                        && e.provider.is_none()
                }
                Target::Host => {
                    (relative(&e.file)
                        || (e.file.is_empty()
                            && e.provider.as_ref().is_some_and(|provider| {
                                e.provides.iter().all(|ext| {
                                    provider.operations.get(ext).is_some_and(|op| {
                                        matches!(&op.route, ProviderRoute::Rig(_)) && !op.wasm_list
                                    })
                                })
                            })))
                        && e.command.is_empty()
                        && !e.provides.contains(&Extension::Perception)
                }
                Target::Client => {
                    relative(&e.file)
                        && e.command.is_empty()
                        && e.uses.is_empty()
                        && e.provider.is_none()
                        && e.provides.iter().all(|kind| {
                            matches!(kind, Extension::Character | Extension::Perception)
                        })
                }
            };
            if !identifier(&e.id)
                || ids.contains(&e.id.as_str())
                || !target_valid
                || e.provides.is_empty()
                || e.provides.len() > 8
                || e.uses.len() > 8
                || !unique(&e.provides)
                || !unique(&e.uses)
            {
                return Err(anyhow::anyhow!("invalid_package"));
            }
            ids.push(&e.id);
            if let Some(provider) = &e.provider {
                if providers.contains(&provider.id.as_str()) {
                    return Err(anyhow::anyhow!("invalid_package"));
                }
                providers.push(&provider.id);
            }
        }
        for entry in &mut manifest.entrypoints {
            validate_provider(entry)?;
        }
        let mut total = raw.len() as u64;
        let mut files = BTreeMap::from([("manifest.json".to_owned(), (raw, manifest_stamp))]);
        let mut portable_names = BTreeMap::new();
        portable_name(&mut portable_names, "manifest.json")?;
        for path in code_files(&manifest) {
            portable_name(&mut portable_names, path)?;
            let (bytes, stamp) = read(&directory, path, MAX_CODE - total, source.bundled())?;
            total += bytes.len() as u64;
            files.insert(path.to_owned(), (bytes, stamp));
        }
        let revision = Self::digest(
            files
                .iter()
                .map(|(path, (bytes, _))| (path.as_str(), bytes.as_slice())),
        );
        Ok(Self {
            root: root.to_path_buf(),
            manifest,
            revision,
            files: Arc::new(files),
            source,
        })
    }
    /// Content identity over relative file names and bytes, including the manifest.
    pub fn digest<'a>(files: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> String {
        let mut hash = Sha256::new();
        for (path, bytes) in files.into_iter().collect::<BTreeMap<_, _>>() {
            hash.update((path.len() as u64).to_le_bytes());
            hash.update(path.as_bytes());
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
        hex::encode(hash.finalize())
    }
    #[cfg(unix)]
    fn current(&self) -> bool {
        let Ok(root) = self.source.open(&self.root) else {
            return false;
        };
        self.files.iter().all(|(path, (_, expected))| {
            read::open_code(&root, path, self.source.bundled())
                .is_ok_and(|(_, stamp)| stamp == *expected)
        })
    }
    pub fn verify(&self) -> Result<()> {
        // ctime/inode make the fast path content-sensitive on Unix. Windows has
        // no equivalent std metadata, so always re-read and hash there.
        #[cfg(unix)]
        {
            if self.current() {
                return Ok(());
            }
        }
        if Self::load_from(&self.root, self.source.clone())?.revision != self.revision {
            return Err(anyhow::anyhow!("package_changed"));
        }
        Ok(())
    }
    pub fn entry(&self, id: &str) -> Result<&EntryPoint> {
        self.manifest
            .entrypoints
            .iter()
            .find(|e| e.id == id)
            .ok_or(anyhow::anyhow!("unsupported_capability"))
    }
    pub fn code(&self, path: &str) -> Result<&[u8]> {
        self.files
            .get(path)
            .map(|(bytes, _)| bytes.as_slice())
            .ok_or(anyhow::anyhow!("invalid_package"))
    }
}
#[cfg(test)]
mod tests {
    use super::paths::{portable_name, relative};
    #[test]
    fn package_paths_cannot_name_devices_or_streams() {
        for path in [
            "../x",
            "/x",
            "C:/x",
            "x:stream",
            "x\\y",
            "a/./b",
            "a//b",
            "NUL.txt",
            "com1",
            "a.",
            "a ",
            "lpt³.log",
            "Com9 .txt",
        ] {
            assert!(!super::relative(path), "{path}");
        }
        for path in ["日本語/main.wasm", "com10.txt", "lpt0", "companion.wasm"] {
            assert!(relative(path), "{path}");
        }
    }
    use super::*;
    fn directory(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    fn write_file(path: &Path, bytes: impl AsRef<[u8]>) {
        std::fs::write(path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    #[test]
    fn package_components_reject_case_aliases_and_file_directory_collisions() {
        let mut names = BTreeMap::new();
        portable_name(&mut names, "code/a.wasm").unwrap();
        portable_name(&mut names, "code/b.wasm").unwrap();
        for path in ["Code/c.wasm", "code/A.wasm", "code/a.wasm/child", "code"] {
            assert!(portable_name(&mut names.clone(), path).is_err(), "{path}");
        }
    }
    fn fixture(dir: &Path) {
        directory(dir);
        write_file(&dir.join("main.wasm"), b"return {}");
        write_file(&dir.join("manifest.json"), serde_json::json!({"contract_version":ene_plugin::CONTRACT_VERSION,"id":"sample","name":"Sample","version":"1","entrypoints":[{"id":"behavior","target":"host","file":"main.wasm","provides":["character"]}]}).to_string().as_bytes());
    }
    #[test]
    fn a_provider_serves_any_modality_and_names_them_when_it_serves_several() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path().join("package");
        directory(&root);
        write_file(&root.join("main.wasm"), b"return {}");
        let write = |provider: serde_json::Value, provides: serde_json::Value| {
            write_file(
                &root.join("manifest.json"),
                serde_json::json!({
                    "contract_version": ene_plugin::CONTRACT_VERSION,
                    "id": "provider", "name": "P", "version": "1",
                    "entrypoints": [{
                        "id": "main", "target": "host", "file": "main.wasm",
                        "provides": provides, "uses": ["http"], "provider": provider
                    }]
                })
                .to_string()
                .as_bytes(),
            );
        };
        let provider = |extensions: serde_json::Value| {
            serde_json::json!({
                "id": "voicevox",
                "auth": {"type": "none"},
                "destinations": ["http://127.0.0.1:50021"],
                "extensions": extensions
            })
        };
        // An embedding-only provider needs no LLM entry.
        write(
            provider(serde_json::json!(["embedding"])),
            serde_json::json!(["embedding"]),
        );
        Package::load(&root).unwrap();
        // One endpoint may serve several modalities.
        write(
            provider(serde_json::json!(["llm", "embedding", "tts"])),
            serde_json::json!(["llm", "embedding", "tts"]),
        );
        Package::load(&root).unwrap();
        // A named extension the entrypoint does not provide is refused.
        write(
            provider(serde_json::json!(["embedding", "tts"])),
            serde_json::json!(["embedding"]),
        );
        assert!(Package::load(&root).is_err());
        // A provider extension without a provider is refused.
        write_file(
            &root.join("manifest.json"),
            serde_json::json!({
                "contract_version": ene_plugin::CONTRACT_VERSION,
                "id": "provider", "name": "P", "version": "1",
                "entrypoints": [{
                    "id": "main", "target": "host", "file": "main.wasm",
                    "provides": ["embedding"]
                }]
            })
            .to_string()
            .as_bytes(),
        );
        assert!(Package::load(&root).is_err());
    }

    #[test]
    fn acp_entrypoints_require_a_command_and_no_code_file() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path().join("package");
        directory(&root);
        let write = |entry: serde_json::Value| {
            write_file(
                &root.join("manifest.json"),
                serde_json::json!({
                    "contract_version": ene_plugin::CONTRACT_VERSION,
                    "id": "acp", "name": "ACP", "version": "1",
                    "entrypoints": [entry]
                })
                .to_string()
                .as_bytes(),
            );
        };
        write(serde_json::json!({
            "id": "main", "target": "acp", "provides": ["harness"],
            "command": ["/bin/agent", "--acp"]
        }));
        Package::load(&root).unwrap();
        write(serde_json::json!({
            "id": "main", "target": "acp", "provides": ["harness"]
        }));
        assert!(Package::load(&root).is_err());
        write(serde_json::json!({
            "id": "main", "target": "acp", "file": "main.wasm",
            "provides": ["harness"], "command": ["/bin/agent"]
        }));
        assert!(Package::load(&root).is_err());
        write(serde_json::json!({
            "id": "main", "target": "acp", "provides": ["character"],
            "command": ["/bin/agent"]
        }));
        assert!(Package::load(&root).is_err());
    }

    #[test]
    fn snapshots_capture_code_and_source_changes_invalidate_revision() {
        let source = tempfile::tempdir().unwrap();
        let source_root = source.path().join("package");
        fixture(&source_root);
        let package = Package::load(&source_root).unwrap();
        std::fs::write(source_root.join("main.wasm"), "return {changed=true}").unwrap();
        assert!((package.verify()).is_err_and(|error| error.to_string() == "package_changed"));
        assert_eq!(package.code("main.wasm").unwrap(), b"return {}");
    }
    #[test]
    fn same_size_and_restored_mtime_still_invalidates_verification() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path().join("package");
        fixture(&root);
        let package = Package::load(&root).unwrap();
        let file = root.join("main.wasm");
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(&file, b"return {x").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!((package.verify()).is_err_and(|error| error.to_string() == "package_changed"));
    }
    #[cfg(unix)]
    #[test]
    fn verification_rejects_a_directory_replaced_by_a_link_to_the_same_code() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path().join("package");
        fixture(&root);
        directory(&root.join("code"));
        std::fs::rename(root.join("main.wasm"), root.join("code/main.wasm")).unwrap();
        let manifest_path = root.join("manifest.json");
        let mut manifest: Manifest =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        manifest.entrypoints[0].file = "code/main.wasm".into();
        write_file(&manifest_path, serde_json::to_vec(&manifest).unwrap());
        let package = Package::load(&root).unwrap();
        std::fs::rename(root.join("code"), root.join("original")).unwrap();
        std::os::unix::fs::symlink("original", root.join("code")).unwrap();
        assert!(!package.current());
        assert!(package.verify().is_err());
    }

    #[test]
    fn entrypoints_share_a_single_code_snapshot_and_budget() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path().join("package");
        fixture(&root);
        let path = root.join("manifest.json");
        let mut manifest: Manifest =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut entry = manifest.entrypoints[0].clone();
        entry.id = "second".into();
        manifest.entrypoints.push(entry);
        write_file(&path, serde_json::to_vec(&manifest).unwrap());
        let code = std::fs::OpenOptions::new()
            .write(true)
            .open(root.join("main.wasm"))
            .unwrap();
        code.set_len(MAX_CODE / 2 + 1).unwrap();
        let package = Package::load(&root).unwrap();
        assert_eq!(package.files.len(), 2);
        assert_eq!(
            package.code("main.wasm").unwrap().len() as u64,
            MAX_CODE / 2 + 1
        );
        code.set_len(MAX_CODE).unwrap();
        assert!((Package::load(&root)).is_err_and(|error| error.to_string() == "invalid_package"));
    }
    #[test]
    fn legacy_manifests_are_rejected() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path().join("package");
        fixture(&root);
        let path = root.join("manifest.json");
        let current: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for field in ["contract_version", "runtime", "code_files"] {
            let mut manifest = current.clone();
            match field {
                "contract_version" => manifest[field] = (ene_plugin::CONTRACT_VERSION - 1).into(),
                "runtime" => manifest["entrypoints"][0][field] = "extism".into(),
                _ => manifest[field] = serde_json::json!(["main.wasm"]),
            }
            write_file(&path, serde_json::to_vec(&manifest).unwrap());
            assert!(Package::load(&root).is_err(), "{field}");
        }
    }
    #[test]
    fn module_traversal_and_links_are_rejected() {
        assert!(!relative("../secret"));
        assert!(!relative("/secret"));
        assert!(!relative("a/./b"));
        let source = tempfile::tempdir().unwrap();
        let source_root = source.path().join("package");
        fixture(&source_root);
        std::fs::remove_file(source_root.join("main.wasm")).unwrap();
        std::fs::hard_link(
            source_root.join("manifest.json"),
            source_root.join("main.wasm"),
        )
        .unwrap();
        assert!(Package::load(&source_root).is_err());
        #[cfg(unix)]
        {
            std::fs::remove_file(source_root.join("main.wasm")).unwrap();
            std::os::unix::fs::symlink("/etc/passwd", source_root.join("main.wasm")).unwrap();
            assert!(Package::load(&source_root).is_err());
        }
    }
    #[cfg(unix)]
    #[test]
    fn packages_in_public_directories_are_rejected() {
        use std::os::unix::fs::PermissionsExt as _;
        let source = tempfile::tempdir().unwrap();
        let root = source.path().join("package");
        fixture(&root);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!((Package::load(&root)).is_err_and(|error| error.to_string() == "invalid_package"));
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(
            root.join("main.wasm"),
            std::fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        assert!((Package::load(&root)).is_err_and(|error| error.to_string() == "invalid_package"));
    }
}
