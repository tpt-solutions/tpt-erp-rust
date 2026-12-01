//! Shared helpers for the broker side of the tests.
#![allow(dead_code)]

use std::io::Cursor;

use mqtt::Decodable;
use mqtt::Encodable;
use mqtt::packet::VariablePacket;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Read one whole packet from the stream, the way a broker would.
pub(crate) async fn read_frame<R: AsyncRead + Unpin>(sock: &mut R) -> VariablePacket {
    let mut header = [0u8; 1];
    sock.read_exact(&mut header).await.unwrap();
    let mut length_bytes = Vec::new();
    let mut remaining = 0usize;
    let mut multiplier = 1usize;
    loop {
        let mut b = [0u8; 1];
        sock.read_exact(&mut b).await.unwrap();
        length_bytes.push(b[0]);
        remaining += usize::from(b[0] & 0x7f) * multiplier;
        multiplier *= 128;
        if b[0] & 0x80 == 0 {
            break;
        }
    }
    let mut body = vec![0u8; remaining];
    sock.read_exact(&mut body).await.unwrap();
    let mut frame = header.to_vec();
    frame.extend(length_bytes);
    frame.extend(body);
    VariablePacket::decode(&mut Cursor::new(frame)).unwrap()
}

pub(crate) async fn write_packet<W: AsyncWrite + Unpin>(sock: &mut W, packet: VariablePacket) {
    let mut buf = Vec::new();
    packet.encode(&mut buf).unwrap();
    sock.write_all(&buf).await.unwrap();
}
