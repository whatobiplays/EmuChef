#[cfg(target_os = "macos")]
use std::process::Command;
use std::{
    io::{Cursor, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    thread,
    time::Duration,
};

#[cfg(target_os = "macos")]
use super::identity_from_process;
use super::{
    host_query_on, parse_server_version, read_length_prefixed, send_service_request,
    validate_test_server_endpoint, AdbProtocolError,
};

#[cfg(target_os = "macos")]
#[test]
fn process_identity_rejects_executable_replacement_after_review() {
    let temporary = tempfile::tempdir().unwrap();
    let executable = temporary.path().join("adb");
    let replacement = temporary.path().join("replacement");
    std::fs::copy("/bin/sleep", &executable).unwrap();
    let mut process = Command::new(&executable).arg("60").spawn().unwrap();

    let reviewed = identity_from_process(
        process.id(),
        "server-start-token".to_owned(),
        executable.clone(),
    );
    std::fs::copy("/bin/cat", &replacement).unwrap();
    std::fs::rename(&replacement, &executable).unwrap();
    let after_replacement =
        identity_from_process(process.id(), "server-start-token".to_owned(), executable);
    let _ = process.kill();
    let _ = process.wait();

    assert!(reviewed.is_ok());
    assert!(after_replacement.is_err());
}

#[test]
fn test_server_endpoint_requires_ephemeral_ipv4_loopback() {
    assert!(validate_test_server_endpoint(SocketAddr::from((Ipv4Addr::LOCALHOST, 49152))).is_ok());
    assert!(validate_test_server_endpoint(SocketAddr::from((Ipv4Addr::LOCALHOST, 5037))).is_err());
    assert!(validate_test_server_endpoint(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).is_err());
    assert!(
        validate_test_server_endpoint(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 49152))).is_err()
    );
}

#[test]
fn verified_connection_rejects_a_different_pinned_process_identity() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let executable_path = std::env::current_exe().unwrap();
    super::install_test_server(endpoint, std::process::id(), &executable_path).unwrap();

    let installed = super::TEST_SERVER.get().unwrap().1.clone();
    let mut expected = installed;
    expected.pid = expected.pid.saturating_add(1);
    let server = super::DirectAdbServer {
        executable: super::ExecutableIdentity::read(&executable_path).unwrap(),
        process: expected,
        protocol_version: 0x29,
        endpoint,
    };

    assert!(matches!(
        server.open_verified_connection(),
        Err(AdbProtocolError::ServerIdentityUnavailable)
    ));
}

#[test]
fn server_protocol_version_is_parsed_as_hexadecimal() {
    assert_eq!(parse_server_version(b"0029").unwrap(), 0x29);
    assert!(matches!(
        parse_server_version(b"not-a-version"),
        Err(AdbProtocolError::MalformedProtocol)
    ));
    assert!(parse_server_version(b"0000").is_err());
}

#[test]
fn host_responses_are_length_checked_before_allocation() {
    let response = read_length_prefixed(&mut Cursor::new(b"0003abc"), 3).unwrap();
    assert_eq!(response, b"abc");

    assert!(matches!(
        read_length_prefixed(&mut Cursor::new(b"0004abcd"), 3),
        Err(AdbProtocolError::OutputLimitExceeded)
    ));
    assert!(read_length_prefixed(&mut Cursor::new(b"zzzz"), 16).is_err());
    assert!(read_length_prefixed(&mut Cursor::new(b"0003ab"), 16).is_err());
}

#[test]
fn host_query_sends_the_service_and_reads_its_bounded_response() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut header = [0_u8; 4];
        stream.read_exact(&mut header).unwrap();
        let length = usize::from_str_radix(std::str::from_utf8(&header).unwrap(), 16).unwrap();
        let mut service = vec![0; length];
        stream.read_exact(&mut service).unwrap();
        assert_eq!(service, b"host:version");
        stream.write_all(b"OKAY00040029").unwrap();
    });

    let mut stream = TcpStream::connect(address).unwrap();
    assert_eq!(
        host_query_on(&mut stream, "host:version", 8).unwrap(),
        b"0029"
    );
    server.join().unwrap();
}

#[test]
fn host_service_rejection_is_not_interpreted_as_a_successful_connection() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut header = [0_u8; 4];
        stream.read_exact(&mut header).unwrap();
        let length = usize::from_str_radix(std::str::from_utf8(&header).unwrap(), 16).unwrap();
        let mut service = vec![0; length];
        stream.read_exact(&mut service).unwrap();
        assert_eq!(service, b"host:transport-id:11");
        stream.write_all(b"FAIL0007missing").unwrap();
    });

    let mut stream = TcpStream::connect(address).unwrap();
    assert!(matches!(
        send_service_request(&mut stream, "host:transport-id:11"),
        Err(AdbProtocolError::ServiceRejected)
    ));
    server.join().unwrap();
}

#[test]
fn cancellable_host_query_stops_waiting_after_engine_cancellation() {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut header = [0_u8; 4];
        stream.read_exact(&mut header).unwrap();
        let length = usize::from_str_radix(std::str::from_utf8(&header).unwrap(), 16).unwrap();
        let mut service = vec![0; length];
        stream.read_exact(&mut service).unwrap();
        assert_eq!(service, b"host:transport-id:11:features");
        stream.write_all(b"OKAY").unwrap();
        thread::sleep(std::time::Duration::from_millis(250));
    });

    let token = super::CancellationToken::new();
    let cancel = token.clone();
    let requester = thread::spawn(move || {
        thread::sleep(std::time::Duration::from_millis(25));
        cancel.request();
    });
    let mut stream = TcpStream::connect(address).unwrap();
    let result =
        super::host_query_cancellable_on(&mut stream, "host:transport-id:11:features", 64, &token);

    assert!(matches!(result, Err(AdbProtocolError::Cancelled)));
    requester.join().unwrap();
    server.join().unwrap();
}

#[test]
fn cancellable_adb_stream_times_out_when_peer_stalls_without_cancellation() {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_millis(100));
    });

    let mut socket = TcpStream::connect(address).unwrap();
    let cancellation = super::CancellationToken::new();
    let mut stream = super::CancellableAdbStream {
        stream: &mut socket,
        cancellation: &cancellation,
        idle_timeout: Duration::from_millis(30),
    };
    let started = std::time::Instant::now();
    let error = stream.read(&mut [0_u8; 1]).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_millis(250));
    server.join().unwrap();
}

#[test]
fn cancellable_adb_stream_times_out_when_peer_stops_reading() {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_millis(200));
    });

    let mut socket = TcpStream::connect(address).unwrap();
    let cancellation = super::CancellationToken::new();
    let mut stream = super::CancellableAdbStream {
        stream: &mut socket,
        cancellation: &cancellation,
        idle_timeout: Duration::from_millis(30),
    };
    let payload = [0_u8; 64 * 1024];
    let started = std::time::Instant::now();
    let error = loop {
        match stream.write(&payload) {
            Ok(written) => assert!(written > 0),
            Err(error) => break error,
        }
    };

    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_millis(250));
    server.join().unwrap();
}
