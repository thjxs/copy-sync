use std::io::{self, Cursor};

#[cfg(any(target_os = "macos", target_os = "windows"))]
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};
use tungstenite::Message;

use crate::config::{MAX_IMAGE_BYTES, MAX_IMAGE_PIXELS, MAX_TEXT_BYTES, MAX_TEXT_MESSAGE_BYTES};

pub const SUBPROTOCOL: &str = "copy-sync.v2";
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, PartialEq, Eq)]
pub enum ClipboardContent {
    Text(String),
    Image(Vec<u8>),
}

#[derive(Serialize, Deserialize)]
struct TextMessage<T> {
    text: T,
}

impl ClipboardContent {
    pub fn to_message(&self) -> io::Result<Message> {
        match self {
            Self::Text(text) if text.len() <= MAX_TEXT_BYTES => {
                serde_json::to_string(&TextMessage {
                    text: text.as_str(),
                })
                .map(Message::Text)
                .map_err(io::Error::other)
            }
            Self::Image(png) if png.len() <= MAX_IMAGE_BYTES && png.starts_with(PNG_SIGNATURE) => {
                Ok(Message::Binary(png.clone()))
            }
            _ => Err(invalid_data("unsupported or oversized clipboard content")),
        }
    }

    pub fn from_message(message: Message) -> io::Result<Self> {
        match message {
            Message::Text(json) if json.len() <= MAX_TEXT_MESSAGE_BYTES => {
                let message: TextMessage<String> = serde_json::from_str(&json)?;
                if message.text.len() > MAX_TEXT_BYTES {
                    return Err(invalid_data("clipboard text is too large"));
                }
                Ok(Self::Text(message.text))
            }
            Message::Binary(png) if png.len() <= MAX_IMAGE_BYTES => {
                validate_png(&png)?;
                Ok(Self::Image(png))
            }
            _ => Err(invalid_data("unsupported or oversized clipboard message")),
        }
    }
}

pub fn relayable(message: &Message) -> bool {
    match message {
        Message::Text(text) => text.len() <= MAX_TEXT_MESSAGE_BYTES,
        Message::Binary(png) => png.len() <= MAX_IMAGE_BYTES && png.starts_with(PNG_SIGNATURE),
        _ => false,
    }
}

fn validate_png(bytes: &[u8]) -> io::Result<()> {
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: MAX_IMAGE_BYTES,
        },
    );
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    let header = decoder.read_header_info().map_err(io::Error::other)?;
    check_image_dimensions(header.width, header.height)?;

    let mut reader = decoder.read_info().map_err(io::Error::other)?;
    while reader
        .next_interlaced_row()
        .map_err(io::Error::other)?
        .is_some()
    {}
    reader.finish().map_err(io::Error::other)
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn decode_image(bytes: &[u8], format: ImageFormat) -> io::Result<DynamicImage> {
    let reader = ImageReader::with_format(Cursor::new(bytes), format);
    let (width, height) = reader.into_dimensions().map_err(io::Error::other)?;
    check_image_dimensions(width, height)?;

    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(8 * MAX_IMAGE_PIXELS + MAX_IMAGE_BYTES as u64);
    reader.limits(limits);
    reader.decode().map_err(io::Error::other)
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn encode_png(image: DynamicImage) -> io::Result<ClipboardContent> {
    let mut output = Cursor::new(Vec::new());
    image
        .write_to(&mut output, ImageFormat::Png)
        .map_err(io::Error::other)?;
    let png = output.into_inner();
    if png.len() > MAX_IMAGE_BYTES {
        return Err(invalid_data("clipboard PNG is too large"));
    }
    Ok(ClipboardContent::Image(png))
}

pub fn check_image_dimensions(width: u32, height: u32) -> io::Result<()> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(invalid_data("clipboard image exceeds the pixel limit"));
    }
    Ok(())
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgba_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&rgba.repeat((width * height) as usize))
            .unwrap();
        bytes
    }

    #[test]
    fn each_png_message_is_independent() {
        let first = ClipboardContent::Image(rgba_png(3, 2, [200, 0, 10, 50]));
        let second = ClipboardContent::Image(rgba_png(2, 9, [0, 30, 190, 0]));
        let first_message = first.to_message().unwrap();
        let second_message = second.to_message().unwrap();

        assert_eq!(
            ClipboardContent::from_message(second_message).unwrap(),
            second
        );
        assert_eq!(
            ClipboardContent::from_message(first_message).unwrap(),
            first
        );
    }

    #[test]
    fn a_truncated_png_cannot_reach_the_clipboard() {
        let mut png = rgba_png(2, 3, [3, 25, 117, 100]);
        png.truncate(png.len() - 12);
        assert!(ClipboardContent::from_message(Message::Binary(png)).is_err());
    }
}
