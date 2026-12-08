//! The MQTT transport, behind two small traits so the session logic runs against an in-process fake printer
//! in tests and against `rumqttc` for real.
//!
//! A connection is one MQTT session: when it ends (`Incoming::Closed`) the session layer builds a new one and
//! registers again, so nothing here reconnects on its own.

use crate::config::AccessCode;
use async_trait::async_trait;
use rumqttc::{AsyncClient, ConnectReturnCode, ConnectionError, Event, MqttOptions, Packet, QoS};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// What a connection delivers.
#[derive(Debug)]
pub(crate) enum Incoming {
    Message {
        topic: String,
        payload: Vec<u8>,
    },
    SubAck,
    /// The connection is over (error text). Nothing follows.
    Closed(String),
}

#[derive(Debug)]
pub(crate) enum ConnectError {
    /// The broker could not be reached.
    Unreachable(String),
    /// It answered and said no (a wrong access code).
    Refused(String),
}

#[async_trait]
pub(crate) trait MqttConn: Send {
    async fn subscribe(&mut self, topic: &str) -> Result<(), String>;
    async fn publish(&mut self, topic: &str, payload: Vec<u8>) -> Result<(), String>;
    /// The next event. Cancel-safe.
    async fn next(&mut self) -> Incoming;
}

#[async_trait]
pub(crate) trait MqttConnector: Send + Sync {
    async fn connect(&self, client_id: &str) -> Result<Box<dyn MqttConn>, ConnectError>;
}

/// Connects with `rumqttc`: MQTT 3.1.1, user `elegoo`, password = the access code.
pub(crate) struct RumqttConnector {
    pub host: String,
    pub port: u16,
    pub access_code: AccessCode,
    pub connect_timeout: Duration,
}

struct RumqttConn {
    client: AsyncClient,
    events: mpsc::Receiver<Incoming>,
    poller: JoinHandle<()>,
}

impl Drop for RumqttConn {
    fn drop(&mut self) {
        let _ = self.client.try_disconnect();
        self.poller.abort();
    }
}

#[async_trait]
impl MqttConnector for RumqttConnector {
    async fn connect(&self, client_id: &str) -> Result<Box<dyn MqttConn>, ConnectError> {
        let mut opts = MqttOptions::new(client_id, &self.host, self.port);
        opts.set_credentials("elegoo", self.access_code.expose());
        opts.set_keep_alive(Duration::from_secs(30));
        opts.set_clean_session(true);
        // A history or file-list reply can be larger than rumqttc's 10 kB default.
        opts.set_max_packet_size(1 << 20, 1 << 20);
        let (client, mut eventloop) = AsyncClient::new(opts, 64);

        // Wait for the broker's CONNACK here, so a wrong code is told apart from an unreachable printer.
        let connack = async {
            loop {
                match eventloop.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(ack))) => {
                        return if ack.code == ConnectReturnCode::Success {
                            Ok(())
                        } else {
                            Err(ConnectError::Refused(format!(
                                "the printer refused the MQTT login ({:?}): check the access code",
                                ack.code
                            )))
                        };
                    }
                    Ok(_) => {}
                    Err(ConnectionError::ConnectionRefused(code)) => {
                        return Err(ConnectError::Refused(format!(
                            "the printer refused the MQTT login ({code:?}): check the access code"
                        )));
                    }
                    Err(e) => return Err(ConnectError::Unreachable(e.to_string())),
                }
            }
        };
        match tokio::time::timeout(self.connect_timeout, connack).await {
            Err(_) => {
                return Err(ConnectError::Unreachable(format!(
                    "no MQTT answer from {}:{} within {:?}",
                    self.host, self.port, self.connect_timeout
                )));
            }
            Ok(Err(e)) => return Err(e),
            Ok(Ok(())) => {}
        }

        let (tx, events) = mpsc::channel(64);
        let poller = tokio::spawn(async move {
            loop {
                let item = match eventloop.poll().await {
                    Ok(Event::Incoming(Packet::Publish(p))) => Incoming::Message {
                        topic: p.topic,
                        payload: p.payload.to_vec(),
                    },
                    Ok(Event::Incoming(Packet::SubAck(_))) => Incoming::SubAck,
                    Ok(_) => continue,
                    Err(e) => {
                        let _ = tx.send(Incoming::Closed(e.to_string())).await;
                        return;
                    }
                };
                if tx.send(item).await.is_err() {
                    return;
                }
            }
        });
        Ok(Box::new(RumqttConn {
            client,
            events,
            poller,
        }))
    }
}

#[async_trait]
impl MqttConn for RumqttConn {
    async fn subscribe(&mut self, topic: &str) -> Result<(), String> {
        self.client
            .subscribe(topic, QoS::AtLeastOnce)
            .await
            .map_err(|e| e.to_string())
    }

    async fn publish(&mut self, topic: &str, payload: Vec<u8>) -> Result<(), String> {
        self.client
            .publish(topic, QoS::AtLeastOnce, false, payload)
            .await
            .map_err(|e| e.to_string())
    }

    async fn next(&mut self) -> Incoming {
        self.events
            .recv()
            .await
            .unwrap_or_else(|| Incoming::Closed("the MQTT task ended".into()))
    }
}
