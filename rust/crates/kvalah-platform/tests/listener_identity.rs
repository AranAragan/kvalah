#![cfg(any(windows, target_os = "macos"))]

// This test inspects the process-wide descriptor table immediately after close.
// Keep it in a separate test executable so process-group fixtures cannot fork
// while the listener is open and retain a copy until exec. Do not retry the
// lookup or relax the PID, generation, four-tuple or teardown checks.
use kvalah_platform::{local_connection, local_listener};

#[test]
fn loopback_listener_is_bound_to_the_actual_process() {
    use std::net::{SocketAddr, TcpListener};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
        panic!("expected IPv4")
    };
    let process = local_listener(address).unwrap().unwrap();
    assert_eq!(process.pid, std::process::id());
    assert_ne!(process.created, 0);
    let socket = std::net::TcpStream::connect(address).unwrap();
    let (_accepted, remote) = listener.accept().unwrap();
    let SocketAddr::V4(client) = remote else {
        panic!("expected IPv4");
    };
    let connected = local_connection(address, client).unwrap().unwrap();
    assert_eq!(connected.pid, process.pid);
    assert_eq!(connected.created, process.created);
    assert!(local_connection(address, address).unwrap().is_none());
    drop(socket);
    drop(listener);
    assert!(local_listener(address).unwrap().is_none());
}
