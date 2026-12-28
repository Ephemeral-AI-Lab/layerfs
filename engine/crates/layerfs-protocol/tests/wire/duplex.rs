//! Owning duplex TCP/Noise proofs, through the public product API.
#![cfg(feature = "duplex")]
use layerfs_protocol::duplex::{
    accept, accept_observed, initiate, initiate_observed, public_key, ChannelError, Connection,
    MAX_PLAINTEXT_BYTES, NOISE,
};
use std::{
    io::Write,
    net::{TcpListener, TcpStream},
    thread,
    time::Duration,
};

// Fixed independent proof stop fence only; no product socket/Exec timeout exists.
fn socket(stream: TcpStream) -> TcpStream {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
}
fn accepted(listener: TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match listener.accept() {
            Ok((stream, _)) => return socket(stream),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "accept readiness fence"
                );
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("accept: {error}"),
        }
    }
}
fn pair() -> (Connection, Connection, TcpStream) {
    let (client, server, raw, _server_raw) = pair_with_retained_sockets();
    (client, server, raw)
}
fn pair_with_retained_sockets() -> (Connection, Connection, TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let client_private = [1; 32];
    let server_private = [2; 32];
    let client_public = public_key(&client_private).unwrap();
    let server_public = public_key(&server_private).unwrap();
    let worker = thread::spawn(move || {
        let stream = accepted(listener);
        stream.set_nodelay(false).unwrap();
        let raw = stream.try_clone().unwrap();
        assert!(!raw.nodelay().unwrap());
        let channel = accept(stream, &server_private, client_public).unwrap();
        (channel, raw)
    });
    let stream = socket(TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap());
    stream.set_nodelay(false).unwrap();
    let raw = stream.try_clone().unwrap();
    assert!(!raw.nodelay().unwrap());
    let client = initiate(stream, &client_private, server_public).unwrap();
    let (server, server_raw) = worker.join().unwrap();
    assert_eq!(client.peer.public_key(), server_public);
    assert_eq!(server.peer.public_key(), client_public);
    (client, server, raw, server_raw)
}

#[test]
fn successful_duplex_channels_enable_nodelay_on_both_authenticated_sockets() {
    let (mut client, mut server, client_raw, server_raw) = pair_with_retained_sockets();
    assert!(client_raw.nodelay().unwrap());
    assert!(server_raw.nodelay().unwrap());
    for channel in [&client, &server] {
        assert_eq!(channel.handshake_work.record_io_attempts, 2);
        assert_eq!(channel.send.work().io_attempts, 0);
        assert_eq!(channel.receive.work().io_attempts, 0);
    }
    client.send.send(b"request").unwrap();
    assert_eq!(server.receive.receive().unwrap(), b"request");
    server.send.send(b"reply").unwrap();
    assert_eq!(client.receive.receive().unwrap(), b"reply");
    for (channel, bytes) in [(&client, 7), (&server, 5)] {
        assert_eq!(channel.send.work().records, 1);
        assert_eq!(channel.send.work().record_io_attempts, 1);
        assert_eq!(channel.send.work().wire_bytes, bytes + 18);
    }
}

#[test]
fn authenticated_duplex_records_stream_beyond_one_window_with_fixed_buffers() {
    let (mut client, mut server, _raw) = pair();
    let worker = thread::spawn(move || {
        for _ in 0..5 {
            let received = server.receive.receive().unwrap();
            server.send.send(received).unwrap();
        }
        let receive = server.receive.work();
        let send = server.send.work();
        assert_eq!(receive.records, 5);
        assert_eq!(send.records, 5);
        assert_eq!(receive.sealed_capacity, u16::MAX as usize);
        assert_eq!(receive.plain_capacity, MAX_PLAINTEXT_BYTES);
        println!(
            "DUPLEX suite={NOISE} server_receive={receive:?} server_send={send:?} handshake={:?}",
            server.handshake_work
        );
    });
    let bytes = vec![0xa7; MAX_PLAINTEXT_BYTES];
    for payload in [
        &bytes[..],
        &bytes[..],
        &b"control"[..],
        &b""[..],
        &bytes[..],
    ] {
        client.send.send(payload).unwrap();
        assert_eq!(client.receive.receive().unwrap(), payload);
    }
    worker.join().unwrap();
    let send = client.send.work();
    assert_eq!(send.records, 5);
    assert_eq!(send.plaintext_bytes, (3 * MAX_PLAINTEXT_BYTES + 7) as u64);
    assert_eq!(send.sealed_capacity, u16::MAX as usize);
    assert_eq!(send.wire_bytes, send.plaintext_bytes + 5 * 18);
    assert_eq!(send.crypto_attempts, 5);
    assert_eq!(send.crypto_input_bytes, send.plaintext_bytes);
    assert_eq!(send.crypto_output_bytes, send.plaintext_bytes + 5 * 16);
    assert_eq!(send.record_io_attempts, 5);
    assert_eq!(send.io_attempts, send.io_calls);
    assert_eq!(send.zeroed_bytes, 131054);
    let receive = client.receive.work();
    assert_eq!(receive.crypto_attempts, 5);
    assert_eq!(receive.crypto_input_bytes, send.crypto_output_bytes);
    assert_eq!(receive.crypto_output_bytes, send.plaintext_bytes);
    assert_eq!(receive.zeroed_bytes, 262102);
    assert_eq!(receive.buffer_allocation_attempts, 2);
    println!(
        "DUPLEX client_send={send:?} client_receive={:?}",
        client.receive.work()
    );
}

#[test]
fn oversized_unattempted_record_does_not_consume_a_nonce() {
    let (mut client, mut server, _raw) = pair();
    assert!(matches!(
        client.send.send(&vec![0; MAX_PLAINTEXT_BYTES + 1]),
        Err(ChannelError::RecordLimit)
    ));
    assert_eq!(client.send.work().records, 0);
    client.send.send(b"next explicit record").unwrap();
    assert_eq!(server.receive.receive().unwrap(), b"next explicit record");
    client.send.close().unwrap();
    assert!(matches!(
        client.send.send(b"again"),
        Err(ChannelError::Quarantined)
    ));
    assert!(matches!(
        client.send.close(),
        Err(ChannelError::Quarantined)
    ));
    assert_eq!(client.send.work().channel_calls, 3);
    assert_eq!(client.send.work().crypto_attempts, 1);
    assert_eq!(client.send.work().record_io_attempts, 1);
}

#[test]
fn wrong_static_identity_fails_the_actual_handshake() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let expected_wrong = public_key(&[3; 32]).unwrap();
    let server_public = public_key(&[2; 32]).unwrap();
    let worker =
        thread::spawn(move || accept_observed(accepted(listener), &[2; 32], expected_wrong));
    let client = initiate_observed(
        socket(TcpStream::connect(address).unwrap()),
        &[1; 32],
        server_public,
    );
    assert!(client.result.is_err());
    assert_eq!(client.work.crypto_attempts, 1);
    assert_eq!(client.work.record_io_attempts, 2);
    assert_eq!(client.work.io_attempts, client.work.io_calls + 1);
    let server = worker.join().unwrap();
    assert!(matches!(server.result, Err(ChannelError::Noise(_))));
    assert_eq!(server.work.crypto_attempts, 1);
    assert_eq!(server.work.record_io_attempts, 1);
    assert!(server.work.crypto_input_bytes > 0);
    assert_eq!(server.work.crypto_output_bytes, 0);
    println!(
        "S7_FAILED_HANDSHAKE client={:?} server={:?}",
        client.work, server.work
    );
}

#[test]
fn malformed_record_quarantines_both_directions_before_body_allocation() {
    let (_client, mut server, mut raw) = pair();
    raw.write_all(&[0, 0]).unwrap();
    assert!(matches!(
        server.receive.receive(),
        Err(ChannelError::Invalid("encrypted record length"))
    ));
    assert_eq!(server.receive.work().records, 0);
    assert_eq!(server.receive.work().wire_bytes, 2);
    assert!(matches!(
        server.receive.receive(),
        Err(ChannelError::Quarantined)
    ));
    assert!(matches!(
        server.send.send(b"no resend"),
        Err(ChannelError::Quarantined)
    ));
}

#[test]
fn corrupted_authenticated_record_retains_the_crypto_failure_without_replay() {
    let (_client, mut server, mut raw) = pair();
    raw.write_all(&16_u16.to_be_bytes()).unwrap();
    raw.write_all(&[0; 16]).unwrap();
    assert!(matches!(
        server.receive.receive(),
        Err(ChannelError::Noise(_))
    ));
    assert!(matches!(
        server.receive.receive(),
        Err(ChannelError::Quarantined)
    ));
    assert!(matches!(
        server.send.send(b"no fallback"),
        Err(ChannelError::Quarantined)
    ));
}

#[test]
fn terminal_reply_retains_eof_and_fences_on_every_platform() {
    let (mut client, mut server, _raw) = pair();
    server.send.send(b"final acknowledgement").unwrap();
    assert_eq!(client.receive.receive().unwrap(), b"final acknowledgement");
    let worker = thread::spawn(move || {
        // macOS answers the fence of a socket whose peer has ended
        // NotConnected; that is the fence having nothing left to close
        server
            .receive
            .wait_peer_end()
            .expect("the peer's end is not a fence failure");
        let work = server.receive.work();
        assert_eq!(work.io_attempts, 1);
        assert_eq!(work.wire_bytes, 0);
        assert!(matches!(
            server.receive.receive(),
            Err(ChannelError::Quarantined)
        ));
        assert!(matches!(
            server.send.send(b"after end"),
            Err(ChannelError::Quarantined)
        ));
    });
    client.send.close().unwrap();
    worker.join().unwrap();
}
#[test]
fn terminal_trailing_input_keeps_original_byte_work_and_has_no_second_read() {
    let (_client, mut server, mut raw) = pair();
    raw.write_all(&[0x7f]).unwrap();
    let failure = server.receive.wait_peer_end().unwrap_err();
    assert_eq!(failure.received, Some(0x7f));
    assert_eq!(failure.phase, layerfs_protocol::duplex::PeerEndPhase::Read);
    assert!(failure.fence_attempted);
    assert!(matches!(failure.cause, ChannelError::Invalid(_)));
    assert_eq!(failure.work.io_attempts, 1);
    assert_eq!(failure.work.wire_bytes, 1);
    let second = server.receive.wait_peer_end().unwrap_err();
    assert!(matches!(second.cause, ChannelError::Quarantined));
    assert_eq!(second.work.io_attempts, 1);
    assert_eq!(second.phase, layerfs_protocol::duplex::PeerEndPhase::Admit);
    assert!(!second.fence_attempted);
}

#[test]
fn terminal_read_error_keeps_phase_and_original_fence_attempt() {
    let (_client, mut server, _client_raw, server_raw) = pair_with_retained_sockets();
    server_raw
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let failure = server.receive.wait_peer_end().unwrap_err();
    assert_eq!(failure.phase, layerfs_protocol::duplex::PeerEndPhase::Read);
    assert!(failure.fence_attempted);
    assert_eq!(failure.received, None);
    assert!(matches!(failure.cause, ChannelError::Io(_)));
    assert_eq!(failure.work.io_attempts, 1);
    assert_eq!(failure.work.wire_bytes, 0);
}

#[cfg(windows)]
#[test]
fn a_reclaimed_channel_releases_parked_reads_while_the_peer_stays_open() {
    use layerfs_protocol::duplex::PeerEndPhase;
    use std::sync::mpsc;
    let bound = Duration::from_secs(2);
    for (name, prefix, terminal) in [
        ("empty", &[][..], false),
        ("header", &[0][..], false),
        ("body", &[0, 16, 7][..], false),
        ("terminal", &[][..], true),
    ] {
        let (mut client, mut server, mut raw, witness) = pair_with_retained_sockets();
        let handle = server.close_handle().unwrap();
        client.send.send(b"initial").unwrap();
        assert_eq!(server.receive.receive().unwrap(), b"initial");
        let prior = server.receive.work();
        if !prefix.is_empty() {
            raw.write_all(prefix).unwrap();
            let mut queued = [0; 3];
            let n = witness.peek(&mut queued).unwrap();
            assert!(n != 0 && n <= prefix.len());
            assert_eq!(&queued[..n], &prefix[..n]);
        }
        server.clear_io_waits().unwrap();
        let (start, ready) = mpsc::sync_channel(0);
        let (result, done) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            start.send(()).unwrap();
            if terminal {
                let err = server.receive.wait_peer_end().unwrap_err();
                assert!(matches!(
                    err.phase,
                    PeerEndPhase::Read | PeerEndPhase::Fence
                ));
                assert!(!err.fence_attempted);
                assert_eq!(err.received, None);
            } else {
                assert!(server.receive.receive().is_err());
            }
            result.send(server).ok();
        });
        ready.recv_timeout(bound).unwrap();
        assert!(matches!(
            done.recv_timeout(Duration::from_millis(150)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        handle.close().unwrap();
        let parked = done.recv_timeout(bound);
        // Hold both ends open until we know whether the fence released the reader.
        let clean = parked.is_ok();
        drop((client, raw));
        let mut server = parked
            .or_else(|_| done.recv_timeout(bound))
            .expect("reader should exit");
        worker.join().unwrap();
        assert!(clean, "{name} read required peer shutdown");
        let work = server.receive.work();
        assert!(server.is_quarantined());
        assert_eq!(work.wire_bytes - prior.wire_bytes, prefix.len() as u64);
        assert_eq!(work.records, prior.records);
        assert_eq!(work.crypto_attempts, prior.crypto_attempts);
        assert!(work.io_attempts - prior.io_attempts > work.io_calls - prior.io_calls);
        assert!(matches!(
            server.receive.receive(),
            Err(ChannelError::Quarantined)
        ));
        assert!(matches!(
            server.send.send(b"late"),
            Err(ChannelError::Quarantined)
        ));
        assert!(matches!(handle.close(), Err(ChannelError::Quarantined)));
        drop(witness);
    }
}

#[cfg(windows)]
#[test]
fn a_fence_cancels_a_parked_writer_without_replaying_the_record() {
    use std::{sync::mpsc, time::Instant};
    let (client, mut server, raw, witness) = pair_with_retained_sockets();
    let handle = server.close_handle().unwrap();
    server.clear_io_waits().unwrap();
    let (progress, sent) = mpsc::sync_channel(1);
    let (completion, done) = mpsc::sync_channel(1);
    let bound = Duration::from_secs(3);
    let start = Instant::now();
    let worker = thread::spawn(move || {
        let mut bytes = vec![0; MAX_PLAINTEXT_BYTES];
        let mut index = 0u64;
        while start.elapsed() < 2 * bound {
            bytes[..8].copy_from_slice(&index.to_be_bytes());
            if let Err(e) = server.send.send(&bytes) {
                completion.send((e, server)).ok();
                return;
            }
            index += 1;
            let _ = progress.try_send(());
        }
    });
    // No reader consumes the frames. First establish positive progress,
    // then observe the writer stall while filling a subsequent record.
    sent.recv_timeout(bound).unwrap();
    while sent.recv_timeout(Duration::from_millis(200)).is_ok() {
        assert!(start.elapsed() < bound);
    }
    handle.close().unwrap();
    let result = done.recv_timeout(bound);
    drop((client, raw));
    let (error, mut server) = result.expect("writer should exit with the peer still open");
    worker.join().unwrap();
    assert!(matches!(error, ChannelError::Io(_)));
    let work = server.send.work();
    assert!(work.records > 0 && work.io_attempts > work.io_calls);
    assert_eq!(work.channel_calls, work.records + 1);
    assert_eq!(work.crypto_attempts, work.channel_calls);
    assert_eq!(work.record_io_attempts, work.channel_calls);
    assert_eq!(
        work.plaintext_bytes,
        work.records * MAX_PLAINTEXT_BYTES as u64
    );
    assert!(matches!(
        server.send.send(b"late"),
        Err(ChannelError::Quarantined)
    ));
    drop(witness);
}
