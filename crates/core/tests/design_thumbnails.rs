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

fn composite(version: u16, depth: u16, compression: u16, image: &[u8]) -> Vec<u8> {
    let mut file = b"8BPS".to_vec();
    file.extend(version.to_be_bytes());
    file.extend([0; 6]);
    file.extend(4_u16.to_be_bytes()); // RGB plus merged alpha
    file.extend(1_u32.to_be_bytes());
    file.extend(2_u32.to_be_bytes());
    file.extend(depth.to_be_bytes());
    file.extend(3_u16.to_be_bytes()); // RGB
    file.extend([0; 8]); // color data and image resources
    if version == 1 {
        file.extend(6_u32.to_be_bytes());
        file.extend(2_u32.to_be_bytes());
    } else {
        file.extend(10_u64.to_be_bytes());
        file.extend(2_u64.to_be_bytes());
    }
    file.extend((-1_i16).to_be_bytes()); // merged image uses transparency
    file.extend(compression.to_be_bytes());
    file.extend(image);
    file
}

#[test]
fn reads_psd_and_psb_composites_without_a_stored_thumbnail() {
    let pixels = [220, 24, 75, 255, 10, 35, 40, 96];
    let planar = [220, 10, 24, 35, 75, 40, 255, 96];
    let mut rle = Vec::new();
    for _ in 0..4 {
        rle.extend(3_u32.to_be_bytes());
    }
    for row in planar.as_chunks::<2>().0 {
        rle.push(1); // PackBits literal run with two samples
        rle.extend(row);
    }
    let mut zip = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    zip.write_all(&planar).unwrap();
    let zip = zip.finish().unwrap();
    let mut delta = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    for row in planar.as_chunks::<2>().0 {
        let start = u16::from(row[0]) << 8;
        let end = u16::from(row[1]) << 8;
        delta.write_all(&start.to_be_bytes()).unwrap();
        delta
            .write_all(&end.wrapping_sub(start).to_be_bytes())
            .unwrap();
    }
    let delta = delta.finish().unwrap();
    for file in [
        composite(1, 8, 0, &planar),
        composite(2, 8, 1, &rle),
        composite(1, 8, 2, &zip),
        composite(1, 16, 3, &delta),
    ] {
        assert!(decode_design_thumbnail(Cursor::new(&file), "psd", 2).is_none());
        let image = arke_core::thumbs::decode_psd_composite(Cursor::new(&file), 2).unwrap();
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(image.rgba, pixels);
        let small = arke_core::thumbs::decode_psd_composite(Cursor::new(&file), 1).unwrap();
        assert_eq!(small.rgba, pixels[4..]);
        let truncated = &file[..file.len() - 8];
        assert!(arke_core::thumbs::decode_psd_composite(Cursor::new(truncated), 2).is_none());
    }
}

#[test]
fn reads_the_tiff_preview_from_a_binary_eps() {
    let mut tiff = Cursor::new(Vec::new());
    RgbaImage::from_pixel(1, 1, Rgba(PIXEL))
        .write_to(&mut tiff, ImageFormat::Tiff)
        .unwrap();
    let tiff = tiff.into_inner();
    let mut eps = vec![0; 30];
    eps[..4].copy_from_slice(&[0xc5, 0xd0, 0xd3, 0xc6]);
    eps[20..24].copy_from_slice(&30_u32.to_le_bytes());
    eps[24..28].copy_from_slice(&(tiff.len() as u32).to_le_bytes());
    eps.extend(tiff);
    assert_eq!(
        decode_design_thumbnail(Cursor::new(eps), "eps", 96)
            .unwrap()
            .rgba,
        PIXEL
    );
}

#[test]
fn cdr_large_view_uses_the_thumbnail_if_the_page_is_blank() {
    let mut thumbnail = RgbaImage::from_pixel(2, 1, Rgba(PIXEL));
    thumbnail.put_pixel(1, 0, Rgba([255, 255, 255, 255]));
    for (alpha, page_has_artwork) in [(0, false), (255, false), (255, true)] {
        let mut page = RgbaImage::from_pixel(600, 400, Rgba([255, 255, 255, alpha]));
        if page_has_artwork {
            page.put_pixel(30, 40, Rgba(PIXEL));
        }
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (path, image) in [
            ("metadata/thumbnails/thumbnail.png", &thumbnail),
            ("previews/page1.png", &page),
        ] {
            let mut buffer = Cursor::new(Vec::new());
            image.write_to(&mut buffer, ImageFormat::Png).unwrap();
            zip.start_file(path, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(buffer.get_ref()).unwrap();
        }
        let file = zip.finish().unwrap().into_inner();
        let small = decode_design_thumbnail(Cursor::new(&file), "cdr", 96).unwrap();
        assert_eq!(small.rgba, thumbnail.as_raw().as_slice());

        let large = decode_design_thumbnail(Cursor::new(&file), "cdr", 3072).unwrap();
        assert_eq!(
            large.rgba,
            if page_has_artwork {
                page.as_raw()
            } else {
                thumbnail.as_raw()
            }
            .as_slice()
        );
    }
}

#[test]
fn cdr_preview_can_skip_embedded_images_below_the_quality_requirement() {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (path, width) in [
        ("previews/page1.png", 512),
        ("metadata/thumbnails/thumbnail.png", 1200),
    ] {
        let mut image = RgbaImage::from_pixel(width, width / 2, Rgba([255; 4]));
        image.put_pixel(0, 0, Rgba(PIXEL));
        let mut png = Cursor::new(Vec::new());
        image.write_to(&mut png, ImageFormat::Png).unwrap();
        zip.start_file(path, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(png.get_ref()).unwrap();
    }
    let file = zip.finish().unwrap().into_inner();
    let preview = arke_core::thumbs::decode_cdr_preview(Cursor::new(&file), 4096, |thumb| {
        thumb.width >= 1024 && thumb.has_visible_detail()
    })
    .unwrap();
    assert_eq!((preview.width, preview.height), (1200, 600));
    assert!(
        arke_core::thumbs::decode_cdr_preview(Cursor::new(&file), 4096, |thumb| thumb.width
            >= 2048)
        .is_none()
    );
}
