//! User-supplied image validation: media-type sniffing by magic bytes
//! (never by file extension or a client-declared type alone), size and
//! count caps. Shared by the chat API and the CLI so both entry points
//! enforce the same rules before an image reaches the model.

use base64::Engine;

/// Most images one user turn may carry.
pub const MAX_IMAGES: usize = 4;
/// Largest decoded image, in bytes.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// The media type an image's magic bytes declare, or `None` when the
/// bytes are not a PNG, JPEG, GIF, or WebP image.
pub fn sniff_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Validate one base64 image against its declared media type: it must
/// decode, fit the size cap, and its magic bytes must match the
/// declared type.
pub fn validate_image(data_b64: &str, declared: &str) -> Result<(), String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_b64)
        .map_err(|_| "image data is not valid base64".to_string())?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image is {} bytes, over the {MAX_IMAGE_BYTES}-byte limit",
            bytes.len()
        ));
    }
    match sniff_media_type(&bytes) {
        Some(actual) if actual == declared => Ok(()),
        Some(actual) => Err(format!(
            "image bytes are {actual}, not the declared {declared}"
        )),
        None => Err("image bytes are not a PNG, JPEG, GIF, or WebP image".to_string()),
    }
}

/// Decode standard base64, the encoding used for image data in turns
/// and fixtures. Returns `None` when the text is not valid base64.
pub fn decode_base64(data: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD.decode(data).ok()
}

/// Encode raw image bytes for a turn: sniff the type, enforce the size
/// cap, base64-encode. Returns `(base64, media_type)`.
pub fn encode_image(bytes: &[u8]) -> Result<(String, &'static str), String> {
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image is {} bytes, over the {MAX_IMAGE_BYTES}-byte limit",
            bytes.len()
        ));
    }
    let media_type = sniff_media_type(bytes)
        .ok_or_else(|| "image bytes are not a PNG, JPEG, GIF, or WebP image".to_string())?;
    Ok((
        base64::engine::general_purpose::STANDARD.encode(bytes),
        media_type,
    ))
}

#[cfg(test)]
#[path = "../tests/unit/image.rs"]
mod tests;
