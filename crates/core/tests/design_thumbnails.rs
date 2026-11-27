//! Verify stored previews without loading the source design.

#![allow(
    clippy::unwrap_used,
    reason = "test fixtures must produce valid previews"
)]

use arke_core::thumbs::decode_design_thumbnail;
use image::{ImageFormat, Rgba, RgbaImage};
use std::io::{Cursor, Write as _};

const PIXEL: [u8; 4] = [220, 24, 75, 255];

fn bitmap() -> Vec<u8> {
    let mut output = Cursor::new(Vec::new());
    RgbaImage::from_pixel(1, 1, Rgba(PIXEL))
        .write_to(&mut output, ImageFormat::Bmp)
        .unwrap();
    output.into_inner()
}

fn psd(resource_id: u16, format: u32, image: &[u8]) -> Vec<u8> {
    let size = 28 + u32::try_from(image.len()).unwrap();
    let mut data = Vec::from(*b"8BPS\0\x01");
    data.resize(30, 0);
    data.extend((12 + size.next_multiple_of(2)).to_be_bytes());
    data.extend(b"8BIM");
    data.extend(resource_id.to_be_bytes());
    data.extend([0, 0]); // empty Pascal name plus padding
    data.extend(size.to_be_bytes());
    for field in [format, 1, 1, 4, 4, size - 28] {
        data.extend(field.to_be_bytes());
    }
    data.extend([0, 24, 0, 1]);
    data.extend(image);
    data.resize(data.len().next_multiple_of(2), 0);
    data
}

#[test]
fn psd_uses_stored_preview_without_layers() {
    let raw = [PIXEL[0], PIXEL[1], PIXEL[2], 0];
    let data = psd(1036, 0, &raw);
    assert_eq!(
        decode_design_thumbnail(Cursor::new(&data), "psd", 96)
            .unwrap()
            .rgba,
        PIXEL
    );
    assert!(decode_design_thumbnail(Cursor::new(&data[..data.len() - 1]), "psd", 96).is_none());
    let old = decode_design_thumbnail(Cursor::new(psd(1033, 0, &raw)), "psd", 96).unwrap();
    assert_eq!(old.rgba, [PIXEL[2], PIXEL[1], PIXEL[0], 255]);
}

#[test]
fn psd_reads_a_photoshop_jpeg_preview() {
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95)
        .encode(&PIXEL[..3], 1, 1, image::ExtendedColorType::Rgb8)
        .unwrap();
    let file = psd(1036, 1, &jpeg);
    let thumbnail = decode_design_thumbnail(Cursor::new(file), "psd", 96).unwrap();
    assert_eq!((thumbnail.width, thumbnail.height), (1, 1));
    for (actual, expected) in thumbnail.rgba.iter().zip(PIXEL) {
        assert!(actual.abs_diff(expected) < 5);
    }
}

#[test]
fn cdr_uses_the_embedded_bitmap_in_a_package() {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    writer
        .start_file(
            "metadata/thumbnails/thumbnail.bmp",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
    writer.write_all(&bitmap()).unwrap();
    let file = writer.finish().unwrap();
    let decoded = decode_design_thumbnail(file, "cdr", 96).unwrap();
    assert_eq!(decoded.rgba, PIXEL);
}

#[test]
fn cdr_reads_an_older_riff_preview() {
    let bmp = bitmap();
    let len = 4 + bmp.len() - 14;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend(((12 + len.next_multiple_of(2)) as u32).to_le_bytes());
    bytes.extend(b"CDR9DISP");
    bytes.extend((len as u32).to_le_bytes());
    bytes.extend(8_u32.to_le_bytes());
    bytes.extend(&bmp[14..]);
    bytes.resize(bytes.len().next_multiple_of(2), 0);
    let decoded = decode_design_thumbnail(Cursor::new(bytes), "cdr", 96).unwrap();
    assert_eq!(decoded.rgba, PIXEL);
}
