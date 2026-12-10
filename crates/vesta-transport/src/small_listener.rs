//! Shared native composition for Host and update-health probe listeners.
//! Same accept, TLS, connection and request deadline loop as the managed host.
use super::*;

/// Bind a small HTTPS application on `listener`. Optional fingerprint pin is
/// used by the update-health probe; Hosts leave it unset.
pub(crate) fn start_small_application<A: HttpApplication, F>(
    listener: &TlsListener,
    expected: Option<&str>,
    make: F,
) -> Result<Transport, TransportError>
where
    F: FnOnce(Arc<tls::Material>, &TlsListener) -> Arc<A> + Send + 'static,
{
    let tls = Arc::new(tls::Material::new(listener)?);
    if let Some(expected) = expected
        && tls.fingerprint()?.as_str() != expected
    {
        return Err(TransportError::Runtime);
    }
    let socket = std::net::TcpListener::bind((listener.bind(), listener.port()))
        .map_err(|_| TransportError::Bind)?;
    socket
        .set_nonblocking(true)
        .map_err(|_| TransportError::Bind)?;
    let address = socket.local_addr().map_err(|_| TransportError::Bind)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        // Host management may await async provider work from an admitted
        // blocking request. Catalogue persistence itself uses spawn_blocking;
        // leave bounded headroom so it cannot queue behind its own caller.
        .max_blocking_threads(12)
        .enable_all()
        .thread_name("vesta-https")
        .build()
        .map_err(|_| TransportError::Runtime)?;
    let (stop, mut stopped) = watch::channel(false);
    let (admission, admitted) = if listener.start_paused() {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        (Some(sender), Some(receiver))
    } else {
        (None, None)
    };
    let (done, complete) = mpsc::sync_channel(1);
    let serving_tls = tls.clone();
    let config = listener.clone();
    let thread = thread::Builder::new()
        .name("vesta-https-owner".into())
        .spawn(move || {
            runtime.block_on(async move {
                let Ok(socket) = TcpListener::from_std(socket) else {
                    return;
                };
                if let Some(admitted) = admitted {
                    tokio::select! {
                        biased;
                        _ = stopped.changed() => return,
                        result = admitted => if result.is_err() { return; },
                    }
                }
                let app = make(serving_tls, &config);
                serve_application(socket, config, app, stopped).await;
            });
            let _ = done.send(());
        })
        .map_err(|_| TransportError::Runtime)?;
    Ok(Transport {
        address,
        tls,
        stop,
        admission,
        complete,
        thread: Some(thread),
    })
}
