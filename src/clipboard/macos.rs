use std::io::{self, Cursor};

use image::ImageFormat;
use objc2::{
    rc::{autoreleasepool, Retained},
    runtime::ProtocolObject,
};
use objc2_app_kit::{
    NSPasteboard, NSPasteboardItem, NSPasteboardTypePNG, NSPasteboardTypeString,
    NSPasteboardTypeTIFF, NSPasteboardWriting,
};
use objc2_foundation::{NSArray, NSData, NSString, NSUTF8StringEncoding};
use tokio::sync::{oneshot, watch};

use crate::{
    config::{MAX_IMAGE_BYTES, MAX_IMAGE_PIXELS, MAX_TEXT_BYTES},
    protocol::{decode_image, encode_png},
};

use super::{polling, polling::NativeClipboard, Change, ClipboardContent};

pub(super) use polling::Sender;

struct MacClipboard(Retained<NSPasteboard>);

pub(super) fn start(
    updates: watch::Sender<Change>,
    ready: oneshot::Sender<io::Result<()>>,
) -> io::Result<Sender> {
    polling::start(
        || {
            Ok(autoreleasepool(|_| {
                MacClipboard(NSPasteboard::generalPasteboard())
            }))
        },
        updates,
        ready,
    )
}

impl NativeClipboard for MacClipboard {
    fn change_count(&self) -> u64 {
        autoreleasepool(|_| self.0.changeCount() as u64)
    }

    fn read(&mut self) -> io::Result<Option<ClipboardContent>> {
        autoreleasepool(|_| {
            if let Some(png) = self.0.dataForType(unsafe { NSPasteboardTypePNG }) {
                if png.len() <= MAX_IMAGE_BYTES {
                    return Ok(Some(ClipboardContent::Image(png.to_vec())));
                }
                return Err(io::Error::other("clipboard PNG is too large"));
            }
            if let Some(tiff) = self.0.dataForType(unsafe { NSPasteboardTypeTIFF }) {
                if tiff.len() as u64 > 8 * MAX_IMAGE_PIXELS + MAX_IMAGE_BYTES as u64 {
                    return Err(io::Error::other("clipboard TIFF is too large"));
                }
                let image = decode_image(&tiff.to_vec(), ImageFormat::Tiff)?;
                return encode_png(image).map(Some);
            }
            if let Some(text) = self.0.stringForType(unsafe { NSPasteboardTypeString }) {
                if text.lengthOfBytesUsingEncoding(NSUTF8StringEncoding) > MAX_TEXT_BYTES {
                    return Err(io::Error::other("clipboard text is too large"));
                }
                return Ok(Some(ClipboardContent::Text(text.to_string())));
            }
            Ok(None)
        })
    }

    fn write(
        &mut self,
        content: &ClipboardContent,
        expected_count: u64,
    ) -> io::Result<Option<u64>> {
        autoreleasepool(|_| {
            let item = NSPasteboardItem::new();
            let prepared = match content {
                ClipboardContent::Text(text) => item
                    .setString_forType(&NSString::from_str(text), unsafe {
                        NSPasteboardTypeString
                    }),
                ClipboardContent::Image(png) => {
                    let image = decode_image(png, ImageFormat::Png)?;
                    let mut tiff = Cursor::new(Vec::new());
                    image
                        .write_to(&mut tiff, ImageFormat::Tiff)
                        .map_err(io::Error::other)?;
                    item.setData_forType(&NSData::with_bytes(png), unsafe { NSPasteboardTypePNG })
                        && item.setData_forType(&NSData::with_bytes(tiff.get_ref()), unsafe {
                            NSPasteboardTypeTIFF
                        })
                }
            };
            if !prepared {
                return Err(io::Error::other("could not prepare pasteboard item"));
            }
            let object: &ProtocolObject<dyn NSPasteboardWriting> = ProtocolObject::from_ref(&*item);
            let objects = NSArray::from_slice(&[object]);
            if self.0.changeCount() as u64 != expected_count {
                return Ok(None);
            }
            self.0.clearContents();
            if !self.0.writeObjects(&objects) {
                return Err(io::Error::other("pasteboard rejected the item"));
            }
            Ok(Some(self.0.changeCount() as u64))
        })
    }
}
