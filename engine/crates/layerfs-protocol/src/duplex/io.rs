//! Complete partial byte progress, with no retry after an I/O error.
use super::{ChannelError, ChannelResult, ChannelWork};
use std::{
    io::{self, Read, Write},
    net::TcpStream,
};

/// One transfer of the unconsumed buffer. Handshake and Unix streams
/// call the socket directly. Windows can wait for readiness after the
/// initial timeout has been cleared.
pub(super) trait Transfer {
    fn transfer(
        &mut self,
        attempts: &mut u64,
        part: impl FnMut(&mut TcpStream) -> io::Result<usize>,
    ) -> io::Result<usize>;
}

impl Transfer for &mut TcpStream {
    fn transfer(
        &mut self,
        attempts: &mut u64,
        mut part: impl FnMut(&mut TcpStream) -> io::Result<usize>,
    ) -> io::Result<usize> {
        *attempts = attempts.saturating_add(1);
        part(self)
    }
}

pub(super) fn read(
    stream: &mut impl Transfer,
    mut bytes: &mut [u8],
    work: &mut ChannelWork,
) -> ChannelResult<()> {
    while !bytes.is_empty() {
        let n = stream.transfer(&mut work.io_attempts, |socket| socket.read(bytes))?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        work.io_calls = work.io_calls.saturating_add(1);
        work.wire_bytes = work.wire_bytes.saturating_add(n as u64);
        bytes = &mut bytes[n..];
    }
    Ok(())
}
pub(super) fn write(
    stream: &mut impl Transfer,
    mut bytes: &[u8],
    work: &mut ChannelWork,
) -> ChannelResult<()> {
    while !bytes.is_empty() {
        let n = stream.transfer(&mut work.io_attempts, |socket| socket.write(bytes))?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero).into());
        }
        work.io_calls = work.io_calls.saturating_add(1);
        work.wire_bytes = work.wire_bytes.saturating_add(n as u64);
        bytes = &bytes[n..];
    }
    Ok(())
}
pub(super) fn read_record(
    mut stream: impl Transfer,
    limit: usize,
    sealed: &mut Vec<u8>,
    work: &mut ChannelWork,
) -> ChannelResult<()> {
    work.record_io_attempts = work.record_io_attempts.saturating_add(1);
    work.zeroed_bytes = work.zeroed_bytes.saturating_add(2);
    let mut header = [0; 2];
    read(&mut stream, &mut header, work)?;
    let length = usize::from(u16::from_be_bytes(header));
    if length < 16 || length > limit {
        return Err(ChannelError::Invalid("encrypted record length"));
    }
    work.zeroed_bytes = work
        .zeroed_bytes
        .saturating_add(length.saturating_sub(sealed.len()) as u64);
    sealed.resize(length, 0);
    read(&mut stream, sealed, work)
}
pub(super) fn write_record(
    mut stream: impl Transfer,
    sealed: &[u8],
    work: &mut ChannelWork,
) -> ChannelResult<()> {
    work.record_io_attempts = work.record_io_attempts.saturating_add(1);
    let length = u16::try_from(sealed.len()).map_err(|_| ChannelError::RecordLimit)?;
    write(&mut stream, &length.to_be_bytes(), work)?;
    write(&mut stream, sealed, work)
}
