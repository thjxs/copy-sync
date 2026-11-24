use std::{borrow::Cow, io};

use arboard::{Clipboard, Error, ImageData};
use image::{DynamicImage, ImageFormat, RgbaImage};
use tokio::sync::{oneshot, watch};
use winapi::um::winuser::GetClipboardSequenceNumber;

use crate::protocol::{check_image_dimensions, decode_image, encode_png};

use super::{polling, polling::NativeClipboard, Change, ClipboardContent};

pub(super) use polling::Sender;

struct WindowsClipboard(Clipboard);

pub(super) fn start(
    updates: watch::Sender<Change>,
    ready: oneshot::Sender<io::Result<()>>,
) -> io::Result<Sender> {
    polling::start(
        || {
            Clipboard::new()
                .map(WindowsClipboard)
                .map_err(io::Error::other)
        },
        updates,
        ready,
    )
}

impl NativeClipboard for WindowsClipboard {
    fn change_count(&self) -> u64 {
        u64::from(unsafe { GetClipboardSequenceNumber() })
    }

    fn read(&mut self) -> io::Result<Option<ClipboardContent>> {
        match self.0.get_image() {
            Ok(image) => {
                let width = u32::try_from(image.width).map_err(io::Error::other)?;
                let height = u32::try_from(image.height).map_err(io::Error::other)?;
                check_image_dimensions(width, height)?;
                let rgba = RgbaImage::from_raw(width, height, image.bytes.into_owned())
                    .ok_or_else(|| io::Error::other("invalid clipboard image"))?;
                encode_png(DynamicImage::ImageRgba8(rgba)).map(Some)
            }
            Err(Error::ContentNotAvailable) => match self.0.get_text() {
                Ok(text) => Ok(Some(ClipboardContent::Text(text))),
                Err(Error::ContentNotAvailable) => Ok(None),
                Err(error) => Err(io::Error::other(error)),
            },
            Err(error) => Err(io::Error::other(error)),
        }
    }

    fn write(
        &mut self,
        content: &ClipboardContent,
        expected_count: u64,
    ) -> io::Result<Option<u64>> {
        match content {
            ClipboardContent::Text(text) => {
                if expected_count != self.change_count() {
                    return Ok(None);
                }
                self.0.set_text(text).map_err(io::Error::other)?;
            }
            ClipboardContent::Image(png) => {
                let image = decode_image(png, ImageFormat::Png)?.into_rgba8();
                let image = ImageData {
                    width: image.width() as usize,
                    height: image.height() as usize,
                    bytes: Cow::Owned(image.into_raw()),
                };
                if expected_count != self.change_count() {
                    return Ok(None);
                }
                self.0.set_image(image).map_err(io::Error::other)?;
            }
        }
        Ok(Some(self.change_count()))
    }
}
