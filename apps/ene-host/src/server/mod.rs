mod access;
mod api;
mod auth;
pub(crate) mod history;

use crate::{actor::Actor, cli::HostArgs};
use anyhow::Result;

#[cfg(test)]
pub(crate) async fn test_endpoint(
    host: crate::actor::Host,
) -> Result<(
    String,
    tokio_util::task::AbortOnDropHandle<std::io::Result<()>>,
)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/rpc", listener.local_addr()?);
    let shutdown = host.shutdown.clone();
    let router = api::router(
        host,
        auth::Guard::with_allowed_hosts("test-token".into(), ""),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
    });
    Ok((endpoint, tokio_util::task::AbortOnDropHandle::new(server)))
}

pub async fn run(args: HostArgs) -> Result<()> {
    use tracing_subscriber::{EnvFilter, filter::filter_fn, prelude::*};
    let events = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(filter_fn(|metadata| {
            metadata.target().starts_with("ene_host")
        }));
    let _subscriber = tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "ene_host=info".into()))
        .with(events)
        .try_init();
    let (state, runtime) = args.paths()?;
    let access = access::Access::acquire(&state, &runtime)?;
    history::reset_pending(&state, args.reset_history).await?;
    if args.reset_history {
        return Ok(());
    }
    std::fs::create_dir_all(state.join("avatars"))?;
    let seeds = crate::character::bundled::assets_dir(args.assets_dir.as_deref())
        .map_or_else(Vec::new, |assets| crate::character::bundled::load(&assets));
    let (host, actor) = Actor::start_with(state.clone(), seeds).await?;
    let result = async {
        let listener = tokio::net::TcpListener::bind(args.bind).await?;
        let address = listener.local_addr()?;
        // Access control is delegated to the OS or a fronting service: the bind
        // address is explicit, and the Owner Bearer stays mandatory even on a
        // non-loopback listener.
        if !address.ip().is_loopback() {
            tracing::warn!(
                %address,
                "listening on a non-loopback address; the Owner Bearer and the Host/Origin \
                 checks stay mandatory, so put your own access control in front of this port"
            );
        }
        let token = access.publish(&format!("http://{}/rpc", crate::cli::advertise(address)))?;
        let guard = auth::Guard::with_allowed_hosts(token, &args.allowed_hosts);
        tracing::info!(%address, "host ready");
        let shutdown = host.shutdown.clone();
        let exit_on_stdin_eof = args.exit_on_stdin_eof;
        let desktop_parent = args.desktop_parent;
        axum::serve(listener, api::router(host.clone(), guard))
            .with_graceful_shutdown(async move {
                tokio::select! {
                    () = wait_for_shutdown(exit_on_stdin_eof, desktop_parent) => shutdown.cancel(),
                    () = shutdown.cancelled() => {},
                }
            })
            .await?;
        Ok(())
    }
    .await;
    host.shutdown.cancel();
    actor.await?;
    history::reset_pending(&state, false).await?;
    result
}

async fn wait_for_shutdown(exit_on_stdin_eof: bool, desktop_parent: bool) {
    if !exit_on_stdin_eof && !desktop_parent {
        shutdown_signal().await;
        return;
    }
    // A caller supervising a short-lived host can close its input to request shutdown.
    let (closed, wait) = tokio::sync::oneshot::channel();
    // Named so a thread dump during a hung shutdown points at this wait. If the
    // OS refuses the thread, the host falls back to signal shutdown rather than
    // waiting forever on something nothing will satisfy.
    let spawned = std::thread::Builder::new()
        .name("ene-host-stdin-eof".into())
        .spawn(move || {
            let should_stop = stdin_requests_shutdown(std::io::stdin().lock(), desktop_parent);
            let _signalled = closed.send(should_stop);
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "cannot watch stdin; falling back to signal shutdown");
        shutdown_signal().await;
        return;
    }
    tokio::select! {
        () = async {
            if !matches!(wait.await, Ok(true)) {
                std::future::pending().await
            }
        } => {}
        () = shutdown_signal() => {}
    }
}

fn stdin_requests_shutdown(mut stdin: impl std::io::Read, desktop_parent: bool) -> bool {
    const DETACH: &[u8] = b"detach\n";
    let mut command = [0; DETACH.len()];
    if desktop_parent && stdin.read_exact(&mut command).is_ok() && &command[..] == DETACH {
        return false;
    }
    let _drained = std::io::copy(&mut stdin, &mut std::io::sink());
    true
}

#[cfg(test)]
#[test]
fn only_a_desktop_parent_can_detach_from_stdin_shutdown() {
    assert!(!stdin_requests_shutdown(&b"detach\n"[..], true));
    assert!(stdin_requests_shutdown(&b""[..], true));
    assert!(stdin_requests_shutdown(&b"detach\n"[..], false));
}

async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
        return;
    }
    let _signal = tokio::signal::ctrl_c().await;
}
