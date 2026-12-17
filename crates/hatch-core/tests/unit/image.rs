use super::*;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0rest";
const GIF: &[u8] = b"GIF89a rest";
const WEBP: &[u8] = b"RIFF\x04\x00\x00\x00WEBPrest";

#[test]
fn sniff_recognizes_the_four_formats() {
    assert_eq!(sniff_media_type(PNG), Some("image/png"));
    assert_eq!(sniff_media_type(JPEG), Some("image/jpeg"));
    assert_eq!(sniff_media_type(GIF), Some("image/gif"));
    assert_eq!(sniff_media_type(WEBP), Some("image/webp"));
    assert_eq!(sniff_media_type(b"plain text"), None);
    assert_eq!(sniff_media_type(b""), None);
}

#[test]
fn validate_accepts_matching_and_rejects_the_rest() {
    let (b64, mt) = encode_image(PNG).unwrap();
    assert_eq!(mt, "image/png");
    validate_image(&b64, "image/png").unwrap();
    assert!(validate_image(&b64, "image/jpeg").is_err());
    assert!(validate_image("not-base64!", "image/png").is_err());
    let text = base64::engine::general_purpose::STANDARD.encode(b"hello");
    assert!(validate_image(&text, "image/png").is_err());
}

#[test]
fn oversize_is_rejected_before_encoding() {
    let big = vec![0u8; MAX_IMAGE_BYTES + 1];
    assert!(encode_image(&big).is_err());
}
