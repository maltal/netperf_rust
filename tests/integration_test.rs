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

/// Opens a control connection to the test server from 127.0.0.1, sends
/// `req` and returns the connection with the server's response.
#[cfg(target_os = "linux")]
fn start_raw_test(
    req: &netperf_rust::NetperfRequest,
) -> (TcpStream, netperf_rust::NetperfResponse) {
    let mut control =
        TcpStream::connect(("127.0.0.1", NetserverRust::BIND_PORT)).expect("connect to netserver");
    netperf_rust::send_request(&mut control, req).expect("send request");
    let res = netperf_rust::recv_response(&mut control).expect("receive response");
    (control, res)
}

/// Regression test for issue #3: UDP_RR must not answer datagrams from a
/// host other than the client, or it can be used to flood a third party.
/// Linux only, because it sends from 127.0.0.2.
#[cfg(target_os = "linux")]
#[test]
fn test_udp_rr_ignores_other_hosts() {
    use netperf_rust::*;
    use std::net::UdpSocket;

    let _guard = match TEST_MUTEX.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let _server = NetserverRust::start();

    let udp_req = UdpRrRequest {
        request_size: 1,
        response_size: 60000,
        test_length: 3,
        ipfamily: NF_INET,
        ..Default::default()
    };
    let mut req = NetperfRequest::default();
    req.request_type = DO_UDP_RR;
    req.test_specific_data = udp_req.to_spec_data();
    let (_control, res) = start_raw_test(&req);
    let port = UdpRrResponse::from_spec_data(&res.test_specific_data).data_port_number as u16;

    let mut buf = vec![0u8; 65536];

    // A datagram from another address gets no reply.
    let stranger = UdpSocket::bind("127.0.0.2:0").expect("bind 127.0.0.2");
    stranger
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    stranger.send_to(b"x", ("127.0.0.1", port)).unwrap();
    assert!(
        stranger.recv_from(&mut buf).is_err(),
        "server answered a datagram from a third party"
    );

    // The real client still gets its response.
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    client.send_to(b"x", ("127.0.0.1", port)).unwrap();
    let (n, _) = client.recv_from(&mut buf).expect("client gets a response");
    assert_eq!(n, 60000);
}

/// Regression test for issue #4: a third party can't take over a test's
/// data connection. Linux only, because it connects from 127.0.0.2.
#[cfg(target_os = "linux")]
#[test]
fn test_data_port_ignores_other_hosts() {
    use netperf_rust::*;
    use std::io::{Read, Write};

    let _guard = match TEST_MUTEX.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let _server = NetserverRust::start();

    let rr_req = TcpRrRequest {
        request_size: 4,
        response_size: 4,
        test_length: 3,
        ipfamily: NF_INET,
        ..Default::default()
    };
    let mut req = NetperfRequest::default();
    req.request_type = DO_TCP_RR;
    req.test_specific_data = rr_req.to_spec_data();
    let (_control, res) = start_raw_test(&req);
    let port = TcpRrResponse::from_spec_data(&res.test_specific_data).data_port_number as u16;

    // The server drops a connection from another address.
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    socket
        .bind(
            &"127.0.0.2:0"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
        )
        .expect("bind 127.0.0.2");
    socket
        .connect(&std::net::SocketAddr::from(([127, 0, 0, 1], port)).into())
        .unwrap();
    let mut stranger: TcpStream = socket.into();
    stranger
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stranger.write_all(b"ping").unwrap();
    let mut buf = [0u8; 4];
    match stranger.read(&mut buf) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("third party was served: {:?}", other),
    }

    // The real client is still accepted and served.
    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    client.write_all(b"ping").unwrap();
    client.read_exact(&mut buf).expect("client gets a response");
}

/// Issue #6: on SIGTERM the server stops accepting clients, ends running
/// tests early so their clients still get results, and exits cleanly.
#[cfg(unix)]
#[test]
fn test_graceful_shutdown_on_sigterm() {
    use std::process::Stdio;
    use std::time::Instant;

    let _guard = match TEST_MUTEX.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let mut server = NetserverRust::start();

    // Two long tests that would otherwise run for 20 seconds.
    let clients: Vec<_> = ["TCP_STREAM", "TCP_RR"]
        .iter()
        .map(|test| {
            Command::new(env!("CARGO_BIN_EXE_netperf_rust"))
                .args(["-H", "localhost", "-l", "20", "-t", test])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("start netperf")
        })
        .collect();
    thread::sleep(Duration::from_millis(1500));

    let pid = server.child.id().to_string();
    let started = Instant::now();
    let status = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(status.success());

    // The server exits cleanly well before the tests would have finished.
    let exit = loop {
        if let Some(exit) = server.child.try_wait().unwrap() {
            break exit;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "server didn't exit after SIGTERM"
        );
        thread::sleep(Duration::from_millis(50));
    };
    assert!(exit.success(), "server exited with {}", exit);

    // Each client still received its results.
    for client in clients {
        let out = client.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("requesting results"),
            "client failed: {}\n{}",
            stdout,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !stdout.contains("Unexpected results type"),
            "client got no results: {}",
            stdout
        );
    }
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// Regression test for issue #13: a client that stalls on the data
/// connection can't keep a test running past its length. The server must
/// still answer the results request shortly after the test should end.
#[test]
fn test_stalled_data_connections_end_on_time() {
    use netperf_rust::*;
    use std::time::Instant;

    let _guard = match TEST_MUTEX.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let _server = NetserverRust::start();

    let rr = TcpRrRequest {
        request_size: 64,
        response_size: 64,
        test_length: 1,
        ..Default::default()
    }
    .to_spec_data();
    let maerts = TcpStreamRequest {
        receive_size: 65536,
        test_length: 1,
        ..Default::default()
    }
    .to_spec_data();

    for (name, request_type, spec, port_index) in [
        ("TCP_RR", DO_TCP_RR, rr, 5),
        ("TCP_CRR", DO_TCP_CRR, rr, 5),
        ("TCP_MAERTS", DO_TCP_MAERTS, maerts, 6),
    ] {
        let mut control = TcpStream::connect(("127.0.0.1", NetserverRust::BIND_PORT))
            .expect("connect to netserver");
        let mut req = NetperfRequest::default();
        req.request_type = request_type;
        req.test_specific_data = spec;
        send_request(&mut control, &req).unwrap();
        let res = recv_response(&mut control).unwrap();
        let port = res.test_specific_data[port_index] as u16;

        // Open the data connection, then go silent: send nothing (RR, CRR)
        // and read nothing (MAERTS).
        let _stalled = TcpStream::connect(("127.0.0.1", port)).unwrap();

        let started = Instant::now();
        thread::sleep(Duration::from_millis(1500));
        send_request(&mut control, &NetperfRequest::default()).unwrap();
        control
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        recv_response(&mut control)
            .unwrap_or_else(|e| panic!("{}: no results after stalling: {}", name, e));
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{}: results took {:?}",
            name,
            started.elapsed()
        );
    }
}

/// Regression test for issue #17: the client must give up, with an error,
/// when the server stops answering, instead of hanging forever.
#[test]
fn test_client_times_out_on_unresponsive_server() {
    use netperf_rust::*;
    use std::net::TcpListener;
    use std::time::Instant;

    // A fake server that reads the request and then, depending on `offer_data`,
    // either never replies or offers a data port, accepts the data
    // connection and never answers on it.
    fn fake_server(offer_data: bool) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut control, _) = listener.accept().unwrap();
            let _req = recv_request(&mut control).unwrap();
            let mut keep = Vec::new();
            if offer_data {
                let data = TcpListener::bind("127.0.0.1:0").unwrap();
                let mut res = NetperfResponse::default();
                res.response_type = TCP_RR_RESPONSE;
                res.test_specific_data = TcpRrResponse {
                    data_port_number: data.local_addr().unwrap().port() as i32,
                    ..Default::default()
                }
                .to_spec_data();
                send_response(&mut control, &res).unwrap();
                keep.push(data.accept().unwrap().0);
            }
            thread::sleep(Duration::from_secs(40));
            drop((control, keep));
        });
        port
    }

    let runs: Vec<_> = [false, true]
        .into_iter()
        .map(|offer_data| {
            let port = fake_server(offer_data).to_string();
            thread::spawn(move || {
                let started = Instant::now();
                let out = Command::new(env!("CARGO_BIN_EXE_netperf_rust"))
                    .args(["-H", "127.0.0.1", "-p", &port, "-l", "1", "-t", "TCP_RR"])
                    .output()
                    .unwrap();
                (offer_data, started.elapsed(), out)
            })
        })
        .collect();

    for run in runs {
        let (offer_data, elapsed, out) = run.join().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "client should fail (offer_data={})",
            offer_data
        );
        assert!(
            stderr.contains("did not respond"),
            "unexpected error (offer_data={}): {}",
            offer_data,
            stderr
        );
        assert!(
            elapsed < Duration::from_secs(25),
            "client took {:?} (offer_data={})",
            elapsed,
            offer_data
        );
    }
}
