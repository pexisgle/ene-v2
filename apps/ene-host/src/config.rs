use anyhow::{Context, Result};
use clap::{
    Parser,
    builder::{OsStringValueParser, TypedValueParser as _},
};
use directories::ProjectDirs;
use std::{net::SocketAddr, path::PathBuf};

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
        value_parser = OsStringValueParser::new().map(|value| !value.is_empty() && value != "0"),
    )]
    pub(crate) exit_on_stdin_eof: bool,
    #[arg(long, hide = true)]
    pub(crate) desktop_parent: bool,
}

impl HostArgs {
    pub(crate) fn paths(&self) -> Result<(PathBuf, PathBuf)> {
        let defaults = ProjectDirs::from("", "", "ene");
        let state = self
            .state_dir
            .clone()
            .or_else(|| self.dev_host_dir.as_ref().map(|dir| dir.join("state")))
            .or_else(|| {
                defaults
                    .as_ref()
                    .map(|dirs| dirs.state_dir().unwrap_or(dirs.data_local_dir()).to_owned())
            })
            .context("set ENE_HOST_STATE_DIR to a writable path")?;
        let runtime = self
            .runtime_dir
            .clone()
            .or_else(|| self.dev_host_dir.as_ref().map(|dir| dir.join("runtime")))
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
