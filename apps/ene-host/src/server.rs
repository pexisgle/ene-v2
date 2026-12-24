//! The process around the actor: it takes the state directory for itself, serves
//! the RPC, and stops both in order.

mod access;
pub(crate) mod api;
pub(crate) mod auth;
pub(crate) mod history;

use crate::{actor::Actor, cli::HostArgs};
use anyhow::Result;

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
    let (host, actor) = Actor::start(args.setup(&state)?).await?;
    host.call(async |actor| {
        actor.follow_catalog();
        Ok(())
    })
    .await?;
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
        axum::serve(listener, api::router(host.clone(), guard))
            .with_graceful_shutdown(async move {
                tokio::select! {
                    () = wait_for_shutdown(args.exit_on_stdin_eof) => shutdown.cancel(),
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

/// Waits for a signal to stop or, when `with_stdin`, for the end of stdin.
async fn wait_for_shutdown(with_stdin: bool) {
    let (ended, end) = tokio::sync::oneshot::channel();
    if with_stdin {
        // Named so a thread dump during a hung shutdown points at this wait.
        let watch = std::thread::Builder::new().name("ene-host-stdin".into());
        let watching = watch.spawn(move || {
            if ends_with(std::io::stdin().lock()) {
                let _stopping = ended.send(());
            }
        });
        if let Err(error) = watching {
            tracing::warn!(%error, "cannot watch stdin, so only a signal stops the host");
        }
    }
    tokio::select! {
        Ok(()) = end => {}
        () = shutdown_signal() => {}
    }
}

/// Waits for the end of `stdin`, and answers whether the host stops with it. A
/// program that leaves its host running says so before it closes its end.
fn ends_with(mut stdin: impl std::io::Read) -> bool {
    const DETACH: &[u8] = b"detach\n";
    let mut command = [0; DETACH.len()];
    if stdin.read_exact(&mut command).is_ok() && command == DETACH {
        return false;
    }
    let _drained = std::io::copy(&mut stdin, &mut std::io::sink());
    true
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

#[cfg(test)]
mod tests {
    use super::ends_with;

    #[test]
    fn a_host_ends_with_its_stdin_unless_it_is_let_go() {
        assert!(!ends_with(&b"detach\n"[..]));
        for input in [&b""[..], b"detach", b"anything else"] {
            assert!(ends_with(input));
        }
    }
}
