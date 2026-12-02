//! End-to-end tests against a tiny in-process broker that speaks raw MQTT 3.1.1.

mod common;

use std::time::Duration;

use common::{read_frame, write_packet};

use mqtt::TopicName;
use mqtt::control::variable_header::ConnectReturnCode;
use mqtt::packet::suback::SubscribeReturnCode;
use mqtt::packet::{
    ConnackPacket, PublishPacket, QoSWithPacketIdentifier, SubackPacket, VariablePacket,
};
use tokio::net::{TcpListener, TcpStream};
use tpt_erp_mqtt::Client;

async fn accept_connect(listener: &TcpListener) -> TcpStream {
    let (mut sock, _) = listener.accept().await.unwrap();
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
    sock
}

#[tokio::test]
async fn subscribes_receives_a_qos1_publish_and_acknowledges_it() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let broker = tokio::spawn(async move {
        let mut sock = accept_connect(&listener).await;
        let pid = match read_frame(&mut sock).await {
            VariablePacket::SubscribePacket(s) => s.packet_identifier(),
            other => panic!("expected SUBSCRIBE, got {other:?}"),
        };
        write_packet(
            &mut sock,
            VariablePacket::SubackPacket(SubackPacket::new(
                pid,
                vec![SubscribeReturnCode::MaximumQoSLevel1],
            )),
        )
        .await;
        let publish = PublishPacket::new(
            TopicName::new("gps/v1").unwrap(),
            QoSWithPacketIdentifier::Level1(7),
            b"hello".to_vec(),
        );
        write_packet(&mut sock, VariablePacket::PublishPacket(publish)).await;
        match read_frame(&mut sock).await {
            VariablePacket::PubackPacket(ack) => assert_eq!(ack.packet_identifier(), 7),
            other => panic!("expected PUBACK, got {other:?}"),
        }
    });

    let mut client = Client::connect(addr, "test-client", 30).await.unwrap();
    client.subscribe("gps/#").await.unwrap();
    assert_eq!(client.next_payload().await.unwrap(), b"hello");
    broker.await.unwrap();
}

#[tokio::test]
async fn sends_a_keep_alive_ping_when_idle() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let client = tokio::spawn(async move {
        let mut client = Client::connect(addr, "idle-client", 1).await.unwrap();
        // Nothing is published, so this only returns when the test ends the wait.
        let _ = tokio::time::timeout(Duration::from_secs(4), client.next_payload()).await;
    });

    let mut sock = accept_connect(&listener).await;
    let frame = tokio::time::timeout(Duration::from_secs(4), read_frame(&mut sock))
        .await
        .expect("a PINGREQ should arrive within the keep-alive interval");
    assert!(matches!(frame, VariablePacket::PingreqPacket(_)));
    client.await.unwrap();
}

#[tokio::test]
async fn reports_a_refused_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let _ = read_frame(&mut sock).await;
        write_packet(
            &mut sock,
            VariablePacket::ConnackPacket(ConnackPacket::new(
                false,
                ConnectReturnCode::NotAuthorized,
            )),
        )
        .await;
    });
    let err = Client::connect(addr, "denied", 30)
        .await
        .err()
        .expect("connect should fail");
    assert!(
        matches!(err, tpt_erp_mqtt::MqttError::Refused(_)),
        "got {err:?}"
    );
}
