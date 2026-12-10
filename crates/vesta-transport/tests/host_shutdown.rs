//! Item 13: shutdown joins with an idle keepalive peer; HostState reopens.
mod host_wire;

use host_wire::{HostLimits, read_reply, start_host_with_limits};
use std::{
    io::Write,
    net::TcpStream,
    sync::Arc,
    time::{Duration, Instant},
};
use vesta_control::machine::HostState;
use vesta_transport::TransportShutdown;

#[test]
fn shutdown_joins_idle_keepalive_and_host_state_can_reopen() {
    let mut f = start_host_with_limits(HostLimits {
        request_timeout_seconds: 30,
        ..HostLimits::default()
    });
    let mut idle = f.stream();
    idle.write_all(b"GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    idle.flush().unwrap();
    assert_eq!(read_reply(&mut idle).unwrap().status, 200);
    // Leave a successfully handshaken, HTTP keepalive peer open throughout shutdown.
    let started = Instant::now();
    let transport = f.transport.take().unwrap();
    assert!(matches!(
        transport.shutdown(Duration::from_secs(2)).unwrap(),
        TransportShutdown::Complete
    ));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(TcpStream::connect(f.address).is_err());
    drop(idle);
    let reopened = HostState::open(&f.state_dir, Arc::new(vesta_state::SystemClock)).unwrap();
    drop(reopened);
}
