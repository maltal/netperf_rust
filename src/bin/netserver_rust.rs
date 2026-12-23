use netperf_rust::*;
use socket2::{Domain, Protocol, Socket, Type};
use std::env;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

fn main() -> std::io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let Some(opts) = parse_args(args) else {
        return Ok(());
    };

    print_banner("netserver_rust");
    let listener = match opts.listen_ip {
        Some(ip) => create_listener(SocketAddr::new(ip, opts.port))?,
        None => {
            let addr_v6 = SocketAddr::new(IpAddr::from([0u16; 8]), opts.port);
            let addr_v4 = SocketAddr::new(IpAddr::from([0u8; 4]), opts.port);
            create_listener(addr_v6).or_else(|_| create_listener(addr_v4))?
        }
    };

    println!("Netserver listening on {}", listener.local_addr()?);

    let limiter = ConnectionLimiter::new(MAX_CONNECTIONS, MAX_CONNECTIONS_PER_IP);

    if let Err(e) = ctrlc::set_handler(|| SHUTDOWN.store(true, Ordering::SeqCst)) {
        eprintln!("Warning: can't handle Ctrl-C/SIGTERM: {}", e);
    }
    let mut rejections = RejectionLog::default();
    // Poll for connections so a shutdown request is noticed promptly.
    listener.set_nonblocking(true)?;

    while !shutting_down() {
        let (mut stream, peer) = match listener.accept() {
            Ok(conn) => conn,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
                continue;
            }
            Err(e) => {
                eprintln!("Error accepting connection: {}", e);
                continue;
            }
        };
        let peer_ip = peer.ip();
        let Some(slot) = limiter.try_acquire(peer_ip) else {
            rejections.record(peer_ip, Instant::now());
            continue;
        };
        // Some platforms hand out accepted sockets in non-blocking mode.
        if let Err(e) = stream.set_nonblocking(false) {
            eprintln!("Error setting up connection from {}: {}", peer_ip, e);
            continue;
        }

        thread::spawn(move || {
            // Held until the thread ends, even if the handler panics.
            let _slot = slot;
            if let Err(e) = handle_client(&mut stream) {
                eprintln!("Error handling client: {}", e);
            }
        });
    }

    drop(listener);
    println!("Shutting down: no longer accepting clients");
    // Running tests stop early and send their results; give them a moment.
    let deadline = Instant::now() + SHUTDOWN_GRACE_PERIOD;
    while limiter.active() > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    let remaining = limiter.active();
    if remaining > 0 {
        println!("Closing {} unfinished connection(s)", remaining);
    }

    Ok(())
}

/// Set by Ctrl-C or SIGTERM. The server stops accepting clients, running
/// tests end early, and the process exits once they finish or the grace
/// period runs out.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

fn shutting_down() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}

/// How often the accept loop checks for a shutdown request.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long a shutdown waits for running tests to report their results.
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(5);

/// Shortest gap between two "connection limit reached" log lines, so a
/// client that keeps reconnecting can't grow the log without limit.
const REJECTION_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Logs rejected connections at most once per `REJECTION_LOG_INTERVAL`,
/// counting the ones it leaves out.
#[derive(Default)]
struct RejectionLog {
    last_logged: Option<Instant>,
    suppressed: u64,
}

impl RejectionLog {
    /// Records a rejection and returns the line it logged, if any.
    fn record(&mut self, ip: IpAddr, now: Instant) -> Option<String> {
        if let Some(last) = self.last_logged {
            if now.duration_since(last) < REJECTION_LOG_INTERVAL {
                self.suppressed += 1;
                return None;
            }
        }
        let mut line = format!("Connection limit reached, rejecting client {}", ip);
        if self.suppressed > 0 {
            line.push_str(&format!(
                " ({} more rejected since the last message)",
                self.suppressed
            ));
        }
        eprintln!("{}", line);
        self.last_logged = Some(now);
        self.suppressed = 0;
        Some(line)
    }
}

/// Most control connections served at once.
const MAX_CONNECTIONS: usize = 64;
/// Most control connections served at once for one client IP, so a single
/// host can't take every slot.
const MAX_CONNECTIONS_PER_IP: usize = 8;
/// How long a client has to send each complete control request. Without a
/// limit, a client that connects and sends nothing (or trickles bytes) holds
/// its slot forever.
const CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct ConnectionCounts {
    total: usize,
    per_ip: HashMap<IpAddr, usize>,
}

/// Limits concurrent control connections, overall and per client IP.
#[derive(Clone)]
struct ConnectionLimiter {
    counts: Arc<Mutex<ConnectionCounts>>,
    max_total: usize,
    max_per_ip: usize,
}

/// The address a connection counts against for the per-IP cap. An IPv6
/// host usually controls a whole /64, so IPv6 clients are grouped by that
/// prefix; IPv4 (including IPv4-mapped IPv6) uses the full address.
fn limit_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::from([s[0], s[1], s[2], s[3], 0, 0, 0, 0])
        }
        v4 => v4,
    }
}

/// A taken connection slot. Dropping it gives the slot back.
struct ConnectionSlot {
    limiter: ConnectionLimiter,
    ip: IpAddr,
}

impl ConnectionLimiter {
    fn new(max_total: usize, max_per_ip: usize) -> Self {
        ConnectionLimiter {
            counts: Arc::new(Mutex::new(ConnectionCounts::default())),
            max_total,
            max_per_ip,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ConnectionCounts> {
        // The counts stay consistent even if a holder panicked.
        self.counts.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Number of connections being served now.
    fn active(&self) -> usize {
        self.lock().total
    }

    fn try_acquire(&self, ip: IpAddr) -> Option<ConnectionSlot> {
        let ip = limit_key(ip);
        let mut counts = self.lock();
        let for_ip = counts.per_ip.get(&ip).copied().unwrap_or(0);
        if counts.total >= self.max_total || for_ip >= self.max_per_ip {
            return None;
        }
        counts.total += 1;
        counts.per_ip.insert(ip, for_ip + 1);
        Some(ConnectionSlot {
            limiter: self.clone(),
            ip,
        })
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let mut counts = self.limiter.lock();
        counts.total = counts.total.saturating_sub(1);
        if let Some(n) = counts.per_ip.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                counts.per_ip.remove(&self.ip);
            }
        }
    }
}

/// Reads one control request, failing with `TimedOut` unless the whole
/// request arrives within `timeout`.
fn recv_request_within(
    stream: &mut TcpStream,
    timeout: Duration,
) -> std::io::Result<NetperfRequest> {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 8 + MAXSPECDATA * 4];
    let mut filled = 0;
    let result = loop {
        if filled == buf.len() {
            break Ok(NetperfRequest::from_bytes(&buf));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "client did not send a complete request in time",
            ));
        }
        stream.set_read_timeout(Some(remaining))?;
        match stream.read(&mut buf[filled..]) {
            Ok(0) => {
                break Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed mid-request",
                ));
            }
            Ok(n) => filled += n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e),
        }
    };
    stream.set_read_timeout(None)?;
    result
}

fn print_usage() {
    println!("Usage: netserver_rust [options]");
    println!("Options:");
    println!(
        "  -p <port>   Port to listen on (default: {})",
        NETPERF_PORT
    );
    println!("  -L <addr>   Local address to listen on (default: all addresses)");
    println!("  -V          Print version");
    println!("  -h, --help  Print this help message");
}

#[derive(Debug, PartialEq)]
struct ServerOptions {
    port: u16,
    /// Address to listen on; `None` means every interface.
    listen_ip: Option<IpAddr>,
}

fn parse_args(args: Vec<String>) -> Option<ServerOptions> {
    let mut opts = ServerOptions {
        port: NETPERF_PORT,
        listen_ip: None,
    };
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-p" => {
                let Some(port) = args.get(i + 1).and_then(|v| v.parse().ok()) else {
                    println!("Error: -p needs a port number from 0 to 65535");
                    return None;
                };
                opts.port = port;
                i += 2;
            }
            "-L" => {
                let Some(ip) = args.get(i + 1).and_then(|v| v.parse().ok()) else {
                    println!("Error: -L needs an IP address, such as 127.0.0.1 or ::1");
                    return None;
                };
                opts.listen_ip = Some(ip);
                i += 2;
            }
            "-V" => {
                println!("netserver_rust version {}", env!("CARGO_PKG_VERSION"));
                return None;
            }
            "-h" | "--help" => {
                print_usage();
                return None;
            }
            _ => {
                println!("Unknown argument: {}", args[i]);
                print_usage();
                return None;
            }
        }
    }
    Some(opts)
}

fn create_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        if let Err(e) = socket.set_only_v6(false) {
            eprintln!("Warning: failed to set_only_v6(false): {}", e);
        }
    }
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    socket.listen(128)?;
    Ok(TcpListener::from(socket))
}

fn handle_client(stream: &mut TcpStream) -> std::io::Result<()> {
    while !shutting_down() {
        let req = match recv_request_within(stream, CONTROL_REQUEST_TIMEOUT) {
            Ok(req) => req,
            Err(_) => return Ok(()), // Connection closed
        };

        match req.request_type {
            DO_TCP_STREAM => {
                handle_tcp_stream(stream, &req)?;
            }
            DO_TCP_RR => {
                handle_tcp_rr(stream, &req)?;
            }
            DO_UDP_STREAM => {
                handle_udp_stream(stream, &req)?;
            }
            DO_UDP_RR => {
                handle_udp_rr(stream, &req)?;
            }
            DO_TCP_MAERTS => {
                handle_tcp_maerts(stream, &req)?;
            }
            DO_TCP_CRR => {
                handle_tcp_crr(stream, &req)?;
            }
            DO_TCP_CC => {
                handle_tcp_cc(stream, &req)?;
            }
            _ => {
                println!("Unknown request type: {}", req.request_type);
                // For now just exit or ignore
                return Ok(());
            }
        }
    }
    Ok(())
}

/// How long the server waits for the client to open the data connection
/// after sending it the data port. Without a limit, a client that never
/// connects would hold its handler thread and connection slot forever.
const DATA_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);

/// Read and write timeout on data connections. A client that stops sending
/// (or, for TCP_MAERTS, stops reading) can't block a handler for longer than
/// this before the test deadline is checked again.
const DATA_IO_TIMEOUT: Duration = Duration::from_secs(1);
/// How long past its test length a transaction may run before the server
/// gives up on it.
const DATA_OVERRUN_GRACE: Duration = Duration::from_secs(2);

/// Puts a data connection in blocking mode with short I/O timeouts.
fn set_data_timeouts(stream: &TcpStream) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(DATA_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(DATA_IO_TIMEOUT))
}

/// True for the errors a read or write returns when its timeout expires.
fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// True once a test that started at `start` has run past its length plus
/// the grace period, or the server is shutting down.
fn test_overrun(start: Instant, test_duration: Duration) -> bool {
    start.elapsed() >= test_duration + DATA_OVERRUN_GRACE || shutting_down()
}

/// True if `addr` is on the same host as the client's control connection.
/// Data connections and datagrams from any other address are ignored, so a
/// third party can't hijack a test or use the server to send traffic to
/// someone else. IPv4-mapped IPv6 addresses count as their IPv4 form.
fn from_client(addr: &SocketAddr, client_ip: IpAddr) -> bool {
    addr.ip().to_canonical() == client_ip.to_canonical()
}

/// Accepts one connection from `client_ip` on `listener`, giving up with
/// `TimedOut` once `timeout` has passed. Connections from other addresses
/// are closed. The returned stream is in blocking mode.
fn accept_data_connection(
    listener: &TcpListener,
    client_ip: IpAddr,
    timeout: Duration,
) -> std::io::Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, addr)) if from_client(&addr, client_ip) => {
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Ok((_stranger, addr)) => {
                eprintln!("Ignoring data connection from unexpected address {}", addr);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if shutting_down() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "server is shutting down",
                    ));
                }
                if Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "client did not open the data connection in time",
                    ));
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e),
        }
    }
}

fn handle_tcp_stream(control_stream: &mut TcpStream, req: &NetperfRequest) -> std::io::Result<()> {
    let tcp_req = TcpStreamRequest::from_spec_data(&req.test_specific_data);

    // Set up data connection
    let local_addr = control_stream.local_addr()?;
    // Canonical form: Windows can't bind an IPv6 socket to an IPv4-mapped
    // address, which is what a dual-stack listener reports for IPv4 clients.
    let bind_addr = SocketAddr::new(local_addr.ip().to_canonical(), 0);
    let data_listener = TcpListener::bind(bind_addr)?;
    let data_port = data_listener.local_addr()?.port();

    let mut res = NetperfResponse::default();
    res.response_type = TCP_STREAM_RESPONSE;
    let mut tcp_res = TcpStreamResponse::default();
    tcp_res.data_port_number = data_port as i32;
    tcp_res.test_length = tcp_req.test_length;
    tcp_res.recv_buf_size = tcp_req.recv_buf_size;
    tcp_res.send_buf_size = tcp_req.send_buf_size;
    tcp_res.no_delay = tcp_req.no_delay;

    res.test_specific_data = tcp_res.to_spec_data();

    send_response(control_stream, &res)?;

    // Accept data connection
    let client_ip = control_stream.peer_addr()?.ip();
    let mut data_stream = accept_data_connection(&data_listener, client_ip, DATA_ACCEPT_TIMEOUT)?;
    set_data_timeouts(&data_stream)?;
    apply_tcp_options(
        &data_stream,
        tcp_req.send_buf_size,
        tcp_req.recv_buf_size,
        tcp_req.no_delay,
    )?;

    let start = Instant::now();
    let mut bytes_received = 0u64;
    let mut recv_calls = 0u32;

    // Security: implement upper bounds for memory allocations
    let buf_size = if tcp_req.receive_size > 0 && tcp_req.receive_size <= 1024 * 1024 {
        tcp_req.receive_size as usize
    } else {
        32768
    };
    let mut buf = vec![0u8; buf_size];

    let test_duration = if tcp_req.test_length > 0 && tcp_req.test_length < 3600 {
        Duration::from_secs(tcp_req.test_length as u64)
    } else {
        Duration::from_secs(10) // Default
    };

    data_stream.set_read_timeout(Some(Duration::from_millis(500)))?;

    while start.elapsed() < test_duration && !shutting_down() {
        match data_stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                bytes_received += n as u64;
                recv_calls += 1;
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }

    // Close the data connection now: if the test ended early (shutdown),
    // this tells the client to stop sending and ask for results.
    drop(data_stream);

    let elapsed = start.elapsed().as_secs_f32();
    println!(
        "Server: received {} bytes in {:.2}s",
        bytes_received, elapsed
    );

    // Send results
    let _result_req = match recv_request_within(control_stream, CONTROL_REQUEST_TIMEOUT) {
        Ok(req) => req,
        Err(e) => return Err(e),
    };

    let mut results = TcpStreamResults::default();
    results.bytes_received = bytes_received as f64;
    results.recv_calls = recv_calls;
    results.elapsed_time = elapsed;

    let mut res_final = NetperfResponse::default();
    res_final.response_type = TCP_STREAM_RESULTS;
    res_final.test_specific_data = results.to_spec_data();

    send_response(control_stream, &res_final)?;

    Ok(())
}

fn handle_tcp_rr(control_stream: &mut TcpStream, req: &NetperfRequest) -> std::io::Result<()> {
    let tcp_req = TcpRrRequest::from_spec_data(&req.test_specific_data);

    let local_addr = control_stream.local_addr()?;
    // Canonical form: Windows can't bind an IPv6 socket to an IPv4-mapped
    // address, which is what a dual-stack listener reports for IPv4 clients.
    let bind_addr = SocketAddr::new(local_addr.ip().to_canonical(), 0);
    let data_listener = TcpListener::bind(bind_addr)?;
    let data_port = data_listener.local_addr()?.port();

    let mut res = NetperfResponse::default();
    res.response_type = TCP_RR_RESPONSE;
    let mut tcp_res = TcpRrResponse::default();
    tcp_res.data_port_number = data_port as i32;
    tcp_res.test_length = tcp_req.test_length;
    tcp_res.recv_buf_size = tcp_req.recv_buf_size;
    tcp_res.send_buf_size = tcp_req.send_buf_size;
    tcp_res.no_delay = tcp_req.no_delay;

    res.test_specific_data = tcp_res.to_spec_data();

    send_response(control_stream, &res)?;

    let client_ip = control_stream.peer_addr()?.ip();
    let mut data_stream = accept_data_connection(&data_listener, client_ip, DATA_ACCEPT_TIMEOUT)?;
    set_data_timeouts(&data_stream)?;
    apply_tcp_options(
        &data_stream,
        tcp_req.send_buf_size,
        tcp_req.recv_buf_size,
        tcp_req.no_delay,
    )?;

    let start = Instant::now();
    let mut trans_received = 0u32;

    // Security: Input validation
    let req_size = if tcp_req.request_size > 0 && tcp_req.request_size <= 1024 * 1024 {
        tcp_req.request_size as usize
    } else {
        1
    };
    let res_size = if tcp_req.response_size > 0 && tcp_req.response_size <= 1024 * 1024 {
        tcp_req.response_size as usize
    } else {
        1
    };

    let mut buf = vec![0u8; std::cmp::max(req_size, res_size)];

    let test_duration = if tcp_req.test_length > 0 && tcp_req.test_length < 3600 {
        Duration::from_secs(tcp_req.test_length as u64)
    } else {
        Duration::from_secs(10)
    };

    while start.elapsed() < test_duration && !shutting_down() {
        // Read request
        let mut read = 0;
        while read < req_size {
            match data_stream.read(&mut buf[read..req_size]) {
                Ok(0) => break,
                Ok(n) => read += n,
                Err(ref e) if is_timeout(e) && !test_overrun(start, test_duration) => continue,
                Err(_) => break,
            }
        }
        if read < req_size {
            break;
        }

        // Send response
        if let Err(_) = data_stream.write_all(&buf[..res_size]) {
            break;
        }
        trans_received += 1;
    }

    // Close the data connection now: if the test ended early (shutdown),
    // this tells the client to stop sending and ask for results.
    drop(data_stream);

    let elapsed = start.elapsed().as_secs_f32();

    let _result_req = match recv_request_within(control_stream, CONTROL_REQUEST_TIMEOUT) {
        Ok(req) => req,
        Err(e) => return Err(e),
    };

    let mut results = TcpRrResults::default();
    results.trans_received = trans_received;
    results.elapsed_time = elapsed;

    let mut res_final = NetperfResponse::default();
    res_final.response_type = TCP_RR_RESULTS;
    res_final.test_specific_data = results.to_spec_data();

    send_response(control_stream, &res_final)?;

    Ok(())
}

fn handle_udp_stream(control_stream: &mut TcpStream, req: &NetperfRequest) -> std::io::Result<()> {
    let udp_req = UdpStreamRequest::from_spec_data(&req.test_specific_data);
    let client_ip = control_stream.peer_addr()?.ip();

    // Bind to the address the client reached, not every interface.
    let local_ip = control_stream.local_addr()?.ip().to_canonical();
    let udp_socket = UdpSocket::bind(SocketAddr::new(local_ip, 0))?;
    apply_udp_options(&udp_socket, 0, udp_req.recv_buf_size)?;
    let data_port = udp_socket.local_addr()?.port();

    let mut res = NetperfResponse::default();
    res.response_type = UDP_STREAM_RESPONSE;
    let mut udp_res = UdpStreamResponse::default();
    udp_res.data_port_number = data_port as i32;
    udp_res.test_length = udp_req.test_length;
    udp_res.recv_buf_size = udp_req.recv_buf_size;

    res.test_specific_data = udp_res.to_spec_data();

    send_response(control_stream, &res)?;

    let start = Instant::now();
    let mut bytes_received = 0u64;
    let mut messages_recvd = 0u32;
    let mut buf = vec![0u8; 65536];

    let test_duration = if udp_req.test_length > 0 && udp_req.test_length < 3600 {
        Duration::from_secs(udp_req.test_length as u64)
    } else {
        Duration::from_secs(10)
    };

    udp_socket.set_read_timeout(Some(Duration::from_millis(500)))?;

    while start.elapsed() < test_duration && !shutting_down() {
        match udp_socket.recv_from(&mut buf) {
            Ok((_, addr)) if !from_client(&addr, client_ip) => continue,
            Ok((n, _addr)) => {
                bytes_received += n as u64;
                messages_recvd += 1;
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }

    let elapsed = start.elapsed().as_secs_f32();
    println!(
        "Server: UDP received {} bytes in {:.2}s",
        bytes_received, elapsed
    );

    let _result_req = match recv_request_within(control_stream, CONTROL_REQUEST_TIMEOUT) {
        Ok(req) => req,
        Err(e) => return Err(e),
    };

    let mut results = UdpStreamResults::default();
    results.bytes_received = bytes_received as u32;
    results.messages_recvd = messages_recvd;
    results.elapsed_time = elapsed;

    let mut res_final = NetperfResponse::default();
    res_final.response_type = UDP_STREAM_RESULTS;
    res_final.test_specific_data = results.to_spec_data();

    send_response(control_stream, &res_final)?;

    Ok(())
}

fn handle_udp_rr(control_stream: &mut TcpStream, req: &NetperfRequest) -> std::io::Result<()> {
    let udp_req = UdpRrRequest::from_spec_data(&req.test_specific_data);
    let client_ip = control_stream.peer_addr()?.ip();

    // Bind to the address the client reached, not every interface.
    let local_ip = control_stream.local_addr()?.ip().to_canonical();
    let udp_socket = UdpSocket::bind(SocketAddr::new(local_ip, 0))?;
    apply_udp_options(&udp_socket, udp_req.send_buf_size, udp_req.recv_buf_size)?;
    let data_port = udp_socket.local_addr()?.port();

    let mut res = NetperfResponse::default();
    res.response_type = UDP_RR_RESPONSE;
    let mut udp_res = UdpRrResponse::default();
    udp_res.data_port_number = data_port as i32;
    udp_res.test_length = udp_req.test_length;
    udp_res.recv_buf_size = udp_req.recv_buf_size;
    udp_res.send_buf_size = udp_req.send_buf_size;
    udp_res.no_delay = udp_req.no_delay;

    res.test_specific_data = udp_res.to_spec_data();

    send_response(control_stream, &res)?;

    let start = Instant::now();
    let mut trans_received = 0u32;

    // Security: Input validation
    let req_size = if udp_req.request_size > 0 && udp_req.request_size <= 65535 {
        udp_req.request_size as usize
    } else {
        1
    };
    let res_size = if udp_req.response_size > 0 && udp_req.response_size <= 65535 {
        udp_req.response_size as usize
    } else {
        1
    };
    let mut buf = vec![0u8; std::cmp::max(req_size, res_size)];

    let test_duration = if udp_req.test_length > 0 && udp_req.test_length < 3600 {
        Duration::from_secs(udp_req.test_length as u64)
    } else {
        Duration::from_secs(10)
    };

    udp_socket.set_read_timeout(Some(Duration::from_millis(500)))?;

    while start.elapsed() < test_duration && !shutting_down() {
        // Read request
        match udp_socket.recv_from(&mut buf) {
            Ok((_, addr)) if !from_client(&addr, client_ip) => continue,
            Ok((n, addr)) => {
                if n >= req_size {
                    // Send response
                    if let Err(_) = udp_socket.send_to(&buf[..res_size], addr) {
                        break;
                    }
                    trans_received += 1;
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }

    let elapsed = start.elapsed().as_secs_f32();

    let _result_req = match recv_request_within(control_stream, CONTROL_REQUEST_TIMEOUT) {
        Ok(req) => req,
        Err(e) => return Err(e),
    };

    let mut results = UdpRrResults::default();
    results.trans_received = trans_received;
    results.elapsed_time = elapsed;

    let mut res_final = NetperfResponse::default();
    res_final.response_type = UDP_RR_RESULTS;
    res_final.test_specific_data = results.to_spec_data();

    send_response(control_stream, &res_final)?;

    Ok(())
}

fn handle_tcp_maerts(control_stream: &mut TcpStream, req: &NetperfRequest) -> std::io::Result<()> {
    let tcp_req = TcpStreamRequest::from_spec_data(&req.test_specific_data);

    let local_addr = control_stream.local_addr()?;
    // Canonical form: Windows can't bind an IPv6 socket to an IPv4-mapped
    // address, which is what a dual-stack listener reports for IPv4 clients.
    let bind_addr = SocketAddr::new(local_addr.ip().to_canonical(), 0);
    let data_listener = TcpListener::bind(bind_addr)?;
    let data_port = data_listener.local_addr()?.port();

    let mut res = NetperfResponse::default();
    res.response_type = TCP_MAERTS_RESPONSE;
    let mut tcp_res = TcpStreamResponse::default();
    tcp_res.data_port_number = data_port as i32;
    tcp_res.test_length = tcp_req.test_length;
    tcp_res.recv_buf_size = tcp_req.recv_buf_size;
    tcp_res.send_buf_size = tcp_req.send_buf_size;
    tcp_res.no_delay = tcp_req.no_delay;

    res.test_specific_data = tcp_res.to_spec_data();

    send_response(control_stream, &res)?;

    let client_ip = control_stream.peer_addr()?.ip();
    let mut data_stream = accept_data_connection(&data_listener, client_ip, DATA_ACCEPT_TIMEOUT)?;
    set_data_timeouts(&data_stream)?;
    apply_tcp_options(
        &data_stream,
        tcp_req.send_buf_size,
        tcp_req.recv_buf_size,
        tcp_req.no_delay,
    )?;

    let start = Instant::now();
    let mut bytes_sent = 0u64;
    let mut send_calls = 0u32;

    // Security: implement upper bounds for memory allocations
    let buf_size = if tcp_req.receive_size > 0 && tcp_req.receive_size <= 1024 * 1024 {
        tcp_req.receive_size as usize
    } else {
        32768
    };
    let buf = vec![0u8; buf_size];

    let test_duration = if tcp_req.test_length > 0 && tcp_req.test_length < 3600 {
        Duration::from_secs(tcp_req.test_length as u64)
    } else {
        Duration::from_secs(10)
    };

    while start.elapsed() < test_duration && !shutting_down() {
        match data_stream.write(&buf) {
            Ok(n) => {
                bytes_sent += n as u64;
                send_calls += 1;
            }
            Err(ref e) if is_timeout(e) => continue,
            Err(_) => break,
        }
    }

    // Close the data connection now: if the test ended early (shutdown),
    // this tells the client to stop sending and ask for results.
    drop(data_stream);

    let elapsed = start.elapsed().as_secs_f32();

    let _result_req = match recv_request_within(control_stream, CONTROL_REQUEST_TIMEOUT) {
        Ok(req) => req,
        Err(e) => return Err(e),
    };

    let mut results = TcpStreamResults::default();
    results.bytes_received = bytes_sent as f64;
    results.recv_calls = send_calls;
    results.elapsed_time = elapsed;

    let mut res_final = NetperfResponse::default();
    res_final.response_type = TCP_MAERTS_RESULTS;
    res_final.test_specific_data = results.to_spec_data();

    send_response(control_stream, &res_final)?;

    Ok(())
}

fn handle_tcp_crr(control_stream: &mut TcpStream, req: &NetperfRequest) -> std::io::Result<()> {
    let tcp_req = TcpRrRequest::from_spec_data(&req.test_specific_data);
    let client_ip = control_stream.peer_addr()?.ip();

    let local_addr = control_stream.local_addr()?;
    // Canonical form: Windows can't bind an IPv6 socket to an IPv4-mapped
    // address, which is what a dual-stack listener reports for IPv4 clients.
    let bind_addr = SocketAddr::new(local_addr.ip().to_canonical(), 0);
    let data_listener = TcpListener::bind(bind_addr)?;
    data_listener.set_nonblocking(true)?;
    let data_port = data_listener.local_addr()?.port();

    let mut res = NetperfResponse::default();
    res.response_type = TCP_CRR_RESPONSE;
    let mut tcp_res = TcpRrResponse::default();
    tcp_res.data_port_number = data_port as i32;
    tcp_res.test_length = tcp_req.test_length;
    tcp_res.recv_buf_size = tcp_req.recv_buf_size;
    tcp_res.send_buf_size = tcp_req.send_buf_size;
    tcp_res.no_delay = tcp_req.no_delay;

    res.test_specific_data = tcp_res.to_spec_data();

    send_response(control_stream, &res)?;

    let start = Instant::now();
    let mut trans_received = 0u32;

    // Security: Input validation
    let req_size = if tcp_req.request_size > 0 && tcp_req.request_size <= 1024 * 1024 {
        tcp_req.request_size as usize
    } else {
        1
    };
    let res_size = if tcp_req.response_size > 0 && tcp_req.response_size <= 1024 * 1024 {
        tcp_req.response_size as usize
    } else {
        1
    };
    let mut buf = vec![0u8; std::cmp::max(req_size, res_size)];

    let test_duration = if tcp_req.test_length > 0 && tcp_req.test_length < 3600 {
        Duration::from_secs(tcp_req.test_length as u64)
    } else {
        Duration::from_secs(10)
    };

    while start.elapsed() < test_duration && !shutting_down() {
        // TCP_CRR accepts a new connection for EACH transaction
        let (mut data_stream, addr) = match data_listener.accept() {
            Ok(s) => s,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            Err(_) => break,
        };
        if !from_client(&addr, client_ip) || set_data_timeouts(&data_stream).is_err() {
            continue;
        }
        let _ = apply_tcp_options(
            &data_stream,
            tcp_req.send_buf_size,
            tcp_req.recv_buf_size,
            tcp_req.no_delay,
        );

        // Read request
        let mut read = 0;
        while read < req_size {
            match data_stream.read(&mut buf[read..req_size]) {
                Ok(0) => break,
                Ok(n) => read += n,
                Err(ref e) if is_timeout(e) && !test_overrun(start, test_duration) => continue,
                Err(_) => break,
            }
        }

        if read == req_size {
            // Send response
            if let Ok(_) = data_stream.write_all(&buf[..res_size]) {
                trans_received += 1;
            }
        }
        // Connection closed after one transaction in CRR
    }

    let elapsed = start.elapsed().as_secs_f32();

    let _result_req = match recv_request_within(control_stream, CONTROL_REQUEST_TIMEOUT) {
        Ok(req) => req,
        Err(e) => return Err(e),
    };

    let mut results = TcpRrResults::default();
    results.trans_received = trans_received;
    results.elapsed_time = elapsed;

    let mut res_final = NetperfResponse::default();
    res_final.response_type = TCP_CRR_RESULTS;
    res_final.test_specific_data = results.to_spec_data();

    send_response(control_stream, &res_final)?;

    Ok(())
}

fn handle_tcp_cc(control_stream: &mut TcpStream, req: &NetperfRequest) -> std::io::Result<()> {
    let tcp_req = TcpCcRequest::from_spec_data(&req.test_specific_data);
    let client_ip = control_stream.peer_addr()?.ip();

    let local_addr = control_stream.local_addr()?;
    // Canonical form: Windows can't bind an IPv6 socket to an IPv4-mapped
    // address, which is what a dual-stack listener reports for IPv4 clients.
    let bind_addr = SocketAddr::new(local_addr.ip().to_canonical(), 0);
    let data_listener = TcpListener::bind(bind_addr)?;
    data_listener.set_nonblocking(true)?;
    let data_port = data_listener.local_addr()?.port();

    let mut res = NetperfResponse::default();
    res.response_type = TCP_CC_RESPONSE;
    let mut tcp_res = TcpCcResponse::default();
    tcp_res.data_port_number = data_port as i32;
    tcp_res.test_length = tcp_req.test_length;
    tcp_res.recv_buf_size = tcp_req.recv_buf_size;
    tcp_res.send_buf_size = tcp_req.send_buf_size;
    tcp_res.no_delay = tcp_req.no_delay;

    res.test_specific_data = tcp_res.to_spec_data();

    send_response(control_stream, &res)?;

    let start = Instant::now();
    let mut trans_received = 0u32;

    let test_duration = if tcp_req.test_length > 0 && tcp_req.test_length < 3600 {
        Duration::from_secs(tcp_req.test_length as u64)
    } else {
        Duration::from_secs(10)
    };

    while start.elapsed() < test_duration && !shutting_down() {
        // TCP_CC accepts and closes immediately
        let (data_stream, addr) = match data_listener.accept() {
            Ok(s) => s,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            Err(_) => break,
        };
        if !from_client(&addr, client_ip) {
            continue;
        }
        let _ = apply_tcp_options(
            &data_stream,
            tcp_req.send_buf_size,
            tcp_req.recv_buf_size,
            tcp_req.no_delay,
        );
        drop(data_stream);
        trans_received += 1;
    }

    let elapsed = start.elapsed().as_secs_f32();

    // Send results
    let _result_req = recv_request_within(control_stream, CONTROL_REQUEST_TIMEOUT)?;

    let mut results = TcpCcResults::default();
    results.trans_received = trans_received;
    results.elapsed_time = elapsed;

    let mut res_final = NetperfResponse::default();
    res_final.response_type = TCP_CC_RESULTS;
    res_final.test_specific_data = results.to_spec_data();

    send_response(control_stream, &res_final)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_accept_data_connection_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let start = Instant::now();
        let err = accept_data_connection(
            &listener,
            "127.0.0.1".parse().unwrap(),
            Duration::from_millis(200),
        )
        .err()
        .expect("should time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn test_accept_data_connection_accepts_client() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || TcpStream::connect(addr).unwrap());
        let stream = accept_data_connection(
            &listener,
            "127.0.0.1".parse().unwrap(),
            Duration::from_secs(5),
        )
        .unwrap();
        // The accepted stream must be blocking so the data loops behave as before.
        stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let mut buf = [0u8; 1];
        let e = (&stream).read(&mut buf).unwrap_err();
        assert!(matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
        drop(client.join().unwrap());
    }

    #[test]
    fn test_limiter_caps_per_ip_and_total() {
        let limiter = ConnectionLimiter::new(3, 2);
        let a: IpAddr = "192.0.2.1".parse().unwrap();
        let b: IpAddr = "192.0.2.2".parse().unwrap();
        let c: IpAddr = "192.0.2.3".parse().unwrap();

        let a1 = limiter.try_acquire(a).expect("first slot for a");
        let _a2 = limiter.try_acquire(a).expect("second slot for a");
        assert!(limiter.try_acquire(a).is_none(), "per-IP cap");
        let _b1 = limiter.try_acquire(b).expect("slot for b");
        assert!(limiter.try_acquire(c).is_none(), "total cap");

        drop(a1);
        assert!(limiter.try_acquire(c).is_some(), "slot freed on drop");
    }

    #[test]
    fn test_limiter_groups_ipv6_by_64() {
        let limiter = ConnectionLimiter::new(10, 2);
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        let c: IpAddr = "2001:db8:1:2:abcd:1:2:3".parse().unwrap();
        let other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        let _a = limiter.try_acquire(a).unwrap();
        let _b = limiter.try_acquire(b).unwrap();
        assert!(limiter.try_acquire(c).is_none(), "same /64 shares the cap");
        assert!(
            limiter.try_acquire(other).is_some(),
            "another /64 has its own"
        );
    }

    #[test]
    fn test_rejection_log_is_rate_limited() {
        let mut log = RejectionLog::default();
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let t0 = Instant::now();
        assert!(log.record(ip, t0).is_some(), "first rejection is logged");
        for i in 1..=1000 {
            assert!(log.record(ip, t0 + Duration::from_millis(i)).is_none());
        }
        let line = log
            .record(ip, t0 + REJECTION_LOG_INTERVAL + Duration::from_secs(1))
            .expect("logged again after the interval");
        assert!(line.contains("1000 more rejected"), "{}", line);
    }

    #[test]
    fn test_limit_key() {
        let v4: IpAddr = "192.0.2.1".parse().unwrap();
        assert_eq!(limit_key(v4), v4);
        let mapped: IpAddr = "::ffff:192.0.2.1".parse().unwrap();
        assert_eq!(limit_key(mapped), v4);
        let v6: IpAddr = "2001:db8:a:b:1:2:3:4".parse().unwrap();
        assert_eq!(limit_key(v6), "2001:db8:a:b::".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn test_limiter_releases_slot_when_thread_panics() {
        let limiter = ConnectionLimiter::new(1, 1);
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let slot = limiter.try_acquire(ip).unwrap();
        let handle = thread::spawn(move || {
            let _slot = slot;
            panic!("handler failed");
        });
        assert!(handle.join().is_err());
        assert!(limiter.try_acquire(ip).is_some());
    }

    fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn test_recv_request_within_times_out_when_idle() {
        let (_client, mut server) = connected_pair();
        let err = recv_request_within(&mut server, Duration::from_millis(200))
            .err()
            .expect("should time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn test_recv_request_within_times_out_on_slow_drip() {
        let (mut client, mut server) = connected_pair();
        let dripper = thread::spawn(move || {
            for _ in 0..10 {
                if client.write_all(&[0u8]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let start = Instant::now();
        let err = recv_request_within(&mut server, Duration::from_millis(300))
            .err()
            .expect("should time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_millis(900));
        drop(server);
        dripper.join().unwrap();
    }

    #[test]
    fn test_recv_request_within_reads_full_request() {
        let (mut client, mut server) = connected_pair();
        let mut req = NetperfRequest::default();
        req.request_type = DO_TCP_RR;
        send_request(&mut client, &req).unwrap();
        let got = recv_request_within(&mut server, Duration::from_secs(5)).unwrap();
        assert_eq!(got.request_type, DO_TCP_RR);
    }

    #[test]
    fn test_from_client_matches_same_host_only() {
        let client: IpAddr = "198.51.100.7".parse().unwrap();
        assert!(from_client(&"198.51.100.7:4000".parse().unwrap(), client));
        assert!(from_client(
            &"[::ffff:198.51.100.7]:4000".parse().unwrap(),
            client
        ));
        assert!(!from_client(&"203.0.113.9:4000".parse().unwrap(), client));
        let mapped: IpAddr = "::ffff:198.51.100.7".parse().unwrap();
        assert!(from_client(&"198.51.100.7:4000".parse().unwrap(), mapped));
    }

    #[test]
    fn test_accept_data_connection_ignores_other_hosts() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // The local connection doesn't come from the expected client, so it
        // is dropped and the accept times out.
        let stranger = thread::spawn(move || TcpStream::connect(addr).unwrap());
        let err = accept_data_connection(
            &listener,
            "192.0.2.1".parse().unwrap(),
            Duration::from_millis(300),
        )
        .err()
        .expect("should time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        drop(stranger.join().unwrap());
    }

    #[test]
    fn test_create_listener() {
        // Test binding to an ephemeral port on localhost
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let listener = create_listener(addr).expect("Failed to create listener");
        assert!(listener.local_addr().unwrap().port() > 0);
    }

    #[test]
    fn test_create_listener_v6() {
        // Test binding to an ephemeral port on [::1]
        let addr: SocketAddr = "[::1]:0".parse().unwrap();
        if let Ok(listener) = create_listener(addr) {
            assert!(listener.local_addr().unwrap().port() > 0);
        } else {
            // IPv6 might not be supported in all environments, so we don't necessarily fail here
            eprintln!("Skipping IPv6 test as it's not supported");
        }
    }

    #[test]
    fn test_parse_args_default() {
        let args = vec!["netserver_rust".to_string()];
        let opts = parse_args(args).unwrap();
        assert_eq!(opts.port, NETPERF_PORT);
        assert_eq!(opts.listen_ip, None);
    }

    #[test]
    fn test_parse_args_custom_port() {
        let args = vec![
            "netserver_rust".to_string(),
            "-p".to_string(),
            "12345".to_string(),
        ];
        let opts = parse_args(args).unwrap();
        assert_eq!(opts.port, 12345);
    }

    #[test]
    fn test_parse_args_listen_address() {
        let args = ["netserver_rust", "-L", "127.0.0.1", "-p", "0"]
            .map(String::from)
            .to_vec();
        let opts = parse_args(args).unwrap();
        assert_eq!(opts.listen_ip, Some("127.0.0.1".parse().unwrap()));
        assert_eq!(opts.port, 0);
    }

    #[test]
    fn test_parse_args_rejects_bad_values() {
        for bad in [
            &["netserver_rust", "-p", "99999"][..],
            &["netserver_rust", "-p"],
            &["netserver_rust", "-L", "not-an-ip"],
            &["netserver_rust", "-L"],
        ] {
            let args = bad.iter().map(|s| s.to_string()).collect();
            assert!(parse_args(args).is_none(), "accepted {:?}", bad);
        }
    }

    #[test]
    fn test_parse_args_invalid() {
        let args = vec!["netserver_rust".to_string(), "-invalid".to_string()];
        let port = parse_args(args);
        assert!(port.is_none());
    }

    #[test]
    fn test_parse_args_help() {
        let args = vec!["netserver_rust".to_string(), "--help".to_string()];
        let port = parse_args(args);
        assert!(port.is_none());
    }
}
