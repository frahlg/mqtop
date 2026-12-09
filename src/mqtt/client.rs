#![allow(dead_code)]

use anyhow::{Context, Result};
use rumqttc::tokio_rustls::rustls::{self, ClientConfig, RootCertStore};
use rumqttc::{
    AsyncClient, ConnectionError, Event, LastWill, MqttOptions, Packet, QoS, StateError,
    TlsConfiguration, Transport,
};
use std::sync::Arc;
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, RwLock};
use tracing::{debug, error, info, warn};

use crate::config::MqttServerConfig;
use crate::mqtt::message::MqttMessage;
use crate::mqtt::resilience::{BackoffStrategy, ConnectionHealth};
use crate::state::Stats;

/// Connection state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
}

/// Events from the MQTT client
#[derive(Debug)]
pub enum MqttEvent {
    Message(MqttMessage),
    StateChange(ConnectionState),
    Error(String),
}

pub struct MqttClient {
    client: AsyncClient,
    config: Arc<MqttServerConfig>,
    health: Arc<RwLock<ConnectionHealth>>,
}

impl MqttClient {
    /// Create a new MQTT client and start the event loop
    pub async fn connect(
        config: MqttServerConfig,
        event_tx: mpsc::UnboundedSender<MqttEvent>,
    ) -> Result<Self> {
        Self::connect_with_backoff(config, event_tx, BackoffStrategy::default()).await
    }

    /// Create a new MQTT client with custom backoff strategy
    pub async fn connect_with_backoff(
        config: MqttServerConfig,
        event_tx: mpsc::UnboundedSender<MqttEvent>,
        backoff: BackoffStrategy,
    ) -> Result<Self> {
        let config = Arc::new(config);
        let health = Arc::new(RwLock::new(ConnectionHealth::new(backoff)));

        // Build MQTT options with client_id based on configuration
        let unique_client_id =
            Self::generate_client_id(&config.client_id, config.use_exact_client_id);
        info!("Connecting with client_id: {}", unique_client_id);
        let mut mqttoptions = MqttOptions::new(&unique_client_id, &config.host, config.port);

        // Set authentication: username (defaults to client_id), password = token
        mqttoptions.set_credentials(config.get_username(), config.get_token());
        mqttoptions.set_keep_alive(Duration::from_secs(config.keep_alive_secs));

        // Set clean session from config
        mqttoptions.set_clean_session(config.clean_session);

        // Configure Last Will and Testament if provided
        if let Some(lwt_topic) = &config.lwt_topic {
            if !lwt_topic.is_empty() {
                let lwt_payload = config.lwt_payload.clone().unwrap_or_default();
                let lwt_qos = match config.lwt_qos {
                    0 => QoS::AtMostOnce,
                    2 => QoS::ExactlyOnce,
                    _ => QoS::AtLeastOnce,
                };
                let last_will = LastWill::new(lwt_topic, lwt_payload, lwt_qos, config.lwt_retain);
                mqttoptions.set_last_will(last_will);
                info!("Configured LWT on topic: {}", lwt_topic);
            }
        }

        // Configure TLS if enabled
        if config.use_tls {
            let transport = Self::build_tls_transport(&config)?;
            mqttoptions.set_transport(transport);
        }

        // Increase capacity for high-throughput scenarios
        mqttoptions.set_inflight(100);

        // rumqttc defaults to 10 KiB. A larger incoming packet is a fatal error
        // that drops the connection, so use the configured limit.
        mqttoptions.set_max_packet_size(config.max_packet_size, config.max_packet_size);

        let (client, mut eventloop) = AsyncClient::new(mqttoptions, 1000);

        let health_clone = Arc::clone(&health);
        let event_tx_clone = event_tx.clone();
        let subscribe_topic = config.subscribe_topic.clone();
        let subscribe_qos = match config.subscribe_qos {
            0 => QoS::AtMostOnce,
            2 => QoS::ExactlyOnce,
            _ => QoS::AtLeastOnce,
        };
        let client_clone = client.clone();
        let use_exact_client_id = config.use_exact_client_id;
        let keep_alive_secs = config.keep_alive_secs;
        let max_packet_size = config.max_packet_size;

        // Spawn the event loop handler
        tokio::spawn(async move {
            loop {
                match eventloop.poll().await {
                    Ok(notification) => {
                        match notification {
                            Event::Incoming(Packet::Publish(publish)) => {
                                let msg = MqttMessage::new(
                                    publish.topic.to_string(),
                                    publish.payload.to_vec(),
                                    publish.qos as u8,
                                    publish.retain,
                                );
                                let _ = event_tx_clone.send(MqttEvent::Message(msg));
                            }
                            Event::Incoming(Packet::ConnAck(connack)) => {
                                info!("Connected to MQTT broker: {:?}", connack);
                                health_clone.write().await.record_success();
                                let _ = event_tx_clone
                                    .send(MqttEvent::StateChange(ConnectionState::Connected));

                                // Subscribe after connection is established
                                info!(
                                    "Subscribing to: {} with QoS {:?}",
                                    subscribe_topic, subscribe_qos
                                );
                                if let Err(e) = client_clone
                                    .subscribe(&subscribe_topic, subscribe_qos)
                                    .await
                                {
                                    error!("Failed to subscribe: {:?}", e);
                                    let _ = event_tx_clone.send(MqttEvent::Error(format!(
                                        "Subscribe failed: {:?}",
                                        e
                                    )));
                                }
                            }
                            Event::Incoming(Packet::SubAck(suback)) => {
                                info!("Subscription acknowledged: {:?}", suback);
                            }
                            Event::Incoming(Packet::PingResp) => {
                                debug!("Ping response received");
                            }
                            Event::Outgoing(_) => {
                                // Outgoing events, usually not interesting
                            }
                            other => {
                                debug!("MQTT event: {:?}", other);
                            }
                        }
                    }
                    Err(e) => {
                        let error_str = describe_connection_error(&e, max_packet_size);
                        error!("MQTT connection error: {}", error_str);

                        let mut health = health_clone.write().await;
                        health.record_failure(error_str.clone());

                        let _ = event_tx_clone
                            .send(MqttEvent::StateChange(ConnectionState::Reconnecting));
                        let _ = event_tx_clone.send(MqttEvent::Error(error_str));

                        // Check if we should continue reconnecting
                        if !health.should_reconnect() {
                            error!("Max reconnection attempts reached, giving up");
                            let _ = event_tx_clone
                                .send(MqttEvent::StateChange(ConnectionState::Disconnected));
                            break;
                        }

                        // Get backoff delay
                        if let Some(mut delay) = health.next_reconnect_delay() {
                            // When using exact client ID, ensure minimum delay to let broker
                            // clean up old session and avoid session takeover kick loops
                            if use_exact_client_id {
                                let min_delay = Duration::from_secs(keep_alive_secs + 2);
                                if delay < min_delay {
                                    delay = min_delay;
                                    info!(
                                        "Using extended delay for exact client ID (keep_alive + 2s)"
                                    );
                                }
                            }
                            warn!(
                                "Reconnecting in {:?} (attempt {}, total reconnects: {})",
                                delay,
                                health.failure_count(),
                                health.total_reconnects()
                            );
                            drop(health); // Release lock before sleeping
                            tokio::time::sleep(delay).await;
                        }
                    }
                }
            }
        });

        let mqtt_client = Self {
            client,
            config,
            health,
        };

        let _ = event_tx.send(MqttEvent::StateChange(ConnectionState::Connecting));

        Ok(mqtt_client)
    }

    /// Subscribe to the configured topic pattern
    pub async fn subscribe(&self) -> Result<()> {
        info!("Subscribing to: {}", self.config.subscribe_topic);
        self.client
            .subscribe(&self.config.subscribe_topic, QoS::AtLeastOnce)
            .await?;
        Ok(())
    }

    /// Subscribe to a specific topic
    pub async fn subscribe_topic(&self, topic: &str) -> Result<()> {
        info!("Subscribing to: {}", topic);
        self.client.subscribe(topic, QoS::AtLeastOnce).await?;
        Ok(())
    }

    /// Unsubscribe from a topic
    pub async fn unsubscribe(&self, topic: &str) -> Result<()> {
        info!("Unsubscribing from: {}", topic);
        self.client.unsubscribe(topic).await?;
        Ok(())
    }

    /// Publish a message
    pub async fn publish(&self, topic: &str, payload: &[u8], qos: QoS, retain: bool) -> Result<()> {
        self.client.publish(topic, qos, retain, payload).await?;
        Ok(())
    }

    /// Disconnect from the broker
    pub async fn disconnect(&self) -> Result<()> {
        self.client.disconnect().await?;
        Ok(())
    }

    /// Check if the connection is healthy
    pub async fn is_healthy(&self) -> bool {
        self.health.read().await.is_healthy()
    }

    /// Get connection health statistics
    pub async fn health_stats(&self) -> (u64, u64, u32) {
        let health = self.health.read().await;
        (
            health.total_connections(),
            health.total_reconnects(),
            health.failure_count(),
        )
    }

    /// Get the last error message if any
    pub async fn last_error(&self) -> Option<String> {
        self.health.read().await.last_error().map(|s| s.to_string())
    }

    /// Build TLS transport based on configuration
    fn build_tls_transport(config: &MqttServerConfig) -> Result<Transport> {
        use rustls_pemfile::{certs, private_key};
        use std::io::BufReader;

        // Build root certificate store
        let mut root_store = RootCertStore::empty();

        if let Some(ca_path) = &config.ca_cert {
            // Load custom CA certificate
            let ca_file = std::fs::File::open(ca_path)
                .with_context(|| format!("Failed to open CA certificate: {}", ca_path))?;
            let mut reader = BufReader::new(ca_file);
            let ca_certs = certs(&mut reader)
                .collect::<Result<Vec<_>, _>>()
                .with_context(|| format!("Failed to parse CA certificate: {}", ca_path))?;
            for cert in ca_certs {
                root_store
                    .add(cert)
                    .with_context(|| "Failed to add CA certificate to store")?;
            }
            info!("Loaded custom CA certificate from: {}", ca_path);
        } else {
            // Use system certificates
            let native_certs = rustls_native_certs::load_native_certs()
                .context("Failed to load native certificates")?;
            for cert in native_certs {
                root_store.add(cert).ok(); // Ignore individual cert errors
            }
        }

        // Build client config
        let builder = ClientConfig::builder().with_root_certificates(root_store);

        let client_config = if let (Some(cert_path), Some(key_path)) =
            (&config.client_cert, &config.client_key)
        {
            // Load client certificate for mTLS
            let cert_file = std::fs::File::open(cert_path)
                .with_context(|| format!("Failed to open client certificate: {}", cert_path))?;
            let mut cert_reader = BufReader::new(cert_file);
            let client_certs = certs(&mut cert_reader)
                .collect::<Result<Vec<_>, _>>()
                .with_context(|| format!("Failed to parse client certificate: {}", cert_path))?;

            let key_file = std::fs::File::open(key_path)
                .with_context(|| format!("Failed to open client key: {}", key_path))?;
            let mut key_reader = BufReader::new(key_file);
            let client_key = private_key(&mut key_reader)
                .with_context(|| format!("Failed to read client key: {}", key_path))?
                .ok_or_else(|| anyhow::anyhow!("No private key found in: {}", key_path))?;

            info!("Loaded client certificate for mTLS from: {}", cert_path);
            builder
                .with_client_auth_cert(client_certs, client_key)
                .context("Failed to configure client authentication")?
        } else {
            builder.with_no_client_auth()
        };

        // Handle insecure mode (skip certificate verification)
        let client_config = if config.tls_insecure {
            warn!("TLS certificate verification disabled - INSECURE!");
            // Create a new config that skips verification
            let mut dangerous_config = ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(InsecureCertVerifier))
                .with_no_client_auth();
            dangerous_config.alpn_protocols = client_config.alpn_protocols.clone();
            dangerous_config
        } else {
            client_config
        };

        Ok(Transport::tls_with_config(TlsConfiguration::Rustls(
            Arc::new(client_config),
        )))
    }

    /// Generate a client_id for MQTT connection
    /// - If use_exact_client_id is true: use client_id exactly as specified
    /// - If use_exact_client_id is false and client_id is empty: generate "mqtop-{timestamp}"
    /// - If use_exact_client_id is false and client_id is set: append "-{timestamp}" for reconnect safety
    fn generate_client_id(configured_id: &str, use_exact: bool) -> String {
        if use_exact {
            // User wants exact client_id (for auth purposes or persistent sessions)
            return configured_id.to_string();
        }

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() % 100000)
            .unwrap_or(0);

        if configured_id.trim().is_empty() {
            format!("mqtop-{}", timestamp)
        } else {
            // Append timestamp suffix for reconnect safety
            format!("{}-{}", configured_id, timestamp)
        }
    }
}

/// Format a connection error for the log and the UI.
/// An oversized packet gets a hint: if the message is retained, the broker
/// resends it on every reconnect and the error repeats until the limit is raised.
fn describe_connection_error(err: &ConnectionError, max_packet_size: usize) -> String {
    match err {
        ConnectionError::MqttState(StateError::Deserialization(
            rumqttc::mqttbytes::Error::PayloadSizeLimitExceeded(size),
        )) => format!(
            "Message too large: {} > max {} (max_packet_size = {} bytes). \
             Raise max_packet_size in config.toml or narrow subscribe_topic",
            Stats::format_bytes(*size as u64),
            Stats::format_bytes(max_packet_size as u64),
            max_packet_size
        ),
        other => format!("{:?}", other),
    }
}

/// Certificate verifier that accepts any certificate (INSECURE - for testing only)
#[derive(Debug)]
struct InsecureCertVerifier;

impl rustls::client::danger::ServerCertVerifier for InsecureCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::ECDSA_NISTP521_SHA512,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
            rustls::SignatureScheme::ED25519,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_MAX_PACKET_SIZE;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn test_config(port: u16, max_packet_size: usize) -> MqttServerConfig {
        let toml = format!(
            "name = \"test\"\nhost = \"127.0.0.1\"\nport = {}\nclient_id = \"mqtop-test\"\nmax_packet_size = {}\n",
            port, max_packet_size
        );
        toml::from_str(&toml).unwrap()
    }

    /// Read one MQTT packet, return (first header byte, body)
    async fn read_packet(stream: &mut TcpStream) -> (u8, Vec<u8>) {
        let byte1 = stream.read_u8().await.unwrap();
        let mut len = 0usize;
        let mut shift = 0;
        loop {
            let b = stream.read_u8().await.unwrap();
            len |= ((b & 0x7f) as usize) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).await.unwrap();
        (byte1, body)
    }

    fn encode_len(mut len: usize, out: &mut Vec<u8>) {
        loop {
            let mut b = (len % 128) as u8;
            len /= 128;
            if len > 0 {
                b |= 0x80;
            }
            out.push(b);
            if len == 0 {
                break;
            }
        }
    }

    /// Minimal broker: accept CONNECT, ack SUBSCRIBE, then send one retained
    /// QoS 0 message with `payload_len` bytes.
    async fn fake_broker_with_retained(payload_len: usize) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (connect, _) = read_packet(&mut stream).await;
            assert_eq!(connect >> 4, 1, "expected CONNECT");
            stream.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();

            let (subscribe, body) = read_packet(&mut stream).await;
            assert_eq!(subscribe >> 4, 8, "expected SUBSCRIBE");
            stream
                .write_all(&[0x90, 0x03, body[0], body[1], 0x01])
                .await
                .unwrap();

            let topic = b"test/large";
            let mut publish = vec![0x31]; // PUBLISH, QoS 0, retain
            encode_len(2 + topic.len() + payload_len, &mut publish);
            publish.extend_from_slice(&(topic.len() as u16).to_be_bytes());
            publish.extend_from_slice(topic);
            publish.resize(publish.len() + payload_len, b'x');
            stream.write_all(&publish).await.unwrap();

            // Keep the connection open until the client goes away
            let mut buf = [0u8; 1024];
            while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {}
        });
        port
    }

    #[tokio::test]
    async fn receives_message_larger_than_1_mib_with_default_limit() {
        let payload_len = 2 * 1024 * 1024;
        let port = fake_broker_with_retained(payload_len).await;
        let config = test_config(port, DEFAULT_MAX_PACKET_SIZE);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _client = MqttClient::connect(config, tx).await.unwrap();

        let received = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match rx.recv().await.expect("event channel closed") {
                    MqttEvent::Message(msg) => break msg,
                    MqttEvent::Error(err) => panic!("unexpected error: {}", err),
                    MqttEvent::StateChange(_) => {}
                }
            }
        })
        .await
        .expect("timed out waiting for message");

        assert_eq!(received.topic, "test/large");
        assert_eq!(received.payload_size(), payload_len);
        assert!(received.retain);
    }

    #[tokio::test]
    async fn oversized_message_reports_clear_error() {
        let port = fake_broker_with_retained(2 * 1024 * 1024).await;
        let config = test_config(port, 1024 * 1024);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _client = MqttClient::connect(config, tx).await.unwrap();

        let err = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match rx.recv().await.expect("event channel closed") {
                    MqttEvent::Error(err) => break err,
                    MqttEvent::Message(_) => panic!("oversized message should not arrive"),
                    MqttEvent::StateChange(_) => {}
                }
            }
        })
        .await
        .expect("timed out waiting for error");

        assert!(err.starts_with("Message too large: 2.00 MB > max 1.00 MB"));
        assert!(err.contains("max_packet_size = 1048576 bytes"));
    }
}
