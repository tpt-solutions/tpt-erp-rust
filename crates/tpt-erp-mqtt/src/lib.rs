//! A minimal async MQTT 3.1.1 client over plain TCP.
//!
//! The client frames packets from the byte stream itself and uses `mqtt-protocol` for
//! encoding and decoding. Its reads are cancel-safe, so [`Client::next_payload`] can be
//! dropped mid-await without losing bytes.

use std::collections::VecDeque;
use std::io::Cursor;
use std::time::Duration;

#[cfg(feature = "tls")]
use std::sync::Arc;

use mqtt::packet::{
    ConnectPacket, DisconnectPacket, PingreqPacket, PubackPacket, PublishPacket,
    QoSWithPacketIdentifier, SubscribePacket, VariablePacket,
};
use mqtt::{Decodable, Encodable, QualityOfService, TopicFilter, TopicName};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::time::Instant;

#[cfg(feature = "tls")]
pub mod tls;

/// Largest packet the client will buffer. Ingestion payloads are small; anything bigger is
/// treated as a protocol error instead of being allocated.
pub const MAX_PACKET_BYTES: usize = 256 * 1024;

/// Keep-alive used when the caller passes zero, so the connection is never left idle forever.
const DEFAULT_KEEP_ALIVE_SECS: u16 = 60;

/// Errors from the MQTT client.
#[derive(Debug, thiserror::Error)]
pub enum MqttError {
    /// The socket failed or was closed by the peer.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// The peer sent bytes that are not a valid MQTT 3.1.1 packet.
    #[error("malformed packet: {0}")]
    Malformed(String),
    /// The broker refused the CONNECT.
    #[error("broker refused the connection: {0}")]
    Refused(String),
    /// The broker sent a packet that does not fit the current step of the protocol.
    #[error("unexpected packet: {0}")]
    Unexpected(&'static str),
    /// A topic name or filter is not valid.
    #[error("invalid topic: {0}")]
    Topic(String),
    /// The peer closed the connection.
    #[error("connection closed by the broker")]
    Closed,
    /// The TLS handshake or its configuration failed.
    #[error("TLS error: {0}")]
    Tls(String),
}

/// A connected MQTT client over any byte stream. `S` is [`TcpStream`] for [`Client::connect`]
/// and a TLS stream for `Client::connect_tls` (feature `tls`).
pub struct Client<S = TcpStream> {
    stream: S,
    /// Bytes read from the socket that do not yet form a whole packet.
    inbox: Vec<u8>,
    /// Publishes received but not yet handed to the caller.
    pending: VecDeque<Vec<u8>>,
    next_packet_id: u16,
    keep_alive: Duration,
    last_sent: Instant,
}

impl Client<TcpStream> {
    /// Open a plain TCP connection, send CONNECT with a clean session, and wait for CONNACK.
    /// A `keep_alive_secs` of zero selects a default keep-alive of 60 seconds.
    pub async fn connect(
        addr: impl ToSocketAddrs,
        client_id: &str,
        keep_alive_secs: u16,
    ) -> Result<Self, MqttError> {
        let stream = TcpStream::connect(addr).await?;
        Self::handshake(stream, client_id, keep_alive_secs).await
    }
}

#[cfg(feature = "tls")]
impl Client<tokio_rustls::client::TlsStream<TcpStream>> {
    /// Open a TLS connection to `addr`, verify the broker as `server_name` against `config`,
    /// then perform the MQTT handshake. Use [`tls::client_config`] for a standard config.
    pub async fn connect_tls(
        addr: impl ToSocketAddrs,
        server_name: rustls::pki_types::ServerName<'static>,
        config: Arc<rustls::ClientConfig>,
        client_id: &str,
        keep_alive_secs: u16,
    ) -> Result<Self, MqttError> {
        let tcp = TcpStream::connect(addr).await?;
        let tls = tokio_rustls::TlsConnector::from(config)
            .connect(server_name, tcp)
            .await?;
        Self::handshake(tls, client_id, keep_alive_secs).await
    }
}

impl<S: AsyncReadExt + AsyncWriteExt + Unpin> Client<S> {
    async fn handshake(
        stream: S,
        client_id: &str,
        keep_alive_secs: u16,
    ) -> Result<Self, MqttError> {
        let keep_alive_secs = if keep_alive_secs == 0 {
            DEFAULT_KEEP_ALIVE_SECS
        } else {
            keep_alive_secs
        };
        let mut client = Client {
            stream,
            inbox: Vec::new(),
            pending: VecDeque::new(),
            next_packet_id: 1,
            keep_alive: Duration::from_secs(u64::from(keep_alive_secs)),
            last_sent: Instant::now(),
        };

        let mut connect = ConnectPacket::new(client_id.to_string());
        connect.set_keep_alive(keep_alive_secs);
        connect.set_clean_session(true);
        client.send(VariablePacket::ConnectPacket(connect)).await?;

        match client.read_packet().await? {
            VariablePacket::ConnackPacket(ack) => {
                let code = ack.connect_return_code();
                if matches!(
                    code,
                    mqtt::control::variable_header::ConnectReturnCode::ConnectionAccepted
                ) {
                    Ok(client)
                } else {
                    Err(MqttError::Refused(format!("{code:?}")))
                }
            }
            _ => Err(MqttError::Unexpected("expected CONNACK")),
        }
    }

    /// Subscribe to `topic` (wildcards allowed) at QoS 1 and wait for the SUBACK. Publishes
    /// that arrive before the SUBACK are kept and returned by [`Client::next_payload`].
    pub async fn subscribe(&mut self, topic: &str) -> Result<(), MqttError> {
        let filter = TopicFilter::new(topic).map_err(|e| MqttError::Topic(format!("{e:?}")))?;
        let id = self.packet_id();
        let subscribe = SubscribePacket::new(id, vec![(filter, QualityOfService::Level1)]);
        self.send(VariablePacket::SubscribePacket(subscribe))
            .await?;
        loop {
            let packet = self.read_packet().await?;
            if let VariablePacket::SubackPacket(ack) = &packet
                && ack.packet_identifier() == id
            {
                return Ok(());
            }
            self.dispatch(packet).await?;
        }
    }

    /// Publish `payload` to `topic` at QoS 0 (fire and forget).
    pub async fn publish(
        &mut self,
        topic: &str,
        payload: impl Into<Vec<u8>>,
    ) -> Result<(), MqttError> {
        let topic = TopicName::new(topic).map_err(|e| MqttError::Topic(format!("{e:?}")))?;
        let packet = PublishPacket::new(topic, QoSWithPacketIdentifier::Level0, payload);
        self.send(VariablePacket::PublishPacket(packet)).await
    }

    /// Wait for the next publish and return its payload. While waiting, keep-alive pings are
    /// sent when the connection has been idle for a full keep-alive interval, and QoS 1
    /// publishes are acknowledged. Returns [`MqttError::Closed`] when the broker disconnects.
    pub async fn next_payload(&mut self) -> Result<Vec<u8>, MqttError> {
        loop {
            if let Some(payload) = self.pending.pop_front() {
                return Ok(payload);
            }
            let ping_at = self.last_sent + self.keep_alive;
            tokio::select! {
                packet = self.read_packet() => {
                    let packet = packet?;
                    self.dispatch(packet).await?;
                }
                _ = tokio::time::sleep_until(ping_at) => {
                    self.send(VariablePacket::PingreqPacket(PingreqPacket::new())).await?;
                }
            }
        }
    }

    /// Send DISCONNECT and close the connection.
    pub async fn disconnect(mut self) -> Result<(), MqttError> {
        self.send(VariablePacket::DisconnectPacket(DisconnectPacket::new()))
            .await?;
        self.stream.shutdown().await?;
        Ok(())
    }

    fn packet_id(&mut self) -> u16 {
        let id = self.next_packet_id;
        self.next_packet_id = if id == u16::MAX { 1 } else { id + 1 };
        id
    }

    async fn send(&mut self, packet: VariablePacket) -> Result<(), MqttError> {
        let mut buf = Vec::new();
        packet
            .encode(&mut buf)
            .map_err(|e| MqttError::Malformed(e.to_string()))?;
        self.stream.write_all(&buf).await?;
        self.last_sent = Instant::now();
        Ok(())
    }

    async fn dispatch(&mut self, packet: VariablePacket) -> Result<(), MqttError> {
        match packet {
            VariablePacket::PublishPacket(publish) => {
                match publish.qos() {
                    QoSWithPacketIdentifier::Level0 => {}
                    QoSWithPacketIdentifier::Level1(id) => {
                        self.send(VariablePacket::PubackPacket(PubackPacket::new(id)))
                            .await?;
                    }
                    QoSWithPacketIdentifier::Level2(_) => {
                        return Err(MqttError::Unexpected("QoS 2 publishes are not supported"));
                    }
                }
                self.pending.push_back(publish.payload().to_vec());
                Ok(())
            }
            VariablePacket::DisconnectPacket(_) => Err(MqttError::Closed),
            // PINGRESP, SUBACK and other acknowledgements need no action here.
            _ => Ok(()),
        }
    }

    /// Read one complete packet. Cancel-safe: partial bytes stay in `inbox` between calls.
    async fn read_packet(&mut self) -> Result<VariablePacket, MqttError> {
        loop {
            if let Some(packet) = self.try_parse()? {
                return Ok(packet);
            }
            let read = self.stream.read_buf(&mut self.inbox).await?;
            if read == 0 {
                return Err(MqttError::Closed);
            }
        }
    }

    /// Parse one packet from `inbox` if it holds a whole one.
    fn try_parse(&mut self) -> Result<Option<VariablePacket>, MqttError> {
        // Fixed header: type byte, then a variable-length "remaining length" of up to 4 bytes.
        let mut remaining = 0usize;
        let mut multiplier = 1usize;
        let mut index = 1usize;
        loop {
            let Some(&byte) = self.inbox.get(index) else {
                return Ok(None);
            };
            remaining += usize::from(byte & 0x7f) * multiplier;
            multiplier *= 128;
            index += 1;
            if byte & 0x80 == 0 {
                break;
            }
            if index > 4 {
                return Err(MqttError::Malformed(
                    "remaining length longer than 4 bytes".into(),
                ));
            }
        }
        if remaining > MAX_PACKET_BYTES {
            return Err(MqttError::Malformed(format!(
                "packet of {remaining} bytes exceeds the limit"
            )));
        }
        let total = index + remaining;
        if self.inbox.len() < total {
            return Ok(None);
        }
        let frame: Vec<u8> = self.inbox.drain(..total).collect();
        VariablePacket::decode(&mut Cursor::new(frame))
            .map(Some)
            .map_err(|e| MqttError::Malformed(e.to_string()))
    }
}
