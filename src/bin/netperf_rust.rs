use netperf_rust::*;
use std::env;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

fn main() -> std::io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let opts = parse_args(args);

    if let Some(opts) = opts {
        print_banner("netperf_rust");
        run_test(opts)
    } else {
        Ok(())
    }
}

fn print_usage() {
    println!("Usage: netperf_rust [global options] -- [test-specific options]");
    println!("\nGlobal options:");
    println!("  -H <host>       Remote host to connect to (default: localhost)");
    println!("  -l <duration>   Test duration in seconds (default: 10)");
    println!(
        "  -t <type>       Test type: TCP_STREAM, TCP_RR, UDP_STREAM, UDP_RR, TCP_MAERTS, TCP_CRR, TCP_CC (default: TCP_STREAM)"
    );
    println!("  -4              Use IPv4");
    println!("  -6              Use IPv6");
    println!("  -p <port>       Port for the control connection (default: 12865)");
    println!("  -V              Print version");
    println!("  -h, --help      Print this help message");
    println!("\nTest-specific options:");
    println!("  -m <size>       Message size for stream tests (default: 32768)");
    println!("  -M <size>       Remote receive buffer size for stream tests");
    println!("  -r <req,res>    Request and response sizes for RR tests (default: 1,1)");
    println!("  -s <send,recv>  Local send and receive socket buffer sizes");
    println!("  -S <send,recv>  Remote send and receive socket buffer sizes");
    println!("  -D              Set TCP_NODELAY (default: false)");
}

fn parse_args(args: Vec<String>) -> Option<TestOptions> {
    let mut host = "localhost".to_string();
    let mut duration = 10;
    let mut test_type = "TCP_STREAM".to_string();
    let mut port = NETPERF_PORT;
    let mut msg_size = 32768;
    let mut request_size = 1;
    let mut response_size = 1;
    let mut ipfamily = NF_INET;
    let mut local_send_buf = 0;
    let mut local_recv_buf = 0;
    let mut remote_send_buf = 0;
    let mut remote_recv_buf = 0;
    let mut no_delay = -1;
    let mut remote_msg_size = 0;

    let mut global_args = Vec::new();
    let mut test_args = Vec::new();
    let mut splitting = false;

    for arg in args.into_iter().skip(1) {
        if arg == "--" {
            splitting = true;
            continue;
        }
        if splitting {
            test_args.push(arg);
        } else {
            global_args.push(arg);
        }
    }

    // Parse global args
    let mut i = 0;
    while i < global_args.len() {
        match global_args[i].as_str() {
            "-H" => {
                if i + 1 < global_args.len() {
                    host = global_args[i + 1]
                        .split(',')
                        .next()
                        .unwrap_or("localhost")
                        .to_string();
                    if global_args[i + 1].contains(',') {
                        let f_part = global_args[i + 1].split(',').nth(1).unwrap_or("");
                        if f_part == "4" || f_part == "inet" {
                            ipfamily = NF_INET;
                        } else if f_part == "6" || f_part == "inet6" {
                            ipfamily = NF_INET6;
                        }
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "-l" => {
                if i + 1 < global_args.len() {
                    duration = global_args[i + 1].parse().unwrap_or(10);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "-t" => {
                if i + 1 < global_args.len() {
                    test_type = global_args[i + 1].clone();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "-4" => {
                ipfamily = NF_INET;
                i += 1;
            }
            "-6" => {
                ipfamily = NF_INET6;
                i += 1;
            }
            "-p" => {
                if i + 1 < global_args.len() {
                    port = global_args[i + 1].parse().unwrap_or(NETPERF_PORT);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "-V" => {
                println!(
                    "rust_netperf version {} (parity with netperf 2.6.0)",
                    env!("CARGO_PKG_VERSION")
                );
                return None;
            }
            "-h" | "--help" => {
                print_usage();
                return None;
            }
            _ => {
                println!("Unknown global argument: {}", global_args[i]);
                print_usage();
                return None;
            }
        }
    }

    // Adjust defaults based on test type
    if test_type.starts_with("UDP") {
        msg_size = 1024;
    }

    // Parse test-specific args
    let mut i = 0;
    while i < test_args.len() {
        match test_args[i].as_str() {
            "-m" => {
                if i + 1 < test_args.len() {
                    let Some(val) = parse_units(&test_args[i + 1]) else {
                        println!("Error: invalid size for -m: {}", test_args[i + 1]);
                        return None;
                    };
                    msg_size = clamp_usize(val);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "-M" => {
                if i + 1 < test_args.len() {
                    let Some(val) = parse_units(&test_args[i + 1]) else {
                        println!("Error: invalid size for -M: {}", test_args[i + 1]);
                        return None;
                    };
                    remote_msg_size = clamp_i32(val);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "-r" => {
                if i + 1 < test_args.len() {
                    if !is_valid_sizespec(&test_args[i + 1]) {
                        println!("Error: invalid sizes for -r: {}", test_args[i + 1]);
                        return None;
                    }
                    let (req, res) = parse_sizespec(&test_args[i + 1]);
                    if let Some(val) = req {
                        request_size = clamp_i32(val);
                    }
                    if let Some(val) = res {
                        response_size = clamp_i32(val);
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "-s" => {
                if i + 1 < test_args.len() {
                    if !is_valid_sizespec(&test_args[i + 1]) {
                        println!(
                            "Error: invalid sizes for {}: {}",
                            test_args[i],
                            test_args[i + 1]
                        );
                        return None;
                    }
                    let (s, r) = parse_sizespec(&test_args[i + 1]);
                    if let Some(val) = s {
                        local_send_buf = clamp_i32(val);
                    }
                    if let Some(val) = r {
                        local_recv_buf = clamp_i32(val);
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "-S" => {
                if i + 1 < test_args.len() {
                    if !is_valid_sizespec(&test_args[i + 1]) {
                        println!(
                            "Error: invalid sizes for {}: {}",
                            test_args[i],
                            test_args[i + 1]
                        );
                        return None;
                    }
                    let (s, r) = parse_sizespec(&test_args[i + 1]);
                    if let Some(val) = s {
                        remote_send_buf = clamp_i32(val);
                    }
                    if let Some(val) = r {
                        remote_recv_buf = clamp_i32(val);
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "-D" => {
                no_delay = 1;
                i += 1;
            }
            "-h" => {
                // Test specific help would go here, but for now we just show general help
                print_usage();
                return None;
            }
            _ => {
                println!("Unknown test-specific argument: {}", test_args[i]);
                print_usage();
                return None;
            }
        }
    }

    let opts = TestOptions {
        host,
        duration,
        test_type,
        port,
        msg_size,
        request_size,
        response_size,
        ipfamily,
        local_send_buf,
        local_recv_buf,
        remote_send_buf,
        remote_recv_buf,
        no_delay,
        remote_msg_size,
    };
    if let Err(msg) = validate_options(&opts) {
        println!("Error: {}", msg);
        return None;
    }
    Some(opts)
}

/// Longest test the server runs; it treats longer requests as 10 seconds.
const MAX_DURATION_SECS: i32 = 3599;
/// Largest send size for stream tests.
const MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;
/// Largest request, response and remote receive size the server accepts for
/// TCP tests; it treats larger values as 1 byte.
const MAX_TCP_TRANSFER_SIZE: i32 = 1024 * 1024;
/// Largest UDP payload over IPv4.
const MAX_UDP_PAYLOAD: i32 = 65507;

/// True if every non-empty part of a sizespec such as `16K,32K` parses.
fn is_valid_sizespec(spec: &str) -> bool {
    spec.split(',')
        .all(|part| part.is_empty() || parse_units(part).is_some())
}

fn clamp_i32(val: u64) -> i32 {
    i32::try_from(val).unwrap_or(i32::MAX)
}

fn clamp_usize(val: u64) -> usize {
    usize::try_from(val).unwrap_or(usize::MAX)
}

/// Checks that every option is in a range the client and server can handle,
/// so bad input gets a clear error instead of a crash or a silently changed
/// test.
fn validate_options(opts: &TestOptions) -> Result<(), String> {
    let is_udp = opts.test_type.starts_with("UDP");
    if !(1..=MAX_DURATION_SECS).contains(&opts.duration) {
        return Err(format!(
            "-l must be between 1 and {} seconds",
            MAX_DURATION_SECS
        ));
    }
    let max_msg = if is_udp {
        MAX_UDP_PAYLOAD as usize
    } else {
        MAX_MESSAGE_SIZE
    };
    if !(1..=max_msg).contains(&opts.msg_size) {
        return Err(format!("-m must be between 1 and {} bytes", max_msg));
    }
    if !(0..=MAX_TCP_TRANSFER_SIZE).contains(&opts.remote_msg_size) {
        return Err(format!(
            "-M must be at most {} bytes",
            MAX_TCP_TRANSFER_SIZE
        ));
    }
    let max_rr = if is_udp {
        MAX_UDP_PAYLOAD
    } else {
        MAX_TCP_TRANSFER_SIZE
    };
    for (name, size) in [
        ("request", opts.request_size),
        ("response", opts.response_size),
    ] {
        if !(1..=max_rr).contains(&size) {
            return Err(format!(
                "-r {} size must be between 1 and {} bytes",
                name, max_rr
            ));
        }
    }
    for (flag, size) in [
        ("-s", opts.local_send_buf),
        ("-s", opts.local_recv_buf),
        ("-S", opts.remote_send_buf),
        ("-S", opts.remote_recv_buf),
    ] {
        if !(0..=MAX_SOCKET_BUFFER).contains(&size) {
            return Err(format!(
                "{} buffer sizes must be at most {} bytes",
                flag, MAX_SOCKET_BUFFER
            ));
        }
    }
    Ok(())
}

struct TestOptions {
    host: String,
    duration: i32,
    test_type: String,
    port: u16,
    msg_size: usize,
    request_size: i32,
    response_size: i32,
    ipfamily: i32,
    local_send_buf: i32,
    local_recv_buf: i32,
    remote_send_buf: i32,
    remote_recv_buf: i32,
    no_delay: i32,
    remote_msg_size: i32,
}

fn run_test(opts: TestOptions) -> std::io::Result<()> {
    match opts.test_type.as_str() {
        "TCP_STREAM" => run_tcp_stream(&opts),
        "TCP_RR" => run_tcp_rr(&opts),
        "UDP_STREAM" => run_udp_stream(&opts),
        "UDP_RR" => run_udp_rr(&opts),
        "TCP_MAERTS" => run_tcp_maerts(&opts),
        "TCP_CRR" => run_tcp_crr(&opts),
        "TCP_CC" => run_tcp_cc(&opts),
        _ => {
            println!(
                "Supported tests: TCP_STREAM, TCP_RR, UDP_STREAM, UDP_RR, TCP_MAERTS, TCP_CRR, TCP_CC"
            );
            Ok(())
        }
    }
}

/// How long the client waits for each reply on the control connection.
/// Without a limit, a server that stops answering would leave the client
/// hanging forever.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// Read and write timeout on data connections, so a stalled server can't
/// block the client for longer than this before the test deadline is
/// checked again.
const DATA_IO_TIMEOUT: Duration = Duration::from_secs(1);
/// How long past the test length a transaction may take before the client
/// gives up on it.
const DATA_OVERRUN_GRACE: Duration = Duration::from_secs(2);

/// Opens the control connection with read and write timeouts.
fn connect_control(opts: &TestOptions) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect(format!("{}:{}", opts.host, opts.port))?;
    stream.set_read_timeout(Some(CONTROL_TIMEOUT))?;
    stream.set_write_timeout(Some(CONTROL_TIMEOUT))?;
    Ok(stream)
}

/// True for the errors a read or write returns when its timeout expires.
fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// Receives a control response, turning a timeout into a clear error.
fn await_response(stream: &mut TcpStream) -> std::io::Result<NetperfResponse> {
    recv_response(stream).map_err(|e| {
        if is_timeout(&e) {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "server did not respond within {} seconds",
                    CONTROL_TIMEOUT.as_secs()
                ),
            )
        } else {
            e
        }
    })
}

/// Gives a data connection short read and write timeouts.
fn set_data_timeouts(stream: &TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(DATA_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(DATA_IO_TIMEOUT))
}

/// True once a test that started at `start` has run past its length plus
/// the grace period.
fn test_overrun(start: Instant, test_duration: Duration) -> bool {
    start.elapsed() >= test_duration + DATA_OVERRUN_GRACE
}

/// The server's address for the data connection: the same IP the control
/// connection reached, with the port the server offered. Reusing the control
/// connection's IP (rather than looking the host name up again) means the
/// data traffic comes from the same client address, which the server checks.
fn data_address(control_stream: &TcpStream, data_port: i32) -> std::io::Result<SocketAddr> {
    let port = u16::try_from(data_port)
        .ok()
        .filter(|&p| p != 0)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("server sent invalid data port {}", data_port),
            )
        })?;
    Ok(SocketAddr::new(control_stream.peer_addr()?.ip(), port))
}

fn run_tcp_stream(opts: &TestOptions) -> std::io::Result<()> {
    let mut control_stream = connect_control(opts)?;
    println!("Connected to control port on {}", opts.host);

    let mut req = NetperfRequest::default();
    req.request_type = DO_TCP_STREAM;

    let mut tcp_req = TcpStreamRequest::default();
    tcp_req.test_length = opts.duration;
    tcp_req.send_buf_size = opts.remote_send_buf;
    tcp_req.recv_buf_size = opts.remote_recv_buf;
    tcp_req.receive_size = if opts.remote_msg_size > 0 {
        opts.remote_msg_size
    } else {
        opts.msg_size as i32
    };
    tcp_req.no_delay = opts.no_delay;
    tcp_req.ipfamily = opts.ipfamily;

    req.test_specific_data = tcp_req.to_spec_data();

    send_request(&mut control_stream, &req)?;
    let res = await_response(&mut control_stream)?;

    if res.response_type != TCP_STREAM_RESPONSE {
        println!("Unexpected response type: {}", res.response_type);
        return Ok(());
    }

    let tcp_res = TcpStreamResponse::from_spec_data(&res.test_specific_data);

    let data_port = tcp_res.data_port_number;
    let data_addr = data_address(&control_stream, data_port)?;
    println!("Connecting to data port {}", data_port);
    let mut data_stream = TcpStream::connect(data_addr)?;
    set_data_timeouts(&data_stream)?;
    apply_tcp_options(
        &data_stream,
        opts.local_send_buf,
        opts.local_recv_buf,
        opts.no_delay,
    )?;

    let start = Instant::now();
    let mut bytes_sent = 0u64;
    let buf = vec![0u8; opts.msg_size];

    let test_duration = Duration::from_secs(opts.duration as u64);
    while start.elapsed() < test_duration {
        match data_stream.write(&buf) {
            Ok(n) => {
                bytes_sent += n as u64;
            }
            Err(ref e) if is_timeout(e) => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => {
                // The server closes the data connection when it ends a test
                // early (for example on shutdown); still fetch the results.
                println!("Data connection closed early: {}", e);
                break;
            }
        }
    }
    drop(data_stream); // Close data connection

    println!(
        "Test finished (sent {} bytes), requesting results...",
        bytes_sent
    );

    // Request results
    let result_req = NetperfRequest::default();
    send_request(&mut control_stream, &result_req)?;

    let res_final = await_response(&mut control_stream)?;
    if res_final.response_type != TCP_STREAM_RESULTS {
        println!("Unexpected results type: {}", res_final.response_type);
        return Ok(());
    }

    let results = TcpStreamResults::from_spec_data(&res_final.test_specific_data);

    let throughput = (results.bytes_received * 8.0) / (results.elapsed_time as f64) / 1_000_000.0;
    println!("Throughput: {:.2} Mbps", throughput);
    println!("Bytes received: {}", results.bytes_received);
    println!("Elapsed time: {:.2} s", results.elapsed_time);

    Ok(())
}

fn run_tcp_rr(opts: &TestOptions) -> std::io::Result<()> {
    let mut control_stream = connect_control(opts)?;
    println!("Connected to control port on {}", opts.host);

    let mut req = NetperfRequest::default();
    req.request_type = DO_TCP_RR;

    let mut tcp_req = TcpRrRequest::default();
    tcp_req.test_length = opts.duration;
    tcp_req.request_size = opts.request_size;
    tcp_req.response_size = opts.response_size;
    tcp_req.send_buf_size = opts.remote_send_buf;
    tcp_req.recv_buf_size = opts.remote_recv_buf;
    tcp_req.no_delay = opts.no_delay;
    tcp_req.ipfamily = opts.ipfamily;

    req.test_specific_data = tcp_req.to_spec_data();

    send_request(&mut control_stream, &req)?;
    let res = await_response(&mut control_stream)?;

    if res.response_type != TCP_RR_RESPONSE {
        println!("Unexpected response type: {}", res.response_type);
        return Ok(());
    }

    let tcp_res = TcpRrResponse::from_spec_data(&res.test_specific_data);

    let data_port = tcp_res.data_port_number;
    let data_addr = data_address(&control_stream, data_port)?;
    println!("Connecting to data port {}", data_port);
    let mut data_stream = TcpStream::connect(data_addr)?;
    set_data_timeouts(&data_stream)?;
    apply_tcp_options(
        &data_stream,
        opts.local_send_buf,
        opts.local_recv_buf,
        opts.no_delay,
    )?;

    let start = Instant::now();
    let mut trans_completed = 0u32;
    let mut buf = vec![0u8; std::cmp::max(opts.request_size, opts.response_size) as usize];

    let test_duration = Duration::from_secs(opts.duration as u64);
    while start.elapsed() < test_duration {
        // Send request
        if let Err(_) = data_stream.write_all(&buf[..opts.request_size as usize]) {
            break;
        }

        // Receive response
        let res_size = opts.response_size as usize;
        let mut read = 0;
        while read < res_size {
            match data_stream.read(&mut buf[read..res_size]) {
                Ok(0) => break,
                Ok(n) => read += n,
                Err(ref e) if is_timeout(e) && !test_overrun(start, test_duration) => continue,
                Err(_) => break,
            }
        }
        if read < res_size {
            break;
        }

        trans_completed += 1;
    }
    drop(data_stream);

    println!(
        "Test finished ({} transactions), requesting results...",
        trans_completed
    );

    let result_req = NetperfRequest::default();
    send_request(&mut control_stream, &result_req)?;

    let res_final = await_response(&mut control_stream)?;
    if res_final.response_type != TCP_RR_RESULTS {
        println!("Unexpected results type: {}", res_final.response_type);
        return Ok(());
    }

    let results = TcpRrResults::from_spec_data(&res_final.test_specific_data);

    let trans_rate = (results.trans_received as f32) / results.elapsed_time;
    println!("Transaction rate: {:.2} Trans/s", trans_rate);
    println!("Transactions: {}", results.trans_received);
    println!("Elapsed time: {:.2} s", results.elapsed_time);

    Ok(())
}

fn run_udp_stream(opts: &TestOptions) -> std::io::Result<()> {
    let mut control_stream = connect_control(opts)?;
    println!("Connected to control port on {}", opts.host);

    let mut req = NetperfRequest::default();
    req.request_type = DO_UDP_STREAM;

    let mut udp_req = UdpStreamRequest::default();
    udp_req.test_length = opts.duration;
    udp_req.message_size = opts.msg_size as i32;
    udp_req.recv_buf_size = opts.remote_recv_buf;
    udp_req.ipfamily = opts.ipfamily;

    req.test_specific_data = udp_req.to_spec_data();

    send_request(&mut control_stream, &req)?;
    let res = await_response(&mut control_stream)?;

    if res.response_type != UDP_STREAM_RESPONSE {
        println!("Unexpected response type: {}", res.response_type);
        return Ok(());
    }

    let udp_res = UdpStreamResponse::from_spec_data(&res.test_specific_data);

    let data_port = udp_res.data_port_number;
    let data_addr = data_address(&control_stream, data_port)?;
    println!("Connecting to UDP data port {}", data_port);
    let bind_addr = match data_addr.ip() {
        IpAddr::V4(_) => "0.0.0.0:0",
        IpAddr::V6(_) => "[::]:0",
    };
    let udp_socket = UdpSocket::bind(bind_addr)?;
    udp_socket.connect(data_addr)?;
    apply_udp_options(&udp_socket, opts.local_send_buf, opts.local_recv_buf)?;

    let start = Instant::now();
    let mut bytes_sent = 0u64;
    let buf = vec![0u8; opts.msg_size];

    let test_duration = Duration::from_secs(opts.duration as u64);
    while start.elapsed() < test_duration {
        match udp_socket.send(&buf) {
            Ok(n) => {
                bytes_sent += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_nanos(100));
            }
            Err(e) => {
                eprintln!("UDP send error: {}", e);
                break;
            }
        }
    }

    println!(
        "Test finished (sent {} bytes), requesting results...",
        bytes_sent
    );

    // Request results
    let result_req = NetperfRequest::default();
    send_request(&mut control_stream, &result_req)?;

    let res_final = await_response(&mut control_stream)?;
    if res_final.response_type != UDP_STREAM_RESULTS {
        println!("Unexpected results type: {}", res_final.response_type);
        return Ok(());
    }

    let results = UdpStreamResults::from_spec_data(&res_final.test_specific_data);

    let throughput =
        (results.bytes_received as f64 * 8.0) / (results.elapsed_time as f64) / 1_000_000.0;
    println!("Throughput: {:.2} Mbps", throughput);
    println!("Messages received: {}", results.messages_recvd);
    println!("Bytes received: {}", results.bytes_received);
    println!("Elapsed time: {:.2} s", results.elapsed_time);

    Ok(())
}

fn run_udp_rr(opts: &TestOptions) -> std::io::Result<()> {
    let mut control_stream = connect_control(opts)?;
    println!("Connected to control port on {}", opts.host);

    let mut req = NetperfRequest::default();
    req.request_type = DO_UDP_RR;

    let mut udp_req = UdpRrRequest::default();
    udp_req.test_length = opts.duration;
    udp_req.request_size = opts.request_size;
    udp_req.response_size = opts.response_size;
    udp_req.send_buf_size = opts.remote_send_buf;
    udp_req.recv_buf_size = opts.remote_recv_buf;
    udp_req.ipfamily = opts.ipfamily;

    req.test_specific_data = udp_req.to_spec_data();

    send_request(&mut control_stream, &req)?;
    let res = await_response(&mut control_stream)?;

    if res.response_type != UDP_RR_RESPONSE {
        println!("Unexpected response type: {}", res.response_type);
        return Ok(());
    }

    let udp_res = UdpRrResponse::from_spec_data(&res.test_specific_data);

    let data_port = udp_res.data_port_number;
    let data_addr = data_address(&control_stream, data_port)?;
    println!("Connecting to UDP data port {}", data_port);
    let bind_addr = match data_addr.ip() {
        IpAddr::V4(_) => "0.0.0.0:0",
        IpAddr::V6(_) => "[::]:0",
    };
    let udp_socket = UdpSocket::bind(bind_addr)?;
    udp_socket.connect(data_addr)?;
    apply_udp_options(&udp_socket, opts.local_send_buf, opts.local_recv_buf)?;
    udp_socket.set_read_timeout(Some(Duration::from_millis(500)))?;

    let start = Instant::now();
    let mut trans_completed = 0u32;
    let mut buf = vec![0u8; std::cmp::max(opts.request_size, opts.response_size) as usize];

    let test_duration = Duration::from_secs(opts.duration as u64);
    while start.elapsed() < test_duration {
        // Send request
        if let Err(_) = udp_socket.send(&buf[..opts.request_size as usize]) {
            break;
        }

        // Receive response
        match udp_socket.recv(&mut buf) {
            Ok(n) if n >= opts.response_size as usize => {
                trans_completed += 1;
            }
            Ok(_) => continue,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }

    println!(
        "Test finished ({} transactions), requesting results...",
        trans_completed
    );

    let result_req = NetperfRequest::default();
    send_request(&mut control_stream, &result_req)?;

    let res_final = await_response(&mut control_stream)?;
    if res_final.response_type != UDP_RR_RESULTS {
        println!("Unexpected results type: {}", res_final.response_type);
        return Ok(());
    }

    let results = UdpRrResults::from_spec_data(&res_final.test_specific_data);

    let trans_rate = (results.trans_received as f32) / results.elapsed_time;
    println!("Transaction rate: {:.2} Trans/s", trans_rate);
    println!("Transactions: {}", results.trans_received);
    println!("Elapsed time: {:.2} s", results.elapsed_time);

    Ok(())
}

fn run_tcp_maerts(opts: &TestOptions) -> std::io::Result<()> {
    let mut control_stream = connect_control(opts)?;
    println!("Connected to control port on {}", opts.host);

    let mut req = NetperfRequest::default();
    req.request_type = DO_TCP_MAERTS;

    let mut tcp_req = TcpStreamRequest::default();
    tcp_req.test_length = opts.duration;
    tcp_req.send_buf_size = opts.remote_send_buf;
    tcp_req.recv_buf_size = opts.remote_recv_buf;
    tcp_req.receive_size = opts.msg_size as i32;
    tcp_req.no_delay = opts.no_delay;
    tcp_req.ipfamily = opts.ipfamily;

    req.test_specific_data = tcp_req.to_spec_data();

    send_request(&mut control_stream, &req)?;
    let res = await_response(&mut control_stream)?;

    if res.response_type != TCP_MAERTS_RESPONSE {
        println!("Unexpected response type: {}", res.response_type);
        return Ok(());
    }

    let tcp_res = TcpStreamResponse::from_spec_data(&res.test_specific_data);

    let data_port = tcp_res.data_port_number;
    let data_addr = data_address(&control_stream, data_port)?;
    println!("Connecting to data port {}", data_port);
    let mut data_stream = TcpStream::connect(data_addr)?;
    set_data_timeouts(&data_stream)?;
    apply_tcp_options(
        &data_stream,
        opts.local_send_buf,
        opts.local_recv_buf,
        opts.no_delay,
    )?;

    let start = Instant::now();
    let mut bytes_received = 0u64;
    let mut buf = vec![0u8; opts.msg_size];

    let test_duration = Duration::from_secs(opts.duration as u64);
    data_stream.set_read_timeout(Some(Duration::from_millis(500)))?;

    while start.elapsed() < test_duration {
        match data_stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                bytes_received += n as u64;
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
    drop(data_stream);

    println!(
        "Test finished (received {} bytes), requesting results...",
        bytes_received
    );

    // Request results
    let result_req = NetperfRequest::default();
    send_request(&mut control_stream, &result_req)?;

    let res_final = await_response(&mut control_stream)?;
    if res_final.response_type != TCP_MAERTS_RESULTS {
        println!("Unexpected results type: {}", res_final.response_type);
        return Ok(());
    }

    let results = TcpStreamResults::from_spec_data(&res_final.test_specific_data);

    let throughput = (results.bytes_received * 8.0) / (results.elapsed_time as f64) / 1_000_000.0;
    println!("Throughput: {:.2} Mbps", throughput);
    println!("Bytes sent by server: {}", results.bytes_received);
    println!("Elapsed time: {:.2} s", results.elapsed_time);

    Ok(())
}

fn run_tcp_crr(opts: &TestOptions) -> std::io::Result<()> {
    let mut control_stream = connect_control(opts)?;
    println!("Connected to control port on {}", opts.host);

    let mut req = NetperfRequest::default();
    req.request_type = DO_TCP_CRR;

    let mut tcp_req = TcpRrRequest::default();
    tcp_req.test_length = opts.duration;
    tcp_req.request_size = opts.request_size;
    tcp_req.response_size = opts.response_size;
    tcp_req.send_buf_size = opts.remote_send_buf;
    tcp_req.recv_buf_size = opts.remote_recv_buf;
    tcp_req.no_delay = opts.no_delay;
    tcp_req.ipfamily = opts.ipfamily;

    req.test_specific_data = tcp_req.to_spec_data();

    send_request(&mut control_stream, &req)?;
    let res = await_response(&mut control_stream)?;

    if res.response_type != TCP_CRR_RESPONSE {
        println!("Unexpected response type: {}", res.response_type);
        return Ok(());
    }

    let tcp_res = TcpRrResponse::from_spec_data(&res.test_specific_data);

    let data_port = tcp_res.data_port_number;
    let data_addr = data_address(&control_stream, data_port)?;
    println!("Target data port {}", data_port);

    let start = Instant::now();
    let mut trans_completed = 0u32;
    let mut buf = vec![0u8; std::cmp::max(opts.request_size, opts.response_size) as usize];

    let test_duration = Duration::from_secs(opts.duration as u64);
    while start.elapsed() < test_duration {
        // TCP_CRR: Connect, Request, Response, Close
        let mut data_stream = match TcpStream::connect(data_addr) {
            Ok(s) => s,
            Err(_) => {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
        };
        set_data_timeouts(&data_stream)?;
        apply_tcp_options(
            &data_stream,
            opts.local_send_buf,
            opts.local_recv_buf,
            opts.no_delay,
        )?;

        // Send request
        if let Err(_) = data_stream.write_all(&buf[..opts.request_size as usize]) {
            break;
        }

        // Receive response
        let res_size = opts.response_size as usize;
        let mut read = 0;
        while read < res_size {
            match data_stream.read(&mut buf[read..res_size]) {
                Ok(0) => break,
                Ok(n) => read += n,
                Err(_) => break,
            }
        }
        if read == res_size {
            trans_completed += 1;
        } else {
            break;
        }
        // data_stream dropped here (closed)
    }

    println!(
        "Test finished ({} transactions), requesting results...",
        trans_completed
    );

    let result_req = NetperfRequest::default();
    send_request(&mut control_stream, &result_req)?;

    let res_final = await_response(&mut control_stream)?;
    if res_final.response_type != TCP_CRR_RESULTS {
        println!("Unexpected results type: {}", res_final.response_type);
        return Ok(());
    }

    let results = TcpRrResults::from_spec_data(&res_final.test_specific_data);

    let trans_rate = (results.trans_received as f32) / results.elapsed_time;
    println!("Transaction rate: {:.2} Trans/s", trans_rate);
    println!("Transactions: {}", results.trans_received);
    println!("Elapsed time: {:.2} s", results.elapsed_time);

    Ok(())
}

fn run_tcp_cc(opts: &TestOptions) -> std::io::Result<()> {
    let mut control_stream = connect_control(opts)?;
    println!("Connected to control port on {}", opts.host);

    let mut req = NetperfRequest::default();
    req.request_type = DO_TCP_CC;

    let mut tcp_req = TcpCcRequest::default();
    tcp_req.test_length = opts.duration;
    tcp_req.send_buf_size = opts.remote_send_buf;
    tcp_req.recv_buf_size = opts.remote_recv_buf;
    tcp_req.no_delay = opts.no_delay;
    tcp_req.ipfamily = opts.ipfamily;

    req.test_specific_data = tcp_req.to_spec_data();

    send_request(&mut control_stream, &req)?;
    let res = await_response(&mut control_stream)?;

    if res.response_type != TCP_CC_RESPONSE {
        println!("Unexpected response type: {}", res.response_type);
        return Ok(());
    }

    let tcp_res = TcpCcResponse::from_spec_data(&res.test_specific_data);

    let data_port = tcp_res.data_port_number;
    let data_addr = data_address(&control_stream, data_port)?;
    println!("Target data port {}", data_port);

    let start = Instant::now();
    let mut trans_completed = 0u32;

    let test_duration = Duration::from_secs(opts.duration as u64);
    while start.elapsed() < test_duration {
        // TCP_CC: Connect, Close
        let data_stream = match TcpStream::connect(data_addr) {
            Ok(s) => s,
            Err(_) => {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
        };
        let _ = apply_tcp_options(
            &data_stream,
            opts.local_send_buf,
            opts.local_recv_buf,
            opts.no_delay,
        );
        drop(data_stream);
        trans_completed += 1;
    }

    println!(
        "Test finished ({} transactions), requesting results...",
        trans_completed
    );

    let result_req = NetperfRequest::default();
    send_request(&mut control_stream, &result_req)?;

    let res_final = await_response(&mut control_stream)?;
    if res_final.response_type != TCP_CC_RESULTS {
        println!("Unexpected results type: {}", res_final.response_type);
        return Ok(());
    }

    let results = TcpCcResults::from_spec_data(&res_final.test_specific_data);

    let trans_rate = (results.trans_received as f32) / results.elapsed_time;
    println!("Transaction rate: {:.2} Trans/s", trans_rate);
    println!("Transactions: {}", results.trans_received);
    println!("Elapsed time: {:.2} s", results.elapsed_time);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        std::iter::once("netperf_rust")
            .chain(list.iter().copied())
            .map(String::from)
            .collect()
    }

    #[test]
    fn test_rejects_out_of_range_sizes() {
        // Each of these used to panic or abort the client (issue #5).
        assert!(parse_args(args(&["-t", "UDP_RR", "--", "-r", "3000000000,1"])).is_none());
        assert!(parse_args(args(&["-t", "TCP_RR", "--", "-r", "1,3000000000"])).is_none());
        assert!(parse_args(args(&["-t", "TCP_STREAM", "--", "-m", "64G"])).is_none());
        assert!(parse_args(args(&["--", "-m", "99999999999G"])).is_none());
        assert!(parse_args(args(&["-t", "TCP_RR", "--", "-r", "2M,1"])).is_none());
        assert!(parse_args(args(&["-t", "UDP_STREAM", "--", "-m", "65508"])).is_none());
        assert!(parse_args(args(&["--", "-s", "65M"])).is_none());
        assert!(parse_args(args(&["--", "-M", "2M"])).is_none());
        assert!(parse_args(args(&["--", "-m", "lots"])).is_none());
        assert!(parse_args(args(&["-t", "TCP_RR", "--", "-r", "1,x"])).is_none());
    }

    #[test]
    fn test_rejects_out_of_range_duration() {
        assert!(parse_args(args(&["-l", "0"])).is_none());
        assert!(parse_args(args(&["-l", "-5"])).is_none());
        assert!(parse_args(args(&["-l", "3600"])).is_none());
        assert!(parse_args(args(&["-l", "3599"])).is_some());
    }

    #[test]
    fn test_accepts_limits() {
        let opts = parse_args(args(&["-t", "TCP_RR", "--", "-r", "1M,1M", "-s", "64M"])).unwrap();
        assert_eq!(opts.request_size, 1024 * 1024);
        let opts = parse_args(args(&["-t", "UDP_RR", "--", "-r", "65507,65507"])).unwrap();
        assert_eq!(opts.response_size, 65507);
        let opts = parse_args(args(&["--", "-m", "16M"])).unwrap();
        assert_eq!(opts.msg_size, 16 * 1024 * 1024);
    }

    #[test]
    fn test_parse_args_global() {
        let args = vec![
            "netperf_rust".to_string(),
            "-H".to_string(),
            "1.2.3.4".to_string(),
            "-l".to_string(),
            "5".to_string(),
        ];
        let opts = parse_args(args).unwrap();
        assert_eq!(opts.host, "1.2.3.4");
        assert_eq!(opts.duration, 5);
        assert_eq!(opts.test_type, "TCP_STREAM");
    }

    #[test]
    fn test_parse_args_test_specific() {
        let args = vec![
            "netperf_rust".to_string(),
            "-t".to_string(),
            "TCP_RR".to_string(),
            "--".to_string(),
            "-r".to_string(),
            "100,200".to_string(),
        ];
        let opts = parse_args(args).unwrap();
        assert_eq!(opts.test_type, "TCP_RR");
        assert_eq!(opts.request_size, 100);
        assert_eq!(opts.response_size, 200);
    }

    #[test]
    fn test_parse_args_units() {
        let args = vec![
            "netperf_rust".to_string(),
            "--".to_string(),
            "-m".to_string(),
            "1M".to_string(),
        ];
        let opts = parse_args(args).unwrap();
        assert_eq!(opts.msg_size, 1024 * 1024);
    }

    #[test]
    fn test_parse_args_ipv6() {
        let args = vec!["netperf_rust".to_string(), "-6".to_string()];
        let opts = parse_args(args).unwrap();
        assert_eq!(opts.ipfamily, NF_INET6);
    }
}
