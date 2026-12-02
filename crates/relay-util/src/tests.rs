use super::*;

// Persisted ids and file names are built from this; the encoding must not move.
#[test]
fn sha256_hex_is_lowercase_hex() {
    assert_eq!(
        sha256_hex("abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(sha256_hex(b"abc"), sha256_hex("abc"));
}

#[test]
fn trims_and_drops_empty_values() {
    assert_eq!(
        trimmed_option_string(Some("  hello  ".to_string())).as_deref(),
        Some("hello")
    );
    assert_eq!(trimmed_option_string(Some("   ".to_string())), None);
    assert_eq!(
        trimmed_string("  world  ".to_string()).as_deref(),
        Some("world")
    );
}
