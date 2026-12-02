use super::*;

#[test]
fn relay_proof_messages_preserve_the_wire_encoding() {
    assert_eq!(
        STANDARD.encode(relay_ws_ticket_message("https://broker.test", "challenge:1", "nonce|☀", "relay:α", "room|1", "peer:2", "tokenhash").unwrap()),
        "YWdlbnQtcmVsYXk6cmVsYXktd3MtdGlja2V0LXYxAAAAABNodHRwczovL2Jyb2tlci50ZXN0AAAAC2NoYWxsZW5nZToxAAAACW5vbmNlfOKYgAAAAAhyZWxheTrOsQAAAAZyb29tfDEAAAAGcGVlcjoyAAAACXRva2VuaGFzaA=="
    );
    assert_eq!(
        STANDARD.encode(relay_join_message("https://broker.test", "challenge:1", "nonce|☀", "tickethash", "relay:α", "room|1", "peer:2").unwrap()),
        "YWdlbnQtcmVsYXk6cmVsYXktam9pbi12MQAAAAATaHR0cHM6Ly9icm9rZXIudGVzdAAAAAtjaGFsbGVuZ2U6MQAAAAlub25jZXzimIAAAAAKdGlja2V0aGFzaAAAAAhyZWxheTrOsQAAAAZyb29tfDEAAAAGcGVlcjoy"
    );
    assert_eq!(
        STANDARD.encode(relay_control_message("https://broker.test", "challenge:1", "nonce|☀", "POST /api/public/devices", "relay:α", "room|1", "tokenhash", "bodyhash").unwrap()),
        "YWdlbnQtcmVsYXk6cmVsYXktY29udHJvbC12MQAAAAATaHR0cHM6Ly9icm9rZXIudGVzdAAAAAtjaGFsbGVuZ2U6MQAAAAlub25jZXzimIAAAAAYUE9TVCAvYXBpL3B1YmxpYy9kZXZpY2VzAAAACHJlbGF5Os6xAAAABnJvb218MQAAAAl0b2tlbmhhc2gAAAAIYm9keWhhc2g="
    );
}

// An enrolled relay keeps its key bytes, so its proofs must keep verifying. Seed
// [7; 32]; key and signature cross-checked with OpenSSL's Ed25519.
#[test]
fn a_relay_proof_from_pinned_key_bytes_still_verifies() {
    let message = relay_control_message(
        "https://broker.test",
        "challenge:1",
        "nonce-1",
        "POST /api/public/devices",
        "relay-1",
        "room-1",
        "tokenhash",
        "bodyhash",
    )
    .unwrap();
    let verify_key = "6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=";
    let signature =
        "0GxAeW78/8u3apvmQ6XxdOTtfe4YVd4iV0+iHJ+Zl/Lia90x2EqthMgKtaMv3UpqJSuf6Q0DiitFM9hEskzsBw==";
    verify_relay_control_signature(verify_key, &message, signature).unwrap();
    let mut tampered = message.clone();
    tampered[0] ^= 1;
    assert!(verify_relay_control_signature(verify_key, &tampered, signature).is_err());
}
