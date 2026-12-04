use std::{
    io::{Cursor, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    thread,
};

use super::{
    host_query_on, parse_server_version, read_length_prefixed, send_service_request,
    validate_test_server_endpoint, AdbProtocolError,
};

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
