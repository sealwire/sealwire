use std::{
    fs,
    net::SocketAddr,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use relay_http::build_content_security_policy;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};

use super::*;
use crate::auth::BrokerAuthMode;
use crate::join_ticket::{JoinTicketClaims, JoinTicketKey};

use crate::public_control::{
    client_claim_message, relay_control_message, relay_control_request_sha256, relay_join_message,
    relay_ws_ticket_message, AccessReleaseRequest, AccessReleaseResponse, ClientClaimRequest,
    ClientClaimResponse, ClientGrantRequest, ClientGrantResponse, ClientIdentityRevokeResponse,
    ClientIdentityRotateResponse, ClientRelaysResponse, ClientSessionResponse,
    DeviceGrantBulkRevokeRequest, DeviceGrantBulkRevokeResponse, DeviceGrantRequest,
    DeviceGrantResponse, DeviceGrantRevokeRequest, DeviceGrantRevokeResponse,
    DeviceSessionResponse, DeviceWsTokenResponse, PairingWsTokenRequest, PairingWsTokenResponse,
    PublicControlPlane, RelayControlChallengeRequest, RelayControlChallengeResponse,
    RelayEnrollmentChallengeRequest, RelayEnrollmentChallengeResponse,
    RelayEnrollmentCompleteRequest, RelayEnrollmentResponse, RelayWsTokenChallengeRequest,
    RelayWsTokenChallengeResponse, RelayWsTokenRequest, RelayWsTokenResponse,
    RELAY_CONTROL_CHALLENGE_HEADER, RELAY_CONTROL_SIGNATURE_HEADER,
};

const RATE_LIMIT_CHURN_TEST_KEYS: usize = 1_024;

#[test]
fn publish_log_fields_are_bounded_without_changing_payload() {
    for value in ["a".repeat(60_000), "中🦀".repeat(8_000)] {
        let prefix: String = value.chars().take(64).collect();
        let payload = json!({"kind": value});
        assert_eq!(
            summarize_published_payload(&payload),
            format!("kind={prefix}")
        );
        assert_eq!(payload["kind"], value);

        let payload = json!({
            "kind": "encrypted_session_snapshot",
            "target_peer_id": value,
            "device_id": value,
        });
        assert_eq!(
            summarize_published_payload(&payload),
            format!("kind=encrypted_session_snapshot target_peer_id={prefix} device_id={prefix}")
        );
        let payload = json!({
            "kind": "targeted_messages",
            "messages": [{"payload": {"kind": value}}],
        });
        assert_eq!(
            summarize_published_payload(&payload),
            format!("kind=targeted_messages target_count=1 inner_kinds={prefix}")
        );
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_socket_writes_time_out() {
    let mut sender = Box::pin(futures_util::sink::unfold(
        (),
        |(), _: super::Message| async {
            std::future::pending::<Result<(), std::io::Error>>().await
        },
    ));
    let error = send_socket_message(&mut sender, super::Message::text("hello"))
        .await
        .expect_err("a stalled writer must time out");
    assert!(error.contains("timed out"));
}

#[tokio::test(flavor = "current_thread")]
async fn surface_batch_flood_is_rejected_without_disconnecting_recipients() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let address = spawn_app().await;
        let relay_url = websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Relay,
            Some("relay-1"),
            JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
        );
        let (mut relay, _) = connect_async(&relay_url).await.unwrap();
        next_server_message(&mut relay).await;
        let surface_url = websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::pairing_surface_join("room-a", "pairing-flood", u64::MAX),
        );
        let (mut surface, _) = connect_async(&surface_url).await.unwrap();
        next_server_message(&mut surface).await;
        next_server_message(&mut relay).await;
        let other_url = websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::pairing_surface_join("room-a", "pairing-other", u64::MAX),
        );
        let (mut other, _) = connect_async(&other_url).await.unwrap();
        let other_id = match next_server_message(&mut other).await {
            ServerMessage::Welcome { peer_id, .. } => peer_id,
            message => panic!("expected welcome, got {message:?}"),
        };
        next_server_message(&mut relay).await;
        next_server_message(&mut surface).await;
        let batch = vec![json!({"target_peer_id":"relay-1", "payload":{"kind":"probe"}}); 400];
        for payload in [
            json!({"kind":"targeted_messages", "messages":batch}),
            json!({"kind":"probe", "target_peer_id":other_id}),
        ] {
            surface
                .send(Message::Text(
                    serde_json::to_string(&ClientMessage::Publish {
                        protocol_version: protocol::BROKER_PROTOCOL_VERSION,
                        payload,
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .unwrap();
            match next_server_message(&mut surface).await {
                ServerMessage::Error { code, .. } => assert_eq!(code, "invalid_publish"),
                message => panic!("expected rejected publish, got {message:?}"),
            }
        }
        surface
            .send(Message::Text(
                serde_json::to_string(&ClientMessage::Publish {
                    protocol_version: protocol::BROKER_PROTOCOL_VERSION,
                    payload: json!({"target_peer_id":"relay-1", "kind":"valid-probe"}),
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        match next_server_message(&mut relay).await {
            ServerMessage::Message {
                payload, from_role, ..
            } => {
                assert_eq!(from_role, protocol::PeerRole::Surface);
                assert_eq!(payload["kind"], "valid-probe");
            }
            message => {
                panic!("relay must stay connected with no queued attack prefix: {message:?}")
            }
        }
        relay
            .send(Message::Text(
                serde_json::to_string(&ClientMessage::Publish {
                    protocol_version: protocol::BROKER_PROTOCOL_VERSION,
                    payload: json!({"target_peer_id":other_id, "kind":"valid-reply"}),
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        match next_server_message(&mut other).await {
            ServerMessage::Message { payload, .. } => assert_eq!(payload["kind"], "valid-reply"),
            message => panic!(
                "other surface must stay connected without receiving the attack: {message:?}"
            ),
        }
    })
    .await
    .expect("flood rejection must not stall or close any recipient");
}

#[tokio::test(flavor = "current_thread")]
async fn an_overflowing_peer_disconnects_and_releases_its_seat_without_disrupting_others() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let broker = BrokerState::default();
        let address = spawn_app_with_state(
            broker.clone(),
            BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
            BrokerHardeningConfig {
                max_connections_per_ip: 3,
                max_total_connections: 3,
                ..BrokerHardeningConfig::default()
            },
            SecurityHeadersConfig::default(),
        )
        .await;
        let relay_url = websocket_url(
            address,
            "overflow-room",
            protocol::PeerRole::Relay,
            Some("relay-1"),
            JoinTicketClaims::relay_join("overflow-room", "relay-1", &seeded_relay_verify_key()),
        );
        let slow_url = websocket_url(
            address,
            "overflow-room",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::pairing_surface_join("overflow-room", "slow-pair", u64::MAX),
        );
        let healthy_url = websocket_url(
            address,
            "overflow-room",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::pairing_surface_join("overflow-room", "healthy-pair", u64::MAX),
        );
        let (mut relay, _) = connect_async(&relay_url).await.unwrap();
        assert!(matches!(
            next_server_message(&mut relay).await,
            ServerMessage::Welcome { .. }
        ));
        let (mut slow, _) = connect_async(&slow_url).await.unwrap();
        let slow_peer_id = match next_server_message(&mut slow).await {
            ServerMessage::Welcome { peer_id, .. } => peer_id,
            other => panic!("expected slow peer welcome, got {other:?}"),
        };
        next_server_message(&mut relay).await;
        let (mut healthy, _) = connect_async(&healthy_url).await.unwrap();
        assert!(matches!(
            next_server_message(&mut healthy).await,
            ServerMessage::Welcome { .. }
        ));
        next_server_message(&mut relay).await;
        next_server_message(&mut slow).await;

        // Prevent the socket task from draining until its queue is full,
        // so overflow does not depend on operating-system TCP buffer sizes.
        tokio::task::unconstrained(async {
            for index in 0..300 {
                broker
                    .publish(
                        "overflow-room",
                        "relay-1",
                        json!({
                            "kind": "targeted_messages",
                            "messages": [{
                                "target_peer_id": slow_peer_id,
                                "payload": {"kind": "probe", "index": index}
                            }]
                        }),
                    )
                    .await
                    .unwrap();
            }
        })
        .await;

        for stream in [&mut relay, &mut healthy] {
            match next_server_message(stream).await {
                ServerMessage::Presence { kind, peer, .. } => {
                    assert_eq!(kind, protocol::PresenceKind::Left);
                    assert_eq!(peer.peer_id, slow_peer_id);
                }
                other => panic!("expected overflow disconnect presence, got {other:?}"),
            }
        }
        while let Some(frame) = slow.next().await {
            match frame {
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(Message::Text(_)) => {}
                other => panic!("unexpected closing frame: {other:?}"),
            }
        }

        let (mut replacement, _) = connect_async(&slow_url)
            .await
            .expect("overflow must release the connection limit and pairing seat");
        match next_server_message(&mut replacement).await {
            ServerMessage::Welcome { peers, .. } => assert_eq!(peers.len(), 2),
            other => panic!("expected replacement welcome, got {other:?}"),
        }
        next_server_message(&mut relay).await;
        next_server_message(&mut healthy).await;
        healthy
            .send(Message::Text(
                serde_json::to_string(&ClientMessage::Publish {
                    protocol_version: protocol::BROKER_PROTOCOL_VERSION,
                    payload: json!({"kind": "probe", "target_peer_id": "relay-1", "healthy": true}),
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        match next_server_message(&mut relay).await {
            ServerMessage::Message { payload, .. } => assert_eq!(payload["healthy"], true),
            other => panic!("healthy peer must remain usable: {other:?}"),
        }
        relay.close(None).await.unwrap();
        healthy.close(None).await.unwrap();
        replacement.close(None).await.unwrap();
    })
    .await
    .expect("overflow handling must finish promptly");
}

async fn spawn_app() -> SocketAddr {
    spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await
}

async fn spawn_app_with(
    join_verifier: BrokerJoinVerifier,
    hardening: BrokerHardeningConfig,
    security_headers: SecurityHeadersConfig,
) -> SocketAddr {
    spawn_app_with_state(
        BrokerState::default(),
        join_verifier,
        hardening,
        security_headers,
    )
    .await
}

async fn spawn_app_with_state(
    broker: BrokerState,
    join_verifier: BrokerJoinVerifier,
    hardening: BrokerHardeningConfig,
    security_headers: SecurityHeadersConfig,
) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    let app = app_with_web_root_and_verifier_and_hardening(
        broker,
        test_web_root(),
        join_verifier,
        hardening,
        security_headers,
    );
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("broker should serve");
    });
    address
}

async fn spawn_public_mode_app() -> SocketAddr {
    spawn_public_mode_app_with(
        test_public_control_plane().await,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await
}

async fn spawn_public_mode_app_with(
    public_control: PublicControlPlane,
    hardening: BrokerHardeningConfig,
    security_headers: SecurityHeadersConfig,
) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    let app = app_with_web_root_and_verifier_and_hardening(
        BrokerState::default(),
        test_web_root(),
        BrokerJoinVerifier::PublicControlPlane(public_control),
        hardening,
        security_headers,
    );
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("broker should serve");
    });
    address
}

async fn read_server_message(
    stream: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> ServerMessage {
    let frame = stream
        .next()
        .await
        .expect("socket should stay open")
        .expect("frame should decode");
    let text = frame.into_text().expect("frame should be text");
    serde_json::from_str(&text).expect("server message should parse")
}

async fn next_server_message(
    stream: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> ServerMessage {
    let message = read_server_message(stream).await;
    let ServerMessage::RelayJoinChallenge {
        challenge_id,
        challenge,
        broker_origin,
        relay_id,
        broker_room_id,
        relay_peer_id,
        ticket_sha256,
        relay_verify_key,
    } = &message
    else {
        return message;
    };
    let Some(signing_key) = signing_key_for_verify_key(relay_verify_key) else {
        return message;
    };
    let bytes = relay_join_message(
        broker_origin,
        challenge_id,
        challenge,
        ticket_sha256,
        relay_id,
        broker_room_id,
        relay_peer_id,
    )
    .expect("relay join message should encode");
    let signature = STANDARD.encode(signing_key.sign(&bytes).to_bytes());
    stream
        .send(Message::Text(
            serde_json::to_string(&ClientMessage::RelayJoinProof {
                challenge_id: challenge_id.clone(),
                signature,
            })
            .expect("relay join proof should encode")
            .into(),
        ))
        .await
        .expect("relay join proof should send");
    read_server_message(stream).await
}

fn signing_key_for_verify_key(verify_key: &str) -> Option<SigningKey> {
    relay_signing_keys()
        .lock()
        .expect("relay signing keys")
        .values()
        .find(|key| STANDARD.encode(key.verifying_key().to_bytes()) == verify_key)
        .cloned()
}

async fn http_get(address: SocketAddr, path: &str) -> String {
    http_get_with_headers(address, path, &[]).await
}

async fn broker_health(address: SocketAddr) -> HealthResponse {
    let response = http_get(address, "/api/health").await;
    let (_, body) = response
        .split_once("\r\n\r\n")
        .expect("response should contain body");
    serde_json::from_str(body.trim()).expect("health body should parse")
}

async fn http_get_with_headers(
    address: SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
) -> String {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("tcp stream should connect");
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("request should write");

    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("response should read");
    response
}

fn remember_relay_signing_key(refresh_token: &str, signing_key: &SigningKey) {
    relay_signing_keys()
        .lock()
        .expect("relay signing keys")
        .insert(refresh_token.to_string(), signing_key.clone());
}

fn relay_signing_keys() -> &'static std::sync::Mutex<std::collections::HashMap<String, SigningKey>>
{
    static KEYS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, SigningKey>>,
    > = std::sync::OnceLock::new();
    KEYS.get_or_init(|| {
        let mut keys = std::collections::HashMap::new();
        keys.insert("relay-refresh-1".to_string(), seeded_relay_signing_key());
        std::sync::Mutex::new(keys)
    })
}

fn signing_key_for_bearer(bearer_token: &str) -> Option<SigningKey> {
    relay_signing_keys()
        .lock()
        .expect("relay signing keys")
        .get(bearer_token)
        .cloned()
}

fn privileged_control_path(path: &str) -> bool {
    path == "/api/public/devices"
        || path == "/api/public/clients/grants"
        || path == "/api/public/pairing/ws-token"
        || path == "/api/public/devices/revoke-others"
        || path == "/api/public/relay/access/release"
        || (path.starts_with("/api/public/devices/") && path.ends_with("/revoke"))
}

async fn send_public_post<TReq>(
    address: SocketAddr,
    path: &str,
    bearer_token: &str,
    request: &TReq,
) -> reqwest::Response
where
    TReq: serde::Serialize + ?Sized,
{
    let url = format!("http://{address}{path}");
    let client = relay_http::client::new();
    if privileged_control_path(path) {
        if let Some(signing_key) = signing_key_for_bearer(bearer_token) {
            let body = serde_json::to_vec(request).expect("control body should encode");
            let request_sha256 = relay_control_request_sha256(&body);
            let operation = format!("POST {path}");
            let challenge = client
                .post(format!(
                    "http://{address}/api/public/relay/control/challenge"
                ))
                .bearer_auth(bearer_token)
                .json(&RelayControlChallengeRequest {
                    operation: operation.clone(),
                    relay_id: serde_json::to_value(request)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("relay_id")
                                .and_then(|item| item.as_str())
                                .map(str::to_string)
                        })
                        .unwrap_or_default(),
                    broker_room_id: serde_json::to_value(request)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("broker_room_id")
                                .and_then(|item| item.as_str())
                                .map(str::to_string)
                        })
                        .unwrap_or_default(),
                    request_sha256: request_sha256.clone(),
                })
                .send()
                .await
                .expect("control challenge should send");
            if !challenge.status().is_success() {
                return challenge;
            }
            let challenge: RelayControlChallengeResponse = challenge
                .json()
                .await
                .expect("control challenge should decode");
            let message = relay_control_message(
                &challenge.broker_origin,
                &challenge.challenge_id,
                &challenge.challenge,
                &challenge.operation,
                &challenge.relay_id,
                &challenge.broker_room_id,
                &challenge.refresh_token_hash,
                &challenge.request_sha256,
            )
            .expect("control message");
            let signature = STANDARD.encode(signing_key.sign(&message).to_bytes());
            return client
                .post(url)
                .bearer_auth(bearer_token)
                .header(RELAY_CONTROL_CHALLENGE_HEADER, challenge.challenge_id)
                .header(RELAY_CONTROL_SIGNATURE_HEADER, signature)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .expect("signed control request should send");
        }
    }
    client
        .post(url)
        .bearer_auth(bearer_token)
        .json(request)
        .send()
        .await
        .expect("request should succeed")
}

async fn public_post<TReq, TResp>(
    address: SocketAddr,
    path: &str,
    bearer_token: &str,
    request: &TReq,
) -> TResp
where
    TReq: serde::Serialize + ?Sized,
    TResp: serde::de::DeserializeOwned,
{
    send_public_post(address, path, bearer_token, request)
        .await
        .error_for_status()
        .expect("response should be successful")
        .json::<TResp>()
        .await
        .expect("response should decode")
}

/// Drive a full client pairing over HTTP: the relay attests the key, then the
/// key holder redeems the attestation on its own (no bearer — the signature is
/// the authentication). Returns the credential the *client* receives; the relay
/// never sees one.
async fn public_client_pair(
    address: SocketAddr,
    relay_bearer: &str,
    signing_key: &SigningKey,
    request: &ClientGrantRequest,
) -> ClientClaimResponse {
    let relay_id = request.relay_id.clone();
    let attestation: ClientGrantResponse =
        public_post(address, "/api/public/clients/grants", relay_bearer, request).await;
    let message = client_claim_message(&attestation.claim_id, &attestation.claim_nonce, &relay_id);
    let claim_signature = STANDARD.encode(signing_key.sign(message.as_bytes()).to_bytes());

    relay_http::client::new()
        .post(format!("http://{address}/api/public/client/claim"))
        .json(&ClientClaimRequest {
            claim_id: attestation.claim_id,
            claim_signature,
        })
        .send()
        .await
        .expect("claim request should succeed")
        .error_for_status()
        .expect("claim response should be successful")
        .json::<ClientClaimResponse>()
        .await
        .expect("claim response should decode")
}

async fn public_post_response<TReq>(
    address: SocketAddr,
    path: &str,
    bearer_token: &str,
    request: &TReq,
) -> reqwest::Response
where
    TReq: serde::Serialize + ?Sized,
{
    send_public_post(address, path, bearer_token, request).await
}

async fn public_post_with_cookie<TReq, TResp>(
    address: SocketAddr,
    path: &str,
    cookie: &str,
    request: &TReq,
) -> TResp
where
    TReq: serde::Serialize + ?Sized,
    TResp: serde::de::DeserializeOwned,
{
    relay_http::client::new()
        .post(format!("http://{address}{path}"))
        .header(reqwest::header::COOKIE, cookie)
        .json(request)
        .send()
        .await
        .expect("request should succeed")
        .error_for_status()
        .expect("response should be successful")
        .json::<TResp>()
        .await
        .expect("response should decode")
}

async fn public_get<TResp>(address: SocketAddr, path: &str, bearer_token: &str) -> TResp
where
    TResp: serde::de::DeserializeOwned,
{
    relay_http::client::new()
        .get(format!("http://{address}{path}"))
        .bearer_auth(bearer_token)
        .send()
        .await
        .expect("request should succeed")
        .error_for_status()
        .expect("response should be successful")
        .json::<TResp>()
        .await
        .expect("response should decode")
}

async fn public_get_with_headers<TResp>(
    address: SocketAddr,
    path: &str,
    bearer_token: &str,
    headers: &[(&str, &str)],
) -> TResp
where
    TResp: serde::de::DeserializeOwned,
{
    let mut request = relay_http::client::new()
        .get(format!("http://{address}{path}"))
        .bearer_auth(bearer_token);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request
        .send()
        .await
        .expect("request should succeed")
        .error_for_status()
        .expect("response should be successful")
        .json::<TResp>()
        .await
        .expect("response should decode")
}

fn set_cookie_name_value(response: &reqwest::Response) -> String {
    response
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::to_string)
        .expect("set-cookie header should include a name=value pair")
}

fn set_cookie_values(response: &reqwest::Response) -> Vec<String> {
    response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_string)
        .collect()
}

async fn public_post_with_cookie_response<TReq>(
    address: SocketAddr,
    path: &str,
    cookie: &str,
    request: &TReq,
) -> reqwest::Response
where
    TReq: serde::Serialize + ?Sized,
{
    relay_http::client::new()
        .post(format!("http://{address}{path}"))
        .header(reqwest::header::COOKIE, cookie)
        .json(request)
        .send()
        .await
        .expect("request should succeed")
}

async fn public_delete_with_cookie_response(
    address: SocketAddr,
    path: &str,
    cookie: &str,
) -> reqwest::Response {
    relay_http::client::new()
        .delete(format!("http://{address}{path}"))
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await
        .expect("request should succeed")
}

async fn public_post_expect_status<TReq>(
    address: SocketAddr,
    path: &str,
    bearer_token: &str,
    request: &TReq,
    expected_status: reqwest::StatusCode,
) -> String
where
    TReq: serde::Serialize + ?Sized,
{
    let response = relay_http::client::new()
        .post(format!("http://{address}{path}"))
        .bearer_auth(bearer_token)
        .json(request)
        .send()
        .await
        .expect("request should complete");
    assert_eq!(response.status(), expected_status);
    response.text().await.expect("error body should read")
}

fn test_web_root() -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock should be monotonic enough for tests")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("agent-relay-broker-web-{unique}"));
    let assets = root.join("assets");
    fs::create_dir_all(&assets).expect("test asset directory should be created");
    fs::write(
        root.join("remote.html"),
        r#"<!doctype html><html><body>Remote Broker Surface<script type="module" src="/static/assets/remote-test.js"></script></body></html>"#,
    )
    .expect("remote html should write");
    fs::write(
        root.join("remote-manifest.webmanifest"),
        r#"{"display":"standalone","src":"/icon.svg"}"#,
    )
    .expect("manifest should write");
    fs::write(
        root.join("remote-sw.js"),
        r#"self.addEventListener("install", () => {}); const CACHE = "agent-relay-remote-v1";"#,
    )
    .expect("service worker should write");
    fs::write(assets.join("remote-test.js"), "console.log('remote');").expect("asset should write");
    // A non-hashed static file served from the web root (not /static/assets/):
    // the frontend fetches this at runtime to detect new builds, so it must
    // revalidate rather than be cached immutable.
    fs::write(root.join("build-meta.json"), r#"{"build":"test"}"#)
        .expect("build meta should write");
    root
}

fn test_join_ticket_key() -> JoinTicketKey {
    JoinTicketKey::from_secret("broker-test-secret-a3f76b4c2089d15e6b0fa873c4e9521d".as_bytes())
        .expect("test join-ticket key should construct")
}

fn seeded_relay_signing_key() -> SigningKey {
    SigningKey::from_bytes(&[7_u8; 32])
}

fn seeded_relay_verify_key() -> String {
    STANDARD.encode(seeded_relay_signing_key().verifying_key().to_bytes())
}

fn signing_key_for_seed_label(seed_label: &str) -> SigningKey {
    let bytes = seed_label.as_bytes();
    let mut seed = [0xABu8; 32];
    for (index, byte) in bytes.iter().take(32).enumerate() {
        seed[index] = *byte;
    }
    SigningKey::from_bytes(&seed)
}

fn sign_relay_ws_ticket(
    signing_key: &SigningKey,
    challenge: &RelayWsTokenChallengeResponse,
    refresh_token: &str,
) -> String {
    let refresh_token_hash = relay_util::sha256_hex(refresh_token.trim());
    let message = relay_ws_ticket_message(
        &challenge.broker_origin,
        &challenge.challenge_id,
        &challenge.challenge,
        &challenge.relay_id,
        &challenge.broker_room_id,
        &challenge.relay_peer_id,
        &refresh_token_hash,
    )
    .expect("ticket message should encode");
    STANDARD.encode(signing_key.sign(&message).to_bytes())
}

async fn post_signed_relay_ws_token_response(
    address: SocketAddr,
    refresh_token: impl AsRef<str>,
    relay_id: impl AsRef<str>,
    broker_room_id: impl AsRef<str>,
    relay_peer_id: impl AsRef<str>,
    signing_key: &SigningKey,
) -> reqwest::Response {
    let refresh_token = refresh_token.as_ref();
    let relay_id = relay_id.as_ref();
    let broker_room_id = broker_room_id.as_ref();
    let relay_peer_id = relay_peer_id.as_ref();
    let challenge: RelayWsTokenChallengeResponse = public_post(
        address,
        "/api/public/relay/ws-token/challenge",
        refresh_token,
        &RelayWsTokenChallengeRequest {
            relay_id: relay_id.to_string(),
            broker_room_id: broker_room_id.to_string(),
            relay_peer_id: relay_peer_id.to_string(),
        },
    )
    .await;
    let challenge_signature = sign_relay_ws_ticket(signing_key, &challenge, refresh_token);
    public_post_response(
        address,
        "/api/public/relay/ws-token",
        refresh_token,
        &RelayWsTokenRequest {
            relay_id: relay_id.to_string(),
            broker_room_id: broker_room_id.to_string(),
            relay_peer_id: relay_peer_id.to_string(),
            challenge_id: challenge.challenge_id,
            challenge_signature,
        },
    )
    .await
}

async fn post_signed_relay_ws_token(
    address: SocketAddr,
    refresh_token: impl AsRef<str>,
    relay_id: impl AsRef<str>,
    broker_room_id: impl AsRef<str>,
    relay_peer_id: impl AsRef<str>,
    signing_key: &SigningKey,
) -> RelayWsTokenResponse {
    post_signed_relay_ws_token_response(
        address,
        refresh_token,
        relay_id,
        broker_room_id,
        relay_peer_id,
        signing_key,
    )
    .await
    .error_for_status()
    .expect("signed relay ws token should succeed")
    .json()
    .await
    .expect("signed relay ws token should decode")
}

async fn test_public_control_plane() -> PublicControlPlane {
    test_public_control_plane_with_parts(None, Some("300"), Some("300")).await
}

async fn test_public_control_plane_with_room(room: &str) -> PublicControlPlane {
    PublicControlPlane::from_parts(
        Some("public-broker-issuer-secret-a3f76b4c2089d15e6b0fa873c4e9521d".to_string()),
        Some(
            serde_json::to_string(&vec![serde_json::json!({
                "relay_id": "relay-1",
                "broker_room_id": room,
                "refresh_token": "relay-refresh-1",
                "relay_verify_key": seeded_relay_verify_key()
            })])
            .expect("relay registrations should encode"),
        ),
        None,
        Some("300".to_string()),
        Some("300".to_string()),
    )
    .await
    .expect("public control plane should configure")
}

async fn test_public_control_plane_with_parts(
    state_path: Option<String>,
    relay_ws_ttl_secs: Option<&str>,
    device_ws_ttl_secs: Option<&str>,
) -> PublicControlPlane {
    PublicControlPlane::from_parts(
        Some("public-broker-issuer-secret-a3f76b4c2089d15e6b0fa873c4e9521d".to_string()),
        Some(
            serde_json::to_string(&vec![serde_json::json!({
                "relay_id": "relay-1",
                "broker_room_id": "room-a",
                "refresh_token": "relay-refresh-1",
                "relay_verify_key": seeded_relay_verify_key()
            })])
            .expect("relay registrations should encode"),
        ),
        state_path,
        relay_ws_ttl_secs.map(str::to_string),
        device_ws_ttl_secs.map(str::to_string),
    )
    .await
    .expect("public control plane should configure")
}

fn temp_state_path(prefix: &str) -> String {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock should be monotonic enough for tests")
        .as_nanos();
    std::env::temp_dir()
        .join(format!("{prefix}-{unique}.json"))
        .display()
        .to_string()
}

fn websocket_url(
    address: SocketAddr,
    channel_id: &str,
    role: protocol::PeerRole,
    peer_id: Option<&str>,
    claims: JoinTicketClaims,
) -> String {
    let role = match role {
        protocol::PeerRole::Relay => "relay",
        protocol::PeerRole::Surface => "surface",
    };
    let join_ticket = test_join_ticket_key()
        .mint(&claims)
        .expect("join ticket should mint");
    let mut url = format!("ws://{address}/ws/{channel_id}?role={role}&join_ticket={join_ticket}");
    if role == "relay" {
        url.push_str("&client_version=");
        url.push_str(client_version::DEFAULT_MIN_RELAY_VERSION);
    }
    if let Some(peer_id) = peer_id {
        url.push_str("&peer_id=");
        url.push_str(peer_id);
    }
    url
}

#[tokio::test]
async fn root_serves_remote_surface_html() {
    let address = spawn_app().await;
    let response = http_get(address, "/").await;

    assert!(response.contains("200 OK"));
    assert!(response.contains("Remote Broker Surface"));
    assert!(response.contains("/static/assets/remote-"));
}

#[tokio::test]
async fn manifest_route_serves_remote_pwa_manifest() {
    let address = spawn_app().await;
    let response = http_get(address, "/manifest.webmanifest").await;

    assert!(response.contains("200 OK"));
    assert!(response.contains("\"display\":\"standalone\""));
    assert!(response.contains("\"src\":\"/icon.svg\""));
}

#[tokio::test]
async fn service_worker_route_serves_remote_cache_script() {
    let address = spawn_app().await;
    let response = http_get(address, "/sw.js").await;

    assert!(response.contains("200 OK"));
    assert!(response.contains("agent-relay-remote-v1"));
    assert!(response.contains("self.addEventListener(\"install\""));
}

#[tokio::test]
async fn websocket_rejects_mismatched_origin_when_present() {
    let address = spawn_app().await;
    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-origin", u64::MAX),
    );
    let mut request = url
        .into_client_request()
        .expect("websocket request should build");
    request.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_static("http://evil.example"),
    );

    let error = connect_async(request)
        .await
        .expect_err("mismatched origin should fail the websocket handshake");
    match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
        }
        other => panic!("unexpected websocket error: {other:?}"),
    }
}

#[tokio::test]
async fn websocket_allows_same_origin_when_origin_is_present() {
    let address = spawn_app().await;
    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-origin-ok", u64::MAX),
    );
    let mut request = url
        .into_client_request()
        .expect("websocket request should build");
    request.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_str(&format!("http://{address}")).expect("origin header should build"),
    );

    let (mut socket, _) = connect_async(request)
        .await
        .expect("same-origin websocket should connect");
    let welcome = next_server_message(&mut socket).await;
    match welcome {
        ServerMessage::Welcome { peer_id, .. } => assert!(peer_id.starts_with("surface-")),
        other => panic!("unexpected welcome frame: {other:?}"),
    }
}

#[tokio::test]
async fn websocket_allows_the_ios_app_origin() {
    let address = spawn_app().await;
    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-ios-app", u64::MAX),
    );
    let mut request = url
        .into_client_request()
        .expect("websocket request should build");
    request.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_static("capacitor://localhost"),
    );

    let (mut socket, _) = connect_async(request)
        .await
        .expect("the iOS app's bundled page should be allowed to connect");
    let welcome = next_server_message(&mut socket).await;
    match welcome {
        ServerMessage::Welcome { peer_id, .. } => assert!(peer_id.starts_with("surface-")),
        other => panic!("unexpected welcome frame: {other:?}"),
    }
}

#[tokio::test]
async fn websocket_relays_messages_between_peers() {
    let address = spawn_app().await;
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );
    // Surfaces do not name themselves — the broker assigns the id (see
    // `a_surface_cannot_squat_the_relays_peer_id`), so read it back out of Welcome.
    let surface_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-1", u64::MAX),
    );

    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay should connect");
    let welcome = next_server_message(&mut relay).await;
    match welcome {
        ServerMessage::Welcome { peers, .. } => assert!(peers.is_empty()),
        other => panic!("unexpected welcome frame: {other:?}"),
    }

    let (mut surface, _) = connect_async(&surface_url)
        .await
        .expect("surface should connect");
    let welcome = next_server_message(&mut surface).await;
    let surface_peer_id = match welcome {
        ServerMessage::Welcome {
            peers,
            peer_id: assigned_peer_id,
            ..
        } => {
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].peer_id, "relay-1");
            assert_eq!(peers[0].device_id, None);
            assigned_peer_id
        }
        other => panic!("unexpected welcome frame: {other:?}"),
    };

    let presence = next_server_message(&mut relay).await;
    match presence {
        ServerMessage::Presence { kind, peer, .. } => {
            assert_eq!(kind, protocol::PresenceKind::Joined);
            assert_eq!(peer.peer_id, surface_peer_id);
            assert_eq!(peer.device_id, None);
        }
        other => panic!("unexpected presence frame: {other:?}"),
    }

    relay
        .send(Message::Text(
            serde_json::to_string(&ClientMessage::Publish {
                protocol_version: protocol::BROKER_PROTOCOL_VERSION,
                payload: json!({"target_peer_id":surface_peer_id, "ciphertext":"abc"}),
            })
            .expect("client frame should serialize")
            .into(),
        ))
        .await
        .expect("publish should send");

    let relayed = next_server_message(&mut surface).await;
    match relayed {
        ServerMessage::Message {
            from_peer_id,
            from_role,
            payload,
            ..
        } => {
            assert_eq!(from_peer_id, "relay-1");
            assert_eq!(from_role, protocol::PeerRole::Relay);
            assert_eq!(
                payload,
                json!({"target_peer_id":surface_peer_id, "ciphertext":"abc"})
            );
        }
        other => panic!("unexpected relayed frame: {other:?}"),
    }
}

#[tokio::test]
async fn a_surface_cannot_squat_the_relays_peer_id() {
    // SECURITY: surface tickets carry no peer_id, so `lib.rs` falls back to the
    // client-supplied query parameter unchecked. A surface can therefore claim the
    // relay's own peer_id, and because a relay's ticket PINS its peer_id the
    // no-peer_id retry loop never fires for it — the relay is locked out of its own
    // room until the squatter drops the socket.
    let address = spawn_app().await;
    let squatter_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        Some("relay-1"),
        JoinTicketClaims::pairing_surface_join("room-a", "pair-squat", u64::MAX),
    );
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );

    let squatter = connect_async(&squatter_url).await;
    let Ok((mut squatter, _)) = squatter else {
        // Already hardened: a surface may not name itself after a relay.
        return;
    };
    let seated = next_server_message(&mut squatter).await;

    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("the real relay should still be able to connect");
    let relay_welcome = next_server_message(&mut relay).await;

    assert!(
        matches!(relay_welcome, ServerMessage::Welcome { .. }),
        "a surface holding a pairing ticket must not be able to lock the relay out \
         of its own room; squatter got {seated:?}, relay got {relay_welcome:?}"
    );
}

#[tokio::test]
async fn websocket_requests_and_replies_never_reach_room_bystanders() {
    tokio::time::timeout(Duration::from_secs(5), async {
    let address = spawn_app().await;
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );
    let intended_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-target", u64::MAX),
    );
    let bystander_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-bystander", u64::MAX),
    );
    let other_relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-other"),
        JoinTicketClaims::relay_join("room-a", "relay-other", &seeded_relay_verify_key()),
    );
    let (mut relay, _) = connect_async(&relay_url).await.unwrap();
    next_server_message(&mut relay).await;
    let (mut intended, _) = connect_async(&intended_url).await.unwrap();
    let intended_peer = match next_server_message(&mut intended).await {
        ServerMessage::Welcome { peer_id, .. } => peer_id,
        other => panic!("expected welcome, got {other:?}"),
    };
    next_server_message(&mut relay).await;
    let (mut bystander, _) = connect_async(&bystander_url).await.unwrap();
    next_server_message(&mut bystander).await;
    next_server_message(&mut relay).await;
    next_server_message(&mut intended).await;
    let (mut other_relay, _) = connect_async(&other_relay_url).await.unwrap();
    next_server_message(&mut other_relay).await;
    next_server_message(&mut relay).await;
    next_server_message(&mut intended).await;
    next_server_message(&mut bystander).await;

    for kind in ["pairing_request", "encrypted_remote_action"] {
        intended.send(Message::text(serde_json::to_string(&ClientMessage::Publish {
            protocol_version: protocol::BROKER_PROTOCOL_VERSION,
            payload: json!({"kind":kind, "target_peer_id":"relay-1", "envelope":{"nonce":"n", "ciphertext":"c"}}),
        }).unwrap())).await.unwrap();
        match next_server_message(&mut relay).await {
            ServerMessage::Message {
                from_peer_id,
                payload,
                ..
            } => {
                assert_eq!(from_peer_id, intended_peer);
                assert_eq!(payload["kind"], kind);
            }
            other => panic!("expected request, got {other:?}"),
        }
    }
    for kind in [
        "encrypted_pairing_result",
        "encrypted_remote_action_result",
        "encrypted_remote_action_result_chunk",
        "remote_action_pending",
        "encrypted_session_snapshot",
        "encrypted_transcript_delta",
        "encrypted_transcript_event",
        "encrypted_terminal_frame",
    ] {
        relay.send(Message::text(serde_json::to_string(&ClientMessage::Publish {
            protocol_version: protocol::BROKER_PROTOCOL_VERSION,
            payload: json!({"kind":kind, "target_peer_id":intended_peer, "envelope":{"nonce":"n", "ciphertext":"c"}}),
        }).unwrap())).await.unwrap();
        match next_server_message(&mut intended).await {
            ServerMessage::Message { payload, .. } => assert_eq!(payload["kind"], kind),
            other => panic!("expected reply, got {other:?}"),
        }
    }
    relay.send(Message::text(serde_json::to_string(&ClientMessage::Publish {
        protocol_version: protocol::BROKER_PROTOCOL_VERSION,
        payload: json!({"kind":"encrypted_remote_action_result", "envelope":{"nonce":"n", "ciphertext":"c"}}),
    }).unwrap())).await.unwrap();
    match next_server_message(&mut relay).await {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "invalid_publish");
            assert!(message.contains("target_peer_id is required"))
        }
        other => panic!("expected rejection, got {other:?}"),
    }
    for socket in [&mut intended, &mut bystander, &mut other_relay] {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), next_server_message(socket))
                .await
                .is_err(),
            "a bystander or unaddressed recipient must receive no ciphertext"
        );
    }
    }).await.expect("directed WebSocket delivery must complete");
}

#[tokio::test]
async fn a_second_join_on_one_pairing_ticket_supersedes_the_first() {
    // SECURITY: the pairing join_ticket is what the QR code hands out, and
    // verification is stateless HMAC + expiry — nothing stops the same ticket from
    // being replayed. Every replay used to become an independent room member, so a
    // bystander who photographed the QR could sit in the room alongside the device
    // being paired and read what the relay published. One ticket must hold exactly
    // one seat: a later join supersedes the earlier holder rather than joining it.
    //
    // Supersede (not reject) is deliberate — the remote client re-presents the
    // pairing ticket automatically after a network blip, and that reconnect has to
    // be able to reclaim its own seat.
    let address = spawn_app().await;
    let ticket = test_join_ticket_key()
        .mint(&JoinTicketClaims::pairing_surface_join(
            "room-a",
            "pair-shared",
            u64::MAX,
        ))
        .expect("pairing join ticket should mint");

    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );
    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay should connect");
    let _ = next_server_message(&mut relay).await;

    let surface_url = format!("ws://{address}/ws/room-a?role=surface&join_ticket={ticket}");

    let (mut first, _) = connect_async(&surface_url)
        .await
        .expect("the first surface should connect");
    let first_peer_id = match next_server_message(&mut first).await {
        ServerMessage::Welcome { peer_id, .. } => peer_id,
        other => panic!("unexpected welcome frame: {other:?}"),
    };

    let (mut second, _) = connect_async(&surface_url)
        .await
        .expect("a reconnect on the same ticket should be admitted");
    match next_server_message(&mut second).await {
        ServerMessage::Welcome { peers, peer_id, .. } => {
            assert_ne!(peer_id, first_peer_id, "the seat should be a fresh peer");
            assert!(
                !peers.iter().any(|peer| peer.peer_id == first_peer_id),
                "the superseded holder must already be gone from the room; saw {peers:?}"
            );
        }
        other => panic!("unexpected welcome frame: {other:?}"),
    }

    match next_server_message(&mut first).await {
        ServerMessage::Error { code, .. } => assert_eq!(code, "pairing_ticket_superseded"),
        other => panic!("the first holder should be told it lost its seat: {other:?}"),
    }
}

#[tokio::test]
async fn unsupported_broker_protocol_version_gets_error_frame() {
    let address = spawn_app().await;
    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-protocol-version", u64::MAX),
    );

    let (mut socket, _) = connect_async(&url).await.expect("surface should connect");
    let _welcome = next_server_message(&mut socket).await;
    socket
        .send(Message::Text(
            json!({
                "type": "publish",
                "protocol_version": protocol::BROKER_PROTOCOL_VERSION + 1,
                "payload": {}
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("publish should send");

    let error = next_server_message(&mut socket).await;
    match error {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "unsupported_protocol_version");
            assert!(message.contains("unsupported broker protocol_version"));
        }
        other => panic!("unexpected protocol version response: {other:?}"),
    }
}

#[tokio::test]
async fn missing_broker_protocol_version_gets_error_frame() {
    let address = spawn_app().await;
    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-missing-version", u64::MAX),
    );

    let (mut socket, _) = connect_async(&url).await.expect("surface should connect");
    let _welcome = next_server_message(&mut socket).await;
    socket
        .send(Message::Text(
            json!({
                "type": "publish",
                "payload": {}
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("publish should send");

    let error = next_server_message(&mut socket).await;
    match error {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "invalid_client_frame");
            assert!(message.contains("protocol_version"));
        }
        other => panic!("unexpected missing protocol version response: {other:?}"),
    }
}

#[tokio::test]
async fn surface_connections_can_use_broker_assigned_peer_ids() {
    let address = spawn_app().await;
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );
    let surface_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-2", u64::MAX),
    );

    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay should connect");
    let _welcome = next_server_message(&mut relay).await;

    let (mut surface, _) = connect_async(&surface_url)
        .await
        .expect("surface should connect");
    let welcome = next_server_message(&mut surface).await;
    let assigned_peer_id = match welcome {
        ServerMessage::Welcome { peer_id, peers, .. } => {
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].peer_id, "relay-1");
            assert!(peer_id.starts_with("surface-"));
            peer_id
        }
        other => panic!("unexpected welcome frame: {other:?}"),
    };

    let presence = next_server_message(&mut relay).await;
    match presence {
        ServerMessage::Presence { kind, peer, .. } => {
            assert_eq!(kind, protocol::PresenceKind::Joined);
            assert_eq!(peer.peer_id, assigned_peer_id);
        }
        other => panic!("unexpected presence frame: {other:?}"),
    }
}

#[tokio::test]
async fn surfaces_asking_for_the_same_peer_id_get_distinct_assigned_ids() {
    // This used to assert the second surface was rejected for reusing `dup-1`.
    // Surfaces no longer name themselves at all — honoring the query parameter let
    // one squat the relay's id and lock it out of its own room — so a requested id
    // is ignored and the broker hands out a fresh one instead. Two surfaces asking
    // for the same id must therefore both be seated, under different ids.
    let address = spawn_app().await;
    // Distinct pairing ids on purpose: one ticket seats only one peer, so sharing a
    // ticket here would evict the first connection and the test would prove nothing
    // about two surfaces coexisting.
    let url = |pairing_id: &str| {
        websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            Some("dup-1"),
            JoinTicketClaims::pairing_surface_join("room-a", pairing_id, u64::MAX),
        )
    };

    let (mut first, _) = connect_async(url("pair-3a"))
        .await
        .expect("first peer should connect");
    let (mut second, _) = connect_async(url("pair-3b"))
        .await
        .expect("second should connect");

    let assigned = |message: ServerMessage| match message {
        ServerMessage::Welcome { peer_id, peers, .. } => (peer_id, peers),
        other => panic!("unexpected welcome frame: {other:?}"),
    };
    let (first_peer_id, _) = assigned(next_server_message(&mut first).await);
    let (second_peer_id, second_sees) = assigned(next_server_message(&mut second).await);

    assert_ne!(
        first_peer_id, second_peer_id,
        "each surface must get its own broker-assigned peer id"
    );
    // Both are genuinely seated at once — the second peer's Welcome lists the first,
    // which is what makes this a statement about coexistence and not about eviction.
    assert!(
        second_sees.iter().any(|peer| peer.peer_id == first_peer_id),
        "the second surface should see the first still seated; saw {second_sees:?}"
    );
    for peer_id in [&first_peer_id, &second_peer_id] {
        assert_ne!(
            peer_id, "dup-1",
            "a client-requested surface peer id must be ignored"
        );
    }
}

#[tokio::test]
async fn duplicate_relay_connection_replaces_stale_socket() {
    let address = spawn_app().await;
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );
    let surface_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::device_surface_join("room-a", "device-1", None),
    );

    let (mut stale_relay, _) = connect_async(&relay_url)
        .await
        .expect("stale relay should connect");
    let _welcome = next_server_message(&mut stale_relay).await;

    let (mut replacement_relay, _) = connect_async(&relay_url)
        .await
        .expect("replacement relay websocket should connect");
    match next_server_message(&mut replacement_relay).await {
        ServerMessage::Welcome { peer_id, peers, .. } => {
            assert_eq!(peer_id, "relay-1");
            assert!(peers.is_empty());
        }
        other => panic!("replacement relay should receive welcome, got: {other:?}"),
    }

    let stale_event = tokio::time::timeout(Duration::from_secs(1), stale_relay.next())
        .await
        .expect("stale relay socket should be closed after replacement");
    match stale_event {
        None => {}
        Some(Ok(Message::Close(_))) => {}
        Some(Err(_)) => {}
        Some(other) => panic!("stale relay should close, got: {other:?}"),
    }

    let (mut surface, _) = connect_async(&surface_url)
        .await
        .expect("surface should connect after relay replacement");
    let surface_peer_id = match next_server_message(&mut surface).await {
        ServerMessage::Welcome { peers, peer_id, .. } => {
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].peer_id, "relay-1");
            assert_eq!(peers[0].role, protocol::PeerRole::Relay);
            peer_id
        }
        other => panic!("surface should see replacement relay, got: {other:?}"),
    };

    let _presence = next_server_message(&mut replacement_relay).await;
    replacement_relay
        .send(Message::Text(
            serde_json::to_string(&ClientMessage::Publish {
                protocol_version: protocol::BROKER_PROTOCOL_VERSION,
                payload: json!({"kind":"session_snapshot", "target_peer_id":surface_peer_id}),
            })
            .expect("client frame should serialize")
            .into(),
        ))
        .await
        .expect("replacement relay publish should send");
    match next_server_message(&mut surface).await {
        ServerMessage::Message {
            from_peer_id,
            payload,
            ..
        } => {
            assert_eq!(from_peer_id, "relay-1");
            assert_eq!(
                payload,
                json!({"kind":"session_snapshot", "target_peer_id":surface_peer_id})
            );
        }
        other => panic!("surface should receive replacement relay publish, got: {other:?}"),
    }
}

#[tokio::test]
async fn missing_join_ticket_gets_error_frame() {
    let address = spawn_app().await;
    let url = format!("ws://{address}/ws/room-a?role=surface");

    let (mut socket, _) = connect_async(&url).await.expect("socket should connect");
    let error = next_server_message(&mut socket).await;
    match error {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "join_rejected");
            assert_eq!(message, "broker join rejected");
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[tokio::test]
async fn expired_join_ticket_gets_error_frame() {
    let address = spawn_app().await;
    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-expired", 1),
    );

    let (mut socket, _) = connect_async(&url).await.expect("socket should connect");
    let error = next_server_message(&mut socket).await;
    match error {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "join_rejected");
            assert_eq!(message, "broker join rejected");
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[tokio::test]
async fn device_join_ticket_can_reconnect() {
    let address = spawn_app().await;
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );
    let surface_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::device_surface_join("room-a", "device-1", None),
    );

    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay should connect");
    let _welcome = next_server_message(&mut relay).await;

    let (mut first_surface, _) = connect_async(&surface_url)
        .await
        .expect("first surface should connect");
    let welcome = next_server_message(&mut first_surface).await;
    let first_peer_id = match welcome {
        ServerMessage::Welcome { peer_id, peers, .. } => {
            assert!(peer_id.starts_with("surface-"));
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].peer_id, "relay-1");
            assert_eq!(peers[0].device_id, None);
            peer_id
        }
        other => panic!("unexpected welcome frame: {other:?}"),
    };
    let joined = next_server_message(&mut relay).await;
    match joined {
        ServerMessage::Presence { kind, peer, .. } => {
            assert_eq!(kind, protocol::PresenceKind::Joined);
            assert_eq!(peer.peer_id, first_peer_id);
            assert_eq!(peer.device_id.as_deref(), Some("device-1"));
        }
        other => panic!("unexpected presence frame: {other:?}"),
    }
    first_surface
        .close(None)
        .await
        .expect("surface should close");
    let left = next_server_message(&mut relay).await;
    match left {
        ServerMessage::Presence { kind, peer, .. } => {
            assert_eq!(kind, protocol::PresenceKind::Left);
            assert_eq!(peer.peer_id, first_peer_id);
            assert_eq!(peer.device_id.as_deref(), Some("device-1"));
        }
        other => panic!("unexpected presence frame: {other:?}"),
    }

    let (mut second_surface, _) = connect_async(&surface_url)
        .await
        .expect("second surface should connect");
    let welcome = next_server_message(&mut second_surface).await;
    match welcome {
        ServerMessage::Welcome { peer_id, peers, .. } => {
            assert!(peer_id.starts_with("surface-"));
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].peer_id, "relay-1");
            assert_eq!(peers[0].device_id, None);
        }
        other => panic!("unexpected welcome frame: {other:?}"),
    }
    let joined = next_server_message(&mut relay).await;
    match joined {
        ServerMessage::Presence { kind, peer, .. } => {
            assert_eq!(kind, protocol::PresenceKind::Joined);
            assert_eq!(peer.device_id.as_deref(), Some("device-1"));
        }
        other => panic!("unexpected presence frame: {other:?}"),
    }
}

#[tokio::test]
async fn health_route_reports_ok() {
    let address = spawn_app().await;
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("tcp stream should connect");
    stream
        .write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("request should send");

    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("response should read");
    let response = String::from_utf8(response).expect("response should be utf8");
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .expect("response should contain body");
    assert!(headers.starts_with("HTTP/1.1 200"));
    let parsed: HealthResponse =
        serde_json::from_str(body.trim()).expect("health body should parse");
    assert_eq!(parsed.status, "ok");
    assert_eq!(parsed.service, "relay-broker");
    assert_eq!(parsed.broker_auth_mode, "self_hosted");
    assert!(parsed.join_auth_ready);
    assert_eq!(
        parsed.minimum_relay_version,
        client_version::DEFAULT_MIN_RELAY_VERSION
    );
    assert_eq!(parsed.broker_protocol_version, BROKER_PROTOCOL_VERSION);
    assert!(parsed.message.is_none());
}

#[tokio::test]
async fn relay_socket_rejects_missing_or_old_client_version_before_join() {
    let address = spawn_app().await;
    let claims =
        JoinTicketClaims::relay_join("room-a", "relay-version", &seeded_relay_verify_key());
    let base_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-version"),
        claims,
    );
    for (url, expected) in [
        (base_url.replace("&client_version=0.11.3", ""), "missing"),
        (
            base_url.replace("client_version=0.11.3", "client_version=0.11.2"),
            "too old",
        ),
    ] {
        let (mut socket, _) = connect_async(url).await.expect("upgrade should succeed");
        match next_server_message(&mut socket).await {
            ServerMessage::Error { code, message } => {
                assert_eq!(code, "unsupported_client_version");
                assert!(message.contains(expected), "{message}");
                assert!(message.contains("npx sealwire@latest"), "{message}");
                assert!(message.contains("desktop users"), "{message}");
            }
            frame => panic!("expected version rejection, got {frame:?}"),
        }
    }
    let (mut socket, _) = connect_async(base_url)
        .await
        .expect("current relay should upgrade");
    assert!(matches!(
        next_server_message(&mut socket).await,
        ServerMessage::Welcome { .. }
    ));
}

#[tokio::test]
async fn public_auth_plane_health_reports_ready() {
    assert_eq!(BrokerAuthMode::PublicControlPlane.as_str(), "public");

    let address = spawn_public_mode_app().await;
    let response = http_get(address, "/api/health").await;

    assert!(response.contains("200 OK"));
    let parsed = broker_health(address).await;
    assert_eq!(parsed.status, "ok");
    assert_eq!(parsed.broker_auth_mode, "public");
    assert!(parsed.join_auth_ready);
    assert!(parsed
        .message
        .as_deref()
        .is_some_and(|message| message.contains("RELAY_BROKER_PUBLIC_STATE_PATH")));
    assert!(parsed
        .message
        .as_deref()
        .is_some_and(|message| message.contains("RELAY_BROKER_PUBLIC_POSTGRES_URL")));
    assert_eq!(
        parsed.public_monitoring,
        Some(PublicBrokerMonitoring::default())
    );
}

#[tokio::test]
async fn public_control_plane_rejects_multiple_persistence_backends() {
    let result = PublicControlPlane::from_parts_with_postgres(
        Some("public-broker-issuer-secret-a3f76b4c2089d15e6b0fa873c4e9521d".to_string()),
        None,
        Some(temp_state_path("public-control-conflict")),
        Some("postgres://localhost/agent_relay".to_string()),
        Some("300".to_string()),
        Some("300".to_string()),
    )
    .await;

    let error = match result {
        Ok(_) => panic!("multiple persistence backends should be rejected"),
        Err(error) => error,
    };
    assert!(error.contains("RELAY_BROKER_PUBLIC_STATE_PATH"));
    assert!(error.contains("RELAY_BROKER_PUBLIC_POSTGRES_URL"));
}

#[tokio::test]
async fn security_headers_are_present_on_static_and_api_routes() {
    let address = spawn_app().await;
    let root_response = http_get(address, "/").await.to_ascii_lowercase();
    let health_response = http_get(address, "/api/health").await.to_ascii_lowercase();

    for response in [root_response, health_response] {
        assert!(response.contains("content-security-policy:"));
        assert!(response.contains("permissions-policy:"));
        assert!(response.contains("referrer-policy: no-referrer"));
        assert!(response.contains("x-content-type-options: nosniff"));
        assert!(!response.contains("strict-transport-security:"));
    }
}

// Regression test for the "broker feels like it's still serving the old UI"
// bug: without an explicit Cache-Control, browsers heuristically cache the
// HTML shell (and sw.js), pinning them to stale content-hashed asset
// filenames after a redeploy — a fresh/incognito profile (no cached entry)
// always looked fine, masking the bug. relay-server already carries this
// fix (see `cache_control_for` there); the broker never got it even though
// it serves the actual remote/PWA surface users hit.
#[tokio::test]
async fn cache_control_headers_are_set_across_the_broker_surface() {
    let address = spawn_app().await;

    let root = http_get(address, "/").await.to_ascii_lowercase();
    assert!(
        root.contains("cache-control: no-cache"),
        "expected the HTML shell to always revalidate, got: {root}"
    );

    let sw = http_get(address, "/sw.js").await.to_ascii_lowercase();
    assert!(
        sw.contains("cache-control: no-cache"),
        "expected sw.js to always revalidate, got: {sw}"
    );

    let asset = http_get(address, "/static/assets/remote-test.js")
        .await
        .to_ascii_lowercase();
    assert!(
        asset.contains("cache-control: public, max-age=31536000, immutable"),
        "expected a content-hashed asset to be cached forever, got: {asset}"
    );

    // A non-hashed static file (served from the web root, not /static/assets/)
    // must revalidate too, so a redeploy is picked up.
    let build_meta = http_get(address, "/static/build-meta.json")
        .await
        .to_ascii_lowercase();
    assert!(
        build_meta.contains("cache-control: no-cache"),
        "expected a non-hashed static file to always revalidate, got: {build_meta}"
    );

    // A missing hashed asset (404) must be no-store — not stamped immutable, and
    // not left bare (a bare 404 can be heuristically negative-cached).
    let missing = http_get(address, "/static/assets/does-not-exist-deadbeef.js")
        .await
        .to_ascii_lowercase();
    assert!(
        missing.contains("404"),
        "expected a missing asset to 404, got: {missing}"
    );
    assert!(
        missing.contains("cache-control: no-store"),
        "expected a 404 asset to be no-store, got: {missing}"
    );

    // API responses are client-specific / cookie-authenticated — never cache.
    let health = http_get(address, "/api/health").await.to_ascii_lowercase();
    assert!(
        health.contains("cache-control: no-store"),
        "expected /api/* to be no-store, got: {health}"
    );
}

// A conditional request for a static asset comes back 304 Not Modified. Per
// RFC 9110 §15.4.5 the 304 must carry the same Cache-Control the 200 would,
// otherwise a revalidating cache can lose the policy. tower-http's
// ServeDir/ServeFile emit 304s without any Cache-Control, so the middleware has
// to supply it.
#[tokio::test]
async fn conditional_static_request_304_keeps_cache_policy() {
    let address = spawn_app().await;

    // Learn the validator from the first (200) fetch.
    let first = http_get(address, "/static/assets/remote-test.js").await;
    assert!(
        first.starts_with("HTTP/1.1 200"),
        "expected first asset fetch to be 200, got: {first}"
    );
    let last_modified =
        raw_header_value(&first, "last-modified").expect("asset 200 should carry Last-Modified");

    // Revalidate → 304, which must still be immutable.
    let revalidated = http_get_with_headers(
        address,
        "/static/assets/remote-test.js",
        &[("If-Modified-Since", &last_modified)],
    )
    .await;
    assert!(
        revalidated.starts_with("HTTP/1.1 304"),
        "expected a conditional asset request to 304, got: {revalidated}"
    );
    assert!(
        revalidated
            .to_ascii_lowercase()
            .contains("cache-control: public, max-age=31536000, immutable"),
        "expected the 304 to keep the immutable policy, got: {revalidated}"
    );
}

/// Extract a single header value (case-insensitive name) from a raw HTTP/1.1
/// response string, returning the trimmed value with its original casing.
fn raw_header_value(raw_response: &str, name: &str) -> Option<String> {
    raw_response
        .split("\r\n")
        .take_while(|line| !line.is_empty())
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
}

// Pins the security-critical asymmetry in `with_cache_headers`: for `/api/*` it
// FORCES `no-store` over whatever the handler set (so a handler can never leave
// private data cacheable, even by mistake), while for the static surface it
// PRESERVES a handler's own `Cache-Control`. Without this, a future refactor
// collapsing the two branches into a uniform "don't overwrite" would silently
// reopen the private-API caching hole with every existing test still green.
#[tokio::test]
async fn with_cache_headers_forces_no_store_over_a_handler_set_api_policy() {
    async fn cacheable_api() -> impl IntoResponse {
        // A misbehaving API handler trying to make a private response cacheable.
        ([(header::CACHE_CONTROL, "public, max-age=999")], "secret")
    }
    async fn opinionated_static() -> impl IntoResponse {
        ([(header::CACHE_CONTROL, "public, max-age=42")], "asset")
    }

    let app = Router::new()
        .route("/api/misconfigured", get(cacheable_api))
        .route("/static/opinionated", get(opinionated_static))
        .layer(middleware::from_fn(with_cache_headers));

    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .expect("test router should serve");
    });

    // API: the handler's `public` policy is overridden with the forced no-store.
    let api = http_get(address, "/api/misconfigured")
        .await
        .to_ascii_lowercase();
    assert!(
        api.contains("cache-control: no-store"),
        "expected /api/* to be forced to no-store, got: {api}"
    );
    assert!(
        !api.contains("max-age=999"),
        "expected the handler's cacheable policy to be dropped, got: {api}"
    );

    // Static: the middleware leaves a handler's explicit policy intact.
    let stat = http_get(address, "/static/opinionated")
        .await
        .to_ascii_lowercase();
    assert!(
        stat.contains("cache-control: public, max-age=42"),
        "expected a static handler's own policy to be preserved, got: {stat}"
    );
}

#[test]
fn cache_control_policy_for_static_surface() {
    // Hashed bundles are immutable on success...
    assert_eq!(
        cache_control_for("/static/assets/remote-deadbeef.js", StatusCode::OK),
        Some("public, max-age=31536000, immutable")
    );
    // ...and a 304 Not Modified on revalidation must carry the SAME policy the
    // 200 would (RFC 9110 §15.4.5), so a conditional request doesn't drop it.
    assert_eq!(
        cache_control_for(
            "/static/assets/remote-deadbeef.js",
            StatusCode::NOT_MODIFIED
        ),
        Some("public, max-age=31536000, immutable")
    );
    // A missing hashed asset must NOT be cached at all — not immutable (a
    // year-long positive-then-negative cache) and not heuristically (RFC 9110
    // §15.5.5 lets a 404 be heuristically cached). `no-store` forbids both.
    assert_eq!(
        cache_control_for("/static/assets/remote-deadbeef.js", StatusCode::NOT_FOUND),
        Some("no-store")
    );
    // The HTML shell, sw.js, and other non-hashed static files revalidate —
    // on both the 200 and its 304.
    assert_eq!(cache_control_for("/", StatusCode::OK), Some("no-cache"));
    assert_eq!(
        cache_control_for("/", StatusCode::NOT_MODIFIED),
        Some("no-cache")
    );
    assert_eq!(
        cache_control_for("/sw.js", StatusCode::OK),
        Some("no-cache")
    );
    // Any other non-success static response is no-store, never left unset.
    assert_eq!(
        cache_control_for("/missing", StatusCode::NOT_FOUND),
        Some("no-store")
    );
    // Every API response is no-store — client-specific and often
    // cookie-authenticated, so it must never be cached by a browser or a shared
    // intermediary. This holds even for error statuses.
    assert_eq!(
        cache_control_for("/api/health", StatusCode::OK),
        Some("no-store")
    );
    assert_eq!(
        cache_control_for("/api/public/relays", StatusCode::OK),
        Some("no-store")
    );
    assert_eq!(
        cache_control_for("/api/public/relays", StatusCode::UNAUTHORIZED),
        Some("no-store")
    );
}

#[tokio::test]
async fn strict_transport_security_is_only_sent_for_secure_requests_when_enabled() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::from_parts(
            true,
            None,
            Some("max-age=86400".to_string()),
            CSP_CONNECT_SRC_ENV,
            HSTS_VALUE_ENV,
        )
        .expect("custom broker HSTS config should parse"),
    )
    .await;

    let insecure = http_get(address, "/api/health").await.to_ascii_lowercase();
    assert!(!insecure.contains("strict-transport-security:"));

    let secure = http_get_with_headers(address, "/api/health", &[("X-Forwarded-Proto", "https")])
        .await
        .to_ascii_lowercase();
    assert!(secure.contains("strict-transport-security: max-age=86400"));
}

#[tokio::test]
async fn content_security_policy_can_override_connect_src() {
    let connect_src = "'self' https://relay.example.com wss://broker.example.com";
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::from_parts(
            false,
            Some(connect_src.to_string()),
            None,
            CSP_CONNECT_SRC_ENV,
            HSTS_VALUE_ENV,
        )
        .expect("custom broker CSP config should parse"),
    )
    .await;

    let response = http_get(address, "/api/health").await.to_ascii_lowercase();
    assert!(response.contains(&format!(
        "content-security-policy: {}",
        build_content_security_policy(connect_src).to_ascii_lowercase()
    )));
}

#[tokio::test]
async fn forwarded_and_forwarded_ssl_headers_are_treated_as_secure() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::from_parts(
            true,
            None,
            Some("max-age=86400".to_string()),
            CSP_CONNECT_SRC_ENV,
            HSTS_VALUE_ENV,
        )
        .expect("custom broker HSTS config should parse"),
    )
    .await;

    let forwarded = http_get_with_headers(
        address,
        "/api/health",
        &[("Forwarded", "for=203.0.113.9;proto=https")],
    )
    .await
    .to_ascii_lowercase();
    assert!(forwarded.contains("strict-transport-security: max-age=86400"));

    let forwarded_ssl = http_get_with_headers(address, "/api/health", &[("X-Forwarded-Ssl", "on")])
        .await
        .to_ascii_lowercase();
    assert!(forwarded_ssl.contains("strict-transport-security: max-age=86400"));
}

#[test]
fn invalid_security_header_overrides_are_rejected() {
    let csp_error = SecurityHeadersConfig::from_parts(
        false,
        Some("https://broker.example.com\r\nx".to_string()),
        None,
        CSP_CONNECT_SRC_ENV,
        HSTS_VALUE_ENV,
    )
    .expect_err("invalid broker CSP override should fail");
    assert!(csp_error.contains(CSP_CONNECT_SRC_ENV));

    let hsts_error = SecurityHeadersConfig::from_parts(
        true,
        None,
        Some("max-age=86400\r\nx".to_string()),
        CSP_CONNECT_SRC_ENV,
        HSTS_VALUE_ENV,
    )
    .expect_err("invalid broker HSTS override should fail");
    assert!(hsts_error.contains(HSTS_VALUE_ENV));
}

#[tokio::test]
async fn public_relay_challenge_enrollment_can_issue_registration_and_relay_tokens() {
    let control_plane = PublicControlPlane::from_parts(
        Some("public-broker-issuer-secret-a3f76b4c2089d15e6b0fa873c4e9521d".to_string()),
        None,
        None,
        Some("300".to_string()),
        Some("300".to_string()),
    )
    .await
    .expect("public control plane should allow challenge bootstrap");
    let address = spawn_public_mode_app_with(
        control_plane,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;

    let signing_key = SigningKey::from_bytes(&[11_u8; 32]);
    let relay_verify_key = STANDARD.encode(signing_key.verifying_key().to_bytes());
    let challenge: RelayEnrollmentChallengeResponse = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/relay-enrollment/challenge"
        ))
        .json(&RelayEnrollmentChallengeRequest {
            relay_verify_key: relay_verify_key.clone(),
            relay_label: Some("Laptop".to_string()),
        })
        .send()
        .await
        .expect("challenge request should complete")
        .error_for_status()
        .expect("challenge request should succeed")
        .json()
        .await
        .expect("challenge response should decode");

    let challenge_signature = STANDARD.encode(
        signing_key
            .sign(
                format!(
                    "agent-relay:relay-enroll:{}:{}",
                    challenge.challenge_id, challenge.challenge
                )
                .as_bytes(),
            )
            .to_bytes(),
    );

    let enrollment: RelayEnrollmentResponse = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/relay-enrollment/complete"
        ))
        .json(&RelayEnrollmentCompleteRequest {
            relay_verify_key,
            challenge_id: challenge.challenge_id,
            challenge_signature,
            relay_label: Some("Laptop".to_string()),
            enrollment_token: None,
        })
        .send()
        .await
        .expect("complete request should complete")
        .error_for_status()
        .expect("complete should succeed")
        .json()
        .await
        .expect("complete response should decode");

    remember_relay_signing_key(&enrollment.relay_refresh_token, &signing_key);
    let relay_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &enrollment.relay_refresh_token,
        enrollment.relay_id.clone(),
        enrollment.broker_room_id.clone(),
        "relay-challenge".to_string(),
        &signing_key,
    )
    .await;

    let url = format!(
        "ws://{address}/ws/{}?role=relay&client_version=0.11.3&peer_id=relay-challenge&join_ticket={}",
        relay_token.broker_room_id, relay_token.relay_ws_token
    );
    let (mut socket, _) = connect_async(&url)
        .await
        .expect("challenge-enrolled relay should connect");
    let welcome = next_server_message(&mut socket).await;
    match welcome {
        ServerMessage::Welcome { peer_id, .. } => assert_eq!(peer_id, "relay-challenge"),
        other => panic!("unexpected response: {other:?}"),
    }
}

#[tokio::test]
async fn public_relay_ws_token_can_join_broker() {
    let address = spawn_public_mode_app().await;
    let relay_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        "relay-refresh-1",
        "relay-1".to_string(),
        "room-a".to_string(),
        "relay-1".to_string(),
        &seeded_relay_signing_key(),
    )
    .await;

    assert_eq!(relay_token.relay_id, "relay-1");
    assert_eq!(relay_token.broker_room_id, "room-a");

    let url = format!(
        "ws://{address}/ws/room-a?role=relay&client_version=0.11.3&peer_id=relay-1&join_ticket={}",
        relay_token.relay_ws_token
    );
    let (mut socket, _) = connect_async(&url).await.expect("relay should connect");
    let welcome = next_server_message(&mut socket).await;
    match welcome {
        ServerMessage::Welcome { peer_id, .. } => assert_eq!(peer_id, "relay-1"),
        other => panic!("unexpected response: {other:?}"),
    }
}

fn assert_no_relay_ticket(status: reqwest::StatusCode, body: &str) {
    assert_ne!(
        status,
        reqwest::StatusCode::OK,
        "refresh bearer alone must not mint a relay ws ticket: {body}"
    );
    assert!(
        !body.contains("eyJ"),
        "rejected ticket response must not carry a join ticket: {body}"
    );
}

async fn relay_ws_challenge(
    address: SocketAddr,
    refresh_token: &str,
    relay_id: &str,
    broker_room_id: &str,
    relay_peer_id: &str,
) -> RelayWsTokenChallengeResponse {
    public_post(
        address,
        "/api/public/relay/ws-token/challenge",
        refresh_token,
        &RelayWsTokenChallengeRequest {
            relay_id: relay_id.to_string(),
            broker_room_id: broker_room_id.to_string(),
            relay_peer_id: relay_peer_id.to_string(),
        },
    )
    .await
}

/// A leaked refresh bearer, even with the real relay peer id, must not mint a
/// relay websocket ticket or replace the seated relay.
#[tokio::test]
async fn stolen_refresh_bearer_cannot_mint_a_relay_ws_ticket_or_take_the_seat() {
    let address = spawn_public_mode_app().await;
    let relay_token = post_signed_relay_ws_token(
        address,
        "relay-refresh-1",
        "relay-1",
        "room-a",
        "relay-1",
        &seeded_relay_signing_key(),
    )
    .await;
    let url = format!(
        "ws://{address}/ws/room-a?role=relay&client_version=0.11.3&peer_id=relay-1&join_ticket={}",
        relay_token.relay_ws_token
    );
    let (mut seated, _) = connect_async(&url)
        .await
        .expect("real relay should connect");
    match next_server_message(&mut seated).await {
        ServerMessage::Welcome { peer_id, .. } => assert_eq!(peer_id, "relay-1"),
        other => panic!("unexpected welcome: {other:?}"),
    }

    let unsigned = public_post_response(
        address,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &RelayWsTokenRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            relay_peer_id: "relay-1".to_string(),
            challenge_id: String::new(),
            challenge_signature: String::new(),
        },
    )
    .await;
    let status = unsigned.status();
    let body = unsigned.text().await.expect("attack body");
    assert_no_relay_ticket(status, &body);

    let challenge =
        relay_ws_challenge(address, "relay-refresh-1", "relay-1", "room-a", "relay-1").await;
    let wrong_key = SigningKey::from_bytes(&[9_u8; 32]);
    let wrong = public_post_response(
        address,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &RelayWsTokenRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            relay_peer_id: "relay-1".to_string(),
            challenge_id: challenge.challenge_id.clone(),
            challenge_signature: sign_relay_ws_ticket(&wrong_key, &challenge, "relay-refresh-1"),
        },
    )
    .await;
    let status = wrong.status();
    let body = wrong.text().await.expect("wrong-key body");
    assert_no_relay_ticket(status, &body);

    let ping = b"seat-still-live".to_vec();
    seated
        .send(Message::Ping(ping.clone().into()))
        .await
        .expect("seated relay must stay writable after the rejected mint");
    let frame = tokio::time::timeout(Duration::from_secs(2), seated.next())
        .await
        .expect("seated relay must still receive a pong")
        .expect("seated socket should stay open")
        .expect("pong frame should decode");
    match frame {
        Message::Pong(payload) => assert_eq!(payload, ping),
        other => panic!("expected a matching pong on the seated socket, got {other:?}"),
    }
}

/// A copied relay websocket ticket cannot take or replace the seat without the
/// enrolled private key. Replaying another socket's proof fails. A second
/// connect that holds the key is still welcomed.
#[tokio::test]
async fn stolen_relay_ws_ticket_cannot_take_or_replace_the_seat() {
    let address = spawn_public_mode_app().await;
    let relay_token = post_signed_relay_ws_token(
        address,
        "relay-refresh-1",
        "relay-1",
        "room-a",
        "relay-1",
        &seeded_relay_signing_key(),
    )
    .await;
    let url = format!(
        "ws://{address}/ws/room-a?role=relay&client_version=0.11.3&peer_id=relay-1&join_ticket={}",
        relay_token.relay_ws_token
    );
    let (mut seated, _) = connect_async(&url)
        .await
        .expect("real relay should connect");
    let seated_challenge = read_server_message(&mut seated).await;
    let ServerMessage::RelayJoinChallenge {
        challenge_id,
        challenge,
        broker_origin,
        relay_id,
        broker_room_id,
        relay_peer_id,
        ticket_sha256,
        relay_verify_key,
    } = &seated_challenge
    else {
        panic!("public relay join must challenge before seating, got {seated_challenge:?}");
    };
    assert_eq!(relay_verify_key, &seeded_relay_verify_key());
    let seated_message = relay_join_message(
        broker_origin,
        challenge_id,
        challenge,
        ticket_sha256,
        relay_id,
        broker_room_id,
        relay_peer_id,
    )
    .expect("seated join message");
    let seated_signature =
        STANDARD.encode(seeded_relay_signing_key().sign(&seated_message).to_bytes());
    seated
        .send(Message::Text(
            serde_json::to_string(&ClientMessage::RelayJoinProof {
                challenge_id: challenge_id.clone(),
                signature: seated_signature.clone(),
            })
            .expect("proof")
            .into(),
        ))
        .await
        .expect("proof should send");
    match read_server_message(&mut seated).await {
        ServerMessage::Welcome { peer_id, .. } => assert_eq!(peer_id, "relay-1"),
        other => panic!("expected welcome after a real proof, got {other:?}"),
    }

    let (mut thief, _) = connect_async(&url)
        .await
        .expect("stolen ticket should still open a socket");
    let thief_challenge = read_server_message(&mut thief).await;
    let ServerMessage::RelayJoinChallenge {
        challenge_id: thief_challenge_id,
        ..
    } = &thief_challenge
    else {
        panic!("stolen ticket must be challenged before any seat, got {thief_challenge:?}");
    };
    thief
        .send(Message::Text(
            serde_json::to_string(&ClientMessage::RelayJoinProof {
                challenge_id: thief_challenge_id.clone(),
                signature: seated_signature,
            })
            .expect("replayed proof")
            .into(),
        ))
        .await
        .expect("replay should send");
    let rejected = tokio::time::timeout(Duration::from_secs(2), thief.next())
        .await
        .expect("rejected join should answer")
        .expect("rejected socket should produce a frame")
        .expect("rejected frame should decode");
    match rejected {
        Message::Close(_) => {}
        Message::Text(text) => {
            assert!(
                !text.contains("\"type\":\"welcome\"") && !text.contains("\"Welcome\""),
                "replayed proof must not welcome the thief: {text}"
            );
            let parsed: ServerMessage = serde_json::from_str(&text).expect("error frame");
            assert!(
                !matches!(parsed, ServerMessage::Welcome { .. }),
                "replayed proof must not welcome the thief: {parsed:?}"
            );
        }
        other => panic!("replayed proof must not deliver room content, got {other:?}"),
    }

    let ping = b"seat-still-live".to_vec();
    seated
        .send(Message::Ping(ping.clone().into()))
        .await
        .expect("original relay must stay writable");
    let frame = tokio::time::timeout(Duration::from_secs(2), seated.next())
        .await
        .expect("original relay must still receive a pong")
        .expect("seated socket should stay open")
        .expect("pong frame should decode");
    match frame {
        Message::Pong(payload) => assert_eq!(payload, ping),
        other => panic!("expected a matching pong on the original socket, got {other:?}"),
    }

    let reconnect = post_signed_relay_ws_token(
        address,
        "relay-refresh-1",
        "relay-1",
        "room-a",
        "relay-1",
        &seeded_relay_signing_key(),
    )
    .await;
    let reconnect_url = format!(
        "ws://{address}/ws/room-a?role=relay&client_version=0.11.3&peer_id=relay-1&join_ticket={}",
        reconnect.relay_ws_token
    );
    let (mut again, _) = connect_async(&reconnect_url)
        .await
        .expect("legitimate reconnect should connect");
    match next_server_message(&mut again).await {
        ServerMessage::Welcome { peer_id, .. } => assert_eq!(peer_id, "relay-1"),
        other => panic!("legitimate reconnect should be welcomed, got {other:?}"),
    }
}

/// A refresh bearer without the relay seed cannot grant, revoke, release, or
/// mint a pairing ticket. The real key still can, and a mismatched body or a
/// second use of the same proof does not.
#[tokio::test]
async fn stolen_refresh_bearer_cannot_drive_privileged_relay_control() {
    let address = spawn_public_mode_app().await;
    let bearer = "relay-refresh-1";
    let device = DeviceGrantRequest {
        relay_id: "relay-1".to_string(),
        broker_room_id: "room-a".to_string(),
        device_id: "stolen-device".to_string(),
    };
    let unsigned = relay_http::client::new()
        .post(format!("http://{address}/api/public/devices"))
        .bearer_auth(bearer)
        .json(&device)
        .send()
        .await
        .expect("unsigned grant should send");
    assert_ne!(unsigned.status(), reqwest::StatusCode::OK);
    let body = unsigned.text().await.expect("unsigned body");
    assert!(!body.contains("device_ws_token"), "{body}");

    let granted: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        bearer,
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "kept-device".to_string(),
        },
    )
    .await;
    assert_eq!(granted.device_id, "kept-device");

    let pairing_body = serde_json::to_vec(&PairingWsTokenRequest {
        relay_id: "relay-1".to_string(),
        broker_room_id: "room-a".to_string(),
        pairing_id: "pair-stolen".to_string(),
        expires_at: crate::join_ticket::unix_now().saturating_add(60),
    })
    .expect("pairing body");
    let operation = "POST /api/public/pairing/ws-token";
    let request_sha256 = relay_control_request_sha256(&pairing_body);
    let challenge: RelayControlChallengeResponse = public_post(
        address,
        "/api/public/relay/control/challenge",
        bearer,
        &RelayControlChallengeRequest {
            operation: operation.to_string(),
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            request_sha256: request_sha256.clone(),
        },
    )
    .await;
    let wrong_key = SigningKey::from_bytes(&[9_u8; 32]);
    let wrong_signature = STANDARD.encode(
        wrong_key
            .sign(
                &relay_control_message(
                    &challenge.broker_origin,
                    &challenge.challenge_id,
                    &challenge.challenge,
                    &challenge.operation,
                    &challenge.relay_id,
                    &challenge.broker_room_id,
                    &challenge.refresh_token_hash,
                    &challenge.request_sha256,
                )
                .expect("message"),
            )
            .to_bytes(),
    );
    let wrong = relay_http::client::new()
        .post(format!("http://{address}/api/public/pairing/ws-token"))
        .bearer_auth(bearer)
        .header(RELAY_CONTROL_CHALLENGE_HEADER, &challenge.challenge_id)
        .header(RELAY_CONTROL_SIGNATURE_HEADER, wrong_signature)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(pairing_body.clone())
        .send()
        .await
        .expect("wrong-key pairing should send");
    assert_ne!(wrong.status(), reqwest::StatusCode::OK);

    let signature = STANDARD.encode(
        seeded_relay_signing_key()
            .sign(
                &relay_control_message(
                    &challenge.broker_origin,
                    &challenge.challenge_id,
                    &challenge.challenge,
                    &challenge.operation,
                    &challenge.relay_id,
                    &challenge.broker_room_id,
                    &challenge.refresh_token_hash,
                    &challenge.request_sha256,
                )
                .expect("message"),
            )
            .to_bytes(),
    );
    let rewritten = String::from_utf8(pairing_body.clone())
        .expect("pairing body")
        .replace("pair-stolen", "pair-rewritten");
    let rewritten_status = relay_http::client::new()
        .post(format!("http://{address}/api/public/pairing/ws-token"))
        .bearer_auth(bearer)
        .header(RELAY_CONTROL_CHALLENGE_HEADER, &challenge.challenge_id)
        .header(RELAY_CONTROL_SIGNATURE_HEADER, &signature)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(rewritten)
        .send()
        .await
        .expect("rewritten body should send")
        .status();
    assert_ne!(rewritten_status, reqwest::StatusCode::OK);

    let first = relay_http::client::new()
        .post(format!("http://{address}/api/public/pairing/ws-token"))
        .bearer_auth(bearer)
        .header(RELAY_CONTROL_CHALLENGE_HEADER, &challenge.challenge_id)
        .header(RELAY_CONTROL_SIGNATURE_HEADER, &signature)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(pairing_body.clone())
        .send()
        .await
        .expect("first pairing proof should send");
    let second = relay_http::client::new()
        .post(format!("http://{address}/api/public/pairing/ws-token"))
        .bearer_auth(bearer)
        .header(RELAY_CONTROL_CHALLENGE_HEADER, &challenge.challenge_id)
        .header(RELAY_CONTROL_SIGNATURE_HEADER, signature)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(pairing_body)
        .send()
        .await
        .expect("replayed pairing proof should send");
    let statuses = [first.status(), second.status()];
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == reqwest::StatusCode::OK)
            .count(),
        1,
        "one proof must mint one pairing ticket: {statuses:?}"
    );

    let release = relay_http::client::new()
        .post(format!("http://{address}/api/public/relay/access/release"))
        .bearer_auth(bearer)
        .json(&AccessReleaseRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
        })
        .send()
        .await
        .expect("unsigned release should send");
    assert_ne!(release.status(), reqwest::StatusCode::OK);
    let listed: DeviceGrantRevokeResponse = public_post(
        address,
        "/api/public/devices/kept-device/revoke",
        bearer,
        &DeviceGrantRevokeRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
        },
    )
    .await;
    assert!(listed.revoked);
}

/// Wrong path, room, device, body, and key must not consume a control
/// challenge. An expired or replayed proof does not run twice, and a bad
/// signature leaves the legitimate proof usable.
#[tokio::test]
async fn relay_control_proof_rejects_wrong_binding_expiry_and_keeps_a_bad_signature() {
    let address = spawn_public_mode_app().await;
    let bearer = "relay-refresh-1";
    let device_body = serde_json::to_vec(&DeviceGrantRequest {
        relay_id: "relay-1".to_string(),
        broker_room_id: "room-a".to_string(),
        device_id: "bound-device".to_string(),
    })
    .expect("device body");
    let operation = "POST /api/public/devices";
    let challenge: RelayControlChallengeResponse = public_post(
        address,
        "/api/public/relay/control/challenge",
        bearer,
        &RelayControlChallengeRequest {
            operation: operation.to_string(),
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            request_sha256: relay_control_request_sha256(&device_body),
        },
    )
    .await;
    let sign = |room: &str| {
        let message = relay_control_message(
            &challenge.broker_origin,
            &challenge.challenge_id,
            &challenge.challenge,
            &challenge.operation,
            &challenge.relay_id,
            room,
            &challenge.refresh_token_hash,
            &challenge.request_sha256,
        )
        .expect("control message");
        STANDARD.encode(seeded_relay_signing_key().sign(&message).to_bytes())
    };
    let signature = sign("room-a");
    let challenge_id = challenge.challenge_id.clone();
    let post_raw = |path: &str, body: Vec<u8>, signature: String| {
        let path = path.to_string();
        let challenge_id = challenge_id.clone();
        async move {
            relay_http::client::new()
                .post(format!("http://{address}{path}"))
                .bearer_auth(bearer)
                .header(RELAY_CONTROL_CHALLENGE_HEADER, challenge_id)
                .header(RELAY_CONTROL_SIGNATURE_HEADER, signature)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .expect("control post should send")
        }
    };
    let pairing_body = serde_json::to_vec(&PairingWsTokenRequest {
        relay_id: "relay-1".to_string(),
        broker_room_id: "room-a".to_string(),
        pairing_id: "pair-wrong-op".to_string(),
        expires_at: crate::join_ticket::unix_now().saturating_add(60),
    })
    .expect("pairing body");
    let wrong_op = post_raw(
        "/api/public/pairing/ws-token",
        pairing_body,
        signature.clone(),
    )
    .await;
    assert_ne!(wrong_op.status(), reqwest::StatusCode::OK);
    let wrong_room = post_raw("/api/public/devices", device_body.clone(), sign("room-b")).await;
    assert_ne!(wrong_room.status(), reqwest::StatusCode::OK);
    let wrong_key = post_raw(
        "/api/public/devices",
        device_body.clone(),
        STANDARD.encode(
            SigningKey::from_bytes(&[9_u8; 32])
                .sign(&[1_u8; 32])
                .to_bytes(),
        ),
    )
    .await;
    assert_ne!(wrong_key.status(), reqwest::StatusCode::OK);
    let granted = post_raw("/api/public/devices", device_body, signature).await;
    assert_eq!(granted.status(), reqwest::StatusCode::OK);

    let revoke_body = serde_json::to_vec(&DeviceGrantRevokeRequest {
        relay_id: "relay-1".to_string(),
        broker_room_id: "room-a".to_string(),
    })
    .expect("revoke body");
    let revoke_operation = "POST /api/public/devices/bound-device/revoke";
    let revoke_challenge: RelayControlChallengeResponse = public_post(
        address,
        "/api/public/relay/control/challenge",
        bearer,
        &RelayControlChallengeRequest {
            operation: revoke_operation.to_string(),
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            request_sha256: relay_control_request_sha256(&revoke_body),
        },
    )
    .await;
    let revoke_signature = STANDARD.encode(
        seeded_relay_signing_key()
            .sign(
                &relay_control_message(
                    &revoke_challenge.broker_origin,
                    &revoke_challenge.challenge_id,
                    &revoke_challenge.challenge,
                    &revoke_challenge.operation,
                    &revoke_challenge.relay_id,
                    &revoke_challenge.broker_room_id,
                    &revoke_challenge.refresh_token_hash,
                    &revoke_challenge.request_sha256,
                )
                .expect("revoke message"),
            )
            .to_bytes(),
    );
    let wrong_device = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/devices/other-device/revoke"
        ))
        .bearer_auth(bearer)
        .header(
            RELAY_CONTROL_CHALLENGE_HEADER,
            &revoke_challenge.challenge_id,
        )
        .header(RELAY_CONTROL_SIGNATURE_HEADER, &revoke_signature)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(revoke_body.clone())
        .send()
        .await
        .expect("wrong device should send");
    assert_ne!(wrong_device.status(), reqwest::StatusCode::OK);
    let revoked = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/devices/bound-device/revoke"
        ))
        .bearer_auth(bearer)
        .header(
            RELAY_CONTROL_CHALLENGE_HEADER,
            &revoke_challenge.challenge_id,
        )
        .header(RELAY_CONTROL_SIGNATURE_HEADER, revoke_signature)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(revoke_body)
        .send()
        .await
        .expect("revoke should send");
    assert_eq!(revoked.status(), reqwest::StatusCode::OK);

    let mut plane = test_public_control_plane().await;
    plane.set_relay_ws_ticket_challenge_ttl_for_test(0);
    let expired_address = spawn_public_mode_app_with(
        plane,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;
    let expired_body = serde_json::to_vec(&DeviceGrantRequest {
        relay_id: "relay-1".to_string(),
        broker_room_id: "room-a".to_string(),
        device_id: "expired-device".to_string(),
    })
    .expect("expired body");
    let expired: RelayControlChallengeResponse = public_post(
        expired_address,
        "/api/public/relay/control/challenge",
        bearer,
        &RelayControlChallengeRequest {
            operation: operation.to_string(),
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            request_sha256: relay_control_request_sha256(&expired_body),
        },
    )
    .await;
    let expired_signature = STANDARD.encode(
        seeded_relay_signing_key()
            .sign(
                &relay_control_message(
                    &expired.broker_origin,
                    &expired.challenge_id,
                    &expired.challenge,
                    &expired.operation,
                    &expired.relay_id,
                    &expired.broker_room_id,
                    &expired.refresh_token_hash,
                    &expired.request_sha256,
                )
                .expect("expired message"),
            )
            .to_bytes(),
    );
    let expired_post = relay_http::client::new()
        .post(format!("http://{expired_address}/api/public/devices"))
        .bearer_auth(bearer)
        .header(RELAY_CONTROL_CHALLENGE_HEADER, expired.challenge_id)
        .header(RELAY_CONTROL_SIGNATURE_HEADER, expired_signature)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(expired_body)
        .send()
        .await
        .expect("expired control should send");
    assert_ne!(expired_post.status(), reqwest::StatusCode::OK);

    let pairing_body = serde_json::to_vec(&PairingWsTokenRequest {
        relay_id: "relay-1".to_string(),
        broker_room_id: "room-a".to_string(),
        pairing_id: "pair-once".to_string(),
        expires_at: crate::join_ticket::unix_now().saturating_add(60),
    })
    .expect("pairing body");
    let once: RelayControlChallengeResponse = public_post(
        address,
        "/api/public/relay/control/challenge",
        bearer,
        &RelayControlChallengeRequest {
            operation: "POST /api/public/pairing/ws-token".to_string(),
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            request_sha256: relay_control_request_sha256(&pairing_body),
        },
    )
    .await;
    let once_signature = STANDARD.encode(
        seeded_relay_signing_key()
            .sign(
                &relay_control_message(
                    &once.broker_origin,
                    &once.challenge_id,
                    &once.challenge,
                    &once.operation,
                    &once.relay_id,
                    &once.broker_room_id,
                    &once.refresh_token_hash,
                    &once.request_sha256,
                )
                .expect("pairing message"),
            )
            .to_bytes(),
    );
    let send_once = || {
        let body = pairing_body.clone();
        let signature = once_signature.clone();
        let challenge_id = once.challenge_id.clone();
        async move {
            relay_http::client::new()
                .post(format!("http://{address}/api/public/pairing/ws-token"))
                .bearer_auth(bearer)
                .header(RELAY_CONTROL_CHALLENGE_HEADER, challenge_id)
                .header(RELAY_CONTROL_SIGNATURE_HEADER, signature)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .expect("concurrent pairing should send")
                .status()
        }
    };
    let (left, right) = tokio::join!(send_once(), send_once());
    assert_eq!(
        [left, right]
            .iter()
            .filter(|status| **status == reqwest::StatusCode::OK)
            .count(),
        1,
        "one control proof must mint one pairing ticket"
    );
}

#[tokio::test]
async fn stolen_self_hosted_relay_ticket_cannot_take_the_seat() {
    use hmac::{KeyInit, Mac};
    let address = spawn_app().await;
    let mut keyless = JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key());
    keyless.relay_verify_key = None;
    assert!(
        test_join_ticket_key().mint(&keyless).is_err(),
        "a relay ticket without a verify key must not mint"
    );
    let payload = serde_json::to_vec(&keyless).expect("keyless claims");
    let payload_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(
        b"broker-test-secret-a3f76b4c2089d15e6b0fa873c4e9521d",
    )
    .expect("test hmac key");
    mac.update(payload_b64.as_bytes());
    let keyless_ticket = format!(
        "{payload_b64}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    );
    let keyless_url = format!(
        "ws://{address}/ws/room-a?role=relay&client_version={}&peer_id=relay-1&join_ticket={keyless_ticket}",
        client_version::DEFAULT_MIN_RELAY_VERSION
    );
    let (mut keyless_socket, _) = connect_async(&keyless_url)
        .await
        .expect("old ticket should still open a socket");
    let keyless_frame = tokio::time::timeout(Duration::from_secs(2), keyless_socket.next())
        .await
        .expect("keyless ticket should be answered")
        .expect("keyless socket should produce a frame")
        .expect("keyless frame should decode");
    let keyless_text = match keyless_frame {
        Message::Text(text) => text,
        Message::Close(_) => String::new().into(),
        other => panic!("keyless ticket must not be seated, got {other:?}"),
    };
    assert!(
        !keyless_text.contains("\"type\":\"welcome\""),
        "a keyless relay ticket must not be welcomed: {keyless_text}"
    );

    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );
    let (mut seated, _) = connect_async(&url)
        .await
        .expect("ticket holder should connect");
    let seated_challenge = read_server_message(&mut seated).await;
    let ServerMessage::RelayJoinChallenge {
        challenge_id,
        challenge,
        broker_origin,
        relay_id,
        broker_room_id,
        relay_peer_id,
        ticket_sha256,
        relay_verify_key,
    } = &seated_challenge
    else {
        panic!("self-hosted relay join must challenge before seating, got {seated_challenge:?}");
    };
    assert_eq!(relay_verify_key, &seeded_relay_verify_key());
    assert_eq!(broker_origin, "self-hosted");
    let seated_message = relay_join_message(
        broker_origin,
        challenge_id,
        challenge,
        ticket_sha256,
        relay_id,
        broker_room_id,
        relay_peer_id,
    )
    .expect("join message");
    let seated_signature =
        STANDARD.encode(seeded_relay_signing_key().sign(&seated_message).to_bytes());
    seated
        .send(Message::Text(
            serde_json::to_string(&ClientMessage::RelayJoinProof {
                challenge_id: challenge_id.clone(),
                signature: seated_signature.clone(),
            })
            .expect("proof")
            .into(),
        ))
        .await
        .expect("proof should send");
    match read_server_message(&mut seated).await {
        ServerMessage::Welcome { peer_id, .. } => assert_eq!(peer_id, "relay-1"),
        other => panic!("expected welcome after possession, got {other:?}"),
    }

    let (mut thief, _) = connect_async(&url)
        .await
        .expect("copied ticket should open a socket");
    let thief_challenge = read_server_message(&mut thief).await;
    let ServerMessage::RelayJoinChallenge {
        challenge_id: thief_challenge_id,
        challenge: thief_challenge_bytes,
        broker_origin: thief_origin,
        relay_id: thief_relay,
        broker_room_id: thief_room,
        relay_peer_id: thief_peer,
        ticket_sha256: thief_ticket,
        ..
    } = &thief_challenge
    else {
        panic!("copied ticket must be challenged, got {thief_challenge:?}");
    };
    let wrong_key = SigningKey::from_bytes(&[9_u8; 32]);
    let wrong_message = relay_join_message(
        thief_origin,
        thief_challenge_id,
        thief_challenge_bytes,
        thief_ticket,
        thief_relay,
        thief_room,
        thief_peer,
    )
    .expect("thief message");
    thief
        .send(Message::Text(
            serde_json::to_string(&ClientMessage::RelayJoinProof {
                challenge_id: thief_challenge_id.clone(),
                signature: STANDARD.encode(wrong_key.sign(&wrong_message).to_bytes()),
            })
            .expect("wrong proof")
            .into(),
        ))
        .await
        .expect("wrong proof should send");
    let rejected = tokio::time::timeout(Duration::from_secs(2), thief.next())
        .await
        .expect("wrong key should be answered")
        .expect("wrong-key socket should produce a frame")
        .expect("wrong-key frame should decode");
    match rejected {
        Message::Close(_) => {}
        Message::Text(text) => assert!(
            !text.contains("\"type\":\"welcome\""),
            "a copied ticket without the relay key must not be welcomed: {text}"
        ),
        other => panic!("copied ticket must not deliver room content, got {other:?}"),
    }

    let ping = b"self-hosted-seat".to_vec();
    seated
        .send(Message::Ping(ping.clone().into()))
        .await
        .expect("original relay must stay writable");
    let frame = tokio::time::timeout(Duration::from_secs(2), seated.next())
        .await
        .expect("original relay must still receive a pong")
        .expect("seated socket should stay open")
        .expect("pong frame should decode");
    match frame {
        Message::Pong(payload) => assert_eq!(payload, ping),
        other => panic!("expected a matching pong on the original socket, got {other:?}"),
    }

    let again = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );
    let (mut reconnect, _) = connect_async(&again)
        .await
        .expect("legitimate reconnect should connect");
    match next_server_message(&mut reconnect).await {
        ServerMessage::Welcome { peer_id, .. } => assert_eq!(peer_id, "relay-1"),
        other => panic!("legitimate reconnect should be welcomed, got {other:?}"),
    }
}

#[tokio::test]
async fn legitimate_relay_can_refresh_its_ticket_and_reconnect() {
    let address = spawn_public_mode_app().await;
    let first = post_signed_relay_ws_token(
        address,
        "relay-refresh-1",
        "relay-1",
        "room-a",
        "relay-1",
        &seeded_relay_signing_key(),
    )
    .await;
    let second = post_signed_relay_ws_token(
        address,
        "relay-refresh-1",
        "relay-1",
        "room-a",
        "relay-1",
        &seeded_relay_signing_key(),
    )
    .await;
    assert_ne!(first.relay_ws_token, second.relay_ws_token);
    for token in [&first.relay_ws_token, &second.relay_ws_token] {
        let url = format!(
            "ws://{address}/ws/room-a?role=relay&client_version=0.11.3&peer_id=relay-1&join_ticket={token}"
        );
        let (mut socket, _) = connect_async(&url).await.expect("relay should reconnect");
        match next_server_message(&mut socket).await {
            ServerMessage::Welcome { peer_id, .. } => assert_eq!(peer_id, "relay-1"),
            other => panic!("unexpected welcome: {other:?}"),
        }
    }
}

#[tokio::test]
async fn relay_ws_ticket_proof_rejects_the_wrong_peer_room_relay_and_origin() {
    let address = spawn_public_mode_app().await;
    let other = spawn_public_mode_app().await;
    let challenge =
        relay_ws_challenge(address, "relay-refresh-1", "relay-1", "room-a", "relay-1").await;
    let signature =
        sign_relay_ws_ticket(&seeded_relay_signing_key(), &challenge, "relay-refresh-1");
    let refresh_token_hash = relay_util::sha256_hex("relay-refresh-1");
    let wrong_origin = relay_ws_ticket_message(
        "https://evil.example",
        &challenge.challenge_id,
        &challenge.challenge,
        &challenge.relay_id,
        &challenge.broker_room_id,
        &challenge.relay_peer_id,
        &refresh_token_hash,
    )
    .expect("message");
    let wrong_origin_signature =
        STANDARD.encode(seeded_relay_signing_key().sign(&wrong_origin).to_bytes());

    for (relay_id, room, peer, signature) in [
        ("relay-1", "room-a", "other-peer", signature.clone()),
        ("relay-1", "room-b", "relay-1", signature.clone()),
        ("relay-2", "room-a", "relay-1", signature.clone()),
        ("relay-1", "room-a", "relay-1", wrong_origin_signature),
    ] {
        let response = public_post_response(
            address,
            "/api/public/relay/ws-token",
            "relay-refresh-1",
            &RelayWsTokenRequest {
                relay_id: relay_id.to_string(),
                broker_room_id: room.to_string(),
                relay_peer_id: peer.to_string(),
                challenge_id: challenge.challenge_id.clone(),
                challenge_signature: signature,
            },
        )
        .await;
        let status = response.status();
        let body = response.text().await.expect("body");
        assert_no_relay_ticket(status, &body);
    }

    let elsewhere = public_post_response(
        other,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &RelayWsTokenRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            relay_peer_id: "relay-1".to_string(),
            challenge_id: challenge.challenge_id.clone(),
            challenge_signature: signature.clone(),
        },
    )
    .await;
    let status = elsewhere.status();
    let body = elsewhere.text().await.expect("body");
    assert_no_relay_ticket(status, &body);

    let minted = public_post_response(
        address,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &RelayWsTokenRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            relay_peer_id: "relay-1".to_string(),
            challenge_id: challenge.challenge_id,
            challenge_signature: signature,
        },
    )
    .await;
    assert_eq!(minted.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn invalid_relay_ws_ticket_proof_leaves_the_challenge_usable() {
    let address = spawn_public_mode_app().await;
    let challenge =
        relay_ws_challenge(address, "relay-refresh-1", "relay-1", "room-a", "relay-1").await;
    let rejected = public_post_response(
        address,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &RelayWsTokenRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            relay_peer_id: "relay-1".to_string(),
            challenge_id: challenge.challenge_id.clone(),
            challenge_signature: STANDARD.encode([7_u8; 64]),
        },
    )
    .await;
    assert_ne!(rejected.status(), reqwest::StatusCode::OK);
    let minted: RelayWsTokenResponse = public_post(
        address,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &RelayWsTokenRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            relay_peer_id: "relay-1".to_string(),
            challenge_id: challenge.challenge_id.clone(),
            challenge_signature: sign_relay_ws_ticket(
                &seeded_relay_signing_key(),
                &challenge,
                "relay-refresh-1",
            ),
        },
    )
    .await;
    let url = format!(
        "ws://{address}/ws/room-a?role=relay&client_version=0.11.3&peer_id=relay-1&join_ticket={}",
        minted.relay_ws_token
    );
    let (mut socket, _) = connect_async(&url).await.expect("relay should connect");
    assert!(matches!(
        next_server_message(&mut socket).await,
        ServerMessage::Welcome { .. }
    ));
}

#[tokio::test]
async fn relay_ws_ticket_challenge_rejects_expiry_replay_and_double_complete() {
    let mut plane = test_public_control_plane().await;
    plane.set_relay_ws_ticket_challenge_ttl_for_test(0);
    let expired_address = spawn_public_mode_app_with(
        plane,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;
    let expired = relay_ws_challenge(
        expired_address,
        "relay-refresh-1",
        "relay-1",
        "room-a",
        "relay-1",
    )
    .await;
    let expired_complete = public_post_response(
        expired_address,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &RelayWsTokenRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            relay_peer_id: "relay-1".to_string(),
            challenge_id: expired.challenge_id.clone(),
            challenge_signature: sign_relay_ws_ticket(
                &seeded_relay_signing_key(),
                &expired,
                "relay-refresh-1",
            ),
        },
    )
    .await;
    assert_eq!(expired_complete.status(), reqwest::StatusCode::BAD_REQUEST);
    let expired_body = expired_complete.text().await.expect("body");
    assert!(expired_body.contains("expired"), "{expired_body}");

    let address = spawn_public_mode_app().await;
    let challenge =
        relay_ws_challenge(address, "relay-refresh-1", "relay-1", "room-a", "relay-1").await;
    let request = RelayWsTokenRequest {
        relay_id: "relay-1".to_string(),
        broker_room_id: "room-a".to_string(),
        relay_peer_id: "relay-1".to_string(),
        challenge_id: challenge.challenge_id.clone(),
        challenge_signature: sign_relay_ws_ticket(
            &seeded_relay_signing_key(),
            &challenge,
            "relay-refresh-1",
        ),
    };
    let first = public_post_response(
        address,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &request,
    )
    .await;
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let replay = public_post_response(
        address,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &request,
    )
    .await;
    assert_ne!(replay.status(), reqwest::StatusCode::OK);

    let again =
        relay_ws_challenge(address, "relay-refresh-1", "relay-1", "room-a", "relay-1").await;
    let raced = RelayWsTokenRequest {
        challenge_id: again.challenge_id.clone(),
        challenge_signature: sign_relay_ws_ticket(
            &seeded_relay_signing_key(),
            &again,
            "relay-refresh-1",
        ),
        ..request
    };
    let left = public_post_response(
        address,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &raced,
    );
    let right = public_post_response(
        address,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &raced,
    );
    let (left, right) = tokio::join!(left, right);
    let statuses = [left.status(), right.status()];
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == reqwest::StatusCode::OK)
            .count(),
        1,
        "concurrent completion must succeed once, got {statuses:?}"
    );
}

#[tokio::test]
async fn relay_ws_ticket_challenges_are_capped() {
    let plane = test_public_control_plane().await;
    for index in 0..64 {
        plane
            .create_relay_ws_ticket_challenge(
                "relay-refresh-1",
                RelayWsTokenChallengeRequest {
                    relay_id: "relay-1".to_string(),
                    broker_room_id: "room-a".to_string(),
                    relay_peer_id: format!("peer-{index}"),
                },
            )
            .await
            .expect("challenge under the cap should be accepted");
    }
    let overflow = plane
        .create_relay_ws_ticket_challenge(
            "relay-refresh-1",
            RelayWsTokenChallengeRequest {
                relay_id: "relay-1".to_string(),
                broker_room_id: "room-a".to_string(),
                relay_peer_id: "peer-overflow".to_string(),
            },
        )
        .await
        .expect_err("the challenge map must stay bounded");
    assert!(overflow.contains("too many"), "{overflow}");
}

#[tokio::test]
async fn public_registration_without_verify_key_cannot_mint_a_relay_ws_ticket() {
    let plane = PublicControlPlane::from_parts(
        Some("public-broker-issuer-secret-a3f76b4c2089d15e6b0fa873c4e9521d".to_string()),
        Some(
            serde_json::to_string(&vec![serde_json::json!({
                "relay_id": "relay-1",
                "broker_room_id": "room-a",
                "refresh_token": "relay-refresh-1"
            })])
            .expect("registrations"),
        ),
        None,
        Some("300".to_string()),
        Some("300".to_string()),
    )
    .await
    .expect("plane");
    let address = spawn_public_mode_app_with(
        plane,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;
    let response = public_post_response(
        address,
        "/api/public/relay/ws-token/challenge",
        "relay-refresh-1",
        &RelayWsTokenChallengeRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            relay_peer_id: "relay-1".to_string(),
        },
    )
    .await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body = response.text().await.expect("body");
    assert!(body.contains("no enrolled verify key"), "{body}");
}

fn pairing_ticket_request(
    relay_id: &str,
    broker_room_id: &str,
    pairing_id: &str,
    expires_at: u64,
) -> PairingWsTokenRequest {
    PairingWsTokenRequest {
        relay_id: relay_id.to_string(),
        broker_room_id: broker_room_id.to_string(),
        pairing_id: pairing_id.to_string(),
        expires_at,
    }
}

/// The relay picks `expires_at`, but a surface ticket must not outlive the 600s the
/// official relay ever asks for (`MAX_PAIRING_TTL_SECS` in relay-server).
#[tokio::test]
async fn a_pairing_ticket_never_outlives_the_relay_pairing_cap() {
    let address = spawn_public_mode_app().await;

    let response: PairingWsTokenResponse = public_post(
        address,
        "/api/public/pairing/ws-token",
        "relay-refresh-1",
        &pairing_ticket_request("relay-1", "room-a", "pair-forever", u64::MAX - 1),
    )
    .await;
    let claims =
        JoinTicketKey::from_secret(b"public-broker-issuer-secret-a3f76b4c2089d15e6b0fa873c4e9521d")
            .expect("issuer key")
            .verify(&response.pairing_join_ticket)
            .expect("the minted ticket should verify");
    let cap = crate::join_ticket::unix_now() + 600;
    assert!(
        claims
            .expires_at
            .is_some_and(|expires_at| expires_at <= cap),
        "pairing ticket outlives the relay pairing cap: {:?}",
        claims.expires_at
    );
    assert_eq!(
        claims.expires_at,
        Some(response.pairing_join_ticket_expires_at)
    );

    let already_expired = public_post_response(
        address,
        "/api/public/pairing/ws-token",
        "relay-refresh-1",
        &pairing_ticket_request(
            "relay-1",
            "room-a",
            "pair-expired",
            crate::join_ticket::unix_now().saturating_sub(1),
        ),
    )
    .await
    .status();
    assert_eq!(already_expired, reqwest::StatusCode::BAD_REQUEST);
}

/// Issuance was bounded only per IP and route, so one relay could mint pairing tickets as
/// fast as the whole API allows.
#[tokio::test]
async fn pairing_tickets_have_a_per_relay_budget() {
    let plane = PublicControlPlane::from_parts(
        Some("public-broker-issuer-secret-a3f76b4c2089d15e6b0fa873c4e9521d".to_string()),
        Some(
            serde_json::to_string(&vec![
                json!({
                    "relay_id": "relay-1",
                    "broker_room_id": "room-a",
                    "refresh_token": "relay-refresh-1",
                    "relay_verify_key": seeded_relay_verify_key(),
                }),
                json!({
                    "relay_id": "relay-2",
                    "broker_room_id": "room-b",
                    "refresh_token": "relay-refresh-2",
                    "relay_verify_key": STANDARD.encode(
                        SigningKey::from_bytes(&[8_u8; 32]).verifying_key().to_bytes()
                    ),
                }),
            ])
            .expect("relay registrations should encode"),
        ),
        None,
        None,
        None,
    )
    .await
    .expect("public control plane should configure");
    let address = spawn_public_mode_app_with(
        plane,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;
    remember_relay_signing_key("relay-refresh-2", &SigningKey::from_bytes(&[8_u8; 32]));

    let mut statuses = Vec::new();
    for index in 0..100 {
        let expires_at = crate::join_ticket::unix_now() + 180;
        statuses.push(
            public_post_response(
                address,
                "/api/public/pairing/ws-token",
                "relay-refresh-1",
                &pairing_ticket_request("relay-1", "room-a", &format!("pair-{index}"), expires_at),
            )
            .await
            .status(),
        );
    }
    assert!(
        statuses[..20]
            .iter()
            .all(|status| *status == reqwest::StatusCode::OK),
        "someone pairing a handful of devices must stay well inside the budget: {statuses:?}"
    );
    assert_eq!(
        statuses[99],
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "one relay must not mint a hundred pairing tickets a minute"
    );

    let other_relay = public_post_response(
        address,
        "/api/public/pairing/ws-token",
        "relay-refresh-2",
        &pairing_ticket_request(
            "relay-2",
            "room-b",
            "pair-other",
            crate::join_ticket::unix_now() + 180,
        ),
    )
    .await
    .status();
    assert_eq!(
        other_relay,
        reqwest::StatusCode::OK,
        "one relay's budget must not spend another's"
    );
}

#[tokio::test]
async fn public_pairing_and_device_tokens_work_end_to_end() {
    let address = spawn_public_mode_app().await;

    let relay_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        "relay-refresh-1",
        "relay-1".to_string(),
        "room-a".to_string(),
        "relay-1".to_string(),
        &seeded_relay_signing_key(),
    )
    .await;
    let relay_url = format!(
        "ws://{address}/ws/room-a?role=relay&client_version=0.11.3&peer_id=relay-1&join_ticket={}",
        relay_token.relay_ws_token
    );
    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay should connect");
    let _welcome = next_server_message(&mut relay).await;

    let pairing_token: PairingWsTokenResponse = public_post(
        address,
        "/api/public/pairing/ws-token",
        "relay-refresh-1",
        &PairingWsTokenRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            pairing_id: "pair-1".to_string(),
            expires_at: u64::MAX - 1,
        },
    )
    .await;
    let pairing_url = format!(
        "ws://{address}/ws/room-a?role=surface&join_ticket={}",
        pairing_token.pairing_join_ticket
    );
    let (mut pairing_surface, _) = connect_async(&pairing_url)
        .await
        .expect("pairing surface should connect");
    let _welcome = next_server_message(&mut pairing_surface).await;
    pairing_surface
        .close(None)
        .await
        .expect("pairing surface should close");
    let _left = next_server_message(&mut relay).await;

    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-1".to_string(),
        },
    )
    .await;
    assert_eq!(device_grant.device_id, "device-1");

    let first_device_url = format!(
        "ws://{address}/ws/room-a?role=surface&join_ticket={}",
        device_grant.device_ws_token
    );
    let (mut device_surface, _) = connect_async(&first_device_url)
        .await
        .expect("device surface should connect");
    let _welcome = next_server_message(&mut device_surface).await;
    device_surface
        .close(None)
        .await
        .expect("device surface should close");
    let _left = next_server_message(&mut relay).await;

    let refreshed: DeviceWsTokenResponse = relay_http::client::new()
        .post(format!("http://{address}/api/public/device/ws-token"))
        .bearer_auth(&device_grant.device_refresh_token)
        .send()
        .await
        .expect("refresh request should send")
        .error_for_status()
        .expect("refresh should succeed")
        .json()
        .await
        .expect("refresh response should parse");
    assert_eq!(refreshed.device_id, "device-1");

    let second_device_url = format!(
        "ws://{address}/ws/room-a?role=surface&join_ticket={}",
        refreshed.device_ws_token
    );
    let (mut second_surface, _) = connect_async(&second_device_url)
        .await
        .expect("refreshed surface should connect");
    let _welcome = next_server_message(&mut second_surface).await;
    second_surface
        .close(None)
        .await
        .expect("refreshed surface should close");
    let _left = next_server_message(&mut relay).await;

    let revoke: DeviceGrantRevokeResponse = public_post(
        address,
        "/api/public/devices/device-1/revoke",
        "relay-refresh-1",
        &DeviceGrantRevokeRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
        },
    )
    .await;
    assert!(revoke.revoked);

    let error_body = public_post_expect_status(
        address,
        "/api/public/device/ws-token",
        &device_grant.device_refresh_token,
        &serde_json::json!({}),
        reqwest::StatusCode::UNAUTHORIZED,
    )
    .await;
    assert!(error_body.contains("request failed"));
}

#[tokio::test]
async fn public_bulk_revoke_keeps_selected_device() {
    let address = spawn_public_mode_app().await;

    let _keep: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "keep-me".to_string(),
        },
    )
    .await;
    let revoked: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "revoke-me".to_string(),
        },
    )
    .await;

    let response: DeviceGrantBulkRevokeResponse = public_post(
        address,
        "/api/public/devices/revoke-others",
        "relay-refresh-1",
        &DeviceGrantBulkRevokeRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            keep_device_id: "keep-me".to_string(),
        },
    )
    .await;
    assert_eq!(response.kept_device_id, "keep-me");
    assert_eq!(response.revoked_device_ids, vec!["revoke-me".to_string()]);

    let error_body = public_post_expect_status(
        address,
        "/api/public/device/ws-token",
        &revoked.device_refresh_token,
        &serde_json::json!({}),
        reqwest::StatusCode::UNAUTHORIZED,
    )
    .await;
    assert!(error_body.contains("request failed"));
}

type TestSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn seat_public_relay(address: SocketAddr) -> TestSocket {
    let relay_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        "relay-refresh-1",
        "relay-1".to_string(),
        "room-a".to_string(),
        "relay-1".to_string(),
        &seeded_relay_signing_key(),
    )
    .await;
    let (mut relay, _) = connect_async(format!(
        "ws://{address}/ws/room-a?role=relay&client_version=0.11.3&peer_id=relay-1&join_ticket={}",
        relay_token.relay_ws_token
    ))
    .await
    .expect("relay should connect");
    let _welcome = next_server_message(&mut relay).await;
    relay
}

async fn seat_surface(address: SocketAddr, ticket: &str) -> (TestSocket, String) {
    let (mut socket, _) = connect_async(format!(
        "ws://{address}/ws/room-a?role=surface&join_ticket={ticket}"
    ))
    .await
    .expect("surface should connect");
    match next_server_message(&mut socket).await {
        ServerMessage::Welcome { peer_id, .. } => (socket, peer_id),
        other => panic!("surface expected a welcome, got {other:?}"),
    }
}

async fn grant_device(address: SocketAddr, device_id: &str) -> DeviceGrantResponse {
    public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: device_id.to_string(),
        },
    )
    .await
}

async fn seat_pairing_surface(address: SocketAddr, pairing_id: &str) -> (TestSocket, String) {
    let pairing: PairingWsTokenResponse = public_post(
        address,
        "/api/public/pairing/ws-token",
        "relay-refresh-1",
        &PairingWsTokenRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            pairing_id: pairing_id.to_string(),
            expires_at: u64::MAX - 1,
        },
    )
    .await;
    seat_surface(address, &pairing.pairing_join_ticket).await
}

/// What the relay sends a phone's pairing seat when the pairing is approved.
async fn approve_pairing_seat(
    relay: &mut TestSocket,
    seat: &mut TestSocket,
    seat_peer_id: &str,
    pairing_id: &str,
    device_id: &str,
) {
    relay
        .send(Message::Text(
            serde_json::to_string(&ClientMessage::Publish {
                protocol_version: protocol::BROKER_PROTOCOL_VERSION,
                payload: serde_json::json!({
                    "kind": "encrypted_pairing_result",
                    "pairing_id": pairing_id,
                    "target_peer_id": seat_peer_id,
                    "device_id": device_id,
                    "envelope": {},
                }),
            })
            .expect("publish should encode")
            .into(),
        ))
        .await
        .expect("relay publish should send");
    loop {
        if let ServerMessage::Message { .. } = read_server_message(seat).await {
            break;
        }
    }
}

/// Skips presence noise; panics if the socket is still open with nothing to say.
async fn expect_closed_with(label: &str, socket: &mut TestSocket, code: &str) {
    let closed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match read_server_message(socket).await {
                ServerMessage::Presence { .. } => continue,
                ServerMessage::Error { code: got, .. } => break got,
                other => panic!("{label}: expected {code}, got {other:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{label}: still open, expected {code}"));
    assert_eq!(closed, code, "{label}");
    match socket.next().await {
        None | Some(Ok(Message::Close(_))) | Some(Err(_)) => {}
        Some(Ok(other)) => panic!("{label}: expected the socket to end, got {other:?}"),
    }
}

// The ws token outlives the grant by up to its TTL, so the join must consult the grant,
// and the open sockets must go: the broker never re-checks a seated peer.
#[tokio::test]
async fn revoking_a_device_closes_its_seats_and_refuses_its_unexpired_token() {
    let (address, broker, _control) = spawn_public_mode_app_with_access_and_state(
        std::sync::Arc::new(OpenAccessStrategy),
        BrokerState::default(),
    )
    .await;
    let mut relay = seat_public_relay(address).await;
    let revoked = grant_device(address, "device-1").await;
    let kept = grant_device(address, "device-2").await;
    let (mut revoked_socket, _) = seat_surface(address, &revoked.device_ws_token).await;
    // Right after pairing a phone keeps its pairing socket, which joined with no device id.
    let (mut pairing_socket, pairing_peer) = seat_pairing_surface(address, "pair-1").await;
    approve_pairing_seat(
        &mut relay,
        &mut pairing_socket,
        &pairing_peer,
        "pair-1",
        "device-1",
    )
    .await;
    let (_kept_socket, _) = seat_surface(address, &kept.device_ws_token).await;
    assert_eq!(broker.room_peer_count("room-a").await, 4);

    let _: DeviceGrantRevokeResponse = public_post(
        address,
        "/api/public/devices/device-1/revoke",
        "relay-refresh-1",
        &DeviceGrantRevokeRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
        },
    )
    .await;

    expect_closed_with("device socket", &mut revoked_socket, "device_revoked").await;
    expect_closed_with("pairing socket", &mut pairing_socket, "device_revoked").await;
    assert_eq!(
        broker.room_peer_count("room-a").await,
        2,
        "the relay and the other device stay seated"
    );
    let (mut rejoin, _) = connect_async(format!(
        "ws://{address}/ws/room-a?role=surface&join_ticket={}",
        revoked.device_ws_token
    ))
    .await
    .expect("tcp connects");
    expect_closed_with("rejoin", &mut rejoin, "join_rejected").await;

    let repaired = grant_device(address, "device-1").await;
    let _ = seat_surface(address, &repaired.device_ws_token).await;
}

#[tokio::test]
async fn bulk_revoke_closes_every_other_devices_seats() {
    let (address, broker, _control) = spawn_public_mode_app_with_access_and_state(
        std::sync::Arc::new(OpenAccessStrategy),
        BrokerState::default(),
    )
    .await;
    let mut relay = seat_public_relay(address).await;
    let kept = grant_device(address, "keep-me").await;
    let revoked = grant_device(address, "revoke-me").await;
    let (_kept_socket, _) = seat_surface(address, &kept.device_ws_token).await;
    let (mut revoked_socket, _) = seat_surface(address, &revoked.device_ws_token).await;
    let (mut pairing_socket, pairing_peer) = seat_pairing_surface(address, "pair-2").await;
    approve_pairing_seat(
        &mut relay,
        &mut pairing_socket,
        &pairing_peer,
        "pair-2",
        "revoke-me",
    )
    .await;
    // A phone still scanning a QR code belongs to no device yet and must not be closed.
    let (_scanning_socket, _) = seat_pairing_surface(address, "pair-3").await;

    let _: DeviceGrantBulkRevokeResponse = public_post(
        address,
        "/api/public/devices/revoke-others",
        "relay-refresh-1",
        &DeviceGrantBulkRevokeRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            keep_device_id: "keep-me".to_string(),
        },
    )
    .await;

    expect_closed_with("device socket", &mut revoked_socket, "device_revoked").await;
    expect_closed_with("pairing socket", &mut pairing_socket, "device_revoked").await;
    assert_eq!(
        broker.room_peer_count("room-a").await,
        3,
        "the relay, the kept device and the phone mid-pairing stay seated"
    );
    let (mut rejoin, _) = connect_async(format!(
        "ws://{address}/ws/room-a?role=surface&join_ticket={}",
        revoked.device_ws_token
    ))
    .await
    .expect("tcp connects");
    expect_closed_with("rejoin", &mut rejoin, "join_rejected").await;
}

#[tokio::test]
async fn public_client_grants_list_relays_and_track_revoke() {
    let address = spawn_public_mode_app().await;
    let signing_key = SigningKey::from_bytes(&[7_u8; 32]);

    let grant = public_client_pair(
        address,
        "relay-refresh-1",
        &signing_key,
        &ClientGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-1".to_string(),
            client_verify_key: STANDARD.encode(signing_key.verifying_key().to_bytes()),
            client_label: Some("Phone".to_string()),
            device_label: Some("Phone".to_string()),
        },
    )
    .await;
    assert!(grant.client_id.starts_with("client-"));

    let relays: ClientRelaysResponse =
        public_get(address, "/api/public/relays", &grant.client_refresh_token).await;
    assert_eq!(relays.client_id, grant.client_id);
    assert_eq!(relays.relays.len(), 1);
    assert_eq!(relays.relays[0].relay_id, "relay-1");
    assert_eq!(relays.relays[0].broker_room_id, "room-a");
    assert_eq!(relays.relays[0].device_id, "device-1");
    assert_eq!(relays.relays[0].device_label.as_deref(), Some("Phone"));

    let _: DeviceGrantRevokeResponse = public_post(
        address,
        "/api/public/devices/device-1/revoke",
        "relay-refresh-1",
        &DeviceGrantRevokeRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
        },
    )
    .await;

    let relays_after_revoke: ClientRelaysResponse =
        public_get(address, "/api/public/relays", &grant.client_refresh_token).await;
    assert!(relays_after_revoke.relays.is_empty());
}

#[tokio::test]
async fn public_client_session_cookie_can_list_relays() {
    let address = spawn_public_mode_app().await;
    let signing_key = SigningKey::from_bytes(&[8_u8; 32]);

    let grant = public_client_pair(
        address,
        "relay-refresh-1",
        &signing_key,
        &ClientGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-client-cookie".to_string(),
            client_verify_key: STANDARD.encode(signing_key.verifying_key().to_bytes()),
            client_label: Some("Tablet".to_string()),
            device_label: Some("Tablet".to_string()),
        },
    )
    .await;

    let session_response = public_post_response(
        address,
        "/api/public/client/session",
        &grant.client_refresh_token,
        &serde_json::json!({}),
    )
    .await
    .error_for_status()
    .expect("client session request should succeed");
    let cookie = set_cookie_name_value(&session_response);
    let session: ClientSessionResponse = session_response
        .json()
        .await
        .expect("client session response should decode");
    assert_eq!(session.client_id, grant.client_id);

    let response = relay_http::client::new()
        .get(format!("http://{address}/api/public/relays"))
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await
        .expect("cookie relay directory request should complete")
        .error_for_status()
        .expect("cookie relay directory request should succeed");
    let relays: ClientRelaysResponse = response
        .json()
        .await
        .expect("relay directory response should decode");
    assert_eq!(relays.client_id, grant.client_id);
    assert_eq!(relays.relays.len(), 1);
    assert_eq!(relays.relays[0].relay_id, "relay-1");
}

// Regression test: the cookie-authenticated relay directory is client-specific
// private data. If the origin sends no `Cache-Control`, a browser or shared
// intermediary is free to store and reuse it, risking stale data or
// cross-client disclosure. Every `/api/*` response must be `no-store` so
// authenticated JSON is never cached.
#[tokio::test]
async fn cookie_authenticated_relay_directory_is_no_store() {
    let address = spawn_public_mode_app().await;
    let signing_key = SigningKey::from_bytes(&[24_u8; 32]);

    let grant = public_client_pair(
        address,
        "relay-refresh-1",
        &signing_key,
        &ClientGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-no-store".to_string(),
            client_verify_key: STANDARD.encode(signing_key.verifying_key().to_bytes()),
            client_label: Some("Tablet".to_string()),
            device_label: Some("Tablet".to_string()),
        },
    )
    .await;

    let session_response = public_post_response(
        address,
        "/api/public/client/session",
        &grant.client_refresh_token,
        &serde_json::json!({}),
    )
    .await
    .error_for_status()
    .expect("client session request should succeed");
    let cookie = set_cookie_name_value(&session_response);

    let response = relay_http::client::new()
        .get(format!("http://{address}/api/public/relays"))
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await
        .expect("cookie relay directory request should complete")
        .error_for_status()
        .expect("cookie relay directory request should succeed");

    let cache_control = response
        .headers()
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .map(str::to_ascii_lowercase);
    assert_eq!(
        cache_control.as_deref(),
        Some("no-store"),
        "cookie-authenticated relay directory must not be cacheable"
    );
}

#[tokio::test]
async fn public_superseded_client_token_cannot_rotate_into_a_fresh_token() {
    let address = spawn_public_mode_app().await;
    let key = SigningKey::from_bytes(&[31; 32]);
    let client = public_client_pair(
        address,
        "relay-refresh-1",
        &key,
        &ClientGrantRequest {
            relay_id: "relay-1".into(),
            broker_room_id: "room-a".into(),
            device_id: "phone-fixed-grace".into(),
            client_verify_key: STANDARD.encode(key.verifying_key().to_bytes()),
            client_label: None,
            device_label: None,
        },
    )
    .await;
    public_post_response(
        address,
        "/api/public/client/rotate",
        &client.client_refresh_token,
        &json!({}),
    )
    .await
    .error_for_status()
    .expect("current token can rotate");
    let rejected = public_post_response(
        address,
        "/api/public/client/rotate",
        &client.client_refresh_token,
        &json!({}),
    )
    .await;
    assert_eq!(rejected.status(), reqwest::StatusCode::UNAUTHORIZED);
}

async fn signed_refresh_request(
    address: SocketAddr,
    key: &SigningKey,
    client_id: &str,
    room: Option<&str>,
) -> serde_json::Value {
    signed_refresh_request_with_origin(address, address, key, client_id, room).await
}

async fn signed_refresh_request_with_origin(
    address: SocketAddr,
    origin_address: SocketAddr,
    key: &SigningKey,
    client_id: &str,
    room: Option<&str>,
) -> serde_json::Value {
    let response = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/client/refresh/challenge"
        ))
        .header(reqwest::header::HOST, origin_address.to_string())
        .json(&refresh_init_body(
            origin_address,
            key,
            client_id,
            room,
            None,
            "test-init-nonce",
        ))
        .send()
        .await
        .expect("challenge request completes");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let challenge: serde_json::Value = response.json().await.expect("challenge decodes");
    let message = format!(
        "agent-relay:credential-refresh:http://{origin_address}:{}:{}:{}:{}:{}",
        challenge["challenge_id"].as_str().unwrap(),
        challenge["nonce"].as_str().unwrap(),
        client_id,
        room.unwrap_or_default(),
        challenge["device_id"].as_str().unwrap_or_default(),
    );
    json!({
        "challenge_id": challenge["challenge_id"],
        "signature": STANDARD.encode(key.sign(message.as_bytes()).to_bytes()),
    })
}

async fn redeem_signed_refresh(
    address: SocketAddr,
    request: &serde_json::Value,
) -> reqwest::Response {
    relay_http::client::new()
        .post(format!("http://{address}/api/public/client/refresh"))
        .json(request)
        .send()
        .await
        .expect("signed refresh request completes")
}

async fn review_refresh_fixture(seed: u8) -> (SocketAddr, SigningKey, ClientClaimResponse) {
    let address = spawn_public_mode_app().await;
    let key = SigningKey::from_bytes(&[seed; 32]);
    let _: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".into(),
            broker_room_id: "room-a".into(),
            device_id: "review-phone".into(),
        },
    )
    .await;
    let client = public_client_pair(
        address,
        "relay-refresh-1",
        &key,
        &ClientGrantRequest {
            relay_id: "relay-1".into(),
            broker_room_id: "room-a".into(),
            device_id: "review-phone".into(),
            client_verify_key: STANDARD.encode(key.verifying_key().to_bytes()),
            client_label: None,
            device_label: None,
        },
    )
    .await;
    (address, key, client)
}

fn refresh_init_body(
    address: SocketAddr,
    key: &SigningKey,
    client_id: &str,
    room: Option<&str>,
    device_id: Option<&str>,
    nonce: &str,
) -> serde_json::Value {
    let message = format!(
        "agent-relay:credential-refresh-init:http://{address}:{client_id}:{}:{}:{nonce}",
        room.unwrap_or_default(),
        device_id.unwrap_or_default(),
    );
    json!({
        "client_id": client_id, "broker_room_id": room, "device_id": device_id,
        "nonce": nonce, "signature": STANDARD.encode(key.sign(message.as_bytes()).to_bytes()),
    })
}

#[tokio::test]
async fn public_signed_refresh_cannot_be_redeemed_under_another_origin() {
    let (address, key, client) = review_refresh_fixture(81).await;
    let request = signed_refresh_request(address, &key, &client.client_id, None).await;
    let response = relay_http::client::new()
        .post(format!("http://{address}/api/public/client/refresh"))
        .header(reqwest::header::HOST, "other-broker.example")
        .json(&request)
        .send()
        .await
        .expect("refresh completes");
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(response
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .is_none());
}

#[tokio::test]
async fn public_lost_refresh_challenge_allows_recovery_after_broker_restart() {
    let path = temp_state_path("lost-refresh-challenge");
    let owner =
        test_public_control_plane_with_parts(Some(path.clone()), Some("300"), Some("300")).await;
    let address = spawn_public_mode_app_with(
        owner,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;
    let key = SigningKey::from_bytes(&[90; 32]);
    let client = public_client_pair(
        address,
        "relay-refresh-1",
        &key,
        &ClientGrantRequest {
            relay_id: "relay-1".into(),
            broker_room_id: "room-a".into(),
            device_id: "restart-phone".into(),
            client_verify_key: STANDARD.encode(key.verifying_key().to_bytes()),
            client_label: None,
            device_label: None,
        },
    )
    .await;
    let request = signed_refresh_request(address, &key, &client.client_id, None).await;
    let restarted = spawn_public_mode_app_with(
        test_public_control_plane_with_parts(Some(path.clone()), Some("300"), Some("300")).await,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;
    let lost = relay_http::client::new()
        .post(format!("http://{restarted}/api/public/client/refresh"))
        .header(reqwest::header::HOST, address.to_string())
        .json(&request)
        .send()
        .await
        .unwrap();
    assert!(lost.headers().get(reqwest::header::SET_COOKIE).is_none());
    let status = lost.status();
    let fresh =
        signed_refresh_request_with_origin(restarted, address, &key, &client.client_id, None).await;
    assert_ne!(fresh["challenge_id"], request["challenge_id"]);
    let restored = relay_http::client::new()
        .post(format!("http://{restarted}/api/public/client/refresh"))
        .header(reqwest::header::HOST, address.to_string())
        .json(&fresh)
        .send()
        .await
        .unwrap();
    fs::remove_file(path).unwrap();
    assert_eq!(
        status,
        reqwest::StatusCode::BAD_REQUEST,
        "losing a challenge is not a client authorization failure",
    );
    assert_eq!(restored.status(), reqwest::StatusCode::OK);
    assert!(restored
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .is_some());
}

#[tokio::test]
async fn public_unsigned_refresh_challenge_cannot_reveal_pairing() {
    let (address, _, client) = review_refresh_fixture(82).await;
    let response = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/client/refresh/challenge"
        ))
        .json(&json!({
            "client_id": client.client_id, "broker_room_id": "room-a", "device_id": "review-phone",
            "nonce": "unsigned-request", "signature": STANDARD.encode([0_u8; 64]),
        }))
        .send()
        .await
        .expect("challenge completes");
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(body.get("device_id").is_none());
    assert!(body.get("challenge_id").is_none());
}

#[tokio::test]
async fn public_refresh_challenges_are_bounded_per_client() {
    let (address, key, client) = review_refresh_fixture(83).await;
    for index in 0..5 {
        let response = relay_http::client::new()
            .post(format!(
                "http://{address}/api/public/client/refresh/challenge"
            ))
            .json(&refresh_init_body(
                address,
                &key,
                &client.client_id,
                None,
                None,
                &format!("nonce-{index}"),
            ))
            .send()
            .await
            .expect("challenge completes");
        if index < 4 {
            assert_eq!(response.status(), reqwest::StatusCode::OK);
        } else {
            assert!(
                response.status().is_client_error(),
                "one client cannot occupy the global challenge table"
            );
        }
    }
}

#[tokio::test]
async fn public_signed_refresh_rejects_ungranted_rooms_and_other_devices() {
    let (address, key, client) = review_refresh_fixture(84).await;
    for (room, device) in [
        ("room-not-granted", "review-phone"),
        ("room-a", "other-device"),
    ] {
        let response = relay_http::client::new()
            .post(format!(
                "http://{address}/api/public/client/refresh/challenge"
            ))
            .json(&refresh_init_body(
                address,
                &key,
                &client.client_id,
                Some(room),
                Some(device),
                "scope-test",
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        assert!(response
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .is_none());
    }
}

#[tokio::test]
async fn public_signed_refresh_restores_cookies_without_a_refresh_token() {
    let address = spawn_public_mode_app().await;
    let key = SigningKey::from_bytes(&[32; 32]);
    let device_id = "phone-signed-refresh";
    let _: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".into(),
            broker_room_id: "room-a".into(),
            device_id: device_id.into(),
        },
    )
    .await;
    let client = public_client_pair(
        address,
        "relay-refresh-1",
        &key,
        &ClientGrantRequest {
            relay_id: "relay-1".into(),
            broker_room_id: "room-a".into(),
            device_id: device_id.into(),
            client_verify_key: STANDARD.encode(key.verifying_key().to_bytes()),
            client_label: None,
            device_label: None,
        },
    )
    .await;
    let request = signed_refresh_request(address, &key, &client.client_id, Some("room-a")).await;
    let response = redeem_signed_refresh(address, &request).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let cookies = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .map(|cookie| cookie.to_str().unwrap().split(';').next().unwrap())
        .collect::<Vec<_>>()
        .join("; ");
    let payload: serde_json::Value = response.json().await.expect("refresh response decodes");
    assert_eq!(payload["client_id"], client.client_id);
    assert_eq!(payload["device"]["device_id"], device_id);
    assert!(payload.get("client_refresh_token").is_none());
    let directory = relay_http::client::new()
        .get(format!("http://{address}/api/public/relays"))
        .header(reqwest::header::COOKIE, &cookies)
        .send()
        .await
        .expect("directory request completes");
    assert_eq!(directory.status(), reqwest::StatusCode::OK);
    let ws = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/device/room-a/ws-token"
        ))
        .header(reqwest::header::COOKIE, &cookies)
        .send()
        .await
        .expect("ws token request completes");
    assert_eq!(ws.status(), reqwest::StatusCode::OK);
    let replay = redeem_signed_refresh(address, &request).await;
    assert!(replay.headers().get(reqwest::header::SET_COOKIE).is_none());
    assert_eq!(
        replay.status(),
        reqwest::StatusCode::BAD_REQUEST,
        "a signature cannot be replayed",
    );

    let pending = signed_refresh_request(address, &key, &client.client_id, Some("room-a")).await;
    let _: DeviceGrantRevokeResponse = public_post(
        address,
        &format!("/api/public/devices/{device_id}/revoke"),
        "relay-refresh-1",
        &DeviceGrantRevokeRequest {
            relay_id: "relay-1".into(),
            broker_room_id: "room-a".into(),
        },
    )
    .await;
    assert_eq!(
        redeem_signed_refresh(address, &pending).await.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a pending challenge cannot restore a revoked device",
    );
}

#[tokio::test]
async fn public_signed_refresh_rejects_wrong_keys_and_revoked_clients() {
    let address = spawn_public_mode_app().await;
    let key = SigningKey::from_bytes(&[33; 32]);
    let client = public_client_pair(
        address,
        "relay-refresh-1",
        &key,
        &ClientGrantRequest {
            relay_id: "relay-1".into(),
            broker_room_id: "room-a".into(),
            device_id: "phone-signature-check".into(),
            client_verify_key: STANDARD.encode(key.verifying_key().to_bytes()),
            client_label: None,
            device_label: None,
        },
    )
    .await;
    let wrong_key = SigningKey::from_bytes(&[34; 32]);
    let mut wrong = signed_refresh_request(address, &key, &client.client_id, None).await;
    wrong["signature"] = json!(STANDARD.encode(wrong_key.sign(b"wrong signing key").to_bytes()));
    let refused = redeem_signed_refresh(address, &wrong).await;
    assert_eq!(refused.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(refused.headers().get(reqwest::header::SET_COOKIE).is_none());

    let valid = signed_refresh_request(address, &key, &client.client_id, None).await;
    let response = redeem_signed_refresh(address, &valid).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let cookie = set_cookie_name_value(&response);
    let pending = signed_refresh_request(address, &key, &client.client_id, None).await;
    let revoke = relay_http::client::new()
        .delete(format!("http://{address}/api/public/client"))
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await
        .expect("revoke completes");
    assert_eq!(revoke.status(), reqwest::StatusCode::OK);
    assert_eq!(
        redeem_signed_refresh(address, &pending).await.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a pending challenge cannot restore a revoked client",
    );
}

#[tokio::test]
async fn public_client_refresh_token_can_rotate() {
    let address = spawn_public_mode_app().await;
    let signing_key = SigningKey::from_bytes(&[9_u8; 32]);

    let grant = public_client_pair(
        address,
        "relay-refresh-1",
        &signing_key,
        &ClientGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-client-rotate".to_string(),
            client_verify_key: STANDARD.encode(signing_key.verifying_key().to_bytes()),
            client_label: Some("Laptop".to_string()),
            device_label: Some("Laptop".to_string()),
        },
    )
    .await;

    let rotate_response = public_post_response(
        address,
        "/api/public/client/rotate",
        &grant.client_refresh_token,
        &serde_json::json!({}),
    )
    .await
    .error_for_status()
    .expect("client rotate request should succeed");
    let rotated: ClientIdentityRotateResponse = rotate_response
        .json()
        .await
        .expect("rotate response should decode");
    assert_eq!(rotated.client_id, grant.client_id);
    assert!(rotated.rotated);
    let new_refresh_token = rotated
        .client_refresh_token
        .expect("bearer-auth rotate should return a fresh refresh token");
    assert_ne!(new_refresh_token, grant.client_refresh_token);

    // The rotated-away token stays valid within the rotation grace window, so a
    // client that never received the fresh credential is not locked out (explicit
    // revocation still cuts access immediately — covered by the revoke tests).
    let old_token_response = relay_http::client::new()
        .get(format!("http://{address}/api/public/relays"))
        .bearer_auth(&grant.client_refresh_token)
        .send()
        .await
        .expect("old token request should complete");
    assert_eq!(old_token_response.status(), reqwest::StatusCode::OK);

    let relays: ClientRelaysResponse =
        public_get(address, "/api/public/relays", &new_refresh_token).await;
    assert_eq!(relays.client_id, grant.client_id);
    assert_eq!(relays.relays.len(), 1);
    assert_eq!(relays.relays[0].relay_id, "relay-1");
}

#[tokio::test]
async fn public_client_session_cookie_can_rotate() {
    let address = spawn_public_mode_app().await;
    let signing_key = SigningKey::from_bytes(&[11_u8; 32]);

    let grant = public_client_pair(
        address,
        "relay-refresh-1",
        &signing_key,
        &ClientGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-client-cookie-rotate".to_string(),
            client_verify_key: STANDARD.encode(signing_key.verifying_key().to_bytes()),
            client_label: Some("Browser".to_string()),
            device_label: Some("Browser".to_string()),
        },
    )
    .await;

    let session_response = public_post_response(
        address,
        "/api/public/client/session",
        &grant.client_refresh_token,
        &serde_json::json!({}),
    )
    .await
    .error_for_status()
    .expect("client session request should succeed");
    let original_cookie = set_cookie_name_value(&session_response);

    let rotate_response = relay_http::client::new()
        .post(format!("http://{address}/api/public/client/rotate"))
        .header(reqwest::header::COOKIE, original_cookie.clone())
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("cookie rotate request should complete")
        .error_for_status()
        .expect("cookie rotate request should succeed");
    let rotated_cookie = set_cookie_name_value(&rotate_response);
    let rotated: ClientIdentityRotateResponse = rotate_response
        .json()
        .await
        .expect("cookie rotate response should decode");
    assert_eq!(rotated.client_id, grant.client_id);
    assert!(rotated.rotated);
    assert!(rotated.cookie_session);
    assert_eq!(rotated.client_refresh_token, None);
    assert_ne!(rotated_cookie, original_cookie);

    // The pre-rotation cookie stays valid within the rotation grace window (a
    // browser that missed the Set-Cookie must not be locked out); revocation
    // tests cover the immediate-cutoff path.
    let old_cookie_response = relay_http::client::new()
        .get(format!("http://{address}/api/public/relays"))
        .header(reqwest::header::COOKIE, original_cookie)
        .send()
        .await
        .expect("old cookie request should complete");
    assert_eq!(old_cookie_response.status(), reqwest::StatusCode::OK);

    let new_cookie_response = relay_http::client::new()
        .get(format!("http://{address}/api/public/relays"))
        .header(reqwest::header::COOKIE, rotated_cookie)
        .send()
        .await
        .expect("rotated cookie request should complete")
        .error_for_status()
        .expect("rotated cookie request should succeed");
    let relays: ClientRelaysResponse = new_cookie_response
        .json()
        .await
        .expect("relay directory response should decode");
    assert_eq!(relays.client_id, grant.client_id);
    assert_eq!(relays.relays.len(), 1);
    assert_eq!(relays.relays[0].relay_id, "relay-1");
}

#[tokio::test]
async fn public_client_session_cookie_fails_after_revoke() {
    let address = spawn_public_mode_app().await;
    let signing_key = SigningKey::from_bytes(&[10_u8; 32]);

    let grant = public_client_pair(
        address,
        "relay-refresh-1",
        &signing_key,
        &ClientGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-client-revoke".to_string(),
            client_verify_key: STANDARD.encode(signing_key.verifying_key().to_bytes()),
            client_label: Some("Desktop".to_string()),
            device_label: Some("Desktop".to_string()),
        },
    )
    .await;

    let session_response = public_post_response(
        address,
        "/api/public/client/session",
        &grant.client_refresh_token,
        &serde_json::json!({}),
    )
    .await
    .error_for_status()
    .expect("client session request should succeed");
    let cookie = set_cookie_name_value(&session_response);

    let revoke_response = relay_http::client::new()
        .delete(format!("http://{address}/api/public/client"))
        .header(reqwest::header::COOKIE, cookie.clone())
        .send()
        .await
        .expect("client revoke request should complete")
        .error_for_status()
        .expect("client revoke request should succeed");
    let revoke: ClientIdentityRevokeResponse = revoke_response
        .json()
        .await
        .expect("client revoke response should decode");
    assert_eq!(revoke.client_id, grant.client_id);
    assert!(revoke.revoked);
    assert_eq!(revoke.revoked_identity_count, 1);
    assert_eq!(revoke.revoked_grant_count, 1);

    let old_token_response = relay_http::client::new()
        .get(format!("http://{address}/api/public/relays"))
        .bearer_auth(&grant.client_refresh_token)
        .send()
        .await
        .expect("old token request should complete");
    assert_eq!(
        old_token_response.status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    let old_cookie_response = relay_http::client::new()
        .get(format!("http://{address}/api/public/relays"))
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await
        .expect("old cookie request should complete");
    assert_eq!(
        old_cookie_response.status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn public_device_ws_tokens_can_refresh_after_expiry() {
    let address = spawn_public_mode_app_with(
        test_public_control_plane_with_parts(None, Some("300"), Some("1")).await,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;

    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-expiring".to_string(),
        },
    )
    .await;

    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    let expired_url = format!(
        "ws://{address}/ws/room-a?role=surface&join_ticket={}",
        device_grant.device_ws_token
    );
    let (mut expired_socket, _) = connect_async(&expired_url)
        .await
        .expect("expired device surface should connect");
    let expired_error = next_server_message(&mut expired_socket).await;
    match expired_error {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "join_rejected");
            assert_eq!(message, "broker join rejected");
        }
        other => panic!("unexpected expired token response: {other:?}"),
    }

    let refreshed: DeviceWsTokenResponse = public_post(
        address,
        "/api/public/device/ws-token",
        &device_grant.device_refresh_token,
        &serde_json::json!({}),
    )
    .await;
    let refreshed_url = format!(
        "ws://{address}/ws/room-a?role=surface&join_ticket={}",
        refreshed.device_ws_token
    );
    let (mut refreshed_socket, _) = connect_async(&refreshed_url)
        .await
        .expect("refreshed device surface should connect");
    let welcome = next_server_message(&mut refreshed_socket).await;
    match welcome {
        ServerMessage::Welcome { peer_id, .. } => assert!(peer_id.starts_with("surface-")),
        other => panic!("unexpected refreshed token response: {other:?}"),
    }
}

#[tokio::test]
async fn public_device_session_cookie_can_refresh_ws_tokens() {
    let address = spawn_public_mode_app().await;
    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-cookie".to_string(),
        },
    )
    .await;

    let session_response = public_post_response(
        address,
        "/api/public/device/session",
        &device_grant.device_refresh_token,
        &serde_json::json!({}),
    )
    .await
    .error_for_status()
    .expect("device session request should succeed");
    let cookie = set_cookie_name_value(&session_response);
    let session: DeviceSessionResponse = session_response
        .json()
        .await
        .expect("device session response should decode");
    assert_eq!(session.device_id, "device-cookie");

    let refreshed: DeviceWsTokenResponse = public_post_with_cookie(
        address,
        "/api/public/device/ws-token",
        &cookie,
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(refreshed.device_id, "device-cookie");
}

#[tokio::test]
async fn public_device_session_scoped_round_trips_per_room_cookie() {
    let address = spawn_public_mode_app().await;
    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-scoped".to_string(),
        },
    )
    .await;

    let session_response = public_post_response(
        address,
        "/api/public/device/room-a/session",
        &device_grant.device_refresh_token,
        &serde_json::json!({}),
    )
    .await
    .error_for_status()
    .expect("scoped device session request should succeed");
    let cookie = set_cookie_name_value(&session_response);
    assert!(
        cookie.starts_with(&format!("{}=", device_session_cookie_name("room-a"))),
        "expected a per-room cookie name, got {cookie}"
    );

    let refreshed: DeviceWsTokenResponse = public_post_with_cookie(
        address,
        "/api/public/device/room-a/ws-token",
        &cookie,
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(refreshed.device_id, "device-scoped");
}

#[tokio::test]
async fn public_device_session_scoped_round_trips_static_room_with_slash() {
    let address = spawn_public_mode_app_with(
        test_public_control_plane_with_room("team/prod").await,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;
    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "team/prod".to_string(),
            device_id: "device-static-slash".to_string(),
        },
    )
    .await;

    let session_response = public_post_response(
        address,
        "/api/public/device/team%2Fprod/session",
        &device_grant.device_refresh_token,
        &serde_json::json!({}),
    )
    .await
    .error_for_status()
    .expect("scoped device session request should succeed");
    let cookie = set_cookie_name_value(&session_response);
    let expected_cookie_name = device_session_cookie_name("team/prod");
    assert!(
        cookie.starts_with(&format!("{expected_cookie_name}=")),
        "static rooms must get their own hashed scoped cookie name, got {cookie}"
    );
    assert!(
        !cookie.starts_with("agent_relay_device_session="),
        "static room must not degrade to the shared legacy cookie, got {cookie}"
    );

    let refreshed: DeviceWsTokenResponse = public_post_with_cookie(
        address,
        "/api/public/device/team%2Fprod/ws-token",
        &cookie,
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(refreshed.device_id, "device-static-slash");
    assert_eq!(refreshed.broker_room_id, "team/prod");
}

#[tokio::test]
async fn public_device_ws_token_scoped_rejects_room_mismatch() {
    let address = spawn_public_mode_app().await;
    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-mismatch".to_string(),
        },
    )
    .await;

    // A room-a token presented (as a bearer) to room-b's endpoint must be rejected,
    // and the error must not reveal the real room.
    let body = public_post_expect_status(
        address,
        "/api/public/device/room-b/ws-token",
        &device_grant.device_refresh_token,
        &serde_json::json!({}),
        reqwest::StatusCode::UNAUTHORIZED,
    )
    .await;
    assert!(
        !body.contains("room-a"),
        "error must not leak the real room"
    );
}

#[tokio::test]
async fn public_device_ws_token_scoped_upgrades_legacy_cookie_on_match_only() {
    let address = spawn_public_mode_app().await;
    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-legacy".to_string(),
        },
    )
    .await;

    // A not-yet-migrated device: the legacy origin-wide cookie carrying room-a's
    // token, presented to the new room-a route → upgrade on use.
    let legacy = format!(
        "agent_relay_device_session={}",
        device_grant.device_refresh_token
    );
    let response = public_post_with_cookie_response(
        address,
        "/api/public/device/room-a/ws-token",
        &legacy,
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let set_cookies = set_cookie_values(&response);
    assert!(
        set_cookies.iter().any(|c| c
            .starts_with(&format!("{}=", device_session_cookie_name("room-a")))
            && !c.contains("Max-Age=0")),
        "upgrade must set the per-room cookie: {set_cookies:?}"
    );
    assert!(
        set_cookies
            .iter()
            .any(|c| c.starts_with("agent_relay_device_session=") && c.contains("Max-Age=0")),
        "upgrade must clear the legacy cookie: {set_cookies:?}"
    );

    // The SAME legacy cookie presented to a DIFFERENT room must 401 and must NOT
    // clear the legacy cookie — a sibling relay may still need it to migrate.
    let response_b = public_post_with_cookie_response(
        address,
        "/api/public/device/room-b/ws-token",
        &legacy,
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(response_b.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(
        set_cookie_values(&response_b).is_empty(),
        "room mismatch must not emit any Set-Cookie"
    );
}

#[tokio::test]
async fn public_device_session_scoped_delete_clears_matching_legacy_cookie_only() {
    let address = spawn_public_mode_app().await;
    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-legacy-forget".to_string(),
        },
    )
    .await;

    let legacy = format!(
        "agent_relay_device_session={}",
        device_grant.device_refresh_token
    );
    let response =
        public_delete_with_cookie_response(address, "/api/public/device/room-a/session", &legacy)
            .await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let set_cookies = set_cookie_values(&response);
    assert!(
        set_cookies.iter().any(|c| c
            .starts_with(&format!("{}=", device_session_cookie_name("room-a")))
            && c.contains("Max-Age=0")),
        "forget must clear the room-a per-room cookie: {set_cookies:?}"
    );
    assert!(
        set_cookies
            .iter()
            .any(|c| c.starts_with("agent_relay_device_session=") && c.contains("Max-Age=0")),
        "forget must clear the legacy cookie when it belongs to room-a: {set_cookies:?}"
    );

    let mismatch =
        public_delete_with_cookie_response(address, "/api/public/device/room-b/session", &legacy)
            .await;
    assert_eq!(mismatch.status(), reqwest::StatusCode::OK);
    let mismatch_cookies = set_cookie_values(&mismatch);
    assert!(
        mismatch_cookies.iter().any(|c| c
            .starts_with(&format!("{}=", device_session_cookie_name("room-b")))
            && c.contains("Max-Age=0")),
        "forget must clear the requested room-b per-room cookie: {mismatch_cookies:?}"
    );
    assert!(
        !mismatch_cookies
            .iter()
            .any(|c| c.starts_with("agent_relay_device_session=") && c.contains("Max-Age=0")),
        "wrong-room forget must not clear a sibling's legacy cookie: {mismatch_cookies:?}"
    );
}

#[tokio::test]
async fn public_device_ws_token_scoped_prefers_bearer_over_stale_room_cookie() {
    let address = spawn_public_mode_app().await;
    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-bearer".to_string(),
        },
    )
    .await;

    // The frontend falls back to Authorization bearer if cookie establishment
    // fails, but browsers may still attach a stale per-room cookie. The bearer
    // must win or the fallback is masked by the stale cookie and returns 401.
    let response = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/device/room-a/ws-token"
        ))
        .header(
            reqwest::header::COOKIE,
            format!(
                "{}=stale-refresh-token",
                device_session_cookie_name("room-a")
            ),
        )
        .bearer_auth(&device_grant.device_refresh_token)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("request should succeed")
        .error_for_status()
        .expect("bearer should authenticate despite a stale per-room cookie");
    let refreshed: DeviceWsTokenResponse = response.json().await.expect("response should decode");
    assert_eq!(refreshed.device_id, "device-bearer");
}

#[tokio::test]
async fn public_device_scoped_accepts_non_prefixed_static_room() {
    // Static registrations allow arbitrary non-empty room ids. validate_room_id
    // must accept URL-sensitive but non-control ids and proceed to token
    // resolution (401 for a bogus token) instead of rejecting the room as invalid
    // (400).
    let address = spawn_public_mode_app().await;
    public_post_expect_status(
        address,
        "/api/public/device/team.prod/ws-token",
        "bogus-token",
        &serde_json::json!({}),
        reqwest::StatusCode::UNAUTHORIZED,
    )
    .await;
    public_post_expect_status(
        address,
        "/api/public/device/team%2Fprod/ws-token",
        "bogus-token",
        &serde_json::json!({}),
        reqwest::StatusCode::UNAUTHORIZED,
    )
    .await;
    public_post_expect_status(
        address,
        "/api/public/device/room-%3Bevil/ws-token",
        "bogus-token",
        &serde_json::json!({}),
        reqwest::StatusCode::UNAUTHORIZED,
    )
    .await;
}

#[tokio::test]
async fn public_device_scoped_rejects_invalid_room() {
    let address = spawn_public_mode_app().await;
    // Control characters are not valid static broker_room_id values in a URL
    // path, and are rejected before they can reach cookie/header handling.
    public_post_expect_status(
        address,
        "/api/public/device/room-%0Aevil/ws-token",
        "any-token",
        &serde_json::json!({}),
        reqwest::StatusCode::BAD_REQUEST,
    )
    .await;
    let long_room = "a".repeat(DEVICE_SESSION_ROOM_MAX_BYTES + 1);
    let long_path = format!("/api/public/device/{long_room}/ws-token");
    public_post_expect_status(
        address,
        &long_path,
        "any-token",
        &serde_json::json!({}),
        reqwest::StatusCode::BAD_REQUEST,
    )
    .await;
}

#[tokio::test]
async fn public_device_refresh_tokens_survive_control_plane_restart() {
    let state_path = temp_state_path("agent-relay-public-control");
    let first_address = spawn_public_mode_app_with(
        test_public_control_plane_with_parts(Some(state_path.clone()), Some("300"), Some("300"))
            .await,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;

    let device_grant: DeviceGrantResponse = public_post(
        first_address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-persisted".to_string(),
        },
    )
    .await;

    let restarted_address = spawn_public_mode_app_with(
        test_public_control_plane_with_parts(Some(state_path), Some("300"), Some("300")).await,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;
    let refreshed: DeviceWsTokenResponse = public_post(
        restarted_address,
        "/api/public/device/ws-token",
        &device_grant.device_refresh_token,
        &serde_json::json!({}),
    )
    .await;

    assert_eq!(refreshed.device_id, "device-persisted");
    let url = format!(
        "ws://{restarted_address}/ws/room-a?role=surface&join_ticket={}",
        refreshed.device_ws_token
    );
    let (mut socket, _) = connect_async(&url)
        .await
        .expect("refreshed device surface should connect after restart");
    let welcome = next_server_message(&mut socket).await;
    match welcome {
        ServerMessage::Welcome { peer_id, .. } => assert!(peer_id.starts_with("surface-")),
        other => panic!("unexpected restart refresh response: {other:?}"),
    }
}

#[tokio::test]
async fn public_device_refresh_tokens_fail_after_revoke() {
    let address = spawn_public_mode_app().await;
    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-revoked".to_string(),
        },
    )
    .await;

    let _: DeviceGrantRevokeResponse = public_post(
        address,
        "/api/public/devices/device-revoked/revoke",
        "relay-refresh-1",
        &DeviceGrantRevokeRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
        },
    )
    .await;

    let error_body = public_post_expect_status(
        address,
        "/api/public/device/ws-token",
        &device_grant.device_refresh_token,
        &serde_json::json!({}),
        reqwest::StatusCode::UNAUTHORIZED,
    )
    .await;
    assert!(error_body.contains("request failed"));

    let health = broker_health(address).await;
    let monitoring = health
        .public_monitoring
        .expect("public health should expose monitoring");
    assert_eq!(monitoring.device_ws_token_refresh_failures, 1);
    assert_eq!(monitoring.invalid_refresh_token_uses, 1);
    assert_eq!(monitoring.repeated_invalid_refresh_token_uses, 0);
}

#[tokio::test]
async fn repeated_invalid_device_refresh_token_use_is_tracked() {
    let address = spawn_public_mode_app().await;
    let revoked: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-reused-invalid-token".to_string(),
        },
    )
    .await;

    let _: DeviceGrantRevokeResponse = public_post(
        address,
        "/api/public/devices/device-reused-invalid-token/revoke",
        "relay-refresh-1",
        &DeviceGrantRevokeRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
        },
    )
    .await;

    for _ in 0..2 {
        let response = relay_http::client::new()
            .post(format!("http://{address}/api/public/device/ws-token"))
            .bearer_auth(&revoked.device_refresh_token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("invalid refresh request should complete");
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    let health = broker_health(address).await;
    let monitoring = health
        .public_monitoring
        .expect("public health should expose monitoring");
    assert_eq!(monitoring.device_ws_token_refresh_failures, 2);
    assert_eq!(monitoring.invalid_refresh_token_uses, 2);
    assert_eq!(monitoring.repeated_invalid_refresh_token_uses, 1);
}

/// Every distinct invalid bearer used to leave its hash behind for the life of the process.
#[tokio::test]
async fn invalid_refresh_token_tracking_is_bounded_and_keeps_repeat_offenders() {
    let monitoring = PublicMonitoringState::default();
    let error = "device refresh token is invalid";
    for _ in 0..2 {
        monitoring
            .record_refresh_failure(RefreshChainKind::DeviceWsToken, "dead-token", error)
            .await;
    }
    for index in 0..5_000 {
        monitoring
            .record_refresh_failure(
                RefreshChainKind::DeviceWsToken,
                &format!("one-off-{index}"),
                error,
            )
            .await;
    }
    monitoring
        .record_refresh_failure(RefreshChainKind::DeviceWsToken, "dead-token", error)
        .await;

    let (tracked_tokens, _) = monitoring.tracked_sizes_for_test().await;
    assert!(
        tracked_tokens <= 1_024,
        "{tracked_tokens} invalid token hashes are held"
    );
    assert_eq!(
        monitoring.snapshot().await.repeated_invalid_refresh_token_uses,
        2,
        "a token that keeps coming back must still count as repeated through a flood of one-off bearers"
    );
}

#[tokio::test]
async fn chain_environment_tracking_is_bounded_and_still_sees_a_hot_chain_change() {
    let monitoring = PublicMonitoringState::default();
    let user_agent = |value: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, value.parse().expect("header value"));
        headers
    };
    for index in 0..5_000 {
        if index % 500 == 0 {
            monitoring
                .observe_chain_environment("client:hot".to_string(), &user_agent("A"))
                .await;
        }
        monitoring
            .observe_chain_environment(format!("client:{index}"), &user_agent("A"))
            .await;
    }
    monitoring
        .observe_chain_environment("client:hot".to_string(), &user_agent("B"))
        .await;

    let (_, tracked_chains) = monitoring.tracked_sizes_for_test().await;
    assert!(
        tracked_chains <= 4_096,
        "{tracked_chains} chain environments are held"
    );
    assert_eq!(monitoring.snapshot().await.environment_mutation_events, 1);
}

/// A refused request used to leave its per-address key behind, so callers from enough
/// addresses filled the map once the shared budget ran out.
#[tokio::test]
async fn public_api_admission_plants_no_keys_for_refused_callers() {
    let limiter = SlidingWindowRateLimiter::default();
    assert!(admit_public_api(&limiter, "public-api:198.18.0.1:route".to_string(), 120, 1).await);
    for index in 0..2_000 {
        let key = format!("public-api:10.0.{}.{}:route", index / 256, index % 256);
        assert!(!admit_public_api(&limiter, key, 120, 1).await);
    }
    assert_eq!(
        limiter.bucket_count_for_test().await,
        2,
        "only the admitted caller and the shared budget may hold keys"
    );
}

#[test]
fn enrollment_locks_stop_at_the_cap_and_idle_ones_give_way() {
    let locks = StdMutex::new(HashMap::new());
    let held = (0..=ENROLLMENT_LOCK_MAP_CAP)
        .map(|index| acquire_enrollment_lock(&locks, &format!("key-{index}")))
        .collect::<Vec<_>>();
    let len = locks.lock().expect("lock map").len();
    assert!(
        len <= ENROLLMENT_LOCK_MAP_CAP && held.iter().any(Result::is_err),
        "{len} enrollment locks are held"
    );
    drop(held);
    assert!(
        acquire_enrollment_lock(&locks, "key-after").is_ok(),
        "idle locks must give way to a new key"
    );
}

#[tokio::test]
async fn public_api_bodies_are_capped_before_they_are_parsed() {
    let address = spawn_public_mode_app().await;
    let status = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/relay-enrollment/challenge"
        ))
        .json(&json!({"relay_verify_key": "k", "relay_label": "x".repeat(200_000)}))
        .send()
        .await
        .expect("request should complete")
        .status();
    assert_eq!(status, reqwest::StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn client_environment_mutations_are_tracked() {
    let address = spawn_public_mode_app().await;
    let signing_key = SigningKey::from_bytes(&[12_u8; 32]);

    let grant = public_client_pair(
        address,
        "relay-refresh-1",
        &signing_key,
        &ClientGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-env-mutation".to_string(),
            client_verify_key: STANDARD.encode(signing_key.verifying_key().to_bytes()),
            client_label: Some("Env Watcher".to_string()),
            device_label: Some("Env Watcher".to_string()),
        },
    )
    .await;

    let _: ClientRelaysResponse = public_get_with_headers(
        address,
        "/api/public/relays",
        &grant.client_refresh_token,
        &[("User-Agent", "EnvProbe/1.0")],
    )
    .await;
    let _: ClientRelaysResponse = public_get_with_headers(
        address,
        "/api/public/relays",
        &grant.client_refresh_token,
        &[("User-Agent", "EnvProbe/2.0")],
    )
    .await;

    let health = broker_health(address).await;
    let monitoring = health
        .public_monitoring
        .expect("public health should expose monitoring");
    assert_eq!(monitoring.environment_mutation_events, 1);
}

#[tokio::test]
async fn public_device_session_cookie_fails_after_revoke() {
    let address = spawn_public_mode_app().await;
    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "device-cookie-revoked".to_string(),
        },
    )
    .await;

    let session_response = public_post_response(
        address,
        "/api/public/device/session",
        &device_grant.device_refresh_token,
        &serde_json::json!({}),
    )
    .await
    .error_for_status()
    .expect("device session request should succeed");
    let cookie = set_cookie_name_value(&session_response);

    let _: DeviceGrantRevokeResponse = public_post(
        address,
        "/api/public/devices/device-cookie-revoked/revoke",
        "relay-refresh-1",
        &DeviceGrantRevokeRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
        },
    )
    .await;

    let response = relay_http::client::new()
        .post(format!("http://{address}/api/public/device/ws-token"))
        .header(reqwest::header::COOKIE, cookie)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("cookie refresh request should complete");
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn public_api_rate_limit_is_enforced() {
    let address = spawn_public_mode_app_with(
        test_public_control_plane().await,
        BrokerHardeningConfig {
            authenticated_api_rate_limit_per_minute: 2,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;

    let _: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        "relay-refresh-1",
        "relay-1".to_string(),
        "room-a".to_string(),
        "relay-1".to_string(),
        &seeded_relay_signing_key(),
    )
    .await;

    let error_body = public_post_expect_status(
        address,
        "/api/public/relay/ws-token",
        "relay-refresh-1",
        &RelayWsTokenRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            relay_peer_id: "relay-2".to_string(),
            challenge_id: String::new(),
            challenge_signature: String::new(),
        },
        reqwest::StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    assert!(error_body.contains("rate limit"));
}

#[tokio::test]
async fn credential_admission_paired_phone_survives_exhausted_anonymous_budget() {
    let plane = test_public_control_plane().await;
    let device = plane
        .issue_device_grant(
            "relay-refresh-1",
            DeviceGrantRequest {
                relay_id: "relay-1".to_string(),
                broker_room_id: "room-a".to_string(),
                device_id: "already-paired".to_string(),
            },
            None,
        )
        .await
        .unwrap();
    let address = spawn_public_mode_app_with(
        plane,
        BrokerHardeningConfig {
            public_api_rate_limit_per_minute: 2,
            public_api_global_rate_limit_per_minute: 2,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let http = relay_http::client::new();
    for _ in 0..2 {
        let response = http
            .post(format!(
                "http://{address}/api/public/relay-enrollment/challenge"
            ))
            .json(&RelayEnrollmentChallengeRequest {
                relay_verify_key: seeded_relay_verify_key(),
                relay_label: None,
            })
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
    }
    let response = http
        .post(format!("http://{address}/api/public/device/ws-token"))
        .bearer_auth(device.device_refresh_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "a paired phone must refresh even from the same address as anonymous callers"
    );
    let ticket: DeviceWsTokenResponse = response.json().await.unwrap();
    assert_eq!(ticket.device_id, "already-paired");
}

#[tokio::test]
async fn public_api_global_rate_limit_bounds_distinct_client_ips() {
    let guard = BanGuard {
        blocklist: Blocklist::disabled(),
        trusted_ip_header: Some("x-forwarded-for".parse().unwrap()),
    };
    let address = spawn_app_with_guard_and_hardening(
        guard,
        BrokerHardeningConfig {
            public_api_rate_limit_per_minute: 100,
            public_api_global_rate_limit_per_minute: 1,
            ..BrokerHardeningConfig::default()
        },
    )
    .await;

    let client = relay_http::client::new();
    let url = format!("http://{address}/api/public/relay-enrollment/challenge");
    let body = RelayEnrollmentChallengeRequest {
        relay_verify_key: seeded_relay_verify_key(),
        relay_label: None,
    };
    let first = client
        .post(&url)
        .header("x-forwarded-for", "203.0.113.10")
        .json(&body)
        .send()
        .await
        .expect("first request")
        .status();
    assert_ne!(first, reqwest::StatusCode::TOO_MANY_REQUESTS);

    let second = client
        .post(&url)
        .header("x-forwarded-for", "203.0.113.11")
        .json(&body)
        .send()
        .await
        .expect("second request")
        .status();
    assert_eq!(second, reqwest::StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn websocket_join_rate_limit_is_enforced() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            join_rate_limit_per_minute: 1,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let first_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-join-rate-1", u64::MAX),
    );
    let second_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-join-rate-1", u64::MAX),
    );

    let (mut first_socket, _) = connect_async(&first_url)
        .await
        .expect("first socket should connect");
    let _welcome = next_server_message(&mut first_socket).await;

    let (mut second_socket, _) = connect_async(&second_url)
        .await
        .expect("second socket should connect");
    let error = next_server_message(&mut second_socket).await;
    match error {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "rate_limited");
            assert!(message.contains("rate limit"));
        }
        other => panic!("unexpected join rate limit response: {other:?}"),
    }
}

// Caller-chosen rooms must not multiply failed-join logs or spend valid API quotas.
#[tokio::test]
async fn ticketless_join_logs_are_capped_per_network_without_spending_api_budget() {
    let address = spawn_public_mode_app().await;
    let attempts = RATE_LIMIT_CHURN_TEST_KEYS + 32;
    let mut codes = Vec::with_capacity(attempts);
    for index in 0..attempts {
        let (mut socket, _) =
            connect_async(format!("ws://{address}/ws/flood-{index}?role=surface"))
                .await
                .expect("upgrade should succeed");
        codes.push(match next_server_message(&mut socket).await {
            ServerMessage::Error { code, .. } => code,
            other => panic!("a ticketless join must be refused, got {other:?}"),
        });
    }
    let first_limited = codes.iter().position(|code| code == "rate_limited");
    assert!(
        first_limited.is_some_and(|index| index <= 300)
            && codes[300..].iter().all(|code| code == "rate_limited"),
        "one source must not get a fresh failed-join log budget by varying the room \
         (first rate_limited at {first_limited:?})"
    );

    let status = post_signed_relay_ws_token_response(
        address,
        "relay-refresh-1",
        "relay-1",
        "room-a",
        "relay-1",
        &seeded_relay_signing_key(),
    )
    .await
    .status();
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "a websocket join flood must not lock a new caller out of the control-plane API"
    );
}

#[test]
fn join_budgets_group_an_ipv6_client_by_its_slash_64() {
    let key = |ip: &str| client_network_key(ip.parse().expect("valid ip"));
    assert_eq!(key("2001:db8:1:2:aaaa::1"), key("2001:db8:1:2:ffff::9"));
    assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
    assert_eq!(key("::ffff:203.0.113.5"), "203.0.113.5");
    assert_ne!(key("203.0.113.5"), key("203.0.113.6"));
}

#[tokio::test]
async fn websocket_connection_limit_is_enforced_per_ip() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            max_connections_per_ip: 1,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let first_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-connection-limit-1", u64::MAX),
    );
    let second_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-connection-limit-2", u64::MAX),
    );

    let (mut first_socket, _) = connect_async(&first_url)
        .await
        .expect("first socket should connect");
    let _welcome = next_server_message(&mut first_socket).await;

    let (mut second_socket, _) = connect_async(&second_url)
        .await
        .expect("second socket should connect");
    let error = next_server_message(&mut second_socket).await;
    match error {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "rate_limited");
            assert!(message.contains("too many broker connections"));
        }
        other => panic!("unexpected connection limit response: {other:?}"),
    }
}

#[tokio::test]
async fn tenant_connections_are_capped_across_ips_and_relay_capacity_is_reserved() {
    let guard = BanGuard {
        blocklist: Blocklist::disabled(),
        trusted_ip_header: Some("x-forwarded-for".parse().unwrap()),
    };
    let address = spawn_app_with_guard_and_hardening(
        guard,
        BrokerHardeningConfig {
            max_surface_connections_per_tenant: 1,
            ..BrokerHardeningConfig::default()
        },
    )
    .await;
    let join = |room: &str, client: u8| {
        let url = websocket_url(
            address,
            room,
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::pairing_surface_join(room, &format!("pair-{client}"), u64::MAX),
        );
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "x-forwarded-for",
            format!("203.0.113.{client}").parse().unwrap(),
        );
        async move {
            let (mut socket, _) = connect_async(request).await.unwrap();
            let reply = next_server_message(&mut socket).await;
            (socket, reply)
        }
    };
    let (mut first, welcome) = join("room-a", 1).await;
    assert!(matches!(welcome, ServerMessage::Welcome { .. }));
    let (_excess, reply) = join("room-a", 2).await;
    assert!(
        matches!(reply, ServerMessage::Error { code, message } if code == "tenant_connection_limit" && message.contains("tenant"))
    );
    let (_other, welcome) = join("room-b", 3).await;
    assert!(matches!(welcome, ServerMessage::Welcome { .. }));
    let key = signing_key_for_seed_label("tenant-relay");
    remember_relay_signing_key("tenant-relay", &key);
    let verify_key = STANDARD.encode(key.verifying_key().to_bytes());
    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-a"),
        JoinTicketClaims::relay_join("room-a", "relay-a", &verify_key),
    );
    let (mut relay, _) = connect_async(url).await.unwrap();
    assert!(matches!(
        next_server_message(&mut relay).await,
        ServerMessage::Welcome { .. }
    ));
    first.close(None).await.unwrap();
    let mut joined = false;
    for attempt in 0..40 {
        let (_socket, reply) = join("room-a", 10 + attempt).await;
        if matches!(reply, ServerMessage::Welcome { .. }) {
            joined = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(joined, "closing a surface releases its tenant slot");
}

#[tokio::test]
async fn tenant_quota_uses_the_access_account_across_rooms() {
    let access = ScriptedAccessStrategy {
        quota_key: Some("license-account-a".into()),
        ..ScriptedAccessStrategy::allow()
    };
    let address = serve_router(app_with_access_strategy_parts(
        BrokerState::default(),
        test_web_root(),
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            max_surface_connections_per_tenant: 1,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
        Arc::new(access),
        None,
        OriginGuard::disabled(),
    ))
    .await;
    let url = |room| {
        websocket_url(
            address,
            room,
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::pairing_surface_join(room, "pair-account-test", u64::MAX),
        )
    };
    let (mut first, _) = connect_async(url("room-a")).await.unwrap();
    assert!(matches!(
        next_server_message(&mut first).await,
        ServerMessage::Welcome { .. }
    ));
    let (mut second, _) = connect_async(url("room-b")).await.unwrap();
    assert!(
        matches!(next_server_message(&mut second).await, ServerMessage::Error { code, message } if code == "tenant_connection_limit" && message.contains("tenant"))
    );
}

#[tokio::test]
async fn tenant_surface_limit_follows_the_verified_device_allowance() {
    for device_limit in [2, 10] {
        let access = ScriptedAccessStrategy {
            device_limit: Some(device_limit),
            quota_key: Some("license-account-a".into()),
            ..ScriptedAccessStrategy::allow()
        };
        let address = serve_router(app_with_access_strategy_parts(
            BrokerState::default(),
            test_web_root(),
            BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
            BrokerHardeningConfig {
                max_surface_connections_per_tenant: 1,
                ..BrokerHardeningConfig::default()
            },
            SecurityHeadersConfig::default(),
            Arc::new(access),
            None,
            OriginGuard::disabled(),
        ))
        .await;
        let url = websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::device_surface_join("room-a", "device-a", None),
        );
        let limit = (device_limit * 3).min(20);
        let mut sockets = Vec::new();
        for index in 0..limit {
            let (mut socket, _) = connect_async(&url).await.unwrap();
            let reply = next_server_message(&mut socket).await;
            assert!(
                matches!(reply, ServerMessage::Welcome { .. }),
                "connection {index} of {limit}: {reply:?}"
            );
            sockets.push(socket);
        }
        let (mut excess, _) = connect_async(&url).await.unwrap();
        assert!(
            matches!(next_server_message(&mut excess).await, ServerMessage::Error { code, message } if code == "tenant_connection_limit" && message.contains("tenant"))
        );
        for mut socket in sockets {
            socket.close(None).await.unwrap();
        }
    }
}

#[test]
fn tenant_permits_bound_relay_overlap_and_remove_idle_tenants() {
    let tracker = TenantConnectionTracker::default();
    let surface = tracker
        .try_acquire("account-a".into(), protocol::PeerRole::Surface, 1)
        .unwrap();
    let relay = tracker
        .try_acquire("account-a".into(), protocol::PeerRole::Relay, 1)
        .unwrap();
    let replacement = tracker
        .try_acquire("account-a".into(), protocol::PeerRole::Relay, 1)
        .unwrap();
    assert!(tracker
        .try_acquire("account-a".into(), protocol::PeerRole::Relay, 1)
        .is_err());
    drop((surface, relay, replacement));
    assert!(tracker.counts.lock().unwrap().is_empty());
}

/// Per-address limits cannot bound the total, so past the cap new joins from any address
/// are refused, and a closed socket frees its slot.
#[tokio::test]
async fn open_sockets_are_capped_across_addresses() {
    let guard = BanGuard {
        blocklist: Blocklist::disabled(),
        trusted_ip_header: Some("x-forwarded-for".parse().expect("valid header name")),
    };
    let address = spawn_app_with_guard_and_hardening(
        guard,
        BrokerHardeningConfig {
            max_total_connections: 2,
            ..BrokerHardeningConfig::default()
        },
    )
    .await;
    let join = |client: u8| {
        let url = websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::pairing_surface_join("room-a", &format!("pair-{client}"), u64::MAX),
        );
        let mut request = url.into_client_request().expect("ws request builds");
        request.headers_mut().append(
            "x-forwarded-for",
            format!("203.0.113.{client}").parse().expect("header value"),
        );
        async move {
            let (mut socket, _) = connect_async(request)
                .await
                .expect("upgrade should succeed");
            let first = next_server_message(&mut socket).await;
            (socket, first)
        }
    };

    let (mut first, welcome) = join(1).await;
    assert!(
        matches!(welcome, ServerMessage::Welcome { .. }),
        "{welcome:?}"
    );
    let (_second, welcome) = join(2).await;
    assert!(
        matches!(welcome, ServerMessage::Welcome { .. }),
        "{welcome:?}"
    );
    let (_third, refused) = join(3).await;
    assert!(
        matches!(&refused, ServerMessage::Error { code, .. } if code == "rate_limited"),
        "a third open socket from a third address must be refused: {refused:?}"
    );

    first.close(None).await.expect("first socket should close");
    let mut rejoined = None;
    for attempt in 0..40 {
        let (_socket, reply) = join(10 + attempt).await;
        if matches!(reply, ServerMessage::Welcome { .. }) {
            rejoined = Some(reply);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(rejoined.is_some(), "closing a socket must free its slot");
}

/// Rotating addresses must not hand one credential a fresh join allowance.
#[tokio::test]
async fn valid_ticket_joins_share_the_identity_budget_across_ipv6_addresses() {
    let guard = BanGuard {
        blocklist: Blocklist::disabled(),
        trusted_ip_header: Some("x-forwarded-for".parse().expect("valid header name")),
    };
    let address = spawn_app_with_guard_and_hardening(
        guard,
        BrokerHardeningConfig {
            join_rate_limit_per_minute: 1,
            ..BrokerHardeningConfig::default()
        },
    )
    .await;
    let join = |source: &str| {
        let url = websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::pairing_surface_join(
                "room-a",
                if source == "2001:db8:5:7::1" {
                    "other"
                } else {
                    "same"
                },
                u64::MAX,
            ),
        );
        let mut request = url.into_client_request().expect("ws request builds");
        request
            .headers_mut()
            .append("x-forwarded-for", source.parse().expect("header value"));
        async move {
            let (mut socket, _) = connect_async(request)
                .await
                .expect("upgrade should succeed");
            let first = next_server_message(&mut socket).await;
            (socket, first)
        }
    };

    let (_first, welcome) = join("2001:db8:5:6::1").await;
    assert!(
        matches!(welcome, ServerMessage::Welcome { .. }),
        "{welcome:?}"
    );
    let (_second, refused) = join("2001:db8:5:6::2").await;
    assert!(
        matches!(&refused, ServerMessage::Error { code, .. } if code == "rate_limited"),
        "the same credential on a second address must share its join budget: {refused:?}"
    );
    let (_other, welcome) = join("2001:db8:5:7::1").await;
    assert!(
        matches!(welcome, ServerMessage::Welcome { .. }),
        "{welcome:?}"
    );
}

/// An IPv6 client usually holds a whole /64, so a per-address socket cap was per socket.
#[tokio::test]
async fn open_sockets_are_capped_per_ipv6_slash_64() {
    let guard = BanGuard {
        blocklist: Blocklist::disabled(),
        trusted_ip_header: Some("x-forwarded-for".parse().expect("valid header name")),
    };
    let address = spawn_app_with_guard_and_hardening(
        guard,
        BrokerHardeningConfig {
            max_connections_per_ip: 1,
            ..BrokerHardeningConfig::default()
        },
    )
    .await;
    let join = |source: &str| {
        let url = websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::pairing_surface_join("room-a", source, u64::MAX),
        );
        let mut request = url.into_client_request().expect("ws request builds");
        request
            .headers_mut()
            .append("x-forwarded-for", source.parse().expect("header value"));
        async move {
            let (mut socket, _) = connect_async(request)
                .await
                .expect("upgrade should succeed");
            let first = next_server_message(&mut socket).await;
            (socket, first)
        }
    };

    let (_first, welcome) = join("2001:db8:1:2::1").await;
    assert!(
        matches!(welcome, ServerMessage::Welcome { .. }),
        "{welcome:?}"
    );
    let (_second, refused) = join("2001:db8:1:2::2").await;
    assert!(
        matches!(&refused, ServerMessage::Error { code, .. } if code == "rate_limited"),
        "a second address in the same /64 must share the cap: {refused:?}"
    );
    let (_other, welcome) = join("2001:db8:1:3::1").await;
    assert!(
        matches!(welcome, ServerMessage::Welcome { .. }),
        "{welcome:?}"
    );
}

#[tokio::test]
async fn websocket_publish_rate_limit_rejects_messages_without_closing_socket() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            // This peer joins as a relay, so it is the relay budget that has to be
            // squeezed to provoke the limit — surfaces and relays have separate
            // allowances (see `DEFAULT_RELAY_PUBLISH_RATE_LIMIT_PER_MINUTE`).
            publish_rate_limit_per_minute: 1,
            relay_publish_rate_limit_per_minute: 1,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );

    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay socket should connect");
    let _welcome = next_server_message(&mut relay).await;

    let publish_frame = serde_json::to_string(&ClientMessage::Publish {
        protocol_version: protocol::BROKER_PROTOCOL_VERSION,
        payload: json!({"target_peer_id":"absent-peer", "ciphertext":"abc"}),
    })
    .expect("client frame should serialize");

    relay
        .send(Message::text(publish_frame.clone()))
        .await
        .expect("first publish should send");
    relay
        .send(Message::text(publish_frame.clone()))
        .await
        .expect("second publish should send");

    let error = next_server_message(&mut relay).await;
    match error {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "rate_limited");
            assert!(message.contains("rate limit"));
        }
        other => panic!("unexpected publish rate limit response: {other:?}"),
    }

    relay
        .send(Message::text(publish_frame))
        .await
        .expect("third publish should still send on same socket");
    let second_error = next_server_message(&mut relay).await;
    match second_error {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "rate_limited");
            assert!(message.contains("rate limit"));
        }
        other => panic!("unexpected repeated publish rate limit response: {other:?}"),
    }
}

#[tokio::test]
async fn default_surface_publish_budget_carries_a_minute_of_terminal_typing() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;
    let relay_url = websocket_url(
        address,
        "typing-room",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("typing-room", "relay-1", &seeded_relay_verify_key()),
    );
    let (mut relay, _) = connect_async(&relay_url).await.unwrap();
    next_server_message(&mut relay).await;
    let phone_url = websocket_url(
        address,
        "typing-room",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::device_surface_join("typing-room", "phone", None),
    );
    let (mut phone, _) = connect_async(&phone_url).await.unwrap();
    next_server_message(&mut phone).await;
    next_server_message(&mut relay).await;
    tokio::time::timeout(Duration::from_secs(15), async {
        for index in 0..1_300 {
            let request = ClientMessage::Publish { protocol_version: protocol::BROKER_PROTOCOL_VERSION,
                payload: json!({ "kind": "encrypted_remote_action", "target_peer_id": "relay-1", "action": "write_terminal",
                    "envelope": { "nonce": "n".repeat(32), "ciphertext": "c".repeat(1024) }, "action_id": index }) };
            phone.send(Message::text(serde_json::to_string(&request).unwrap())).await.unwrap();
            match next_server_message(&mut relay).await {
                ServerMessage::Message { payload, .. } => assert_eq!(payload["action_id"], index),
                other => panic!("terminal input was not forwarded: {other:?}"),
            }
        }
    }).await.expect("all terminal inputs must reach the relay without a quota disconnect");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), next_server_message(&mut phone))
            .await
            .is_err(),
        "no rate-limit error may be pending"
    );
}

/// The frame cap used to be checked only after the WebSocket layer had buffered the whole
/// message, up to its 64 MiB default, so every seated socket could pin that much memory.
#[tokio::test]
async fn a_message_far_past_the_frame_cap_is_cut_off_before_it_is_buffered() {
    let address = spawn_app().await;
    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-huge-frame", u64::MAX),
    );
    let (mut socket, _) = connect_async(&url).await.expect("socket should connect");
    let _welcome = next_server_message(&mut socket).await;

    // The broker may hang up mid-send, which is the point.
    let _ = socket
        .send(Message::text("x".repeat(4 * 1024 * 1024)))
        .await;
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
        .await
        .expect("the broker should answer or hang up");
    if let Some(Ok(Message::Text(text))) = reply {
        panic!("the broker read the whole message before refusing it: {text}");
    }
}

/// Oversized frames are still refused — at the floor, which is now the smallest cap a
/// deployment can actually have.
///
/// This used to configure a 64-BYTE cap. `MIN_MAX_TEXT_FRAME_BYTES` makes that
/// unreachable: a cap below what relay-server is compiled to emit rejects frames it cannot
/// shrink, so the floor raises it. The rejection itself is unchanged — it just takes a
/// genuinely oversized frame to trigger.
#[tokio::test]
async fn oversized_client_frames_are_rejected() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            // Below the floor on purpose: the effective cap is MIN_MAX_TEXT_FRAME_BYTES.
            max_text_frame_bytes: 64,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-frame-limit", u64::MAX),
    );

    let (mut socket, _) = connect_async(&url).await.expect("socket should connect");
    let _welcome = next_server_message(&mut socket).await;
    socket
        .send(Message::Text(
            "x".repeat(MIN_MAX_TEXT_FRAME_BYTES + 1).into(),
        ))
        .await
        .expect("oversized frame should send");

    let error = next_server_message(&mut socket).await;
    match error {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "frame_too_large");
            assert!(
                message.contains(&MIN_MAX_TEXT_FRAME_BYTES.to_string()),
                "the message must quote the EFFECTIVE cap, not the configured one, or an \
                 operator debugging this chases a number the broker is not using: {message}"
            );
        }
        other => panic!("unexpected oversized frame response: {other:?}"),
    }
}

#[tokio::test]
async fn idle_connections_are_closed() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            idle_timeout: std::time::Duration::from_millis(100),
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", "pair-idle-timeout", u64::MAX),
    );

    let (mut socket, _) = connect_async(&url).await.expect("socket should connect");
    let _welcome = next_server_message(&mut socket).await;
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        next_server_message(&mut socket),
    )
    .await
    .expect("socket should receive an idle-timeout frame");
    match error {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "idle_timeout");
            assert!(message.contains("idle"));
        }
        other => panic!("unexpected idle-timeout response: {other:?}"),
    }
}

#[test]
fn summarize_published_payload_reports_transcript_page_stats() {
    let summary = summarize_published_payload(&json!({
        "kind": "remote_action_result",
        "action": "fetch_thread_transcript",
        "ok": true,
        "thread_transcript": {
            "thread_id": "thread-1",
            "entries": [
                {
                    "entry_index": 0,
                    "parts": [
                        {"part_index": 0, "text": "a"},
                        {"part_index": 1, "text": "b"}
                    ]
                },
                {
                    "entry_index": 1,
                    "parts": [
                        {"part_index": 0, "text": "c"}
                    ]
                }
            ],
            "prev_cursor": "tc1.space.4"
        }
    }));

    assert!(summary.contains("kind=remote_action_result"));
    assert!(summary.contains("action=fetch_thread_transcript"));
    assert!(summary.contains("ok=true"));
    assert!(summary.contains("entries=2"));
    assert!(summary.contains("parts=3"));
    assert!(summary.contains("prev_cursor=tc1.space.4"));
}

async fn spawn_app_with_guard(guard: BanGuard) -> SocketAddr {
    spawn_app_with_guard_and_hardening(guard, BrokerHardeningConfig::default()).await
}

async fn spawn_app_with_guard_and_hardening(
    guard: BanGuard,
    hardening: BrokerHardeningConfig,
) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    let app = app_with_web_root_and_verifier_and_hardening(
        BrokerState::default(),
        test_web_root(),
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        hardening,
        SecurityHeadersConfig::default(),
    )
    .layer(middleware::from_fn_with_state(guard, reject_banned_ips));
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("broker should serve");
    });
    address
}

#[tokio::test]
async fn banned_socket_ip_gets_403_on_health() {
    let guard = BanGuard {
        blocklist: Blocklist::from_entries(&["127.0.0.1"]),
        trusted_ip_header: None,
    };
    let address = spawn_app_with_guard(guard).await;
    let response = relay_http::client::new()
        .get(format!("http://{address}/api/health"))
        .send()
        .await
        .expect("request should complete");
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unbanned_socket_ip_reaches_health() {
    let guard = BanGuard {
        blocklist: Blocklist::from_entries(&["9.9.9.9"]),
        trusted_ip_header: None,
    };
    let address = spawn_app_with_guard(guard).await;
    let response = relay_http::client::new()
        .get(format!("http://{address}/api/health"))
        .send()
        .await
        .expect("request should complete");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn banned_ip_rejects_websocket_upgrade() {
    let guard = BanGuard {
        blocklist: Blocklist::from_entries(&["127.0.0.1"]),
        trusted_ip_header: None,
    };
    let address = spawn_app_with_guard(guard).await;
    let result = connect_async(format!("ws://{address}/ws/room-a?role=relay")).await;
    assert!(
        result.is_err(),
        "banned ip must not be able to upgrade the websocket"
    );
}

#[tokio::test]
async fn banned_client_via_trusted_forwarded_header_gets_403() {
    let guard = BanGuard {
        blocklist: Blocklist::from_entries(&["203.0.113.9"]),
        trusted_ip_header: Some("x-forwarded-for".parse().expect("valid header name")),
    };
    let address = spawn_app_with_guard(guard).await;
    let client = relay_http::client::new();

    // The banned client IP arrives via the trusted forwarded header -> 403,
    // even though the socket IP (127.0.0.1) is not itself banned.
    let banned = client
        .get(format!("http://{address}/api/health"))
        .header("x-forwarded-for", "203.0.113.9")
        .send()
        .await
        .expect("request should complete");
    assert_eq!(banned.status(), reqwest::StatusCode::FORBIDDEN);

    // No forwarded header -> falls back to the socket IP (127.0.0.1), not banned.
    let allowed = client
        .get(format!("http://{address}/api/health"))
        .send()
        .await
        .expect("request should complete");
    assert_eq!(allowed.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn duplicate_forwarded_headers_use_the_proxy_appended_value() {
    let real = "203.0.113.9"; // appended by the trusted proxy (last field)
    let spoof = "9.9.9.9"; // client-supplied earlier field

    let mut headers = reqwest::header::HeaderMap::new();
    headers.append("x-forwarded-for", spoof.parse().unwrap());
    headers.append("x-forwarded-for", real.parse().unwrap());

    // Banning the real (last) IP -> 403 despite the spoofed first field.
    let address = spawn_app_with_guard(BanGuard {
        blocklist: Blocklist::from_entries(&[real]),
        trusted_ip_header: Some("x-forwarded-for".parse().unwrap()),
    })
    .await;
    let banned = relay_http::client::new()
        .get(format!("http://{address}/api/health"))
        .headers(headers.clone())
        .send()
        .await
        .expect("request should complete");
    assert_eq!(banned.status(), reqwest::StatusCode::FORBIDDEN);

    // Banning only the spoofed (first) IP -> not blocked; we key on the last value.
    let address2 = spawn_app_with_guard(BanGuard {
        blocklist: Blocklist::from_entries(&[spoof]),
        trusted_ip_header: Some("x-forwarded-for".parse().unwrap()),
    })
    .await;
    let allowed = relay_http::client::new()
        .get(format!("http://{address2}/api/health"))
        .headers(headers)
        .send()
        .await
        .expect("request should complete");
    assert_eq!(allowed.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn per_ip_rate_limit_keys_on_forwarded_client_ip() {
    let guard = BanGuard {
        blocklist: Blocklist::disabled(),
        trusted_ip_header: Some("x-forwarded-for".parse().unwrap()),
    };
    let address = spawn_app_with_guard_and_hardening(
        guard,
        BrokerHardeningConfig {
            public_api_rate_limit_per_minute: 1,
            ..BrokerHardeningConfig::default()
        },
    )
    .await;

    let client = relay_http::client::new();
    let url = format!("http://{address}/api/public/relay/ws-token");
    let body = RelayWsTokenRequest {
        relay_id: "relay-1".to_string(),
        broker_room_id: "room-a".to_string(),
        relay_peer_id: "relay-1".to_string(),
        challenge_id: String::new(),
        challenge_signature: String::new(),
    };

    // Same forwarded client IP twice: the second exceeds the per-IP limit. (The
    // rate limiter runs before the auth-mode check, so self-hosted mode is fine —
    // we only care whether the status is 429.)
    let first = client
        .post(&url)
        .header("x-forwarded-for", "203.0.113.5")
        .json(&body)
        .send()
        .await
        .expect("request 1")
        .status();
    let second = client
        .post(&url)
        .header("x-forwarded-for", "203.0.113.5")
        .json(&body)
        .send()
        .await
        .expect("request 2")
        .status();
    // A different forwarded IP gets its own bucket, so it is not rate-limited —
    // proving the limit keys on the forwarded client IP, not the shared socket IP.
    let other = client
        .post(&url)
        .header("x-forwarded-for", "203.0.113.6")
        .json(&body)
        .send()
        .await
        .expect("request 3")
        .status();

    assert_ne!(first, reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(second, reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert_ne!(other, reqwest::StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn websocket_join_rate_limit_follows_identity_instead_of_forwarded_ip() {
    let guard = BanGuard {
        blocklist: Blocklist::disabled(),
        trusted_ip_header: Some("x-forwarded-for".parse().unwrap()),
    };
    let address = spawn_app_with_guard_and_hardening(
        guard,
        BrokerHardeningConfig {
            join_rate_limit_per_minute: 1,
            ..BrokerHardeningConfig::default()
        },
    )
    .await;

    // A ws upgrade request carrying the forwarded client IP the proxy would add.
    let join_request = |pairing_id: &str, xff: &str| {
        let url = websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::pairing_surface_join("room-a", pairing_id, u64::MAX),
        );
        let mut request = url.into_client_request().expect("ws request builds");
        request
            .headers_mut()
            .append("x-forwarded-for", xff.parse().unwrap());
        request
    };

    let (mut a1, _) = connect_async(join_request("pair-a-1", "203.0.113.5"))
        .await
        .expect("a1 connects");
    assert!(matches!(
        next_server_message(&mut a1).await,
        ServerMessage::Welcome { .. }
    ));

    let (mut a2, _) = connect_async(join_request("pair-a-1", "203.0.113.6"))
        .await
        .expect("a2 connects");
    match next_server_message(&mut a2).await {
        ServerMessage::Error { code, .. } => assert_eq!(code, "rate_limited"),
        other => panic!("expected rate_limited, got {other:?}"),
    }

    let (mut b1, _) = connect_async(join_request("pair-b-1", "203.0.113.5"))
        .await
        .expect("b1 connects");
    assert!(matches!(
        next_server_message(&mut b1).await,
        ServerMessage::Welcome { .. }
    ));
}

// ---------------------------------------------------------------------------
// Access-strategy helpers + Round 4A regressions (no public LicenseStore)
// ---------------------------------------------------------------------------

async fn spawn_public_mode_app_full(admin_token: Option<std::sync::Arc<str>>) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    // Uses the same access-selection path as production `app()`.
    let app = app_with_standard_public_access_for_test(
        BrokerState::default(),
        test_web_root(),
        BrokerJoinVerifier::PublicControlPlane(test_public_control_plane().await),
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
        admin_token,
    );
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("broker should serve");
    });
    address
}

/// Obtain a relay ws-token with the enrolled signing key. Returns the completion
/// status, so tests can assert the refresh bearer still authenticates.
async fn relay_ws_token_status(
    address: SocketAddr,
    refresh_token: &str,
    relay_id: &str,
    broker_room_id: &str,
    signing_key: &SigningKey,
) -> reqwest::StatusCode {
    post_signed_relay_ws_token_response(
        address,
        refresh_token,
        relay_id,
        broker_room_id,
        "relay-peer",
        signing_key,
    )
    .await
    .status()
}

/// Enroll a relay against the test public control-plane, optionally supplying an
/// enrollment token. `seed_label` derives a unique deterministic ed25519 key.
async fn enroll_relay(
    address: SocketAddr,
    seed_label: &str,
    enrollment_token: Option<&str>,
) -> Result<RelayEnrollmentResponse, (reqwest::StatusCode, String)> {
    let signing_key = signing_key_for_seed_label(seed_label);
    let verify_key_b64 = STANDARD.encode(signing_key.verifying_key().to_bytes());

    let challenge_resp = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/relay-enrollment/challenge"
        ))
        .json(&RelayEnrollmentChallengeRequest {
            relay_verify_key: verify_key_b64.clone(),
            relay_label: None,
        })
        .send()
        .await
        .expect("challenge request should complete");
    if !challenge_resp.status().is_success() {
        let status = challenge_resp.status();
        let body = challenge_resp.text().await.unwrap_or_default();
        return Err((status, format!("challenge failed: {body}")));
    }
    let challenge: RelayEnrollmentChallengeResponse = challenge_resp
        .json()
        .await
        .expect("challenge response should parse");

    let msg = format!(
        "agent-relay:relay-enroll:{}:{}",
        challenge.challenge_id, challenge.challenge
    );
    let sig_b64 = STANDARD.encode(signing_key.sign(msg.as_bytes()).to_bytes());

    let response = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/relay-enrollment/complete"
        ))
        .json(&RelayEnrollmentCompleteRequest {
            relay_verify_key: verify_key_b64,
            challenge_id: challenge.challenge_id,
            challenge_signature: sig_b64,
            relay_label: None,
            enrollment_token: enrollment_token.map(ToString::to_string),
        })
        .send()
        .await
        .expect("enroll request should complete");

    let status = response.status();
    let body = response.text().await.expect("body should read");
    if status.is_success() {
        let parsed: RelayEnrollmentResponse =
            serde_json::from_str(&body).expect("enrollment response should parse");
        remember_relay_signing_key(&parsed.relay_refresh_token, &signing_key);
        Ok(parsed)
    } else {
        Err((status, body))
    }
}

/// Fake required-token strategy: tracks binds for conflict/idempotence/race tests.
/// `fail_bind` forces `authorize_enrollment` → Bind then `bind_enrollment` → Err,
/// so tests can prove post-complete rollback / restore.
struct FakeTokenAccessStrategy {
    tokens: std::sync::Mutex<std::collections::HashMap<String, String>>,
    device_limit: Option<u32>,
    deny_device_after_bind: std::sync::atomic::AtomicBool,
    fail_bind: std::sync::atomic::AtomicBool,
}

impl FakeTokenAccessStrategy {
    fn new(device_limit: Option<u32>) -> Self {
        Self {
            tokens: std::sync::Mutex::new(std::collections::HashMap::new()),
            device_limit,
            deny_device_after_bind: std::sync::atomic::AtomicBool::new(false),
            fail_bind: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn force_deny_device(&self) {
        self.deny_device_after_bind
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn set_fail_bind(&self, fail: bool) {
        self.fail_bind
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl BrokerAccessStrategy for FakeTokenAccessStrategy {
    async fn authorize_enrollment(
        &self,
        _ctx: &AccessRequestContext,
        enrollment_token: Option<&str>,
        existing_relay_id: Option<&str>,
    ) -> Result<EnrollmentBindDecision, AccessDenial> {
        let Some(token) = enrollment_token.map(str::trim).filter(|t| !t.is_empty()) else {
            return Err(AccessDenial::bad_request("enrollment token is required"));
        };
        if self.fail_bind.load(std::sync::atomic::Ordering::SeqCst) {
            // Deterministically exercise the post-complete bind path.
            return Ok(EnrollmentBindDecision::Bind);
        }
        let map = self.tokens.lock().expect("tokens");
        match map.get(token) {
            Some(bound) if existing_relay_id == Some(bound.as_str()) => {
                Ok(EnrollmentBindDecision::AlreadyBound)
            }
            Some(_) => Err(AccessDenial::conflict("enrollment token is already bound")),
            None => Ok(EnrollmentBindDecision::Bind),
        }
    }

    async fn bind_enrollment(
        &self,
        _ctx: &AccessRequestContext,
        enrollment_token: &str,
        relay_id: &str,
        _existing_relay_id: Option<&str>,
    ) -> Result<(), AccessDenial> {
        if self.fail_bind.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(AccessDenial::conflict("injected bind failure")
                .with_internal("test-only bind failure must not appear in the public body"));
        }
        let mut map = self.tokens.lock().expect("tokens");
        match map.get(enrollment_token) {
            Some(bound) if bound == relay_id => Ok(()),
            Some(_) => Err(AccessDenial::conflict("enrollment token is already bound")),
            None => {
                map.insert(enrollment_token.to_string(), relay_id.to_string());
                Ok(())
            }
        }
    }

    async fn authorize_relay(
        &self,
        _ctx: &AccessRequestContext,
        _relay_id: &str,
    ) -> Result<(), AccessDenial> {
        Ok(())
    }

    async fn authorize_device(
        &self,
        _ctx: &AccessRequestContext,
        _relay_id: &str,
    ) -> Result<DeviceAccessDecision, AccessDenial> {
        if self
            .deny_device_after_bind
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(AccessDenial::forbidden("access denied for this relay"));
        }
        Ok(DeviceAccessDecision {
            device_limit: self.device_limit,
        })
    }
}

#[tokio::test]
async fn standard_public_app_stays_open_despite_removed_legacy_env() {
    // Must go through `select_standard_public_access_strategy` (same as `app()`).
    // A helper that hard-codes OpenAccessStrategy would stay green even if `app()`
    // started consulting removed commercial env and fail-closed.
    use std::sync::{Mutex, OnceLock};
    static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();

    let keys = [
        "RELAY_BROKER_REQUIRE_LICENSE_CODE",
        "RELAY_BROKER_TIER_DEVICE_LIMITS",
        "RELAY_LICENSE_CODE",
    ];
    let prev: Vec<_> = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
    std::env::set_var("RELAY_BROKER_REQUIRE_LICENSE_CODE", "1");
    std::env::set_var("RELAY_BROKER_TIER_DEVICE_LIMITS", "free:2,pro:10");
    std::env::set_var("RELAY_LICENSE_CODE", "must-not-activate");

    let result = async {
        let address = spawn_public_mode_app_full(None).await;
        enroll_relay(address, "legacy-env-open", None).await
    }
    .await;

    for (key, value) in prev {
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }

    result.expect("standard public app selection must stay open when legacy commercial env is set");
}

#[tokio::test]
async fn required_injected_unavailable_remains_fail_closed() {
    let address =
        spawn_public_mode_app_with_access(std::sync::Arc::new(UnavailableAccessStrategy::new()))
            .await;
    let (status, body) = enroll_relay(address, "req-unavail", None)
        .await
        .expect_err("unavailable strategy must fail closed");
    assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let json: serde_json::Value = serde_json::from_str(&body).expect("error JSON");
    assert_eq!(json["error"], "unavailable");
}

#[tokio::test]
async fn enrollment_rejects_legacy_license_code_wire_field() {
    let address = spawn_public_mode_app_with_access(std::sync::Arc::new(OpenAccessStrategy)).await;
    let seed_label = "legacy-wire";
    let seed: [u8; 32] = {
        let b = seed_label.as_bytes();
        let mut s = [0xABu8; 32];
        for (i, byte) in b.iter().take(32).enumerate() {
            s[i] = *byte;
        }
        s
    };
    let signing_key = SigningKey::from_bytes(&seed);
    let verify_key_b64 = STANDARD.encode(signing_key.verifying_key().to_bytes());
    let challenge_resp = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/relay-enrollment/challenge"
        ))
        .json(&RelayEnrollmentChallengeRequest {
            relay_verify_key: verify_key_b64.clone(),
            relay_label: None,
        })
        .send()
        .await
        .expect("challenge");
    let challenge: RelayEnrollmentChallengeResponse =
        challenge_resp.json().await.expect("challenge json");
    let msg = format!(
        "agent-relay:relay-enroll:{}:{}",
        challenge.challenge_id, challenge.challenge
    );
    let sig_b64 = STANDARD.encode(signing_key.sign(msg.as_bytes()).to_bytes());
    let resp = relay_http::client::new()
        .post(format!(
            "http://{address}/api/public/relay-enrollment/complete"
        ))
        .json(&serde_json::json!({
            "relay_verify_key": verify_key_b64,
            "challenge_id": challenge.challenge_id,
            "challenge_signature": sig_b64,
            "license_code": "legacy-only-payload"
        }))
        .send()
        .await
        .expect("complete");
    assert!(
        resp.status().is_client_error(),
        "legacy license_code-only payload must be rejected, got {}",
        resp.status()
    );
    // Also prove enrollment_token still serializes without the legacy alias.
    let encoded = serde_json::to_value(&RelayEnrollmentCompleteRequest {
        relay_verify_key: "k".into(),
        challenge_id: "c".into(),
        challenge_signature: "s".into(),
        relay_label: None,
        enrollment_token: Some("tok".into()),
    })
    .unwrap();
    assert!(encoded.get("enrollment_token").is_some());
    assert!(encoded.get("license_code").is_none());
    let via_alias = serde_json::from_value::<RelayEnrollmentCompleteRequest>(serde_json::json!({
        "relay_verify_key": "k",
        "challenge_id": "c",
        "challenge_signature": "s",
        "license_code": "tok-legacy"
    }));
    assert!(
        via_alias.is_err(),
        "license_code must not deserialize as enrollment_token"
    );
}

#[tokio::test]
async fn injected_required_token_conflict_idempotence_and_same_identity_race() {
    let access = std::sync::Arc::new(FakeTokenAccessStrategy::new(None));
    let (address, _, _) = spawn_public_mode_app_with_access_hardening(
        access.clone(),
        BrokerState::default(),
        BrokerHardeningConfig {
            public_api_rate_limit_per_minute: 100,
            ..BrokerHardeningConfig::default()
        },
    )
    .await;

    let (status, body) = enroll_relay(address, "tok-missing", None)
        .await
        .expect_err("required token strategy must reject missing token");
    assert!(status.is_client_error());
    assert!(body.contains("required"));

    enroll_relay(address, "tok-valid", Some("TOKEN-A"))
        .await
        .expect("valid token enrolls");
    enroll_relay(address, "tok-valid", Some("TOKEN-A"))
        .await
        .expect("same relay + token re-enroll is idempotent (AlreadyBound)");

    let (status, _) = enroll_relay(address, "tok-other", Some("TOKEN-A"))
        .await
        .expect_err("token cannot bind a second relay");
    assert_eq!(status, reqwest::StatusCode::CONFLICT);

    // Same verify key + same fresh token, concurrent completes: per-identity
    // serialization makes enroll+bind atomic so both succeed (Bind then
    // AlreadyBound) without deleting the registration.
    let a = address;
    let t1 = tokio::spawn(async move { enroll_relay(a, "tok-race", Some("TOKEN-RACE")).await });
    let t2 = tokio::spawn(async move { enroll_relay(a, "tok-race", Some("TOKEN-RACE")).await });
    let (r1, r2) = tokio::join!(t1, t2);
    let reg_a = r1
        .expect("join1")
        .expect("concurrent enrollment a must succeed");
    let reg_b = r2
        .expect("join2")
        .expect("concurrent enrollment b must succeed");
    assert_eq!(
        reg_a.relay_id, reg_b.relay_id,
        "same identity must share relay_id"
    );

    let reg_c = enroll_relay(address, "tok-race", Some("TOKEN-RACE"))
        .await
        .expect("follow-up re-enrollment must still succeed");
    assert_eq!(reg_c.relay_id, reg_a.relay_id);
    assert_eq!(
        relay_ws_token_status(
            address,
            &reg_c.relay_refresh_token,
            &reg_c.relay_id,
            &reg_c.broker_room_id,
            &signing_key_for_seed_label("tok-race"),
        )
        .await,
        reqwest::StatusCode::OK,
        "the most recently issued refresh token must authenticate"
    );
}

#[tokio::test]
async fn injected_device_limit_enforced_through_endpoint() {
    let access = std::sync::Arc::new(FakeTokenAccessStrategy::new(Some(1)));
    let address = spawn_public_mode_app_with_access(access).await;
    let enrolled = enroll_relay(address, "cap-seed", Some("CAP-TOKEN"))
        .await
        .expect("enroll");

    let _first: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        &enrolled.relay_refresh_token,
        &DeviceGrantRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
            device_id: "d1".to_string(),
        },
    )
    .await;

    let response = public_post_response(
        address,
        "/api/public/devices",
        &enrolled.relay_refresh_token,
        &DeviceGrantRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
            device_id: "d2".to_string(),
        },
    )
    .await;
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
    let body: serde_json::Value = response.json().await.expect("error body");
    assert_eq!(body["error"], "device_limit_reached");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        !message.contains("license"),
        "device-limit message must stay product-neutral: {message}"
    );
}

#[tokio::test]
async fn device_grant_invalid_bearer_hides_access_state() {
    let access = std::sync::Arc::new(FakeTokenAccessStrategy::new(None));
    let (address, _, _) = spawn_public_mode_app_with_access_hardening(
        access.clone(),
        BrokerState::default(),
        BrokerHardeningConfig {
            public_api_rate_limit_per_minute: 100,
            ..BrokerHardeningConfig::default()
        },
    )
    .await;
    let active = enroll_relay(address, "leak-active", Some("ACTIVE-T"))
        .await
        .expect("enroll active");
    let denied = enroll_relay(address, "leak-denied", Some("DENIED-T"))
        .await
        .expect("enroll denied-path relay");
    access.force_deny_device();

    let bad_bearer = "totally-not-a-valid-refresh-token";
    let against_active = public_post_response(
        address,
        "/api/public/devices",
        bad_bearer,
        &DeviceGrantRequest {
            relay_id: active.relay_id.clone(),
            broker_room_id: active.broker_room_id.clone(),
            device_id: "x".to_string(),
        },
    )
    .await;
    let against_denied = public_post_response(
        address,
        "/api/public/devices",
        bad_bearer,
        &DeviceGrantRequest {
            relay_id: denied.relay_id.clone(),
            broker_room_id: denied.broker_room_id.clone(),
            device_id: "x".to_string(),
        },
    )
    .await;
    assert_eq!(against_active.status(), against_denied.status());
    assert_eq!(against_active.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn ws_token_access_check_requires_auth_first() {
    let access = std::sync::Arc::new(FakeTokenAccessStrategy::new(None));
    let address = spawn_public_mode_app_with_access(access).await;
    let response = relay_http::client::new()
        .post(format!("http://{address}/api/public/relay/ws-token"))
        .json(&RelayWsTokenRequest {
            relay_id: "no-such-relay".to_string(),
            broker_room_id: "room".to_string(),
            relay_peer_id: "peer".to_string(),
            challenge_id: String::new(),
            challenge_signature: String::new(),
        })
        .send()
        .await
        .expect("ws-token");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "unauthenticated ws-token must 401 before access strategy"
    );
}

#[tokio::test]
async fn failed_bind_rolls_back_new_relay_and_restores_existing_refresh() {
    let access = std::sync::Arc::new(FakeTokenAccessStrategy::new(None));
    let (address, _, control) =
        spawn_public_mode_app_with_access_and_state(access.clone(), BrokerState::default()).await;

    let relays_before = control.admin_stats(10).await.expect("stats").totals.relays;

    // New relay: authorize returns Bind, complete persists, bind fails → delete.
    access.set_fail_bind(true);
    let (status, body) = enroll_relay(address, "bind-fail-new", Some("BIND-FAIL-NEW"))
        .await
        .expect_err("bind failure must reject enrollment");
    assert!(status.is_client_error(), "got {status}");
    assert!(
        !body.to_ascii_lowercase().contains("test-only bind failure"),
        "must not leak internal bind failure text, got {body}"
    );
    let relays_after = control.admin_stats(10).await.expect("stats").totals.relays;
    assert_eq!(
        relays_after, relays_before,
        "failed bind must not leave an orphan registration"
    );
    // Derive the same verify key enroll_relay uses for this seed label.
    let seed: [u8; 32] = {
        let b = b"bind-fail-new";
        let mut s = [0xABu8; 32];
        for (i, byte) in b.iter().take(32).enumerate() {
            s[i] = *byte;
        }
        s
    };
    let verify_key_b64 = STANDARD.encode(SigningKey::from_bytes(&seed).verifying_key().to_bytes());
    assert!(
        control
            .snapshot_relay_registration(&verify_key_b64)
            .await
            .is_none(),
        "rolled-back verify key must have no registration"
    );

    // Existing relay: first enroll succeeds; failed re-bind must restore the
    // original cached refresh bearer.
    access.set_fail_bind(false);
    let first = enroll_relay(address, "bind-fail-existing", Some("BIND-KEEP"))
        .await
        .expect("initial enroll");
    assert_eq!(
        relay_ws_token_status(
            address,
            &first.relay_refresh_token,
            &first.relay_id,
            &first.broker_room_id,
            &signing_key_for_seed_label("bind-fail-existing"),
        )
        .await,
        reqwest::StatusCode::OK,
        "original token must authenticate after enrollment"
    );

    access.set_fail_bind(true);
    let (status, body) = enroll_relay(address, "bind-fail-existing", Some("BIND-REPLACE"))
        .await
        .expect_err("re-enroll bind failure must fail closed");
    assert!(!status.is_success(), "got {status}");
    assert!(
        !body.to_ascii_lowercase().contains("test-only bind failure"),
        "must not leak internal bind failure text, got {body}"
    );
    assert_eq!(
        relay_ws_token_status(
            address,
            &first.relay_refresh_token,
            &first.relay_id,
            &first.broker_room_id,
            &signing_key_for_seed_label("bind-fail-existing"),
        )
        .await,
        reqwest::StatusCode::OK,
        "original refresh token must still authenticate after a failed bind"
    );
    assert!(
        control
            .has_relay_registration(&first.relay_id, &first.broker_room_id)
            .await,
        "existing registration must remain after failed re-bind"
    );
}

#[tokio::test]
async fn admin_stats_contain_no_commercial_attribution() {
    let token: std::sync::Arc<str> = std::sync::Arc::from("s3cret-operator-token");
    let address = spawn_public_mode_app_full(Some(token.clone())).await;
    let enrolled = enroll_relay(address, "admin-neutral", None)
        .await
        .expect("enroll");
    let ok = relay_http::client::new()
        .get(format!("http://{address}/api/admin/stats"))
        .bearer_auth(token.as_ref())
        .send()
        .await
        .expect("stats");
    assert_eq!(ok.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = ok.json().await.expect("json");
    let relays = body["relays"].as_array().expect("relays");
    let row = relays
        .iter()
        .find(|r| r["relay_id"] == serde_json::json!(enrolled.relay_id))
        .expect("enrolled row");
    assert!(
        row.get("license").is_none(),
        "admin stats must not include license attribution: {row}"
    );
    let dumped = body.to_string();
    for forbidden in ["tier", "grant_days", "pepper", "Plus", "Pro"] {
        assert!(
            !dumped.contains(forbidden),
            "admin stats must not mention {forbidden}: {dumped}"
        );
    }
}

// ---------------------------------------------------------------------------
// Injected BrokerAccessStrategy handler tests
// ---------------------------------------------------------------------------
// These go through the real HTTP stack with a caller-supplied strategy so the
// public access seam is proven end-to-end.

async fn spawn_public_mode_app_with_access(
    access: std::sync::Arc<dyn BrokerAccessStrategy>,
) -> SocketAddr {
    spawn_public_mode_app_with_access_and_state(access, BrokerState::default())
        .await
        .0
}

async fn spawn_public_mode_app_with_access_and_state(
    access: std::sync::Arc<dyn BrokerAccessStrategy>,
    broker: BrokerState,
) -> (SocketAddr, BrokerState, PublicControlPlane) {
    spawn_public_mode_app_with_access_hardening(access, broker, BrokerHardeningConfig::default())
        .await
}

async fn spawn_public_mode_app_with_access_hardening(
    access: std::sync::Arc<dyn BrokerAccessStrategy>,
    broker: BrokerState,
    hardening: BrokerHardeningConfig,
) -> (SocketAddr, BrokerState, PublicControlPlane) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    let control_plane = test_public_control_plane().await;
    let app = app_with_access_strategy_parts(
        broker.clone(),
        test_web_root(),
        BrokerJoinVerifier::PublicControlPlane(control_plane.clone()),
        hardening,
        SecurityHeadersConfig::default(),
        access,
        None,
        OriginGuard::disabled(),
    );
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("broker should serve");
    });
    (address, broker, control_plane)
}

/// Test double: optional typed denials per gate; otherwise open. Records every
/// request context so tests can assert operation + ConnectInfo IP.
struct ScriptedAccessStrategy {
    deny_enrollment: Option<AccessDenial>,
    deny_relay: Option<AccessDenial>,
    deny_relay_socket: Option<AccessDenial>,
    deny_device: Option<AccessDenial>,
    deny_device_socket: Option<AccessDenial>,
    deny_release: Option<AccessDenial>,
    device_limit: Option<u32>,
    quota_key: Option<String>,
    /// Optional pause before returning from authorize_* (for TOCTOU tests).
    authorize_hook: Option<std::sync::Arc<dyn Fn(&AccessRequestContext) + Send + Sync>>,
    seen: std::sync::Mutex<Vec<AccessRequestContext>>,
}

impl ScriptedAccessStrategy {
    fn allow() -> Self {
        Self {
            deny_enrollment: None,
            deny_relay: None,
            deny_relay_socket: None,
            deny_device: None,
            deny_device_socket: None,
            deny_release: None,
            device_limit: None,
            quota_key: None,
            authorize_hook: None,
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn seen_contexts(&self) -> Vec<AccessRequestContext> {
        self.seen.lock().expect("seen lock").clone()
    }

    fn record(&self, ctx: &AccessRequestContext) {
        self.seen.lock().expect("seen lock").push(ctx.clone());
        if let Some(hook) = &self.authorize_hook {
            hook(ctx);
        }
    }
}

#[async_trait::async_trait]
impl BrokerAccessStrategy for ScriptedAccessStrategy {
    async fn relay_quota_key(&self, _relay_id: &str) -> Result<Option<String>, AccessDenial> {
        Ok(self.quota_key.clone())
    }
    async fn authorize_enrollment(
        &self,
        ctx: &AccessRequestContext,
        _enrollment_token: Option<&str>,
        _existing_relay_id: Option<&str>,
    ) -> Result<EnrollmentBindDecision, AccessDenial> {
        self.record(ctx);
        match &self.deny_enrollment {
            Some(denial) => Err(denial.clone()),
            None => Ok(EnrollmentBindDecision::Skip),
        }
    }

    async fn bind_enrollment(
        &self,
        ctx: &AccessRequestContext,
        _enrollment_token: &str,
        _relay_id: &str,
        _existing_relay_id: Option<&str>,
    ) -> Result<(), AccessDenial> {
        self.record(ctx);
        Ok(())
    }

    async fn authorize_relay(
        &self,
        ctx: &AccessRequestContext,
        _relay_id: &str,
    ) -> Result<(), AccessDenial> {
        self.record(ctx);
        if ctx.operation == AccessOperation::RelaySocketJoin {
            if let Some(denial) = &self.deny_relay_socket {
                return Err(denial.clone());
            }
        }
        match &self.deny_relay {
            Some(denial) => Err(denial.clone()),
            None => Ok(()),
        }
    }

    async fn authorize_device(
        &self,
        ctx: &AccessRequestContext,
        _relay_id: &str,
    ) -> Result<DeviceAccessDecision, AccessDenial> {
        self.record(ctx);
        if ctx.operation == AccessOperation::DeviceSocketJoin {
            if let Some(denial) = &self.deny_device_socket {
                return Err(denial.clone());
            }
        }
        match &self.deny_device {
            Some(denial) => Err(denial.clone()),
            None => Ok(DeviceAccessDecision {
                device_limit: self.device_limit,
            }),
        }
    }

    async fn release_access(
        &self,
        ctx: &AccessRequestContext,
        _relay_id: &str,
    ) -> Result<(), AccessDenial> {
        self.record(ctx);
        match &self.deny_release {
            Some(denial) => Err(denial.clone()),
            None => Ok(()),
        }
    }
}

fn parse_api_error(body: &str) -> (String, String, Option<u64>) {
    let json: serde_json::Value = serde_json::from_str(body).expect("error JSON");
    (
        json["error"].as_str().unwrap_or_default().to_string(),
        json["message"].as_str().unwrap_or_default().to_string(),
        json["retry_after_secs"].as_u64(),
    )
}

#[tokio::test]
async fn injected_open_strategy_allows_enrollment_without_token() {
    let address = spawn_public_mode_app_with_access(std::sync::Arc::new(OpenAccessStrategy)).await;
    enroll_relay(address, "access-open", None)
        .await
        .expect("open/self-host strategy must allow enrollment without a token");
}

#[tokio::test]
async fn injected_conflict_denial_returns_409_with_machine_code() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy {
        deny_enrollment: Some(AccessDenial::conflict("enrollment token is already bound")),
        ..ScriptedAccessStrategy::allow()
    });
    let address = spawn_public_mode_app_with_access(access.clone()).await;
    let (status, body) = enroll_relay(address, "access-conflict", None)
        .await
        .expect_err("conflict must reject enrollment");
    assert_eq!(status, reqwest::StatusCode::CONFLICT);
    let (error, message, _) = parse_api_error(&body);
    assert_eq!(error, "conflict");
    assert!(message.contains("already bound"));
    let seen = access.seen_contexts();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].operation, AccessOperation::EnrollmentComplete);
    assert_eq!(
        seen[0].remote_ip,
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    );
}

#[tokio::test]
async fn injected_rate_limited_denial_returns_429_with_retry_metadata() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy {
        deny_enrollment: Some(AccessDenial::rate_limited(
            "too many enrollment attempts",
            Some(42),
        )),
        ..ScriptedAccessStrategy::allow()
    });
    let address = spawn_public_mode_app_with_access(access).await;
    let (status, body) = enroll_relay(address, "access-rate", None)
        .await
        .expect_err("rate limit must reject enrollment");
    assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS);
    let (error, message, retry) = parse_api_error(&body);
    assert_eq!(error, "rate_limited");
    assert!(message.contains("too many"));
    assert_eq!(retry, Some(42));
}

#[tokio::test]
async fn injected_unavailable_strategy_is_fail_closed_on_enrollment() {
    let access = std::sync::Arc::new(UnavailableAccessStrategy::new());
    let address = spawn_public_mode_app_with_access(access).await;
    let (status, body) = enroll_relay(address, "access-unavailable", None)
        .await
        .expect_err("unavailable strategy must fail closed");
    assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let (error, message, _) = parse_api_error(&body);
    assert_eq!(error, "unavailable");
    assert!(message.contains("unavailable"));
}

#[tokio::test]
async fn injected_forbidden_denial_blocks_relay_ws_token_after_auth() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy {
        deny_relay: Some(AccessDenial::forbidden(
            "relay lease denied by injected policy",
        )),
        ..ScriptedAccessStrategy::allow()
    });
    let address = spawn_public_mode_app_with_access(access.clone()).await;
    let enrolled = enroll_relay(address, "access-deny-relay", None)
        .await
        .expect("enrollment should succeed under allow-enroll script");
    let resp = post_signed_relay_ws_token_response(
        address,
        &enrolled.relay_refresh_token,
        &enrolled.relay_id,
        &enrolled.broker_room_id,
        "relay-peer",
        &signing_key_for_seed_label("access-deny-relay"),
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body = resp.text().await.unwrap_or_default();
    let (error, message, _) = parse_api_error(&body);
    assert_eq!(error, "forbidden");
    assert!(message.contains("relay lease denied"));
    let ops: Vec<_> = access
        .seen_contexts()
        .into_iter()
        .map(|c| c.operation)
        .collect();
    assert!(ops.contains(&AccessOperation::EnrollmentComplete));
    assert!(ops.contains(&AccessOperation::RelayLease));
}

#[tokio::test]
async fn injected_forbidden_denial_blocks_device_grant_after_auth() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy {
        deny_device: Some(AccessDenial::forbidden(
            "device grant denied by injected policy",
        )),
        ..ScriptedAccessStrategy::allow()
    });
    let address = spawn_public_mode_app_with_access(access.clone()).await;
    let enrolled = enroll_relay(address, "access-deny-device", None)
        .await
        .expect("enrollment should succeed");
    let resp = public_post_response(
        address,
        "/api/public/devices",
        &enrolled.relay_refresh_token,
        &DeviceGrantRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
            device_id: "phone".to_string(),
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body = resp.text().await.unwrap_or_default();
    let (error, message, _) = parse_api_error(&body);
    assert_eq!(error, "forbidden");
    assert!(message.contains("device grant denied"));
    assert!(
        !body.contains("sql") && !body.contains("postgres"),
        "must not leak backend text: {body}"
    );
    let seen = access.seen_contexts();
    assert!(seen
        .iter()
        .any(|c| c.operation == AccessOperation::DeviceGrant
            && c.remote_ip == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)));
}

#[tokio::test]
async fn injected_strategy_observes_connect_info_ip_on_enrollment() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy::allow());
    let address = spawn_public_mode_app_with_access(access.clone()).await;
    enroll_relay(address, "access-ctx-ip", None)
        .await
        .expect("open script allows enrollment");
    let seen = access.seen_contexts();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].operation, AccessOperation::EnrollmentComplete);
    // axum ConnectInfo for loopback clients is 127.0.0.1 today.
    assert_eq!(
        seen[0].remote_ip,
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    );
}

#[tokio::test]
async fn access_release_orders_auth_before_strategy_and_revokes_on_success() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy::allow());
    let (address, broker, control) =
        spawn_public_mode_app_with_access_and_state(access.clone(), BrokerState::default()).await;
    let enrolled = enroll_relay(address, "release-ok", None)
        .await
        .expect("enroll");

    let relay_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &enrolled.relay_refresh_token,
        enrolled.relay_id.clone(),
        enrolled.broker_room_id.clone(),
        "relay-peer".to_string(),
        &signing_key_for_seed_label("release-ok"),
    )
    .await;
    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        &enrolled.relay_refresh_token,
        &DeviceGrantRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
            device_id: "device-1".to_string(),
        },
    )
    .await;
    assert!(
        control
            .device_grant_count_for_test(&enrolled.relay_id, &enrolled.broker_room_id)
            .await
            >= 1
    );

    let client_signing = SigningKey::from_bytes(&[0xC1_u8; 32]);
    let _client = public_client_pair(
        address,
        &enrolled.relay_refresh_token,
        &client_signing,
        &ClientGrantRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
            device_id: "device-1".to_string(),
            client_verify_key: STANDARD.encode(client_signing.verifying_key().to_bytes()),
            client_label: Some("Phone".to_string()),
            device_label: Some("Phone".to_string()),
        },
    )
    .await;
    assert!(
        control
            .client_relay_grant_count_for_test(&enrolled.relay_id, &enrolled.broker_room_id)
            .await
            > 0,
        "client grant must exist before release so cleanup is proven"
    );

    let (mut relay_ws, _) = connect_async(format!(
        "ws://{address}/ws/{}?role=relay&client_version=0.11.3&peer_id=relay-peer&join_ticket={}",
        enrolled.broker_room_id, relay_token.relay_ws_token
    ))
    .await
    .expect("relay should join");
    let _ = next_server_message(&mut relay_ws).await;

    let (mut device_ws, _) = connect_async(format!(
        "ws://{address}/ws/{}?role=surface&join_ticket={}",
        enrolled.broker_room_id, device_grant.device_ws_token
    ))
    .await
    .expect("device should join");
    let _ = next_server_message(&mut device_ws).await;
    // Relay sees the surface join; drain so force-close is the next message.
    match next_server_message(&mut relay_ws).await {
        ServerMessage::Presence { kind, .. } => {
            assert_eq!(kind, protocol::PresenceKind::Joined);
        }
        other => panic!("expected surface presence on relay, got {other:?}"),
    }
    assert_eq!(broker.room_peer_count(&enrolled.broker_room_id).await, 2);

    let released: AccessReleaseResponse = public_post(
        address,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert!(released.released);
    assert_eq!(broker.room_peer_count(&enrolled.broker_room_id).await, 0);

    expect_closed_with("relay", &mut relay_ws, "access_released").await;
    expect_closed_with("device", &mut device_ws, "access_released").await;

    assert!(
        !control
            .has_relay_registration(&enrolled.relay_id, &enrolled.broker_room_id)
            .await
    );
    assert_eq!(
        control
            .device_grant_count_for_test(&enrolled.relay_id, &enrolled.broker_room_id)
            .await,
        0
    );
    assert_eq!(
        control
            .client_relay_grant_count_for_test(&enrolled.relay_id, &enrolled.broker_room_id)
            .await,
        0
    );

    let ops: Vec<_> = access
        .seen_contexts()
        .into_iter()
        .map(|c| c.operation)
        .collect();
    assert!(ops.contains(&AccessOperation::AccessRelease));

    let again = public_post_response(
        address,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert_eq!(again.status(), reqwest::StatusCode::UNAUTHORIZED);

    for (role, peer, ticket) in [
        (
            "relay",
            Some("relay-peer"),
            relay_token.relay_ws_token.as_str(),
        ),
        ("surface", None, device_grant.device_ws_token.as_str()),
    ] {
        let client_version = if role == "relay" {
            "&client_version=0.11.3"
        } else {
            ""
        };
        let url = match peer {
            Some(peer_id) => format!(
                "ws://{address}/ws/{}?role={role}{client_version}&peer_id={peer_id}&join_ticket={ticket}",
                enrolled.broker_room_id
            ),
            None => format!(
                "ws://{address}/ws/{}?role={role}&join_ticket={ticket}",
                enrolled.broker_room_id
            ),
        };
        let (mut ws, _) = connect_async(url).await.expect("tcp");
        match next_server_message(&mut ws).await {
            ServerMessage::Error { code, .. } => assert_eq!(code, "join_rejected"),
            other => panic!("expected join_rejected for {role}, got {other:?}"),
        }
        assert_eq!(broker.room_peer_count(&enrolled.broker_room_id).await, 0);
    }
}

#[tokio::test]
async fn access_release_strategy_denial_preserves_registration_and_sockets() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy {
        deny_release: Some(AccessDenial::forbidden("release denied by policy")),
        ..ScriptedAccessStrategy::allow()
    });
    let (address, broker, control) =
        spawn_public_mode_app_with_access_and_state(access.clone(), BrokerState::default()).await;
    let enrolled = enroll_relay(address, "release-deny", None)
        .await
        .expect("enroll");
    let relay_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &enrolled.relay_refresh_token,
        enrolled.relay_id.clone(),
        enrolled.broker_room_id.clone(),
        "relay-peer".to_string(),
        &signing_key_for_seed_label("release-deny"),
    )
    .await;
    let (mut relay_ws, _) = connect_async(format!(
        "ws://{address}/ws/{}?role=relay&client_version=0.11.3&peer_id=relay-peer&join_ticket={}",
        enrolled.broker_room_id, relay_token.relay_ws_token
    ))
    .await
    .expect("relay should join");
    let _ = next_server_message(&mut relay_ws).await;
    assert_eq!(broker.room_peer_count(&enrolled.broker_room_id).await, 1);

    let denied = public_post_response(
        address,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(broker.room_peer_count(&enrolled.broker_room_id).await, 1);
    assert!(
        control
            .has_relay_registration(&enrolled.relay_id, &enrolled.broker_room_id)
            .await
    );

    let _still: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &enrolled.relay_refresh_token,
        enrolled.relay_id.clone(),
        enrolled.broker_room_id.clone(),
        "relay-peer-2".to_string(),
        &signing_key_for_seed_label("release-deny"),
    )
    .await;
}

#[tokio::test]
async fn access_release_wrong_room_and_wrong_relay_cannot_target_victim() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy::allow());
    let address = spawn_public_mode_app_with_access(access.clone()).await;
    let a = enroll_relay(address, "release-a", None).await.expect("a");
    let b = enroll_relay(address, "release-b", None).await.expect("b");

    let wrong_room = public_post_response(
        address,
        "/api/public/relay/access/release",
        &a.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: a.relay_id.clone(),
            broker_room_id: b.broker_room_id.clone(),
        },
    )
    .await;
    assert_eq!(wrong_room.status(), reqwest::StatusCode::UNAUTHORIZED);

    let wrong_relay = public_post_response(
        address,
        "/api/public/relay/access/release",
        &a.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: b.relay_id.clone(),
            broker_room_id: a.broker_room_id.clone(),
        },
    )
    .await;
    assert_eq!(wrong_relay.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(
        !access
            .seen_contexts()
            .iter()
            .any(|c| c.operation == AccessOperation::AccessRelease),
        "strategy must not run before auth succeeds"
    );

    let _ok: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &b.relay_refresh_token,
        b.relay_id.clone(),
        b.broker_room_id.clone(),
        "relay-b".to_string(),
        &signing_key_for_seed_label("release-b"),
    )
    .await;
}

#[tokio::test]
async fn unavailable_strategy_fails_closed_on_access_release() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy {
        deny_release: Some(AccessDenial::unavailable()),
        ..ScriptedAccessStrategy::allow()
    });
    let address = spawn_public_mode_app_with_access(access).await;
    let enrolled = enroll_relay(address, "release-unavail", None)
        .await
        .expect("enroll");
    let denied = public_post_response(
        address,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert_eq!(denied.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let _ok: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &enrolled.relay_refresh_token,
        enrolled.relay_id.clone(),
        enrolled.broker_room_id.clone(),
        "relay-peer".to_string(),
        &signing_key_for_seed_label("release-unavail"),
    )
    .await;
}

#[tokio::test]
async fn open_access_release_still_revokes_registration() {
    let open = spawn_public_mode_app_with_access(std::sync::Arc::new(OpenAccessStrategy)).await;
    let enrolled = enroll_relay(open, "release-open", None)
        .await
        .expect("enroll");
    let released: AccessReleaseResponse = public_post(
        open,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert!(released.released);
    let again = public_post_response(
        open,
        "/api/public/relay/ws-token",
        &enrolled.relay_refresh_token,
        &RelayWsTokenRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
            relay_peer_id: "relay-peer".to_string(),
            challenge_id: String::new(),
            challenge_signature: String::new(),
        },
    )
    .await;
    assert_eq!(again.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn socket_join_consults_strategy_after_ticket_verify() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy {
        deny_relay_socket: Some(
            AccessDenial::forbidden("relay socket denied")
                .with_internal("internal cause must be logged not serialized"),
        ),
        ..ScriptedAccessStrategy::allow()
    });
    let address = spawn_public_mode_app_with_access(access.clone()).await;
    let enrolled = enroll_relay(address, "sock-deny", None)
        .await
        .expect("enroll");
    let relay_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &enrolled.relay_refresh_token,
        enrolled.relay_id.clone(),
        enrolled.broker_room_id.clone(),
        "relay-peer".to_string(),
        &signing_key_for_seed_label("sock-deny"),
    )
    .await;
    let (mut ws, _) = connect_async(format!(
        "ws://{address}/ws/{}?role=relay&client_version=0.11.3&peer_id=relay-peer&join_ticket={}",
        enrolled.broker_room_id, relay_token.relay_ws_token
    ))
    .await
    .expect("tcp connect");
    let msg = next_server_message(&mut ws).await;
    match msg {
        ServerMessage::Error { code, message } => {
            assert_eq!(code, "join_rejected");
            assert!(!message.contains("internal cause"));
        }
        other => panic!("expected join_rejected, got {other:?}"),
    }
    assert!(access
        .seen_contexts()
        .iter()
        .any(|c| c.operation == AccessOperation::RelaySocketJoin));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn released_ticket_cannot_seat_after_concurrent_access_release() {
    use std::sync::mpsc::sync_channel;

    let (at_auth_tx, at_auth_rx) = sync_channel::<()>(0);
    let (go_tx, go_rx) = sync_channel::<()>(0);
    let go_rx = std::sync::Mutex::new(go_rx);
    let once = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let once_h = std::sync::Arc::clone(&once);
    let access = std::sync::Arc::new(ScriptedAccessStrategy {
        authorize_hook: Some(std::sync::Arc::new(move |ctx: &AccessRequestContext| {
            if ctx.operation != AccessOperation::RelaySocketJoin {
                return;
            }
            if once_h.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != 0 {
                return;
            }
            // Park off the runtime so release HTTP can still be served.
            tokio::task::block_in_place(|| {
                let _ = at_auth_tx.send(());
                let _ = go_rx.lock().unwrap().recv();
            });
        })),
        ..ScriptedAccessStrategy::allow()
    });
    let (address, broker, _) =
        spawn_public_mode_app_with_access_and_state(access, BrokerState::default()).await;
    let enrolled = enroll_relay(address, "release-toctou", None)
        .await
        .expect("enroll");
    let relay_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &enrolled.relay_refresh_token,
        enrolled.relay_id.clone(),
        enrolled.broker_room_id.clone(),
        "relay-peer".to_string(),
        &signing_key_for_seed_label("release-toctou"),
    )
    .await;

    let join_url = format!(
        "ws://{address}/ws/{}?role=relay&client_version=0.11.3&peer_id=relay-peer&join_ticket={}",
        enrolled.broker_room_id, relay_token.relay_ws_token
    );
    let join_task = tokio::spawn(async move {
        let (mut ws, _) = connect_async(join_url).await.expect("tcp");
        next_server_message(&mut ws).await
    });

    tokio::task::spawn_blocking(move || at_auth_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let released: AccessReleaseResponse = public_post(
        address,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert!(released.released);
    go_tx.send(()).unwrap();

    match join_task.await.unwrap() {
        ServerMessage::Error { code, .. } => assert_eq!(code, "join_rejected"),
        ServerMessage::Welcome { .. } => panic!("stale ticket must not Welcome after release"),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(broker.room_peer_count(&enrolled.broker_room_id).await, 0);
}

/// Holds one device join inside the access strategy, after its grant check passed, while
/// `interrupt` runs; the join must then be refused rather than seated.
async fn assert_device_join_refused_after<Fut>(
    seed_label: &str,
    interrupt: impl FnOnce(SocketAddr, RelayEnrollmentResponse) -> Fut,
) where
    Fut: std::future::Future<Output = ()>,
{
    use std::sync::mpsc::sync_channel;

    let (at_auth_tx, at_auth_rx) = sync_channel::<()>(0);
    let (go_tx, go_rx) = sync_channel::<()>(0);
    let go_rx = std::sync::Mutex::new(go_rx);
    let once = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let once_h = std::sync::Arc::clone(&once);
    let access = std::sync::Arc::new(ScriptedAccessStrategy {
        authorize_hook: Some(std::sync::Arc::new(move |ctx: &AccessRequestContext| {
            if ctx.operation != AccessOperation::DeviceSocketJoin {
                return;
            }
            if once_h.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != 0 {
                return;
            }
            tokio::task::block_in_place(|| {
                let _ = at_auth_tx.send(());
                let _ = go_rx.lock().unwrap().recv();
            });
        })),
        ..ScriptedAccessStrategy::allow()
    });
    let (address, broker, _) =
        spawn_public_mode_app_with_access_and_state(access, BrokerState::default()).await;
    let enrolled = enroll_relay(address, seed_label, None)
        .await
        .expect("enroll");
    let device_grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        &enrolled.relay_refresh_token,
        &DeviceGrantRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
            device_id: "device-race".to_string(),
        },
    )
    .await;

    let join_url = format!(
        "ws://{address}/ws/{}?role=surface&join_ticket={}",
        enrolled.broker_room_id, device_grant.device_ws_token
    );
    let join_task = tokio::spawn(async move {
        let (mut ws, _) = connect_async(join_url).await.expect("tcp");
        next_server_message(&mut ws).await
    });
    tokio::task::spawn_blocking(move || at_auth_rx.recv())
        .await
        .unwrap()
        .unwrap();
    interrupt(address, enrolled.clone()).await;
    go_tx.send(()).unwrap();
    match join_task.await.unwrap() {
        ServerMessage::Error { code, .. } => assert_eq!(code, "join_rejected"),
        ServerMessage::Welcome { .. } => panic!("{seed_label}: the held join must not Welcome"),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(broker.room_peer_count(&enrolled.broker_room_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn released_device_ticket_cannot_seat_after_concurrent_access_release() {
    assert_device_join_refused_after("release-toctou-device", |address, enrolled| async move {
        let released: AccessReleaseResponse = public_post(
            address,
            "/api/public/relay/access/release",
            &enrolled.relay_refresh_token,
            &AccessReleaseRequest {
                relay_id: enrolled.relay_id.clone(),
                broker_room_id: enrolled.broker_room_id.clone(),
            },
        )
        .await;
        assert!(released.released);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoked_device_ticket_cannot_seat_after_a_concurrent_revoke() {
    assert_device_join_refused_after("revoke-toctou-device", |address, enrolled| async move {
        let _: DeviceGrantRevokeResponse = public_post(
            address,
            "/api/public/devices/device-race/revoke",
            &enrolled.relay_refresh_token,
            &DeviceGrantRevokeRequest {
                relay_id: enrolled.relay_id.clone(),
                broker_room_id: enrolled.broker_room_id.clone(),
            },
        )
        .await;
    })
    .await;
}

#[tokio::test]
async fn access_release_cleanup_failpoint_closes_sockets_and_retries() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy::allow());
    let (address, broker, control) =
        spawn_public_mode_app_with_access_and_state(access, BrokerState::default()).await;
    let enrolled = enroll_relay(address, "release-failpoint", None)
        .await
        .expect("enroll");
    let relay_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &enrolled.relay_refresh_token,
        enrolled.relay_id.clone(),
        enrolled.broker_room_id.clone(),
        "relay-peer".to_string(),
        &signing_key_for_seed_label("release-failpoint"),
    )
    .await;
    let (mut relay_ws, _) = connect_async(format!(
        "ws://{address}/ws/{}?role=relay&client_version=0.11.3&peer_id=relay-peer&join_ticket={}",
        enrolled.broker_room_id, relay_token.relay_ws_token
    ))
    .await
    .expect("join");
    let _ = next_server_message(&mut relay_ws).await;

    control.arm_save_failpoint_for_test(1);
    let failed = public_post_response(
        address,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert_eq!(failed.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value = failed.json().await.expect("json");
    assert_eq!(body["error"], "unavailable");
    let body_text = body.to_string();
    assert!(!body_text.to_ascii_lowercase().contains("sql"));
    assert_eq!(broker.room_peer_count(&enrolled.broker_room_id).await, 0);
    assert!(
        control
            .has_relay_registration(&enrolled.relay_id, &enrolled.broker_room_id)
            .await
    );

    let retried: AccessReleaseResponse = public_post(
        address,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert!(retried.released);
    assert!(
        !control
            .has_relay_registration(&enrolled.relay_id, &enrolled.broker_room_id)
            .await
    );
}

#[tokio::test]
async fn access_release_reload_uncertain_returns_503_even_when_memory_target_cleared() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy::allow());
    let (address, broker, control) =
        spawn_public_mode_app_with_access_and_state(access, BrokerState::default()).await;
    let enrolled = enroll_relay(address, "release-reload-uncertain", None)
        .await
        .expect("enroll");
    let relay_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &enrolled.relay_refresh_token,
        enrolled.relay_id.clone(),
        enrolled.broker_room_id.clone(),
        "relay-peer".to_string(),
        &signing_key_for_seed_label("release-reload-uncertain"),
    )
    .await;
    let (mut relay_ws, _) = connect_async(format!(
        "ws://{address}/ws/{}?role=relay&client_version=0.11.3&peer_id=relay-peer&join_ticket={}",
        enrolled.broker_room_id, relay_token.relay_ws_token
    ))
    .await
    .expect("join");
    let _ = next_server_message(&mut relay_ws).await;

    // Simulate Postgres save+reload failure: memory is target-cleared but durable
    // outcome is unknown — must be 503, never released=true.
    control.arm_reload_uncertain_failpoint_for_test(1);
    let failed = public_post_response(
        address,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert_eq!(failed.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value = failed.json().await.expect("json");
    assert_eq!(body["error"], "unavailable");
    assert_eq!(
        body["access_released"],
        true,
        "post-strategy cleanup failure must signal access_released so clients can commit a pending-release marker"
    );
    assert!(!body.to_string().to_ascii_lowercase().contains("sql"));
    assert_eq!(broker.room_peer_count(&enrolled.broker_room_id).await, 0);
    expect_closed_with("relay", &mut relay_ws, "access_released").await;

    // Memory was left target-cleared without a confirmed durable commit; a
    // follow-up with the same bearer is Unauthorized (ambiguous 503→Unauthorized
    // = treat as already released for clients).
    let again = public_post_response(
        address,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert_eq!(again.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn released_credentials_are_rejected_without_consulting_access_again() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy::allow());
    let mut hardening = BrokerHardeningConfig::default();
    hardening.authenticated_api_rate_limit_per_minute = 2;
    let (address, _, _) = spawn_public_mode_app_with_access_hardening(
        access.clone(),
        BrokerState::default(),
        hardening,
    )
    .await;
    let enrolled = enroll_relay(address, "release-limit", None)
        .await
        .expect("enroll");
    // The control challenge and release consume the same identity budget.
    let released: AccessReleaseResponse = public_post(
        address,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert!(released.released);
    assert_eq!(
        access
            .seen_contexts()
            .iter()
            .filter(|c| c.operation == AccessOperation::AccessRelease)
            .count(),
        1
    );

    // Released credentials no longer own the relay budget.
    let limited = public_post_response(
        address,
        "/api/public/relay/access/release",
        &enrolled.relay_refresh_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert_eq!(limited.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        access
            .seen_contexts()
            .iter()
            .filter(|c| c.operation == AccessOperation::AccessRelease)
            .count(),
        1,
        "spam rejection must never call release_access again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_access_release_force_closes_stale_join_seated_during_cleanup() {
    use std::sync::mpsc::sync_channel;

    let (at_cleanup_tx, at_cleanup_rx) = sync_channel::<()>(0);
    let (go_tx, go_rx) = sync_channel::<()>(0);
    let go_rx = std::sync::Mutex::new(go_rx);
    let (address, broker, control) = spawn_public_mode_app_with_access_and_state(
        std::sync::Arc::new(OpenAccessStrategy),
        BrokerState::default(),
    )
    .await;
    let enrolled = enroll_relay(address, "open-cleanup-race", None)
        .await
        .expect("enroll");
    let relay_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &enrolled.relay_refresh_token,
        enrolled.relay_id.clone(),
        enrolled.broker_room_id.clone(),
        "relay-peer".to_string(),
        &signing_key_for_seed_label("open-cleanup-race"),
    )
    .await;

    control.arm_cleanup_pause_for_test(std::sync::Arc::new(move || {
        tokio::task::block_in_place(|| {
            let _ = at_cleanup_tx.send(());
            let _ = go_rx.lock().unwrap().recv();
        });
    }));

    let release_token = enrolled.relay_refresh_token.clone();
    let release_body = AccessReleaseRequest {
        relay_id: enrolled.relay_id.clone(),
        broker_room_id: enrolled.broker_room_id.clone(),
    };
    let release_address = address;
    let release_task = tokio::spawn(async move {
        send_public_post(
            release_address,
            "/api/public/relay/access/release",
            &release_token,
            &release_body,
        )
        .await
    });

    tokio::task::spawn_blocking(move || at_cleanup_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Registration still exists during the pause; OpenAccess allows seating.
    // Peer id must match the ticket pin or join is rejected before seating.
    let join_url = format!(
        "ws://{address}/ws/{}?role=relay&client_version=0.11.3&peer_id=relay-peer&join_ticket={}",
        enrolled.broker_room_id, relay_token.relay_ws_token
    );
    let (mut stale_ws, _) = connect_async(join_url).await.expect("stale join tcp");
    match next_server_message(&mut stale_ws).await {
        ServerMessage::Welcome { .. } => {}
        other => panic!("stale ticket must Welcome during cleanup pause, got {other:?}"),
    }
    assert_eq!(broker.room_peer_count(&enrolled.broker_room_id).await, 1);

    go_tx.send(()).unwrap();
    let response = release_task.await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: AccessReleaseResponse = response.json().await.expect("json");
    assert!(body.released);
    // Final force-close must have cleared the seat before released=true returned.
    assert_eq!(broker.room_peer_count(&enrolled.broker_room_id).await, 0);
    expect_closed_with("stale", &mut stale_ws, "access_released").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_and_same_identity_reenrollment_serialize_on_lifecycle_lock() {
    use std::sync::mpsc::sync_channel;

    // Case A: release holds the lock; re-enrollment waits; old bearer dies; new works.
    let (at_release_tx, at_release_rx) = sync_channel::<()>(0);
    let (go_tx, go_rx) = sync_channel::<()>(0);
    let go_rx = std::sync::Mutex::new(go_rx);
    let once = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let once_h = std::sync::Arc::clone(&once);
    let access = std::sync::Arc::new(ScriptedAccessStrategy {
        authorize_hook: Some(std::sync::Arc::new(move |ctx: &AccessRequestContext| {
            if ctx.operation != AccessOperation::AccessRelease {
                return;
            }
            if once_h.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != 0 {
                return;
            }
            tokio::task::block_in_place(|| {
                let _ = at_release_tx.send(());
                let _ = go_rx.lock().unwrap().recv();
            });
        })),
        ..ScriptedAccessStrategy::allow()
    });
    let (address, _, _) =
        spawn_public_mode_app_with_access_and_state(access.clone(), BrokerState::default()).await;
    let enrolled = enroll_relay(address, "release-vs-reenroll", None)
        .await
        .expect("enroll");
    let old_token = enrolled.relay_refresh_token.clone();

    let release_body = AccessReleaseRequest {
        relay_id: enrolled.relay_id.clone(),
        broker_room_id: enrolled.broker_room_id.clone(),
    };
    let release_task = tokio::spawn({
        let old_token = old_token.clone();
        let release_address = address;
        async move {
            send_public_post(
                release_address,
                "/api/public/relay/access/release",
                &old_token,
                &release_body,
            )
            .await
        }
    });
    tokio::task::spawn_blocking(move || at_release_rx.recv())
        .await
        .unwrap()
        .unwrap();

    let reenroll_task =
        tokio::spawn(async move { enroll_relay(address, "release-vs-reenroll", None).await });
    // Give re-enroll a moment to block on the lifecycle lock.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    go_tx.send(()).unwrap();

    let release_response = release_task.await.unwrap();
    assert_eq!(release_response.status(), reqwest::StatusCode::OK);
    let reenrolled = reenroll_task
        .await
        .unwrap()
        .expect("re-enrollment must succeed after release");
    assert_ne!(reenrolled.relay_refresh_token, old_token);

    let old_denied = public_post_response(
        address,
        "/api/public/relay/ws-token",
        &old_token,
        &RelayWsTokenRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
            relay_peer_id: "old".to_string(),
            challenge_id: String::new(),
            challenge_signature: String::new(),
        },
    )
    .await;
    assert_eq!(old_denied.status(), reqwest::StatusCode::UNAUTHORIZED);

    let _new_ok: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &reenrolled.relay_refresh_token,
        reenrolled.relay_id.clone(),
        reenrolled.broker_room_id.clone(),
        "new".to_string(),
        &signing_key_for_seed_label("release-vs-reenroll"),
    )
    .await;
}

#[tokio::test]
async fn release_after_reenroll_fails_reauth_before_strategy() {
    let access = std::sync::Arc::new(ScriptedAccessStrategy::allow());
    let address = spawn_public_mode_app_with_access(access.clone()).await;
    let enrolled = enroll_relay(address, "reenroll-wins", None)
        .await
        .expect("enroll");
    let old_token = enrolled.relay_refresh_token.clone();
    let reenrolled = enroll_relay(address, "reenroll-wins", None)
        .await
        .expect("re-enroll");
    assert_ne!(reenrolled.relay_refresh_token, old_token);

    let denied = public_post_response(
        address,
        "/api/public/relay/access/release",
        &old_token,
        &AccessReleaseRequest {
            relay_id: enrolled.relay_id.clone(),
            broker_room_id: enrolled.broker_room_id.clone(),
        },
    )
    .await;
    assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(
        !access
            .seen_contexts()
            .iter()
            .any(|c| c.operation == AccessOperation::AccessRelease),
        "stale bearer must fail re-auth before strategy; must not unbind the new identity"
    );

    let _still: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        &reenrolled.relay_refresh_token,
        reenrolled.relay_id.clone(),
        reenrolled.broker_room_id.clone(),
        "still".to_string(),
        &signing_key_for_seed_label("reenroll-wins"),
    )
    .await;
}

#[tokio::test]
async fn required_public_control_plane_from_env_rejects_self_hosted_and_missing_issuer() {
    use std::sync::{Mutex, OnceLock};
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();

    let prev_auth = std::env::var(crate::auth::BROKER_AUTH_MODE_ENV).ok();
    let prev_issuer = std::env::var(PUBLIC_ISSUER_SECRET_ENV).ok();
    let prev_state = std::env::var(crate::public_control::PUBLIC_STATE_PATH_ENV).ok();
    let prev_pg = std::env::var(crate::public_control::PUBLIC_POSTGRES_URL_ENV).ok();

    fn restore(key: &str, prev: Option<String>) {
        match prev {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }

    std::env::remove_var(crate::auth::BROKER_AUTH_MODE_ENV);
    assert!(
        require_public_auth_mode_from_env().is_err(),
        "default self_hosted (no I/O)"
    );
    assert!(
        required_public_control_plane_from_env().await.is_err(),
        "default self_hosted"
    );

    std::env::set_var(crate::auth::BROKER_AUTH_MODE_ENV, "self_hosted");
    let err = match required_public_control_plane_from_env().await {
        Ok(_) => panic!("explicit self_hosted must fail"),
        Err(e) => e,
    };
    assert!(err.contains("public control plane is required"));

    std::env::set_var(crate::auth::BROKER_AUTH_MODE_ENV, "public");
    std::env::remove_var(PUBLIC_ISSUER_SECRET_ENV);
    std::env::remove_var(crate::public_control::PUBLIC_STATE_PATH_ENV);
    std::env::remove_var(crate::public_control::PUBLIC_POSTGRES_URL_ENV);
    let err = match required_public_control_plane_from_env().await {
        Ok(_) => panic!("public without issuer must fail"),
        Err(e) => e,
    };
    assert!(
        err.contains("public control plane is required but invalid")
            || err.contains("RELAY_BROKER_PUBLIC_ISSUER_SECRET"),
        "{err}"
    );

    // Valid public config constructs once without binding a listener.
    let dir = tempfile_dir("required-public-ok");
    let state_path = dir.join("public-control.json");
    std::env::set_var(
        PUBLIC_ISSUER_SECRET_ENV,
        "unit-test-issuer-secret-a3f76b4c2089d15e6b0fa873c4e9521d",
    );
    std::env::set_var(
        crate::public_control::PUBLIC_STATE_PATH_ENV,
        state_path.to_str().unwrap(),
    );
    let plane = required_public_control_plane_from_env()
        .await
        .expect("valid public config");
    assert!(plane.has_persistent_state());

    restore(crate::auth::BROKER_AUTH_MODE_ENV, prev_auth);
    restore(PUBLIC_ISSUER_SECRET_ENV, prev_issuer);
    restore(crate::public_control::PUBLIC_STATE_PATH_ENV, prev_state);
    restore(crate::public_control::PUBLIC_POSTGRES_URL_ENV, prev_pg);
}

fn tempfile_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "relay-broker-{label}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn admin_auth_outcome_disabled_when_no_token_configured() {
    // No configured token → endpoint disabled regardless of what is presented.
    assert_eq!(
        admin_auth_outcome(None, None),
        AdminAuthOutcome::Disabled,
        "unset admin token disables the endpoint"
    );
    assert_eq!(
        admin_auth_outcome(None, Some("anything")),
        AdminAuthOutcome::Disabled,
        "a presented token cannot enable a disabled endpoint"
    );
}

#[test]
fn admin_auth_outcome_requires_exact_token() {
    assert_eq!(
        admin_auth_outcome(Some("s3cret"), None),
        AdminAuthOutcome::Unauthorized,
        "missing token is unauthorized"
    );
    assert_eq!(
        admin_auth_outcome(Some("s3cret"), Some("wrong")),
        AdminAuthOutcome::Unauthorized,
        "wrong token is unauthorized"
    );
    assert_eq!(
        admin_auth_outcome(Some("s3cret"), Some("s3cret")),
        AdminAuthOutcome::Authorized,
        "exact token is authorized"
    );
}

#[test]
fn constant_time_eq_matches_only_identical_bytes() {
    assert!(constant_time_eq(b"abc", b"abc"));
    assert!(!constant_time_eq(b"abc", b"abd"));
    assert!(
        !constant_time_eq(b"abc", b"ab"),
        "length mismatch is not equal"
    );
    assert!(constant_time_eq(b"", b""), "empty equals empty");
}

// --- HTTP-level /api/admin/stats coverage -----------------------------------

#[tokio::test]
async fn admin_stats_disabled_is_indistinguishable_from_missing_route() {
    // With no admin token configured the route is not mounted, so hitting it must
    // look exactly like any other unknown path (same 404, same body) — no telltale.
    let address = spawn_public_mode_app_full(None).await;
    let client = relay_http::client::new();

    let admin = client
        .get(format!("http://{address}/api/admin/stats"))
        .send()
        .await
        .expect("admin request");
    let missing = client
        .get(format!("http://{address}/api/definitely-not-a-route"))
        .send()
        .await
        .expect("missing request");

    assert_eq!(admin.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    let admin_body = admin.text().await.expect("admin body");
    let missing_body = missing.text().await.expect("missing body");
    assert_eq!(
        admin_body, missing_body,
        "a disabled admin endpoint must not be distinguishable by its body"
    );
}

#[tokio::test]
async fn admin_stats_requires_valid_token_and_returns_stats() {
    let token: std::sync::Arc<str> = std::sync::Arc::from("s3cret-operator-token");
    let address = spawn_public_mode_app_full(Some(token.clone())).await;
    let client = relay_http::client::new();

    // Missing token → 401.
    let no_token = client
        .get(format!("http://{address}/api/admin/stats"))
        .send()
        .await
        .expect("no-token request");
    assert_eq!(no_token.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Wrong token → 401.
    let wrong = client
        .get(format!("http://{address}/api/admin/stats"))
        .bearer_auth("not-the-token")
        .send()
        .await
        .expect("wrong-token request");
    assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Enroll a relay so the stats are non-trivial.
    let enrolled = enroll_relay(address, "admin-http", None)
        .await
        .expect("enroll should succeed");

    // Correct token → 200 with a stats payload reflecting the enrolled relay.
    let ok = client
        .get(format!("http://{address}/api/admin/stats"))
        .bearer_auth(token.as_ref())
        .send()
        .await
        .expect("valid-token request");
    assert_eq!(ok.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = ok.json().await.expect("stats json");
    assert!(
        body["totals"]["relays"].as_u64().unwrap_or(0) >= 1,
        "totals should count at least the enrolled relay, got {body}"
    );
    let relays = body["relays"].as_array().expect("relays is an array");
    assert!(
        relays
            .iter()
            .any(|r| r["relay_id"] == serde_json::json!(enrolled.relay_id)),
        "the enrolled relay must appear in the stats rows"
    );

    // Every publish-allowance counter must actually reach the wire. A metric that exists
    // only in the struct is not a metric an operator has — and these are the numbers the
    // observe-only global egress policy asks them to watch before deciding on enforcement.
    let publish_limits = &body["publish_limits"];
    for field in [
        "frame_limit_exceeded",
        "byte_limit_exceeded",
        "published_bytes",
        "egress_bytes",
        "peak_egress_bytes_per_minute",
        "global_egress_warnings",
    ] {
        assert!(
            publish_limits[field].is_u64(),
            "publish_limits.{field} must be present and numeric in the admin stats \
             payload, got {publish_limits}"
        );
    }
}

/// A relay publishing at the cadence it is *designed* for must not be throttled.
///
/// The relay's own constants put it well past the shared 240/minute allowance:
/// `TRANSCRIPT_DELTA_PUBLISH_WINDOW_MILLIS = 100` is up to 10 publishes a second during
/// streaming, plus up to 2 snapshots a second, plus a chunked action reply's 4 a second.
/// The allowance is 4 a second in total.
///
/// Exceeding it is not a soft failure: the broker drops the frame and keeps the socket
/// open, and the relay only slows its *snapshots* in response — transcript deltas keep
/// being sent and keep being discarded. A client then waits on content that was thrown
/// away. Chunked action replies are worse, because a client resolves one only after
/// every chunk lands, so a single dropped chunk costs it the full 15-second timeout.
///
/// The allowance exists to stop an abusive peer, and a relay is a first-party peer whose
/// legitimate traffic is an order of magnitude above a surface's. So the two get
/// separate budgets rather than the relay being squeezed into the surface's.
#[tokio::test]
async fn a_relays_designed_publish_cadence_is_not_rate_limited() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );

    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay socket should connect");
    let _welcome = next_server_message(&mut relay).await;

    let publish_frame = serde_json::to_string(&ClientMessage::Publish {
        protocol_version: protocol::BROKER_PROTOCOL_VERSION,
        payload: json!({"target_peer_id":"absent-peer", "ciphertext":"abc"}),
    })
    .expect("client frame should serialize");

    // Comfortably past the surface allowance, and still under a minute of the relay's
    // real streaming rate.
    for _ in 0..300 {
        relay
            .send(Message::text(publish_frame.clone()))
            .await
            .expect("publish should send");
    }

    // Nobody else is in the room, so the only thing that can come back is an error.
    let unexpected = tokio::time::timeout(
        std::time::Duration::from_millis(400),
        next_server_message(&mut relay),
    )
    .await;
    assert!(
        unexpected.is_err(),
        "the relay was rate limited at its own designed cadence: {unexpected:?}. The \
         broker drops those frames silently, so this is lost transcript content and \
         chunked replies the client can only time out on."
    );
}

/// API callers from enough addresses used to fill the limiter map publishes shared, and a
/// refused publish is fatal to a relay.
#[tokio::test]
async fn an_api_flood_from_many_addresses_cannot_refuse_a_relays_publish() {
    let guard = BanGuard {
        blocklist: Blocklist::disabled(),
        trusted_ip_header: Some("x-forwarded-for".parse().expect("valid header name")),
    };
    let address = spawn_app_with_guard_and_hardening(guard, BrokerHardeningConfig::default()).await;
    let client = relay_http::client::new();
    for index in 0..RATE_LIMIT_CHURN_TEST_KEYS {
        client
            .post(format!("http://{address}/api/public/relay/ws-token"))
            .header(
                "x-forwarded-for",
                format!("198.18.{}.{}", index / 256, index % 256),
            )
            .json(&RelayWsTokenRequest {
                relay_id: "relay-x".to_string(),
                broker_room_id: "room-x".to_string(),
                relay_peer_id: "relay-x".to_string(),
                challenge_id: String::new(),
                challenge_signature: String::new(),
            })
            .send()
            .await
            .expect("request should complete");
    }

    let (mut relay, _) = connect_async(websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    ))
    .await
    .expect("relay socket should connect");
    match next_server_message(&mut relay).await {
        ServerMessage::Welcome { .. } => {}
        other => panic!("the relay should still be able to join, got {other:?}"),
    }
    relay
        .send(Message::Text(
            serde_json::to_string(&ClientMessage::Publish {
                protocol_version: protocol::BROKER_PROTOCOL_VERSION,
                payload: json!({"target_peer_id":"absent-peer", "ciphertext": "abc"}),
            })
            .expect("client frame should serialize")
            .into(),
        ))
        .await
        .expect("publish should send");

    // Nobody else is in the room, so the only thing that can come back is an error.
    let unexpected = tokio::time::timeout(
        std::time::Duration::from_millis(400),
        next_server_message(&mut relay),
    )
    .await;
    assert!(
        unexpected.is_err(),
        "an API flood from other addresses refused the relay's publish: {unexpected:?}"
    );
}

/// …and a surface is still held to the tighter budget, so the split above is a
/// separation of concerns rather than a way to switch the protection off.
#[tokio::test]
async fn a_surface_is_still_held_to_the_tighter_publish_budget() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            publish_rate_limit_per_minute: 2,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let surface_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::device_surface_join("room-a", "device-1", None),
    );

    let (mut surface, _) = connect_async(&surface_url)
        .await
        .expect("surface socket should connect");
    let _welcome = next_server_message(&mut surface).await;

    let publish_frame = serde_json::to_string(&ClientMessage::Publish {
        protocol_version: protocol::BROKER_PROTOCOL_VERSION,
        payload: json!({"target_peer_id":"absent-peer", "ciphertext":"abc"}),
    })
    .expect("client frame should serialize");
    for _ in 0..4 {
        surface
            .send(Message::text(publish_frame.clone()))
            .await
            .expect("publish should send");
    }

    match next_server_message(&mut surface).await {
        ServerMessage::Error { code, .. } => assert_eq!(code, "rate_limited"),
        other => panic!("a surface over its budget must still be limited, got {other:?}"),
    }
}

/// Splitting the publish allowance must not quietly widen a deployment that had
/// deliberately tightened it.
///
/// `RELAY_BROKER_PUBLISH_RATE_LIMIT_PER_MINUTE` used to govern every peer. An operator
/// who set it low did so on purpose, and an upgrade that promotes relays to the much
/// larger relay default would be a hardening setting weakening itself on their behalf.
/// So the generic limit keeps governing relays until they opt into the split.
#[test]
fn an_explicit_generic_publish_limit_still_governs_relays() {
    assert_eq!(
        resolve_relay_publish_rate_limit(None, Some("60")).expect("limit parses"),
        60,
        "an operator who tightened the generic limit must keep it for relays too"
    );
    assert_eq!(
        resolve_relay_publish_rate_limit(Some("900"), Some("60")).expect("limit parses"),
        900,
        "setting the relay limit is how they opt into the split"
    );
    assert_eq!(
        resolve_relay_publish_rate_limit(None, None).expect("limit parses"),
        DEFAULT_RELAY_PUBLISH_RATE_LIMIT_PER_MINUTE,
        "an untouched deployment gets the relay default"
    );
    assert!(
        resolve_relay_publish_rate_limit(None, Some("nonsense")).is_err(),
        "a malformed limit must fail loudly rather than fall back to a wider default"
    );
}

// ---------------------------------------------------------------------------
// Byte-rate limiting
//
// The frame allowance above bounds how MANY frames a peer may publish, and says
// nothing about how BIG they are. A relay's 36000 frames/minute at the 64KiB
// frame cap is ~2.2GiB a minute from one peer, and a non-targeted payload fans
// out to every peer in the room on top of that. These tests pin the byte
// dimension, and — just as importantly — pin that it stays far enough above real
// traffic to never fire on it. A `rate_limited` is fatal for a relay: it ends the
// session and resyncs (see `relay-server/src/broker.rs`, the `rate_limited` arm),
// so a byte budget set too tight is not a throttle, it is a reconnect loop.
// ---------------------------------------------------------------------------

/// Publish frames just under the 64KiB frame cap, so a peer inside its *frame*
/// budget is still moving a lot of bytes.
fn large_publish_frame(payload_bytes: usize) -> String {
    serde_json::to_string(&ClientMessage::Publish {
        protocol_version: protocol::BROKER_PROTOCOL_VERSION,
        payload: json!({ "target_peer_id":"absent-peer", "ciphertext": "x".repeat(payload_bytes) }),
    })
    .expect("client frame should serialize")
}

/// Pump `frame` into `socket` `count` times while watching for a server error,
/// so a `rate_limited` reply is observed as soon as it lands instead of after the
/// whole run. Returns the first error code the broker sent, if any.
///
/// Reading concurrently matters: without it a broker that starts replying mid-run
/// can fill the socket buffer and stall the sender.
async fn publish_until_error(
    socket: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    frame: String,
    count: usize,
) -> Option<String> {
    let (mut writer, mut reader) = socket.split();
    let sender = tokio::spawn(async move {
        for _ in 0..count {
            if writer.send(Message::text(frame.clone())).await.is_err() {
                break;
            }
        }
    });

    let observed = tokio::time::timeout(std::time::Duration::from_secs(20), async move {
        while let Some(Ok(frame)) = reader.next().await {
            let Ok(text) = frame.into_text() else {
                continue;
            };
            if let Ok(ServerMessage::Error { code, .. }) = serde_json::from_str(&text) {
                return Some(code);
            }
        }
        None
    })
    .await
    .unwrap_or(None);

    sender.abort();
    observed
}

/// A small byte budget makes this independent of how fast the test machine can
/// send: the default budget may refill faster than a busy runner pumps frames.
#[tokio::test]
async fn a_relay_cannot_publish_unbounded_bytes_inside_its_frame_budget() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            relay_publish_bytes_per_minute: 16 * 1024,
            relay_publish_burst_bytes: 128 * 1024,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );

    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay socket should connect");
    let _welcome = next_server_message(&mut relay).await;

    let observed = publish_until_error(relay, large_publish_frame(56 * 1024), 8).await;

    assert_eq!(
        observed.as_deref(),
        Some("rate_limited"),
        "eight frames are inside the frame allowance, but ~448KiB exceeds the byte \
         burst plus any refill during the test; the byte budget must refuse a frame"
    );
}

/// …and the budget must still sit above the traffic the relay is *designed* to
/// send, because being refused is not a throttle for a relay — it ends the session
/// and resyncs.
///
/// The largest legitimate burst is a chunked action reply: a workspace diff can be ~4MiB,
/// sent as `REMOTE_ACTION_RESULT_CHUNK_TARGET_BYTES` (32KiB) chunks.
///
/// The frames here are ~56KiB, not 32KiB, deliberately. A chunk's *payload* target is
/// 32KiB, but what the budget charges is the frame on the wire, and encryption plus
/// base64 plus the JSON envelope expand that by roughly a third. Sizing the test off the
/// plaintext target would quietly test a lighter load than production sends. These frames
/// sit just under `max_text_frame_bytes`, so they are at least as heavy as any real chunk
/// can be.
///
/// It is harsher than production in two further ways: the whole reply goes out as fast as
/// the socket allows, where real pacing is 50ms apart and lets the bucket refill
/// throughout, and 128 such frames is ~7MiB against a ~4MiB diff.
#[tokio::test]
async fn a_relays_largest_designed_reply_is_not_byte_limited() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
    )
    .await;
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );

    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay socket should connect");
    let _welcome = next_server_message(&mut relay).await;

    // 128 wire-sized chunks = ~7MiB, unpaced.
    let observed = publish_until_error(relay, large_publish_frame(56 * 1024), 128).await;

    assert_eq!(
        observed, None,
        "the relay was byte limited while sending one large-but-ordinary chunked reply. \
         A refused publish is fatal for a relay (it reconnects and resyncs), so this \
         budget would turn every big workspace diff into a session teardown."
    );
}

/// Reconnecting must not hand a peer a fresh budget.
///
/// The bucket is keyed by `(channel, peer)` and lives on broker state, not on the
/// connection, so dropping the socket and coming back does not clear it. If it
/// did, the budget would be advisory: any peer could reset it at will, and a relay
/// that gets refused reconnects *by design*.
#[tokio::test]
async fn reconnecting_does_not_reset_the_byte_budget() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            relay_publish_bytes_per_minute: 1,
            relay_publish_burst_bytes: 64 * 1024,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );

    // First connection: spend the budget until the broker refuses.
    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay socket should connect");
    let _welcome = next_server_message(&mut relay).await;
    let first = publish_until_error(relay, large_publish_frame(56 * 1024), 4).await;
    assert_eq!(
        first.as_deref(),
        Some("rate_limited"),
        "precondition: the first connection should have exhausted the byte budget"
    );

    // One frame fits a fresh burst but not the balance carried over from before.
    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay socket should reconnect");
    let _welcome = next_server_message(&mut relay).await;
    let second = publish_until_error(relay, large_publish_frame(56 * 1024), 1).await;

    assert_eq!(
        second.as_deref(),
        Some("rate_limited"),
        "a reconnect handed the peer a fresh byte budget. The bucket must outlive the \
         connection, or a refused peer can reset it simply by doing what a refused \
         relay already does automatically: reconnect."
    );
}

/// Burst is a separate quota, not a slice of the rate.
///
/// A rate alone would refuse the first large reply after an idle period — exactly when one
/// is most likely, because a surface that just opened a tab is what asks for a workspace
/// diff. So an idle peer may spend up to `burst_bytes` back-to-back, and then is held to
/// the sustained rate.
#[tokio::test]
async fn an_idle_peer_may_spend_its_burst_then_drops_to_the_sustained_rate() {
    let limiter = ByteRateLimiter::default();
    // 60 bytes/minute = 1 byte/second sustained, with a 1000-byte burst. The two are
    // deliberately far apart so the test cannot pass by confusing one for the other.
    let budget = ByteBudget {
        bytes_per_minute: 60,
        burst_bytes: 1_000,
    };

    assert!(
        limiter.charge("peer".to_string(), 1_000, budget).await,
        "an idle peer must be able to spend its whole burst at once"
    );
    assert!(
        !limiter.charge("peer".to_string(), 1_000, budget).await,
        "a second full burst back-to-back must be refused: the burst is a one-off \
         allowance that refills at the sustained rate, not a per-call ceiling"
    );
}

/// A refused charge must not deduct anything.
///
/// A relay that gets refused reconnects and retries. If a refusal still spent the tokens
/// it could not afford, every retry would push the peer further under and the bucket would
/// never recover — a limiter that latches instead of throttling.
#[tokio::test]
async fn a_refused_charge_does_not_spend_the_budget() {
    let limiter = ByteRateLimiter::default();
    let budget = ByteBudget {
        bytes_per_minute: 60,
        burst_bytes: 1_000,
    };

    for _ in 0..5 {
        assert!(
            !limiter.charge("peer".to_string(), 5_000, budget).await,
            "a charge above the burst ceiling can never be afforded"
        );
    }
    assert!(
        limiter.charge("peer".to_string(), 1_000, budget).await,
        "after five refusals the bucket must still hold its full burst; a refusal that \
         deducted would leave the peer permanently short"
    );
}

/// Setting the byte budget to zero switches it off.
///
/// The escape hatch matters because the failure mode of a too-tight relay budget is a
/// flapping session, not a slow one. An operator who hits that needs a way to turn the
/// control off without redeploying a build.
#[tokio::test]
async fn a_zero_byte_budget_disables_the_limit() {
    let limiter = ByteRateLimiter::default();
    let budget = ByteBudget {
        bytes_per_minute: 0,
        burst_bytes: 0,
    };

    for _ in 0..100 {
        assert!(
            limiter.charge("peer".to_string(), usize::MAX, budget).await,
            "a zero budget must admit everything, including a charge no bucket could hold"
        );
    }
}

/// A burst smaller than the frame cap would refuse frames the broker itself accepts —
/// and refuse them forever, since the bucket could never hold enough to pay for one.
/// A misconfigured burst must throttle, not brick, so it is raised to the frame cap.
#[test]
fn a_burst_below_the_frame_cap_is_raised_to_it() {
    let config = BrokerHardeningConfig {
        relay_publish_burst_bytes: 1_024,
        publish_burst_bytes: 1_024,
        max_text_frame_bytes: 64 * 1024,
        ..BrokerHardeningConfig::default()
    };

    for role in [protocol::PeerRole::Relay, protocol::PeerRole::Surface] {
        assert_eq!(
            config.byte_budget(role).burst_bytes,
            64 * 1024,
            "a burst under the frame cap must be raised to it, or {role:?} frames that \
             pass the frame cap would be permanently unaffordable"
        );
    }
}

/// The shipped defaults must leave the relay's real traffic comfortably affordable.
///
/// This is the arithmetic behind `DEFAULT_RELAY_PUBLISH_BYTES_PER_MINUTE`, pinned so a
/// future edit to the constant has to confront it.
///
/// Bounded by the **frame cap**, not by the chunk payload target.
///
/// Two earlier revisions of this constant were sized from the relay's chunk *payload*
/// target (32KiB) and were both wrong, because this budget charges the frame and the frame
/// is bigger — how much bigger depends on encoding layers that have already changed once
/// (chunks used to be base64'd a second time inside the encrypted envelope). Modelling that
/// chain here would be a third guess that drifts the next time the encoding moves.
///
/// So this derives the ceiling from something the broker owns and the relay must obey: the
/// relay's chunk builders halve the chunk until the frame fits `MAX_BROKER_TEXT_FRAME_BYTES`,
/// which is this broker's `max_text_frame_bytes`. A chunk frame therefore cannot exceed the
/// cap regardless of how many encodings are layered inside it, and cap x cadence is a true
/// upper bound that no relay-server encoding change can invalidate.
#[test]
fn the_default_relay_byte_budget_sits_well_above_real_traffic() {
    let config = BrokerHardeningConfig::default();
    let budget = config.byte_budget(protocol::PeerRole::Relay);

    // `REMOTE_ACTION_RESULT_CHUNK_PUBLISH_INTERVAL_MILLIS` is 50ms → 20 frames a second,
    // each at most one full frame.
    let chunks_per_minute = (1_000 / 50) * 60;
    let chunk_train_ceiling_per_minute = config.max_text_frame_bytes * chunks_per_minute;

    assert_eq!(
        chunk_train_ceiling_per_minute,
        75 * 1024 * 1024,
        "sanity: the chunk train ceiling should be 75MiB/min. Every doc comment quoting \
         that figure is now wrong if this changed."
    );
    assert!(
        budget.bytes_per_minute >= chunk_train_ceiling_per_minute * 6,
        "the relay byte budget ({} B/min) must stay well above the chunked reply ceiling \
         alone ({chunk_train_ceiling_per_minute} B/min), with room left for transcript \
         deltas and snapshots running at the same time. Being refused ends a relay session \
         and resyncs, so a budget near real traffic is a reconnect loop that spends more \
         bandwidth than it saves.",
        budget.bytes_per_minute
    );
    assert!(
        budget.burst_bytes >= 2 * config.max_text_frame_bytes * 100,
        "the burst must swallow a whole large workspace diff in one go. A ~4MiB diff \
         becomes ~7MiB on the wire once both base64 layers are applied, so sizing the \
         burst off the plaintext figure would refuse the first big reply after an idle \
         period — exactly when one is most likely."
    );
}

/// The byte budget follows the same migration rule as the frame budget: an operator who
/// tightens the generic setting keeps it for relays until they opt into the split.
#[test]
fn an_explicit_generic_byte_budget_still_governs_relays() {
    let resolve = |relay, generic| {
        resolve_relay_byte_setting(
            relay,
            generic,
            RELAY_PUBLISH_BYTES_ENV,
            PUBLISH_BYTES_ENV,
            DEFAULT_RELAY_PUBLISH_BYTES_PER_MINUTE,
        )
    };

    assert_eq!(
        resolve(None, Some("1024")).expect("budget parses"),
        1024,
        "an operator who tightened the generic byte budget must keep it for relays too"
    );
    assert_eq!(
        resolve(Some("2048"), Some("1024")).expect("budget parses"),
        2048,
        "setting the relay byte budget is how they opt into the split"
    );
    assert_eq!(
        resolve(None, None).expect("budget parses"),
        DEFAULT_RELAY_PUBLISH_BYTES_PER_MINUTE,
        "an untouched deployment gets the relay default"
    );
    assert!(
        resolve(None, Some("nonsense")).is_err(),
        "a malformed budget must fail loudly rather than fall back to a wider default"
    );
}

/// The global egress view observes; it never refuses.
///
/// Refusing on a global condition would punish a peer for its neighbours' traffic, and for
/// a relay that means a session teardown whose resync sends a full snapshot — the control
/// would amplify the overload it fired on. So this records, warns, and admits.
#[tokio::test]
async fn global_egress_is_metered_without_ever_refusing() {
    let metrics = PublishMetrics::default();

    metrics.record_egress(GLOBAL_EGRESS_WARN_BYTES_PER_MINUTE * 4);
    metrics.record_published(4_096);

    let snapshot = metrics.snapshot();
    assert_eq!(
        snapshot.egress_bytes,
        GLOBAL_EGRESS_WARN_BYTES_PER_MINUTE * 4,
        "egress must be accumulated even far past the warning threshold"
    );
    assert_eq!(
        snapshot.byte_limit_exceeded, 0,
        "crossing the global egress threshold must not be recorded as a peer refusal: \
         nothing was refused, and a future enforcement decision needs these separable"
    );
    assert_eq!(snapshot.published_bytes, 4_096);
}

/// A surface must not get a fresh budget by reconnecting.
///
/// This is the abuse-facing case, and it is the one the relay reconnect test above does
/// **not** cover: a relay's ticket pins its `peer_id`, so its bucket key is stable by
/// accident of that. A surface ticket pins nothing — the broker assigns a random
/// `peer_id` on every join (see `generated_peer_id`) — so keying the bucket on `peer_id`
/// hands the same credential a brand new burst every time it reconnects. At the default
/// 40 joins/minute that converts an 8MiB/minute budget into ~80MiB/minute, and concurrent
/// sockets multiply it further.
///
/// The budget must therefore key on the authenticated identity from the join ticket
/// (`device_id` / `pairing_id`), which the peer cannot roll by reconnecting.
#[tokio::test]
async fn a_surface_cannot_reset_its_byte_budget_by_reconnecting() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            // Effectively no refill, so the test measures the burst and nothing else.
            // The burst floor raises this to `max_text_frame_bytes` (64KiB).
            publish_bytes_per_minute: 1,
            publish_burst_bytes: 1,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;

    // Same device credential every time; only the broker-assigned peer_id changes.
    let surface_url = || {
        websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::device_surface_join("room-a", "device-1", None),
        )
    };
    let frame = large_publish_frame(56 * 1024);

    let (mut surface, _) = connect_async(&surface_url())
        .await
        .expect("surface socket should connect");
    let first_peer_id = match next_server_message(&mut surface).await {
        ServerMessage::Welcome { peer_id, .. } => peer_id,
        other => panic!("expected welcome, got {other:?}"),
    };
    let first = publish_until_error(surface, frame.clone(), 4).await;
    assert_eq!(
        first.as_deref(),
        Some("rate_limited"),
        "precondition: the first connection should have exhausted the 64KiB burst"
    );

    // Reconnect on the same credential. The broker hands out a different peer_id.
    let (mut surface, _) = connect_async(&surface_url())
        .await
        .expect("surface socket should reconnect");
    let second_peer_id = match next_server_message(&mut surface).await {
        ServerMessage::Welcome { peer_id, .. } => peer_id,
        other => panic!("expected welcome, got {other:?}"),
    };
    assert_ne!(
        first_peer_id, second_peer_id,
        "precondition: surfaces are meant to get a fresh broker-assigned peer_id per join; \
         if that ever changes this test is no longer testing what it thinks it is"
    );

    // Exactly ONE frame, which is smaller than a fresh 64KiB burst. That is what makes
    // this test able to tell the two outcomes apart: a reset budget affords it, a carried
    // -over budget does not. Sending more would be refused either way and the test would
    // pass without proving anything.
    let second = publish_until_error(surface, frame, 1).await;
    assert_eq!(
        second.as_deref(),
        Some("rate_limited"),
        "a surface reset its byte budget by reconnecting. The bucket must key on the \
         authenticated ticket identity, not on the peer_id the broker freshly assigns on \
         every join — otherwise the limit is advisory for exactly the peers it targets."
    );
}

/// The same bypass applies to the frame allowance, which is keyed the same way.
///
/// Pre-existing rather than introduced by the byte budget, but it is the same key and the
/// same credential, so fixing one and leaving the other would just move the hole.
#[tokio::test]
async fn a_surface_cannot_reset_its_frame_budget_by_reconnecting() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            publish_rate_limit_per_minute: 2,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let surface_url = || {
        websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::device_surface_join("room-a", "device-1", None),
        )
    };
    let frame = large_publish_frame(16);

    let (mut surface, _) = connect_async(&surface_url())
        .await
        .expect("surface socket should connect");
    let _welcome = next_server_message(&mut surface).await;
    assert_eq!(
        publish_until_error(surface, frame.clone(), 4)
            .await
            .as_deref(),
        Some("rate_limited"),
        "precondition: the first connection should have exhausted the 2-frame allowance"
    );

    let (mut surface, _) = connect_async(&surface_url())
        .await
        .expect("surface socket should reconnect");
    let _welcome = next_server_message(&mut surface).await;

    // One frame, for the same reason as the byte test above: a fresh 2-frame allowance
    // would afford it, an already-spent one would not.
    assert_eq!(
        publish_until_error(surface, frame, 1).await.as_deref(),
        Some("rate_limited"),
        "a surface reset its frame allowance by reconnecting, for the same reason as the \
         byte budget: a broker-assigned peer_id is not an identity a limit can rest on."
    );
}

/// Two live connections on one credential share a budget.
///
/// The reconnect test proves a *sequential* bypass is closed; this proves the concurrent
/// one is too. Opening a second socket must not double the allowance, or the fix would
/// only have made the bypass slightly less convenient.
#[tokio::test]
async fn concurrent_connections_on_one_credential_share_a_byte_budget() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            publish_bytes_per_minute: 1,
            publish_burst_bytes: 1,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let surface_url = || {
        websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::device_surface_join("room-a", "device-1", None),
        )
    };
    let frame = large_publish_frame(56 * 1024);

    // Both sockets open at once, same credential.
    let (mut first, _) = connect_async(&surface_url())
        .await
        .expect("first surface should connect");
    let _welcome = next_server_message(&mut first).await;
    let (mut second, _) = connect_async(&surface_url())
        .await
        .expect("second surface should connect");
    let _welcome = next_server_message(&mut second).await;

    // The first spends the shared 64KiB burst.
    assert_eq!(
        publish_until_error(first, frame.clone(), 4)
            .await
            .as_deref(),
        Some("rate_limited"),
        "precondition: the first socket should have exhausted the shared burst"
    );

    assert_eq!(
        publish_until_error(second, frame, 1).await.as_deref(),
        Some("rate_limited"),
        "a second concurrent socket on the same credential got its own budget. The \
         credential is the peer, not the socket."
    );
}

/// A completed minute must show up even if traffic stops.
///
/// Rolling the window only when the *next* frame arrives means a burst followed by silence
/// is never folded into the peak and never warns — the two things an operator would act
/// on. Reading the metric has to close an elapsed window too.
#[tokio::test(start_paused = true)]
async fn an_idle_completed_minute_still_reports_its_peak_and_warning() {
    let metrics = PublishMetrics::default();
    let burst = GLOBAL_EGRESS_WARN_BYTES_PER_MINUTE + 1;

    metrics.record_egress(burst);
    // Traffic stops. The minute completes with nothing to trigger a rollover.
    tokio::time::advance(Duration::from_secs(RATE_LIMIT_WINDOW_SECS + 1)).await;

    let snapshot = metrics.snapshot();
    assert_eq!(
        snapshot.peak_egress_bytes_per_minute, burst,
        "a completed minute must appear in the peak even though no further frame arrived \
         to roll the window"
    );
    assert_eq!(
        snapshot.global_egress_warnings, 1,
        "and it must warn: a burst followed by silence is exactly the shape an operator \
         needs told about"
    );
}

/// Egress must equal the bytes that actually went out — including for a targeted batch
/// whose payloads are wildly different sizes.
///
/// This is the case that killed the previous approach. Egress used to be estimated at
/// publish time by scaling the inbound frame by `delivered / targets`, which assumes every
/// target's payload is about the same size. One large delivered payload beside one tiny
/// undelivered one reported **half** the real figure, and more tiny missing targets made
/// it arbitrarily worse. Counting at the socket removes the assumption rather than
/// tightening it, so this asserts exact equality, not a tolerance.
///
/// It also covers fan-out and the small-message case in the same measurement: the numbers
/// compared are whatever the clients genuinely received.
#[tokio::test]
async fn reported_egress_equals_the_bytes_clients_actually_received() {
    let token: std::sync::Arc<str> = std::sync::Arc::from("s3cret-operator-token");
    let address = spawn_public_mode_app_full(Some(token.clone())).await;
    let http = relay_http::client::new();

    let egress_now = |http: reqwest::Client, token: std::sync::Arc<str>| async move {
        let body: serde_json::Value = http
            .get(format!("http://{address}/api/admin/stats"))
            .bearer_auth(token.as_ref())
            .send()
            .await
            .expect("stats request")
            .json()
            .await
            .expect("stats json");
        body["publish_limits"]["egress_bytes"]
            .as_u64()
            .expect("egress_bytes must be reported")
    };

    let ws_token: RelayWsTokenResponse = post_signed_relay_ws_token(
        address,
        "relay-refresh-1",
        "relay-1".to_string(),
        "room-a".to_string(),
        "sender".to_string(),
        &seeded_relay_signing_key(),
    )
    .await;
    let url = format!(
        "ws://{address}/ws/room-a?role=relay&client_version=0.11.3&peer_id=sender&join_ticket={}",
        ws_token.relay_ws_token
    );
    let (mut sender, _) = connect_async(&url).await.expect("relay should connect");
    match next_server_message(&mut sender).await {
        ServerMessage::Welcome { .. } => {}
        other => panic!("relay should be seated before measuring egress, got {other:?}"),
    }
    let grant: DeviceGrantResponse = public_post(
        address,
        "/api/public/devices",
        "relay-refresh-1",
        &DeviceGrantRequest {
            relay_id: "relay-1".to_string(),
            broker_room_id: "room-a".to_string(),
            device_id: "receiver-device".to_string(),
        },
    )
    .await;
    let url = format!(
        "ws://{address}/ws/room-a?role=surface&client_version=0.11.3&join_ticket={}",
        grant.device_ws_token
    );
    let (mut receiver, _) = connect_async(&url).await.expect("surface should connect");

    let receiver_peer_id = match next_server_message(&mut receiver).await {
        ServerMessage::Welcome { peer_id, .. } => peer_id,
        other => panic!("expected surface welcome, got {other:?}"),
    };
    match next_server_message(&mut sender).await {
        ServerMessage::Presence { .. } => {}
        other => panic!("expected the receiver join before measuring egress, got {other:?}"),
    };

    let baseline = egress_now(http.clone(), token.clone()).await;

    // One large payload to a peer that IS connected, one empty payload to a peer that is
    // not. The estimator reported ~half of this; the truth is one large frame.
    let publish = serde_json::to_string(&ClientMessage::Publish {
        protocol_version: protocol::BROKER_PROTOCOL_VERSION,
        payload: json!({
            "kind": "targeted_messages",
            "messages": [
                {"target_peer_id": receiver_peer_id, "payload": {"ciphertext": "x".repeat(32 * 1024)}},
                {"target_peer_id": "absent-peer", "payload": {"ciphertext": ""}},
            ],
        }),
    })
    .expect("publish frame serializes");
    sender
        .send(Message::text(publish))
        .await
        .expect("publish should send");

    // Exactly what arrived on the wire.
    let delivered = receiver
        .next()
        .await
        .expect("receiver should get the targeted message")
        .expect("frame decodes")
        .into_text()
        .expect("frame is text")
        .len() as u64;

    let after = egress_now(http.clone(), token.clone()).await;

    assert_eq!(
        after - baseline,
        delivered,
        "reported egress ({}) must equal the bytes the client actually received \
         ({delivered}). A targeted batch with unequal payloads is precisely where a \
         scaled estimate goes wrong.",
        after - baseline
    );
    assert!(
        delivered > 32 * 1024,
        "sanity: the delivered frame should be the large payload, got {delivered} bytes"
    );
}

/// The pairing branch of the identity must hold too.
///
/// A pairing surface carries `pairing_id` and no `device_id`, so it exercises a different
/// arm of `verified_rate_limit_identity` than the device reconnect test. It is also the branch
/// that matters most for abuse: a pairing ticket is the credential encoded in a QR code,
/// which is the one an attacker is most likely to have a copy of.
#[tokio::test]
async fn a_pairing_surface_cannot_reset_its_byte_budget_by_reconnecting() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            publish_bytes_per_minute: 1,
            publish_burst_bytes: 1,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let expires_at = unix_now_secs() + 300;
    let surface_url = || {
        websocket_url(
            address,
            "room-a",
            protocol::PeerRole::Surface,
            None,
            JoinTicketClaims::pairing_surface_join("room-a", "pairing-1", expires_at),
        )
    };
    let frame = large_publish_frame(56 * 1024);

    let (mut surface, _) = connect_async(&surface_url())
        .await
        .expect("pairing surface should connect");
    let _welcome = next_server_message(&mut surface).await;
    assert_eq!(
        publish_until_error(surface, frame.clone(), 4)
            .await
            .as_deref(),
        Some("rate_limited"),
        "precondition: the first connection should have exhausted the burst"
    );

    let (mut surface, _) = connect_async(&surface_url())
        .await
        .expect("pairing surface should reconnect");
    let _welcome = next_server_message(&mut surface).await;

    // One frame: affordable from a fresh burst, not from a spent one.
    assert_eq!(
        publish_until_error(surface, frame, 1).await.as_deref(),
        Some("rate_limited"),
        "a pairing surface reset its byte budget by reconnecting. `pairing_id` is the \
         stable identity for this branch, and it is the credential most likely to be \
         copied — a QR code."
    );
}

/// The bucket refills at the sustained rate, not in a lump.
///
/// Everything else about the budget is tested at its ceiling; this pins the slope between
/// ceilings. Paused time rather than sleeping, so the assertion is exact instead of racy.
#[tokio::test(start_paused = true)]
async fn a_depleted_bucket_refills_at_the_sustained_rate() {
    let limiter = ByteRateLimiter::default();
    // 600 bytes/minute = 10 bytes/second, burst 100.
    let budget = ByteBudget {
        bytes_per_minute: 600,
        burst_bytes: 100,
    };

    assert!(limiter.charge("peer".to_string(), 100, budget).await);
    assert!(
        !limiter.charge("peer".to_string(), 10, budget).await,
        "precondition: the burst is spent"
    );

    tokio::time::advance(Duration::from_secs(5)).await;
    assert!(
        limiter.charge("peer".to_string(), 50, budget).await,
        "five seconds at 10 B/s must have refilled 50 bytes"
    );
    assert!(
        !limiter.charge("peer".to_string(), 10, budget).await,
        "...and not a byte more: refill is a rate, not a reset"
    );

    // Refill must also stop at the burst ceiling rather than accruing without bound.
    tokio::time::advance(Duration::from_secs(600)).await;
    assert!(
        limiter.charge("peer".to_string(), 100, budget).await,
        "a long idle must refill to the full burst"
    );
    assert!(
        !limiter.charge("peer".to_string(), 1, budget).await,
        "but must not accrue beyond it — ten minutes idle at 10 B/s would be 6000 bytes \
         if the ceiling were not applied, which would hand an idle peer a free flood"
    );
}

/// Pruning must never hand a peer that is still in debt a fresh budget.
///
/// The map is pruned once it grows past `BYTE_BUCKET_PRUNE_THRESHOLD`, and pruning the
/// wrong entry is indistinguishable from resetting that peer's allowance — the exact bypass
/// the identity fix closed. Only fully-refilled buckets may be dropped.
#[tokio::test(start_paused = true)]
async fn pruning_keeps_buckets_that_are_still_in_debt() {
    let limiter = ByteRateLimiter::default();
    // Slow refill so the victim stays in debt for the whole test.
    let budget = ByteBudget {
        bytes_per_minute: 60,
        burst_bytes: 1_000,
    };

    // A peer that spends its whole burst: 1000 bytes of debt at 1 B/s is ~1000s to refill.
    assert!(limiter.charge("victim".to_string(), 1_000, budget).await);

    // Push the map past the prune threshold with peers that spend almost nothing, so they
    // refill to full quickly and become legitimately prunable.
    for index in 0..(BYTE_BUCKET_PRUNE_THRESHOLD * 2) {
        assert!(limiter.charge(format!("filler-{index}"), 1, budget).await);
    }
    let before = limiter.buckets.lock().await.len();

    // Ten seconds: enough for a 1-byte deficit to refill, nowhere near enough for 1000.
    tokio::time::advance(Duration::from_secs(10)).await;
    // One more charge to run the prune pass.
    assert!(limiter.charge("trigger".to_string(), 1, budget).await);
    let after = limiter.buckets.lock().await.len();

    assert!(
        after < before,
        "precondition: the prune pass must actually have dropped the settled buckets \
         ({before} -> {after}), otherwise this test proves nothing about selectivity"
    );
    assert!(
        !limiter.charge("victim".to_string(), 1_000, budget).await,
        "pruning dropped a bucket that was still in debt, handing that peer a fresh burst. \
         A limit that a peer can clear by waiting for unrelated churn is not a limit."
    );
}

/// Untrusted key churn is bounded by admitted traffic, without resetting active windows.
#[tokio::test(start_paused = true)]
async fn sliding_window_rate_limiter_bounds_unique_key_churn() {
    let limiter = SlidingWindowRateLimiter::default();
    let window = Duration::from_secs(RATE_LIMIT_WINDOW_SECS);

    let budget = RATE_LIMIT_CHURN_TEST_KEYS;
    assert!(admit_public_api(&limiter, "hot".to_string(), 2, budget).await);
    assert!(admit_public_api(&limiter, "hot".to_string(), 2, budget).await);
    assert!(!admit_public_api(&limiter, "hot".to_string(), 2, budget).await);

    for index in 0..(RATE_LIMIT_CHURN_TEST_KEYS * 2) {
        let _ = admit_public_api(&limiter, format!("filler-{index}"), 1, budget).await;
    }
    assert!(
        limiter.bucket_count_for_test().await <= budget + 1,
        "unique-key churn must not grow the map past the shared budget plus its counter"
    );
    assert!(
        !admit_public_api(&limiter, "hot".to_string(), 2, budget).await,
        "hot key must keep its window through unrelated unique-key churn"
    );
    assert!(
        !admit_public_api(&limiter, "overflow-new".to_string(), 1, budget).await,
        "requests past the shared budget must be refused without inserting"
    );
    assert_eq!(limiter.bucket_count_for_test().await, budget);

    tokio::time::advance(window + Duration::from_millis(1)).await;
    assert!(
        admit_public_api(&limiter, "after-expiry".to_string(), 2, budget).await,
        "after the window elapses, a new caller has shared allowance again"
    );
    assert!(
        limiter.bucket_count_for_test().await <= budget + 1,
        "expired windows must not make the map exceed the shared budget"
    );
}

/// A rejected join's error frame counts as egress too.
///
/// `reject_socket` writes its `ServerMessage` on a path of its own, so it was invisible to
/// the metric while the documentation claimed to count client-socket egress. That is the
/// one path an abusive client drives hardest — a flood of bad joins is all rejections — so
/// exempting it would blind the metric to exactly the traffic it exists to show.
///
/// This drives a REAL rejected join and reads the REAL metric over HTTP. An earlier version
/// re-implemented `reject_socket`'s body in the test and called `record_egress` itself,
/// which proved only that addition works: deleting the accounting from the actual function
/// left it green.
#[tokio::test]
async fn a_rejected_join_counts_its_error_frame_as_egress() {
    let token: std::sync::Arc<str> = std::sync::Arc::from("s3cret-operator-token");
    let address = spawn_public_mode_app_full(Some(token.clone())).await;
    let http = relay_http::client::new();

    let egress_now = |http: reqwest::Client, token: std::sync::Arc<str>| async move {
        let body: serde_json::Value = http
            .get(format!("http://{address}/api/admin/stats"))
            .bearer_auth(token.as_ref())
            .send()
            .await
            .expect("stats request")
            .json()
            .await
            .expect("stats json");
        body["publish_limits"]["egress_bytes"]
            .as_u64()
            .expect("egress_bytes must be reported")
    };

    let baseline = egress_now(http.clone(), token.clone()).await;

    // A real join the broker refuses: well-formed URL, unusable ticket.
    let (mut socket, _) = connect_async(&format!(
        "ws://{address}/ws/room-a?role=relay&client_version=0.11.3&peer_id=relay-1&join_ticket=not-a-valid-ticket"
    ))
    .await
    .expect("the socket connects before the join is judged");

    let rejection = socket
        .next()
        .await
        .expect("the broker should send a rejection")
        .expect("frame decodes")
        .into_text()
        .expect("frame is text");
    let received = rejection.len() as u64;
    assert!(
        rejection.contains("join_rejected"),
        "expected a join rejection, got {rejection}"
    );

    let after = egress_now(http, token).await;
    assert_eq!(
        after - baseline,
        received,
        "the rejection frame must be counted, and counted exactly: the client read \
         {received} bytes"
    );
}

/// A frame cap configured below what a relay can emit must not brick large replies.
///
/// The relay fits its chunks against a **fixed** 64KiB limit compiled into relay-server; it
/// does not learn this broker's configured cap. So a cap set below that turns ordinary
/// encrypted chunks into `frame_too_large`, and the broker CLOSES the socket on that — the
/// relay reconnects, replays the same cached result, and fails identically. A workspace
/// diff becomes permanently undeliverable from a single hardening knob.
///
/// The floor is raised rather than the deploy refused, matching how a too-small publish
/// burst is handled: a misconfigured limit should throttle, never brick.
#[tokio::test]
async fn a_frame_cap_below_the_relays_fixed_size_is_raised_to_it() {
    let address = spawn_app_with(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            max_text_frame_bytes: 16 * 1024,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
    )
    .await;
    let relay_url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Relay,
        Some("relay-1"),
        JoinTicketClaims::relay_join("room-a", "relay-1", &seeded_relay_verify_key()),
    );

    let (mut relay, _) = connect_async(&relay_url)
        .await
        .expect("relay socket should connect");
    let _welcome = next_server_message(&mut relay).await;

    // A chunk the size the relay actually produces, just under its fixed 64KiB ceiling.
    relay
        .send(Message::text(large_publish_frame(60 * 1024)))
        .await
        .expect("publish should send");

    let unexpected = tokio::time::timeout(
        std::time::Duration::from_millis(400),
        next_server_message(&mut relay),
    )
    .await;
    assert!(
        unexpected.is_err(),
        "a relay-sized frame was refused by a broker configured below the relay's fixed \
         64KiB fitting limit: {unexpected:?}. The relay cannot negotiate this cap, so the \
         reply is undeliverable and the reconnect replays the same failure."
    );
}

// --- Origin auth: only requests that came through the edge (Cloudflare) are served. ---

// Test-only value; shaped like a real one so it passes validation.
const EDGE_SECRET: &str = "Test0nly-origin-secret-0123456789abcdefXYZ";

fn enforced_origin_guard() -> OriginGuard {
    OriginGuard::from_config(None, Some(EDGE_SECRET), false).expect("valid origin auth config")
}

fn public_router_with_origin_guard(
    join_verifier: BrokerJoinVerifier,
    origin_guard: OriginGuard,
) -> Router {
    app_with_access_strategy_parts(
        BrokerState::default(),
        test_web_root(),
        join_verifier,
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
        Arc::new(OpenAccessStrategy),
        None,
        origin_guard,
    )
}

async fn serve_router(app: Router) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    tokio::spawn(async move {
        serve(listener, app, server::ServerConfig::from_env().unwrap())
            .await
            .expect("broker should serve");
    });
    address
}

async fn spawn_app_with_origin_guard(origin_guard: OriginGuard) -> SocketAddr {
    serve_router(public_router_with_origin_guard(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        origin_guard,
    ))
    .await
}

async fn get_with_edge_header(
    address: SocketAddr,
    path: &str,
    edge_secret: Option<&str>,
) -> reqwest::Response {
    let mut request = relay_http::client::new().get(format!("http://{address}{path}"));
    if let Some(secret) = edge_secret {
        request = request.header(DEFAULT_ORIGIN_AUTH_HEADER, secret);
    }
    request.send().await.expect("request should complete")
}

fn surface_ws_request(
    address: SocketAddr,
    pairing_id: &str,
    edge_secret: Option<&str>,
) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let url = websocket_url(
        address,
        "room-a",
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::pairing_surface_join("room-a", pairing_id, u64::MAX),
    );
    let mut request = url
        .into_client_request()
        .expect("websocket request should build");
    if let Some(secret) = edge_secret {
        request.headers_mut().insert(
            DEFAULT_ORIGIN_AUTH_HEADER,
            HeaderValue::from_str(secret).expect("edge header should build"),
        );
    }
    request
}

async fn ws_handshake_status(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> reqwest::StatusCode {
    match connect_async(request).await {
        Ok(_) => panic!("handshake should have been refused"),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            reqwest::StatusCode::from_u16(response.status().as_u16()).expect("status")
        }
        Err(other) => panic!("unexpected websocket error: {other:?}"),
    }
}

#[tokio::test]
async fn direct_origin_requests_without_the_edge_header_are_refused() {
    let address = spawn_app_with_origin_guard(enforced_origin_guard()).await;
    for path in [
        "/",
        "/static/assets/remote-test.js",
        "/sw.js",
        "/manifest.webmanifest",
        "/api/public/relays",
        "/no-such-path",
    ] {
        for presented in [None, Some("wrong-secret")] {
            let response = get_with_edge_header(address, path, presented).await;
            assert_eq!(
                response.status(),
                reqwest::StatusCode::FORBIDDEN,
                "{path} with {presented:?}"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|value| value.to_str().ok()),
                Some("no-store"),
                "{path}: a refusal must never be cached"
            );
            let body = response.text().await.expect("body should read");
            assert!(!body.contains(EDGE_SECRET), "{path}: {body}");
            assert!(!body.contains(DEFAULT_ORIGIN_AUTH_HEADER), "{path}: {body}");
        }
    }
}

#[tokio::test]
async fn edge_requests_reach_the_frontend() {
    let address = spawn_app_with_origin_guard(enforced_origin_guard()).await;
    let html = get_with_edge_header(address, "/", Some(EDGE_SECRET)).await;
    assert_eq!(html.status(), reqwest::StatusCode::OK);
    assert!(html
        .text()
        .await
        .expect("html should read")
        .contains("Remote Broker Surface"));
    let asset =
        get_with_edge_header(address, "/static/assets/remote-test.js", Some(EDGE_SECRET)).await;
    assert_eq!(asset.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn edge_requests_reach_the_public_control_plane() {
    let address = serve_router(public_router_with_origin_guard(
        BrokerJoinVerifier::PublicControlPlane(test_public_control_plane().await),
        enforced_origin_guard(),
    ))
    .await;
    let signing_key = SigningKey::from_bytes(&[23_u8; 32]);
    let body = RelayEnrollmentChallengeRequest {
        relay_verify_key: STANDARD.encode(signing_key.verifying_key().to_bytes()),
        relay_label: None,
    };
    let url = format!("http://{address}/api/public/relay-enrollment/challenge");

    let direct = relay_http::client::new()
        .post(&url)
        .json(&body)
        .send()
        .await
        .expect("request should complete");
    assert_eq!(direct.status(), reqwest::StatusCode::FORBIDDEN);

    let via_edge = relay_http::client::new()
        .post(&url)
        .header(DEFAULT_ORIGIN_AUTH_HEADER, EDGE_SECRET)
        .json(&body)
        .send()
        .await
        .expect("request should complete");
    assert_eq!(via_edge.status(), reqwest::StatusCode::OK);
    via_edge
        .json::<RelayEnrollmentChallengeResponse>()
        .await
        .expect("challenge should decode");
}

#[tokio::test]
async fn readiness_stays_reachable_without_the_edge_header() {
    let address = spawn_app_with_origin_guard(enforced_origin_guard()).await;
    let health = broker_health(address).await;
    assert_eq!(health.status, "ok");
    assert!(health.join_auth_ready);
}

#[tokio::test]
async fn duplicate_or_folded_edge_headers_are_refused() {
    let address = spawn_app_with_origin_guard(enforced_origin_guard()).await;
    let folded = format!("{EDGE_SECRET}, {EDGE_SECRET}");
    for headers in [
        vec![
            (DEFAULT_ORIGIN_AUTH_HEADER, EDGE_SECRET),
            (DEFAULT_ORIGIN_AUTH_HEADER, EDGE_SECRET),
        ],
        vec![
            ("X-Relay-Origin-Auth", "attacker-guess"),
            (DEFAULT_ORIGIN_AUTH_HEADER, EDGE_SECRET),
        ],
        vec![(DEFAULT_ORIGIN_AUTH_HEADER, folded.as_str())],
    ] {
        let response = http_get_with_headers(address, "/", &headers).await;
        assert!(
            response.starts_with("HTTP/1.1 403"),
            "{headers:?} -> {}",
            response.lines().next().unwrap_or_default()
        );
    }
    let single =
        http_get_with_headers(address, "/", &[(DEFAULT_ORIGIN_AUTH_HEADER, EDGE_SECRET)]).await;
    assert!(single.starts_with("HTTP/1.1 200"), "{single}");
}

#[tokio::test]
async fn websocket_upgrade_requires_the_edge_header() {
    let address = spawn_app_with_origin_guard(enforced_origin_guard()).await;
    for presented in [None, Some("wrong-secret")] {
        assert_eq!(
            ws_handshake_status(surface_ws_request(address, "pair-direct", presented)).await,
            reqwest::StatusCode::FORBIDDEN,
            "{presented:?}"
        );
    }

    let (mut socket, _) =
        connect_async(surface_ws_request(address, "pair-edge", Some(EDGE_SECRET)))
            .await
            .expect("edge websocket should connect");
    match next_server_message(&mut socket).await {
        ServerMessage::Welcome { peer_id, .. } => assert!(peer_id.starts_with("surface-")),
        other => panic!("unexpected welcome frame: {other:?}"),
    }
}

#[tokio::test]
async fn misconfigured_origin_auth_fails_closed_and_fails_readiness() {
    let address = spawn_app_with_origin_guard(OriginGuard::fail_closed()).await;
    assert_eq!(
        get_with_edge_header(address, "/", Some(EDGE_SECRET))
            .await
            .status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        ws_handshake_status(surface_ws_request(address, "pair-bad", Some(EDGE_SECRET))).await,
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );

    let health = get_with_edge_header(address, "/api/health", None).await;
    assert_eq!(health.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let health: HealthResponse = health.json().await.expect("health should decode");
    assert_eq!(health.status, "misconfigured");
    assert!(!health.join_auth_ready);
}

/// Mirrors how the hosted broker merges its own admin + readiness routes onto this router.
#[tokio::test]
async fn origin_auth_stays_scoped_to_the_public_router_when_merged() {
    async fn private_handler(headers: HeaderMap) -> String {
        format!(
            "private route; access assertion present: {}",
            headers.contains_key("cf-access-jwt-assertion")
        )
    }
    let public = public_router_with_origin_guard(
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        enforced_origin_guard(),
    );
    let private = Router::new()
        .route("/api/private/ready", get(private_handler))
        .route("/api/private/admin/licenses", get(private_handler));
    let address = serve_router(public.merge(private)).await;

    let ready = get_with_edge_header(address, "/api/private/ready", None).await;
    assert_eq!(ready.status(), reqwest::StatusCode::OK);

    let admin = relay_http::client::new()
        .get(format!("http://{address}/api/private/admin/licenses"))
        .header("cf-access-jwt-assertion", "opaque-test-assertion")
        .send()
        .await
        .expect("request should complete");
    assert_eq!(admin.status(), reqwest::StatusCode::OK);
    assert_eq!(
        admin.text().await.expect("body"),
        "private route; access assertion present: true"
    );

    assert_eq!(
        get_with_edge_header(address, "/", None).await.status(),
        reqwest::StatusCode::FORBIDDEN
    );
}

/// With `cf-connecting-ip` trusted, a direct caller can put any address in it. The ban
/// check runs first and sees that address, so this pins that the origin check still
/// refuses the request before any per-IP state is touched.
#[tokio::test]
async fn a_spoofed_edge_ip_off_the_edge_cannot_dodge_a_ban_or_spend_a_victims_budget() {
    const EDGE_IP_HEADER: &str = "cf-connecting-ip";
    let ban_guard = BanGuard {
        blocklist: Blocklist::from_entries(&["198.51.100.7"]),
        trusted_ip_header: Some(EDGE_IP_HEADER.parse().unwrap()),
    };
    let app = app_with_access_strategy_parts(
        BrokerState::default(),
        test_web_root(),
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig {
            public_api_rate_limit_per_minute: 1,
            ..BrokerHardeningConfig::default()
        },
        SecurityHeadersConfig::default(),
        Arc::new(OpenAccessStrategy),
        None,
        enforced_origin_guard(),
    )
    .layer(middleware::from_fn_with_state(ban_guard, reject_banned_ips));
    let address = serve_router(app).await;
    let client = relay_http::client::new();
    let get_root = |edge_ip: &'static str, secret: Option<&'static str>| {
        let mut request = client
            .get(format!("http://{address}/"))
            .header(EDGE_IP_HEADER, edge_ip);
        if let Some(secret) = secret {
            request = request.header(DEFAULT_ORIGIN_AUTH_HEADER, secret);
        }
        async move {
            let response = request.send().await.expect("request should complete");
            let status = response.status();
            (status, response.text().await.expect("body"))
        }
    };

    let (status, body) = get_root("198.51.100.7", Some(EDGE_SECRET)).await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
    assert_eq!(
        body, "forbidden",
        "the ban, not origin auth, refused the edge request"
    );
    let (status, body) = get_root("203.0.113.9", None).await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
    assert!(
        body.contains("request failed"),
        "origin auth refused the dodge: {body}"
    );

    let ws_token = |secret: Option<&'static str>| {
        let mut request = client
            .post(format!("http://{address}/api/public/relay/ws-token"))
            .header(EDGE_IP_HEADER, "203.0.113.5")
            .json(&RelayWsTokenRequest {
                relay_id: "relay-1".to_string(),
                broker_room_id: "room-a".to_string(),
                relay_peer_id: "relay-1".to_string(),
                challenge_id: String::new(),
                challenge_signature: String::new(),
            });
        if let Some(secret) = secret {
            request = request.header(DEFAULT_ORIGIN_AUTH_HEADER, secret);
        }
        async move {
            request
                .send()
                .await
                .expect("request should complete")
                .status()
        }
    };
    for _ in 0..3 {
        assert_eq!(ws_token(None).await, reqwest::StatusCode::FORBIDDEN);
    }
    assert_ne!(
        ws_token(Some(EDGE_SECRET)).await,
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "direct requests spoofing the victim's address must not spend its budget"
    );
    assert_eq!(
        ws_token(Some(EDGE_SECRET)).await,
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "the budget is live and keyed on the edge address"
    );
}

#[tokio::test]
async fn audit_public_api_budget_is_per_ipv6_network_not_per_address() {
    let guard = BanGuard {
        blocklist: Blocklist::disabled(),
        trusted_ip_header: Some("x-forwarded-for".parse().unwrap()),
    };
    let address = spawn_app_with_guard_and_hardening(
        guard,
        BrokerHardeningConfig {
            public_api_rate_limit_per_minute: 1,
            public_api_global_rate_limit_per_minute: 100,
            ..BrokerHardeningConfig::default()
        },
    )
    .await;
    let client = relay_http::client::new();
    let url = format!("http://{address}/api/public/client/claim");
    let body = serde_json::json!({ "claim_id": "x", "claim_signature": "x" });
    let send = |ip: &'static str| {
        let (client, url, body) = (client.clone(), url.clone(), body.clone());
        async move {
            client
                .post(&url)
                .header("x-forwarded-for", ip)
                .json(&body)
                .send()
                .await
                .expect("request")
                .status()
        }
    };
    assert_ne!(
        send("2001:db8:9:9::1").await,
        reqwest::StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        send("2001:db8:9:9::1").await,
        reqwest::StatusCode::TOO_MANY_REQUESTS
    );
    assert_ne!(
        send("2001:db8:1:2::1").await,
        reqwest::StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        send("2001:db8:1:2::2").await,
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "a second address in the same /64 got a fresh per-client budget"
    );
}

#[tokio::test]
async fn audit_one_address_cannot_fill_the_shared_budget_by_spreading_over_routes() {
    let guard = BanGuard {
        blocklist: Blocklist::disabled(),
        trusted_ip_header: Some("x-forwarded-for".parse().unwrap()),
    };
    let address = spawn_app_with_guard_and_hardening(
        guard,
        BrokerHardeningConfig {
            public_api_rate_limit_per_minute: 2,
            public_api_global_rate_limit_per_minute: 4,
            ..BrokerHardeningConfig::default()
        },
    )
    .await;
    let client = relay_http::client::new();
    let send = |get: bool, path: &'static str, ip: &'static str| {
        let client = client.clone();
        let url = format!("http://{address}{path}");
        async move {
            let request = if get {
                client.get(&url)
            } else {
                client.post(&url)
            };
            request
                .header("x-forwarded-for", ip)
                .send()
                .await
                .expect("request")
                .status()
        }
    };
    let mut admitted = 0;
    for (get, path) in [
        (true, "/api/public/relays"),
        (false, "/api/public/client/session"),
        (false, "/api/public/device/session"),
    ] {
        for _ in 0..2 {
            let status = send(get, path, "198.51.100.7").await;
            if status != reqwest::StatusCode::TOO_MANY_REQUESTS {
                admitted += 1;
            }
        }
    }
    let victim = send(false, "/api/public/device/ws-token", "203.0.113.9").await;
    assert!(
        admitted <= 2,
        "one address got {admitted} requests through, more than its own budget of 2"
    );
    assert_ne!(
        victim,
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "one address used up the shared budget and locked out a phone reconnecting from elsewhere"
    );
}

#[path = "tests/credential_admission.rs"]
mod credential_admission_tests;

#[path = "tests/rate_limit_isolation.rs"]
mod rate_limit_isolation;

struct RevocableAccessStrategy {
    denied: std::sync::Mutex<std::collections::HashMap<String, AccessDenial>>,
    seen: std::sync::Mutex<Vec<AccessOperation>>,
}

impl RevocableAccessStrategy {
    fn new() -> Self {
        Self {
            denied: Default::default(),
            seen: Default::default(),
        }
    }

    fn deny(&self, relay_id: &str, denial: AccessDenial) {
        self.denied
            .lock()
            .expect("denied lock")
            .insert(relay_id.to_string(), denial);
    }

    fn seen(&self) -> Vec<AccessOperation> {
        self.seen.lock().expect("seen lock").clone()
    }
}

#[async_trait::async_trait]
impl BrokerAccessStrategy for RevocableAccessStrategy {
    async fn authorize_enrollment(
        &self,
        _ctx: &AccessRequestContext,
        _enrollment_token: Option<&str>,
        _existing_relay_id: Option<&str>,
    ) -> Result<EnrollmentBindDecision, AccessDenial> {
        Ok(EnrollmentBindDecision::Skip)
    }

    async fn bind_enrollment(
        &self,
        _ctx: &AccessRequestContext,
        _enrollment_token: &str,
        _relay_id: &str,
        _existing_relay_id: Option<&str>,
    ) -> Result<(), AccessDenial> {
        Ok(())
    }

    async fn authorize_relay(
        &self,
        ctx: &AccessRequestContext,
        relay_id: &str,
    ) -> Result<(), AccessDenial> {
        self.seen.lock().expect("seen lock").push(ctx.operation);
        match self.denied.lock().expect("denied lock").get(relay_id) {
            Some(denial) => Err(denial.clone()),
            None => Ok(()),
        }
    }

    async fn authorize_device(
        &self,
        _ctx: &AccessRequestContext,
        _relay_id: &str,
    ) -> Result<DeviceAccessDecision, AccessDenial> {
        Ok(DeviceAccessDecision { device_limit: None })
    }
}

async fn serve_self_hosted_with(access: Arc<RevocableAccessStrategy>) -> (BrokerState, SocketAddr) {
    let broker = BrokerState::default();
    let address = serve_router(app_with_access_strategy_parts(
        broker.clone(),
        test_web_root(),
        BrokerJoinVerifier::SelfHosted(test_join_ticket_key()),
        BrokerHardeningConfig::default(),
        SecurityHeadersConfig::default(),
        access,
        None,
        OriginGuard::disabled(),
    ))
    .await;
    (broker, address)
}

async fn seat_surface_in(address: SocketAddr, room: &str) -> TestSocket {
    let (mut socket, _) = connect_async(websocket_url(
        address,
        room,
        protocol::PeerRole::Surface,
        None,
        JoinTicketClaims::device_surface_join(room, "device-1", None),
    ))
    .await
    .expect("surface should connect");
    assert!(matches!(
        next_server_message(&mut socket).await,
        ServerMessage::Welcome { .. }
    ));
    socket
}

async fn expect_access_revoked_then_closed(socket: &mut TestSocket) {
    assert!(matches!(
        next_server_message(socket).await,
        ServerMessage::Error { code, .. } if code == "access_revoked"
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match socket.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => {}
            }
        }
    })
    .await
    .expect("the revoked room's socket must end, not merely carry an error");
}

#[tokio::test]
async fn access_recheck_closes_only_the_rooms_whose_relay_lost_access() {
    let access = Arc::new(RevocableAccessStrategy::new());
    let (broker, address) = serve_self_hosted_with(Arc::clone(&access)).await;
    let mut revoked = seat_surface_in(address, "room-a").await;
    let mut kept = seat_surface_in(address, "room-b").await;

    assert_eq!(
        recheck_room_access(&broker, access.as_ref(), None).await,
        0,
        "nothing has been revoked yet"
    );
    assert!(access.seen().contains(&AccessOperation::AccessRecheck));

    // No registration table in self-hosted mode, so access is keyed by room id.
    access.deny("room-a", AccessDenial::forbidden("license is not active"));
    assert_eq!(recheck_room_access(&broker, access.as_ref(), None).await, 1);

    expect_access_revoked_then_closed(&mut revoked).await;
    assert_eq!(broker.room_peer_count("room-a").await, 0);
    assert_eq!(broker.room_peer_count("room-b").await, 1);
    kept.close(None).await.expect("kept socket closes cleanly");
}

#[tokio::test]
async fn access_recheck_keeps_rooms_it_could_not_verify() {
    let access = Arc::new(RevocableAccessStrategy::new());
    let (broker, address) = serve_self_hosted_with(Arc::clone(&access)).await;
    let mut seated = seat_surface_in(address, "room-a").await;

    access.deny("room-a", AccessDenial::unavailable());
    assert_eq!(
        recheck_room_access(&broker, access.as_ref(), None).await,
        0,
        "an unreachable access service is not a revocation"
    );
    assert_eq!(broker.room_peer_count("room-a").await, 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), seated.next())
            .await
            .is_err(),
        "the seated socket received nothing"
    );
}
