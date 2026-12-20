use std::net::TcpStream;
use std::process::{Child, Command};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

static TEST_MUTEX: Mutex<()> = Mutex::new(());

struct NetserverRust {
    child: Child,
}

impl NetserverRust {
    const BIND_PORT: u16 = 12865;
    const MAX_ATTEMPTS: usize = 40;
    const POLL_DELAY_MS: u64 = 250;
    const READY_GRACE_MS: u64 = 200;

    fn wait_for_bind(child: &mut Child) {
        for _ in 0..Self::MAX_ATTEMPTS {
            if let Ok(Some(status)) = child.try_wait() {
                panic!("Netserver_rust exited early with status: {}", status);
            }

            if Self::is_listening() {
                thread::sleep(Duration::from_millis(Self::READY_GRACE_MS));
                return;
            }

            thread::sleep(Duration::from_millis(Self::POLL_DELAY_MS));
        }

        let _ = child.kill();
        panic!("Netserver_rust failed to start after 10 seconds");
    }

    fn is_listening() -> bool {
        TcpStream::connect(format!("localhost:{}", Self::BIND_PORT)).is_ok()
    }

    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_netserver_rust"))
            .spawn()
            .expect("Failed to start netserver_rust");

        Self::wait_for_bind(&mut child);
        NetserverRust { child }
    }
}

impl Drop for NetserverRust {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Give some time for the OS to release ports
        thread::sleep(Duration::from_millis(100));
    }
}

fn run_netperf(args: &[&str]) {
    let output = Command::new(env!("CARGO_BIN_EXE_netperf_rust"))
        .args(args)
        .output()
        .expect("Failed to run netperf");

    assert!(
        output.status.success(),
        "netperf failed with args {:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_tcp_stream_v4() {
    let _guard = match TEST_MUTEX.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let _server = NetserverRust::start();
    run_netperf(&["-H", "localhost", "-l", "1", "-t", "TCP_STREAM"]);
}

#[test]
fn test_tcp_stream_v6() {
    let _guard = match TEST_MUTEX.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let _server = NetserverRust::start();
    run_netperf(&["-H", "localhost", "-6", "-l", "1", "-t", "TCP_STREAM"]);
}

#[test]
fn test_tcp_rr_options() {
    let _guard = match TEST_MUTEX.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let _server = NetserverRust::start();
    run_netperf(&[
        "-H",
        "localhost",
        "-l",
        "1",
        "-t",
        "TCP_RR",
        "-s",
        "65536",
        "-S",
        "65536",
        "-D",
    ]);
}

#[test]
fn test_udp_stream() {
    let _guard = match TEST_MUTEX.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let _server = NetserverRust::start();
    run_netperf(&["-H", "localhost", "-l", "1", "-t", "UDP_STREAM"]);
}

#[test]
fn test_tcp_cc() {
    let _guard = match TEST_MUTEX.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let _server = NetserverRust::start();
    run_netperf(&["-H", "localhost", "-l", "1", "-t", "TCP_CC"]);
}

/// Regression test for issue #1: clients that request a test and never open
/// the data connection must not keep their connection slots forever.
#[test]
fn test_abandoned_requests_release_slots() {
    use netperf_rust::{DO_TCP_STREAM, NetperfRequest, recv_response, send_request};

    let _guard = match TEST_MUTEX.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let _server = NetserverRust::start();

    // Fill every slot this client IP may use (8) with requests whose data
    // port is never used.
    let mut req = NetperfRequest::default();
    req.request_type = DO_TCP_STREAM;
    for _ in 0..8 {
        let mut control = TcpStream::connect(format!("localhost:{}", NetserverRust::BIND_PORT))
            .expect("connect to netserver");
        send_request(&mut control, &req).expect("send request");
        recv_response(&mut control).expect("receive response");
    }

    // The server gives up on each data connection after 10 s; leave some margin.
    thread::sleep(Duration::from_secs(12));
    run_netperf(&["-H", "localhost", "-l", "1", "-t", "TCP_RR"]);
}

/// Regression test for issue #2: one host can't take every server slot by
/// opening idle control connections, and closed ones free their slot.
#[test]
fn test_idle_connections_capped_per_ip() {
    use std::io::Read;

    let _guard = match TEST_MUTEX.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let _server = NetserverRust::start();
    let addr = format!("localhost:{}", NetserverRust::BIND_PORT);

    // Hold the 8 slots allowed for one IP with connections that send nothing.
    let idle: Vec<TcpStream> = (0..8)
        .map(|_| TcpStream::connect(&addr).expect("connect to netserver"))
        .collect();
    thread::sleep(Duration::from_millis(300));

    // A ninth connection from the same IP is closed straight away.
    let mut extra = TcpStream::connect(&addr).expect("connect to netserver");
    extra
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut buf = [0u8; 1];
    match extra.read(&mut buf) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!(
            "expected the extra connection to be closed, got {:?}",
            other
        ),
    }

    // Closing the idle connections frees their slots for real clients.
    drop(idle);
    thread::sleep(Duration::from_millis(300));
    run_netperf(&["-H", "localhost", "-l", "1", "-t", "TCP_RR"]);
}
