//! TLS loopback tests: the client uses tpt-crypto-rustls, and a rustls server uses
//! rustls-rustcrypto (dev-only) with the test-only certificates in `tests/fixtures`.
#![cfg(feature = "tls")]

mod common;

use std::sync::Arc;

use common::{read_frame, write_packet};
use mqtt::TopicName;
use mqtt::control::variable_header::ConnectReturnCode;
use mqtt::packet::{
    ConnackPacket, PublishPacket, QoSWithPacketIdentifier, SubackPacket, VariablePacket,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject};
use rustls::{RootCertStore, ServerConfig};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tpt_erp_mqtt::{Client, tls};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

fn read(name: &str) -> Vec<u8> {
    std::fs::read(format!("{FIXTURES}/{name}")).expect("fixture present")
}

fn server_acceptor() -> TlsAcceptor {
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(&read("leaf_p256.pem"))
            .collect::<Result<_, _>>()
            .unwrap();
    let key = PrivateKeyDer::from_pem_slice(&read("leaf_p256.key")).unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

fn trusted_test_ca() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(&read("ca_p256.pem")) {
        roots.add(cert.unwrap()).unwrap();
    }
    roots
}

#[tokio::test]
async fn subscribes_and_receives_over_tls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = server_acceptor();

    let broker = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut sock = acceptor.accept(tcp).await.expect("TLS handshake succeeds");
        assert!(matches!(
            read_frame(&mut sock).await,
            VariablePacket::ConnectPacket(_)
        ));
        write_packet(
            &mut sock,
            VariablePacket::ConnackPacket(ConnackPacket::new(
                false,
                ConnectReturnCode::ConnectionAccepted,
            )),
        )
        .await;
        let pid = match read_frame(&mut sock).await {
            VariablePacket::SubscribePacket(s) => s.packet_identifier(),
            other => panic!("expected SUBSCRIBE, got {other:?}"),
        };
        write_packet(
            &mut sock,
            VariablePacket::SubackPacket(SubackPacket::new(
                pid,
                vec![mqtt::packet::suback::SubscribeReturnCode::MaximumQoSLevel1],
            )),
        )
        .await;
        let publish = PublishPacket::new(
            TopicName::new("gps/v1").unwrap(),
            QoSWithPacketIdentifier::Level0,
            b"secure".to_vec(),
        );
        write_packet(&mut sock, VariablePacket::PublishPacket(publish)).await;
    });

    let config = tls::client_config_with_roots(trusted_test_ca()).unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let mut client = Client::connect_tls(addr, name, config, "tls-client", 30)
        .await
        .unwrap();
    client.subscribe("gps/#").await.unwrap();
    assert_eq!(client.next_payload().await.unwrap(), b"secure");
    broker.await.unwrap();
}

#[tokio::test]
async fn refuses_a_broker_certificate_from_an_untrusted_ca() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = server_acceptor();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let _ = acceptor.accept(tcp).await; // the client aborts the handshake
    });

    // The default (Mozilla) roots do not include the test CA, so verification must fail.
    let config = tls::client_config().unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let result = Client::connect_tls(addr, name, config, "untrusted", 30).await;
    assert!(
        matches!(result, Err(tpt_erp_mqtt::MqttError::Io(_))),
        "got {:?}",
        result.err()
    );
}
