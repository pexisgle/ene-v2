use anyhow::{Context, Result};
use clap::{Parser, builder::BoolishValueParser};
use directories::ProjectDirs;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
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
    pub(crate) assets_dir: Option<PathBuf>,
    /// Socket address to listen on. A non-loopback address is accepted because
    /// the Owner Bearer and the Host/Origin checks stay mandatory either way.
    #[arg(long, env = "ENE_HOST_BIND", default_value = "127.0.0.1:0")]
    pub(crate) bind: SocketAddr,
    #[arg(long, env = "ENE_HOST_ALLOWED_HOSTS", default_value = "")]
    pub(crate) allowed_hosts: String,
    /// Exit when stdin reaches end of file.
    #[arg(
        long,
        env = "ENE_HOST_EXIT_ON_STDIN_EOF",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_value = "0",
        default_missing_value = "1",
        value_parser = BoolishValueParser::new(),
    )]
    pub(crate) exit_on_stdin_eof: bool,
    #[arg(long, hide = true)]
    pub(crate) desktop_parent: bool,
}

/// This repository's development host folder, which `cargo` also points
/// `ENE_DEV_HOST_DIR` at.
///
/// It is built from the crate folder's ancestors rather than with `..`, which
/// the host's private folder check refuses.
fn repo_dev_host() -> PathBuf {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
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
                    dirs.runtime_dir().map_or_else(
                        || dirs.cache_dir().join("runtime"),
                        std::path::Path::to_owned,
                    )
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

    #[test]
    fn the_exit_on_stdin_eof_flag_takes_a_bare_and_an_explicit_value() {
        let bare = HostArgs::try_parse_from(["ene-host", "--exit-on-stdin-eof"])
            .expect("a bare flag parses");
        assert!(bare.exit_on_stdin_eof);
        let explicit = HostArgs::try_parse_from(["ene-host", "--exit-on-stdin-eof=0"])
            .expect("an explicit value parses");
        assert!(!explicit.exit_on_stdin_eof);
        let enabled = HostArgs::try_parse_from(["ene-host", "--exit-on-stdin-eof=1"])
            .expect("an explicit value parses");
        assert!(enabled.exit_on_stdin_eof);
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
