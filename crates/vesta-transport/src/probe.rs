//! Native updater health probe: fixed loopback TLS response, no runtime/auth/
//! setup/files/mutation routes. No caller-provided path or secret is served.
use super::*;
use http::Method;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};
/// Observations only. Native updater composition validates these against its
/// own child, held signed payload, TLS pin and exclusive maintenance fences.
pub struct LocalUpdateProbe {
    pub protocol: u16,
    pub nonce: String,
    pub manifest_sha256: String,
    pub tls_sha256: String,
    pub observation: vesta_control::onboarding::consumer::Observation,
}
/// v1 first-run/update setup route. Loopback only, single use, short-lived.
const PATH: &str = "/v1/setup/update-health";
/// The helper process lives at most ~20s after it prints its address, so the
/// trial window is enforced by lifetime; this in-process deadline is a backstop.
const WINDOW: Duration = Duration::from_secs(20);

/// Admission state: the payload is served once, only to a loopback peer, and
/// only before the deadline. The peer is the socket address from accept, never
/// a forwarded header.
struct Gate {
    deadline: Instant,
    used: AtomicBool,
}
impl Gate {
    fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            used: AtomicBool::new(false),
        }
    }
    fn peer_allowed(peer: SocketAddr) -> bool {
        peer.ip().to_canonical().is_loopback()
    }
    /// Consumes the single use. Expired probes are refused without consuming.
    fn take(&self, now: Instant) -> Result<(), &'static str> {
        if now >= self.deadline {
            Err("probe_expired")
        } else if self.used.swap(true, Ordering::SeqCst) {
            Err("probe_consumed")
        } else {
            Ok(())
        }
    }
}
struct Application {
    tls: Arc<tls::Material>,
    timeout: Duration,
    payload: Vec<u8>,
    gate: Gate,
}
impl HttpApplication for Application {
    fn tls(&self) -> &Arc<tls::Material> {
        &self.tls
    }
    fn timeout(&self) -> Duration {
        self.timeout
    }
    async fn reap(&self, _: bool) {}
    async fn dispatch(
        self: Arc<Self>,
        request: Request<Incoming>,
        peer: SocketAddr,
    ) -> Result<Reply, Infallible> {
        Ok(if !Gate::peer_allowed(peer) {
            error(StatusCode::FORBIDDEN, "local_only")
        } else if request.method() != Method::GET || request.uri().path() != PATH {
            error(StatusCode::NOT_FOUND, "not_found")
        } else if request.uri().query().is_some() || !request.body().is_end_stream() {
            error(StatusCode::BAD_REQUEST, "invalid_request")
        } else {
            match self.gate.take(Instant::now()) {
                Ok(()) => response(StatusCode::OK, self.payload.clone(), "application/json"),
                Err(code) => error(StatusCode::GONE, code),
            }
        })
    }
}
impl Transport {
    /// Only trusted local composition may supply this small, nonsecret response.
    /// The listener must be loopback; it can use a kernel-assigned trial port.
    pub fn start_local_probe(
        data: LocalUpdateProbe,
        listener: &TlsListener,
        expected_fingerprint: &str,
    ) -> Result<Self, TransportError> {
        let hex = |s: &str, length| s.len() == length && s.bytes().all(|b| b.is_ascii_hexdigit());
        if !listener.bind().is_loopback()
            || data.protocol == 0
            || !hex(&data.nonce, 32)
            || !hex(&data.manifest_sha256, 64)
            || !hex(&data.tls_sha256, 64)
            || data.tls_sha256 != expected_fingerprint
        {
            return Err(TransportError::Runtime);
        }
        let mut scope =
            serde_json::to_value(data.observation).map_err(|_| TransportError::Runtime)?;
        scope["tls_sha256"] = serde_json::json!(data.tls_sha256);
        let payload=serde_json::to_vec(&serde_json::json!({"protocol":data.protocol,"nonce":data.nonce,"health":{"manifest_sha256":data.manifest_sha256,"scope":scope}})).map_err(|_|TransportError::Runtime)?;
        if payload.len() > CONTROL_BODY_MAXIMUM {
            return Err(TransportError::Runtime);
        }
        small_listener::start_small_application(
            listener,
            Some(expected_fingerprint),
            move |tls, config| {
                Arc::new(Application {
                    tls,
                    timeout: Duration::from_secs(config.request_timeout_seconds().into()),
                    payload,
                    gate: Gate::new(Instant::now() + WINDOW),
                })
            },
        )
    }
}
#[cfg(test)]
mod gate_tests {
    use super::*;
    #[test]
    fn remote_caller_refused_by_peer_address_not_headers() {
        for ok in ["127.0.0.1:1", "[::1]:1", "[::ffff:127.0.0.1]:1"] {
            assert!(Gate::peer_allowed(ok.parse().unwrap()), "{ok}");
        }
        for refused in [
            "8.8.8.8:1234",
            "192.168.1.5:1",
            "0.0.0.0:1",
            "[2001:db8::1]:1",
        ] {
            assert!(!Gate::peer_allowed(refused.parse().unwrap()), "{refused}");
        }
    }
    #[test]
    fn replayed_or_stale_nonce_refused() {
        let now = Instant::now();
        let gate = Gate::new(now + Duration::from_secs(5));
        assert_eq!(gate.take(now), Ok(()));
        assert_eq!(gate.take(now), Err("probe_consumed"));
        let stale = Gate::new(now + Duration::from_secs(5));
        assert_eq!(
            stale.take(now + Duration::from_secs(5)),
            Err("probe_expired")
        );
        assert_eq!(stale.take(now), Ok(()), "expiry does not burn the nonce");
    }
}
