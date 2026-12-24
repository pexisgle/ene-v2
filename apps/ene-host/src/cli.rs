//! How a host is started. The arguments and the variables beside them are read
//! here once; what the host does with them starts from a [`Setup`].

use crate::{
    actor::Setup,
    companion::bundled,
    device::grants::Defaults,
    keyring::Keychain,
    local::{Local, catalog::Engine},
    workspace::Workspace,
};
use anyhow::{Context, Result, ensure};
use clap::{
    Parser, ValueEnum,
    builder::{StringValueParser, TypedValueParser as _},
};
use directories::ProjectDirs;
use ene_core::id::{ClientId, InvalidId};
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Component, Path, PathBuf},
};

#[derive(Debug, Parser)]
#[command(version, about = "Serve the authenticated ene API")]
pub struct HostArgs {
    #[arg(long, help = "Clear learned history while the host is stopped")]
    pub(crate) reset_history: bool,
    #[arg(long, env = "ENE_HOST_STATE_DIR")]
    state_dir: Option<PathBuf>,
    #[arg(long, env = "ENE_HOST_RUNTIME_DIR")]
    runtime_dir: Option<PathBuf>,
    #[arg(long, env = "ENE_DEV_HOST_DIR", hide = true)]
    dev_host_dir: Option<PathBuf>,
    /// Folder whose `characters/*/character.toml` seed an empty state.
    #[arg(long, env = "ENE_HOST_ASSETS")]
    assets_dir: Option<PathBuf>,
    /// Folder the host's own file tools work in. They are not offered without
    /// one.
    #[arg(long, env = "ENE_WORKSPACE")]
    workspace: Option<PathBuf>,
    /// Folder of the local engines and models, such as one on a larger disk,
    /// instead of `local` in the state folder.
    #[arg(long, env = "ENE_HOST_LOCAL_DIR", value_parser = absolute)]
    local_dir: Option<PathBuf>,
    /// Where the host keeps its secrets.
    #[arg(long, env = "ENE_HOST_CREDENTIALS", value_enum, default_value_t)]
    credentials: SecretStore,
    /// What every device may do before the person changes anything, by grant
    /// name.
    #[arg(
        long,
        env = "ENE_HOST_DEVICE_CAPABILITIES",
        value_delimiter = ',',
        value_parser = StringValueParser::new().map(|name| name.trim().to_owned()),
    )]
    device_capabilities: Vec<String>,
    /// Socket address to listen on. A non-loopback address is accepted because
    /// the Owner Bearer and the Host/Origin checks stay mandatory either way.
    #[arg(long, env = "ENE_HOST_BIND", default_value = "127.0.0.1:0")]
    pub(crate) bind: SocketAddr,
    #[arg(long, env = "ENE_HOST_ALLOWED_HOSTS", default_value = "")]
    pub(crate) allowed_hosts: String,
    /// Stop when stdin reaches its end, as it does when the program that started
    /// this host is gone, unless that program wrote `detach` before.
    #[arg(long)]
    pub(crate) exit_on_stdin_eof: bool,
    /// The device of the desktop that starts this host as its own, which may
    /// use what it declares.
    #[arg(long, hide = true, value_parser = device)]
    pub(crate) desktop: Option<ClientId>,
}

/// Where a host may keep its secrets.
#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum SecretStore {
    /// The signed-in person's system keychain.
    #[default]
    Keychain,
    /// A private file in the state folder, for a machine without a desktop
    /// session.
    File,
    /// Nowhere: they are forgotten when the host stops.
    Memory,
}

fn device(id: &str) -> Result<ClientId, InvalidId> {
    id.to_owned().try_into()
}

/// A path that names one place whatever folder the host is started in.
fn absolute(path: &str) -> Result<PathBuf> {
    let path = PathBuf::from(path);
    let climbs = path.components().any(|part| part == Component::ParentDir);
    ensure!(
        path.is_absolute() && !climbs,
        "an absolute path is required"
    );
    Ok(path)
}

/// The servers the operator runs instead of the ones the host installs, each
/// named by the variable of its engine.
fn own_servers() -> Result<BTreeMap<Engine, PathBuf>> {
    let mut servers = BTreeMap::new();
    for engine in Engine::ALL {
        let variable = engine.profile().override_var;
        let Some(path) = std::env::var_os(variable) else {
            continue;
        };
        let path = path
            .to_str()
            .and_then(|path| absolute(path).ok())
            .filter(|path| path.is_file())
            .with_context(|| format!("{variable} must be the absolute path of a server"))?;
        servers.insert(engine, path);
    }
    Ok(servers)
}

/// This repository's development host folder, which `cargo` also points
/// `ENE_DEV_HOST_DIR` at.
///
/// It is built from the crate folder's ancestors rather than with `..`, which
/// the host's private folder check refuses.
fn repo_dev_host() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .ancestors()
        .nth(2)
        .unwrap_or(manifest)
        .join("target")
        .join("run")
        .join("host")
}

/// The development host folder this process uses, unless it keeps the user's
/// regular state.
///
/// An explicit `--dev-host-dir` or `ENE_DEV_HOST_DIR` always wins. A debug build
/// started straight from `target/debug`, without cargo to set the variable,
/// falls back to this repository's `target/run/host`, so a development host
/// never writes over the installed one's state.
fn resolved_dev_host_dir(explicit: Option<PathBuf>) -> Option<PathBuf> {
    explicit.or_else(|| cfg!(debug_assertions).then(repo_dev_host))
}

impl HostArgs {
    /// What the host starts from, with its state in `state`.
    pub(crate) fn setup(&self, state: &Path) -> Result<Setup> {
        let assets = bundled::assets_dir(self.assets_dir.as_deref());
        let local = self
            .local_dir
            .clone()
            .unwrap_or_else(|| state.join("local"));
        Ok(Setup {
            state: state.to_owned(),
            characters: assets.map_or_else(Vec::new, |assets| bundled::load(&assets)),
            keychain: match self.credentials {
                SecretStore::Keychain => Keychain::System,
                SecretStore::File => Keychain::file(state.join("credentials.json")),
                SecretStore::Memory => Keychain::Memory(std::sync::Arc::default()),
            },
            local: Local::new(local, own_servers()?)?,
            workspace: self.workspace.as_deref().map(Workspace::open).transpose()?,
            grants: Defaults {
                names: self.device_capabilities.clone(),
                desktop: self.desktop.clone(),
            },
        })
    }

    pub(crate) fn paths(&self) -> Result<(PathBuf, PathBuf)> {
        let defaults = ProjectDirs::from("", "", "ene-host");
        let dev_host_dir = resolved_dev_host_dir(self.dev_host_dir.clone());
        let state = self
            .state_dir
            .clone()
            .or_else(|| dev_host_dir.as_ref().map(|dir| dir.join("state")))
            .or_else(|| {
                defaults
                    .as_ref()
                    .map(|dirs| dirs.state_dir().unwrap_or(dirs.data_local_dir()).to_owned())
            })
            .context("set ENE_HOST_STATE_DIR to a writable path")?;
        let runtime = self
            .runtime_dir
            .clone()
            .or_else(|| dev_host_dir.as_ref().map(|dir| dir.join("runtime")))
            .or_else(|| {
                defaults.as_ref().map(|dirs| {
                    dirs.runtime_dir()
                        .map_or_else(|| dirs.cache_dir().join("runtime"), Path::to_owned)
                })
            })
            .context("set ENE_HOST_RUNTIME_DIR to a writable path")?;
        Ok((state, runtime))
    }
}

/// The address a client is told to dial.
///
/// A wildcard bind is advertised as loopback: `connection.json` carries the
/// owner token, so it never names an interface the operator did not choose to
/// hand out.
pub(crate) fn advertise(address: SocketAddr) -> SocketAddr {
    match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), address.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(Ipv6Addr::LOCALHOST.into(), address.port())
        }
        _ => address,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explicit_development_host_dir_wins_and_a_debug_build_falls_back_to_the_repository() {
        let explicit = PathBuf::from("/tmp/ene-dev-host");
        assert_eq!(
            resolved_dev_host_dir(Some(explicit.clone())),
            Some(explicit)
        );
        assert_eq!(
            resolved_dev_host_dir(None),
            cfg!(debug_assertions).then(repo_dev_host)
        );
    }

    /// A setting that names no place is refused at the start, not when the first
    /// model needs it.
    #[test]
    fn a_folder_that_depends_on_where_the_host_starts_is_refused() {
        let parse = |dir: &str| HostArgs::try_parse_from(["ene-host", "--local-dir", dir]);
        assert!(parse("models").is_err());
        let here = std::env::temp_dir();
        assert!(parse(&here.join("..").to_string_lossy()).is_err());
        let args = parse(&here.to_string_lossy()).expect("an absolute folder parses");
        assert_eq!(args.local_dir, Some(here));
    }

    #[test]
    fn the_names_of_a_list_may_be_spaced() {
        let list = [
            "ene-host",
            "--device-capabilities",
            "work.read, body.motion",
        ];
        let args = HostArgs::try_parse_from(list).expect("a list parses");
        assert_eq!(args.device_capabilities, ["work.read", "body.motion"]);
    }

    #[test]
    fn a_non_loopback_bind_address_parses() {
        let args = HostArgs::try_parse_from(["ene-host", "--bind", "0.0.0.0:8080"])
            .expect("a non-loopback bind parses");
        assert_eq!(args.bind.to_string(), "0.0.0.0:8080");
        assert!(!args.bind.ip().is_loopback());
        let v6 = HostArgs::try_parse_from(["ene-host", "--bind", "[::]:8080"])
            .expect("a non-loopback bind parses");
        assert_eq!(v6.bind.to_string(), "[::]:8080");
    }

    #[test]
    fn the_published_endpoint_is_loopback_even_for_a_wildcard_bind() {
        for (bound, published) in [
            ("0.0.0.0:8080", "127.0.0.1:8080"),
            ("[::]:8080", "[::1]:8080"),
            ("127.0.0.1:8080", "127.0.0.1:8080"),
            ("192.168.1.5:8080", "192.168.1.5:8080"),
        ] {
            let bound: SocketAddr = bound.parse().expect("a socket address");
            assert_eq!(advertise(bound).to_string(), published, "{bound}");
        }
    }
}
