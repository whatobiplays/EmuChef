use std::io::{self, Cursor, Read, Write};

use super::{
    authorize_shell_v2_after_ready, authorize_shell_v2_after_ready_with_payload,
    authorize_shell_v2_after_ready_with_payload_and_progress, close_stdin_frame,
    decode_shell_v2_output, host_service_frame, parse_device_listing, require_shell_v2,
    select_transport, select_transport_for_serial, stdin_frame, AdbProtocolError,
};

struct MemoryDuplex {
    input: Cursor<Vec<u8>>,
    output: Vec<u8>,
}

impl Read for MemoryDuplex {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.input.read(buffer)
    }
}

impl Write for MemoryDuplex {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.output.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn shell_packet(id: u8, bytes: &[u8]) -> Vec<u8> {
    let mut packet = vec![id];
    packet.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    packet.extend_from_slice(bytes);
    packet
}

fn service_authority(operation_id: &str) -> Vec<u8> {
    format!("AUTH {operation_id} 2000 u:r:shell:s0 arm64-v8a helper-digest device-digest\n")
        .into_bytes()
}

#[test]
fn host_service_request_uses_the_adb_four_digit_length_prefix() {
    assert_eq!(
        host_service_frame("host:version").unwrap(),
        b"000chost:version"
    );
}

#[test]
fn host_service_request_rejects_empty_oversized_and_non_ascii_services() {
    assert!(matches!(
        host_service_frame(""),
        Err(AdbProtocolError::InvalidService)
    ));
    assert!(matches!(
        host_service_frame(&"x".repeat(0x10000)),
        Err(AdbProtocolError::InvalidService)
    ));
    assert!(matches!(
        host_service_frame("host:version☃"),
        Err(AdbProtocolError::InvalidService)
    ));
}

#[test]
fn transport_selection_requires_the_exact_serial_and_transport_id() {
    let listing = b"List of devices attached\nserial-A device product:p model:m transport_id:11\nserial-B unauthorized transport_id:12\n";
    select_transport(listing, "serial-A", 11).expect("exact transport should be selectable");
    assert!(select_transport(listing, "serial-B", 12).is_err());
    assert!(select_transport(listing, "serial-A", 12).is_err());
}

#[test]
fn device_listing_parser_accepts_adb_37_padding_and_mixed_row_separators() {
    let actual_adb_37_listing = include_bytes!("../../tests/fixtures/adb-37-host-devices-l.txt");
    let actual = parse_device_listing(actual_adb_37_listing).unwrap();
    assert_eq!(actual.len(), 1);
    assert_eq!(actual[0].serial, "emulator-5554");
    assert_eq!(actual[0].state, "device");
    assert_eq!(actual[0].transport_id, Some(2));

    let mixed_listing = [
        actual_adb_37_listing.as_slice(),
        b"physical-test-serial\tdevice usb:1-4 product:test model:test transport_id:7\r\n",
    ]
    .concat();
    let emulator = select_transport(&mixed_listing, "emulator-5554", 2).unwrap();
    assert_eq!(emulator.serial, "emulator-5554");
    assert_eq!(emulator.transport_id, 2);
    let physical = select_transport_for_serial(&mixed_listing, "physical-test-serial").unwrap();
    assert_eq!(physical.serial, "physical-test-serial");
    assert_eq!(physical.transport_id, 7);
    assert_eq!(physical.usb_connection.as_deref(), Some("1-4"));
}

#[test]
fn device_listing_preserves_explicit_usb_connection_metadata() {
    let listing = b"usb-target device usb:1-2.3 product:test model:test transport_id:17\nnetwork-target device product:test model:test transport_id:18\n";

    let selected = select_transport_for_serial(listing, "usb-target").unwrap();
    assert_eq!(selected.serial, "usb-target");
    assert_eq!(selected.transport_id, 17);
    assert_eq!(selected.usb_connection.as_deref(), Some("1-2.3"));

    let network = select_transport_for_serial(listing, "network-target").unwrap();
    assert_eq!(network.usb_connection, None);

    for malformed in [
        b"serial device usb: transport_id:17\n".as_slice(),
        b"serial device usb:1-2 usb:1-3 transport_id:17\n".as_slice(),
        b"serial device usb:bad/path transport_id:17\n".as_slice(),
        b"serial device usb transport_id:17\n".as_slice(),
    ] {
        assert!(
            parse_device_listing(malformed).is_err(),
            "malformed USB metadata was accepted: {:?}",
            String::from_utf8_lossy(malformed)
        );
    }
}

#[test]
fn transport_selection_rejects_duplicate_and_malformed_rows() {
    let duplicate = b"serial-A device transport_id:11\nserial-B device transport_id:11\n";
    assert!(select_transport(duplicate, "serial-A", 11).is_err());
    let duplicate_serial =
        b"serial-A device transport_id:11\nserial-A unauthorized transport_id:12\n";
    assert!(select_transport(duplicate_serial, "serial-A", 11).is_err());
    assert!(parse_device_listing(b"bad\x01serial device transport_id:11\n").is_err());
    assert!(select_transport(b"serial-A device transport_id:zero\n", "serial-A", 0).is_err());
    assert!(select_transport(b"serial-A device\n", "serial-A", 1).is_err());
    let selected_transport_id_missing = b"serial-A device\nserial-B device transport_id:12\n";
    assert!(select_transport(selected_transport_id_missing, "serial-A", 11).is_err());
    assert!(select_transport_for_serial(selected_transport_id_missing, "serial-A").is_err());
    assert!(select_transport(
        b"serial-A device transport_id transport_id:11\n",
        "serial-A",
        11
    )
    .is_err());
}

#[test]
fn transport_discovery_resolves_one_online_serial_to_its_current_id() {
    let listing = b"List of devices attached\nserial-A device product:p transport_id:11\nserial-B device transport_id:12\n";
    let selected = select_transport_for_serial(listing, "serial-B").unwrap();
    assert_eq!(selected.serial, "serial-B");
    assert_eq!(selected.transport_id, 12);
    assert!(select_transport_for_serial(listing, "missing").is_err());
    assert!(matches!(
        select_transport_for_serial(b"serial-X unauthorized transport_id:13\n", "serial-X"),
        Err(AdbProtocolError::TransportUnavailable)
    ));
}

#[test]
fn transport_selection_ignores_missing_transport_id_on_unrelated_row() {
    let listing = b"serial-A device transport_id:11\nserial-B device\n";
    let selected = select_transport(listing, "serial-A", 11).unwrap();
    assert_eq!(selected.serial, "serial-A");
    assert_eq!(selected.transport_id, 11);

    let discovered = select_transport_for_serial(listing, "serial-A").unwrap();
    assert_eq!(discovered.serial, "serial-A");
    assert_eq!(discovered.transport_id, 11);
}

#[test]
fn shell_v2_must_be_negotiated_as_a_device_feature() {
    require_shell_v2(b"cmd,shell_v2,stat_v2").unwrap();
    assert!(matches!(
        require_shell_v2(b"cmd,stat_v2"),
        Err(AdbProtocolError::ShellV2Unavailable)
    ));
    assert!(require_shell_v2(b"cmd,shell_v2_extra").is_err());
}

#[test]
fn shell_v2_output_preserves_binary_streams_and_requires_a_terminal_exit() {
    let mut bytes = shell_packet(1, b"ready\0");
    bytes.extend(shell_packet(2, b"warning\n"));
    bytes.extend(shell_packet(3, &[0]));
    let output = decode_shell_v2_output(&mut Cursor::new(bytes), 64, 64).unwrap();
    assert_eq!(output.stdout, b"ready\0");
    assert_eq!(output.stderr, b"warning\n");
    assert_eq!(output.exit_code, 0);

    let nonzero_exit =
        decode_shell_v2_output(&mut Cursor::new(shell_packet(3, &[7])), 64, 64).unwrap();
    assert_eq!(nonzero_exit.exit_code, 7);

    assert!(decode_shell_v2_output(&mut Cursor::new(shell_packet(1, b"open")), 64, 64).is_err());
}

#[test]
fn shell_v2_output_rejects_unknown_oversized_and_malformed_exit_frames() {
    assert!(decode_shell_v2_output(&mut Cursor::new(shell_packet(9, b"x")), 64, 64).is_err());
    let mut oversized = shell_packet(1, b"too long");
    oversized.extend(shell_packet(3, &[0]));
    assert!(decode_shell_v2_output(&mut Cursor::new(oversized), 4, 64).is_err());
    assert!(decode_shell_v2_output(&mut Cursor::new(shell_packet(3, &[])), 64, 64).is_err());
    assert!(decode_shell_v2_output(&mut Cursor::new(shell_packet(3, &[0, 1])), 64, 64).is_err());
    assert!(decode_shell_v2_output(
        &mut Cursor::new(shell_packet(3, &0_i32.to_le_bytes())),
        64,
        64
    )
    .is_err());
}

#[test]
fn shell_v2_input_frames_have_bounded_binary_lengths() {
    assert_eq!(
        stdin_frame(b"\0x").unwrap(),
        [vec![0], 2_u32.to_le_bytes().to_vec(), b"\0x".to_vec()].concat()
    );
    assert_eq!(close_stdin_frame(), [4, 0, 0, 0, 0]);
    assert!(stdin_frame(&vec![0; 1_048_577]).is_err());
}

#[test]
fn helper_commit_is_sent_only_after_exact_ready_and_terminal_output_is_retained() {
    let mut authority_and_ready = service_authority("op-7");
    authority_and_ready.extend_from_slice(b"READY op-7\n");
    let mut input = shell_packet(1, &authority_and_ready);
    input.extend(shell_packet(1, b"APPLIED 1\n"));
    input.extend(shell_packet(3, &[0]));
    let mut stream = MemoryDuplex {
        input: Cursor::new(input),
        output: Vec::new(),
    };

    let result =
        authorize_shell_v2_after_ready(&mut stream, "op-7", &service_authority("op-7"), 64, 64)
            .unwrap();

    assert_eq!(result.stdout, b"READY op-7\nAPPLIED 1\n");
    assert_eq!(result.exit_code, 0);
    assert_eq!(
        stream.output,
        [
            stdin_frame(b"COMMIT op-7\n").unwrap(),
            close_stdin_frame().to_vec()
        ]
        .concat()
    );
}

#[test]
fn helper_commit_is_not_sent_for_a_different_or_unbounded_ready_frame() {
    let mut wrong_authority = MemoryDuplex {
        input: Cursor::new(shell_packet(
            1,
            b"AUTH op-7 0 u:r:shell:s0 arm64-v8a helper-digest device-digest\nREADY op-7\n",
        )),
        output: Vec::new(),
    };
    assert!(matches!(
        authorize_shell_v2_after_ready(
            &mut wrong_authority,
            "op-7",
            &service_authority("op-7"),
            64,
            64
        ),
        Err(AdbProtocolError::MutationAuthorityMismatch)
    ));
    assert!(wrong_authority.output.is_empty());

    let mut wrong = MemoryDuplex {
        input: Cursor::new(shell_packet(
            1,
            &[service_authority("op-7"), b"READY other\n".to_vec()].concat(),
        )),
        output: Vec::new(),
    };
    assert!(
        authorize_shell_v2_after_ready(&mut wrong, "op-7", &service_authority("op-7"), 64, 64)
            .is_err()
    );
    assert!(wrong.output.is_empty());

    let mut oversized = MemoryDuplex {
        input: Cursor::new(shell_packet(
            1,
            &[service_authority("op-7"), b"READY op-7\nextra".to_vec()].concat(),
        )),
        output: Vec::new(),
    };
    assert!(authorize_shell_v2_after_ready(
        &mut oversized,
        "op-7",
        &service_authority("op-7"),
        64,
        64
    )
    .is_err());
    assert!(oversized.output.is_empty());
}

#[test]
fn binary_payload_follows_commit_and_is_closed_only_after_transfer() {
    let mut authority_and_ready = service_authority("op-8");
    authority_and_ready.extend_from_slice(b"READY op-8\n");
    let mut input = shell_packet(1, &authority_and_ready);
    input.extend(shell_packet(1, b"APPLIED\n"));
    input.extend(shell_packet(3, &[0]));
    let mut stream = MemoryDuplex {
        input: Cursor::new(input),
        output: Vec::new(),
    };
    let mut payload = Cursor::new(b"ROM\0bytes".to_vec());

    let result = authorize_shell_v2_after_ready_with_payload(
        &mut stream,
        "op-8",
        &service_authority("op-8"),
        64,
        64,
        &mut payload,
        32,
    )
    .unwrap();

    assert_eq!(result.exit_code, 0);
    assert_eq!(
        stream.output,
        [
            stdin_frame(b"COMMIT op-8\n").unwrap(),
            stdin_frame(b"ROM\0bytes").unwrap(),
            close_stdin_frame().to_vec()
        ]
        .concat()
    );
}

#[test]
fn remote_exit_before_authority_preserves_diagnostics_without_committing_payload() {
    let operation_id = "op-writer-lock";
    let authority = service_authority(operation_id);
    let mut input = Vec::new();
    input.extend(shell_packet(2, b"flock: Bad file descriptor\n"));
    input.extend(shell_packet(3, &[121]));
    let mut stream = MemoryDuplex {
        input: Cursor::new(input),
        output: Vec::new(),
    };
    let mut payload = Cursor::new(b"helper bytes".to_vec());
    let mut progress = Vec::new();

    let result = authorize_shell_v2_after_ready_with_payload_and_progress(
        &mut stream,
        operation_id,
        &authority,
        authority.len() + 64,
        256,
        &mut payload,
        12,
        &mut |bytes_sent| progress.push(bytes_sent),
    );
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("remote exit before READY must fail closed"),
    };
    assert!(matches!(
        &error,
        AdbProtocolError::RemoteCommandExitedBeforeAuthority { exit_code: 121, .. }
    ));

    let detail = error.to_string();
    assert!(detail.contains("121"), "{detail}");
    assert!(detail.contains("flock: Bad file descriptor"), "{detail}");
    assert!(stream.output.is_empty(), "COMMIT or payload was sent");
    assert!(progress.is_empty(), "payload progress was reported");
}

#[test]
fn remote_exit_during_partial_authority_remains_unproven() {
    let operation_id = "op-partial-authority";
    let authority = service_authority(operation_id);
    let mut input = shell_packet(1, &authority[..authority.len() - 1]);
    input.extend(shell_packet(3, &[121]));
    let mut stream = MemoryDuplex {
        input: Cursor::new(input),
        output: Vec::new(),
    };

    let error = match authorize_shell_v2_after_ready(
        &mut stream,
        operation_id,
        &authority,
        authority.len() + 64,
        256,
    ) {
        Err(error) => error,
        Ok(_) => panic!("partial AUTH must not authorize the mutation service"),
    };
    assert!(matches!(
        error,
        AdbProtocolError::RemoteCommandExitedBeforeAuthority { exit_code: 121, .. }
    ));
    assert!(stream.output.is_empty(), "COMMIT must not be sent");
}

#[test]
fn remote_exit_after_authority_before_ready_proves_no_commit_was_sent() {
    let operation_id = "op-authorized-writer-lock";
    let authority = service_authority(operation_id);
    let mut input = shell_packet(1, &authority);
    input.extend(shell_packet(2, b"flock: Bad file descriptor\n"));
    input.extend(shell_packet(3, &[121]));
    let mut stream = MemoryDuplex {
        input: Cursor::new(input),
        output: Vec::new(),
    };

    let error = match authorize_shell_v2_after_ready(
        &mut stream,
        operation_id,
        &authority,
        authority.len() + 64,
        256,
    ) {
        Err(error) => error,
        Ok(_) => panic!("exit before READY must stop the mutation service"),
    };
    assert!(matches!(
        error,
        AdbProtocolError::RemoteCommandExitedBeforeReady { exit_code: 121, .. }
    ));
    assert!(stream.output.is_empty(), "COMMIT must not be sent");
}

#[test]
fn remote_exit_during_partial_ready_proves_no_commit_was_sent() {
    let operation_id = "op-partial-ready";
    let authority = service_authority(operation_id);
    let mut input = shell_packet(1, &authority);
    input.extend(shell_packet(1, b"READY op-part"));
    input.extend(shell_packet(2, b"flock: Bad file descriptor\n"));
    input.extend(shell_packet(3, &[121]));
    let mut stream = MemoryDuplex {
        input: Cursor::new(input),
        output: Vec::new(),
    };

    let error = match authorize_shell_v2_after_ready(
        &mut stream,
        operation_id,
        &authority,
        authority.len() + 64,
        256,
    ) {
        Err(error) => error,
        Ok(_) => panic!("exit during partial READY must stop the mutation service"),
    };
    assert!(matches!(
        error,
        AdbProtocolError::RemoteCommandExitedBeforeReady { exit_code: 121, .. }
    ));
    assert!(stream.output.is_empty(), "COMMIT must not be sent");
}

#[test]
fn authorized_payload_reports_each_completed_write() {
    let mut authority_and_ready = service_authority("op-progress");
    authority_and_ready.extend_from_slice(b"READY op-progress\n");
    let mut input = shell_packet(1, &authority_and_ready);
    input.extend(shell_packet(1, b"APPLIED\n"));
    input.extend(shell_packet(3, &[0]));
    let mut stream = MemoryDuplex {
        input: Cursor::new(input),
        output: Vec::new(),
    };
    let mut payload = Cursor::new(vec![0x5a; 150_000]);
    let mut progress = Vec::new();

    let result = authorize_shell_v2_after_ready_with_payload_and_progress(
        &mut stream,
        "op-progress",
        &service_authority("op-progress"),
        64,
        64,
        &mut payload,
        150_000,
        &mut |bytes_sent| progress.push(bytes_sent),
    )
    .expect("authorized payload should complete");

    assert_eq!(result.exit_code, 0);
    assert_eq!(progress, vec![64 * 1024, 128 * 1024, 150_000]);
}
