//! Small, embedded previews in Photoshop and CorelDRAW documents.

mod psd;
pub use psd::decode_psd_composite;

use std::io::{Cursor, Read, Seek, SeekFrom};

use image::{DynamicImage, ImageDecoder, ImageReader, RgbImage};

use super::{Thumbnail, decode_thumbnail, fit};

const MAX_PREVIEW: u64 = 8 * 1024 * 1024;
const MAX_BLOCKS: usize = 4096;
const MAX_SIDE: u32 = 4096;

/// Reads a stored preview without decoding document layers or vector artwork.
pub fn decode_design_thumbnail(
    mut file: impl Read + Seek,
    extension: &str,
    max_side: u32,
) -> Option<Thumbnail> {
    file.rewind().ok()?;
    match extension {
        "psd" | "psb" => psd_preview(&mut file, max_side),
        "cdr" => decode_cdr_preview(file, max_side, |_| true),
        "eps" | "ps" | "ai" => eps_preview(file, max_side),
        _ => None,
    }
}

/// Reads a CDR preview that meets the caller's image requirements. Rejected images do not
/// prevent another embedded image from being considered.
pub fn decode_cdr_preview(
    mut file: impl Read + Seek,
    max_side: u32,
    accept: impl Fn(&Thumbnail) -> bool,
) -> Option<Thumbnail> {
    file.rewind().ok()?;
    let magic = read::<4>(&mut file)?;
    file.rewind().ok()?;
    match &magic {
        b"PK\x03\x04" => cdr_package(file, max_side, accept),
        b"RIFF" => cdr_riff(file, max_side).filter(accept),
        _ => None,
    }
}

fn eps_preview(mut file: impl Read + Seek, max_side: u32) -> Option<Thumbnail> {
    let header = read::<30>(&mut file)?;
    // DOS EPS may contain a TIFF preview separate from its PostScript stream.
    if header[..4] != [0xc5, 0xd0, 0xd3, 0xc6] {
        return None;
    }
    let offset = u64::from(u32::from_le_bytes(header[20..24].try_into().ok()?));
    let size = u64::from(u32::from_le_bytes(header[24..28].try_into().ok()?));
    if offset < 30 || !(1..=MAX_PREVIEW).contains(&size) {
        return None;
    }
    seek(&mut file, offset)?;
    let mut data = vec![0; size as usize];
    file.read_exact(&mut data).ok()?;
    decode_preview(&data, max_side)
}

fn read<const N: usize>(file: &mut impl Read) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn seek(file: &mut impl Seek, offset: u64) -> Option<()> {
    file.seek(SeekFrom::Start(offset)).ok().map(|_| ())
}

fn psd_preview(file: &mut (impl Read + Seek), max_side: u32) -> Option<Thumbnail> {
    let file_end = file.seek(SeekFrom::End(0)).ok()?;
    seek(file, 0)?;
    let header = read::<26>(file)?;
    if &header[..4] != b"8BPS" || !matches!(&header[4..6], [0, 1 | 2]) {
        return None;
    }
    let color_data = u64::from(u32::from_be_bytes(read(file)?));
    seek(file, 30 + color_data)?;
    let length = u64::from(u32::from_be_bytes(read(file)?));
    let mut at = 34 + color_data;
    let end = at + length;
    // A truncated resource section cannot contain a complete resource.
    if end > file_end {
        return None;
    }
    for _ in 0..MAX_BLOCKS {
        if at + 12 > end {
            break;
        }
        seek(file, at)?;
        if read::<4>(file)? != *b"8BIM" {
            return None;
        }
        let id = u16::from_be_bytes(read(file)?);
        let name = u64::from(read::<1>(file)?[0]) + 1;
        let size_at = at + 6 + name.next_multiple_of(2);
        if size_at + 4 > end {
            return None;
        }
        seek(file, size_at)?;
        let size = u64::from(u32::from_be_bytes(read(file)?));
        let data = size_at + 4;
        if data + size > end {
            return None;
        }
        if matches!(id, 1033 | 1036)
            && (28..=MAX_PREVIEW).contains(&size)
            && let Some(thumb) = psd_resource(file, size, id == 1033, max_side)
        {
            return Some(thumb);
        }
        at = data + size.next_multiple_of(2);
    }
    None
}

fn psd_resource(file: &mut impl Read, size: u64, bgr: bool, max_side: u32) -> Option<Thumbnail> {
    let format = u32::from_be_bytes(read(file)?);
    let width = u32::from_be_bytes(read(file)?);
    let height = u32::from_be_bytes(read(file)?);
    let row = u32::from_be_bytes(read(file)?);
    let _total = read::<4>(file)?;
    let compressed = u64::from(u32::from_be_bytes(read(file)?));
    let bits = u16::from_be_bytes(read(file)?);
    let planes = u16::from_be_bytes(read(file)?);
    if compressed > size - 28
        || !(1..=MAX_SIDE).contains(&width)
        || !(1..=MAX_SIDE).contains(&height)
        || bits != 24
        || planes != 1
    {
        return None;
    }
    let mut data = vec![0; usize::try_from(compressed).ok()?];
    file.read_exact(&mut data).ok()?;
    if format == 1 && data.starts_with(&[0xff, 0xd8]) {
        let mut thumb = decode_preview(&data, max_side)?;
        if bgr {
            for pixel in thumb.rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        return Some(thumb);
    }
    if format != 0
        || row < width.checked_mul(3)?
        || u64::from(row) * u64::from(height) != compressed
    {
        return None;
    }
    let width_bytes = width as usize * 3;
    let mut rgb = Vec::with_capacity(width_bytes * height as usize);
    for line in data.chunks_exact(row as usize) {
        rgb.extend_from_slice(&line[..width_bytes]);
    }
    if bgr {
        for pixel in rgb.as_chunks_mut::<3>().0 {
            pixel.swap(0, 2);
        }
    }
    let small = fit(
        DynamicImage::ImageRgb8(RgbImage::from_raw(width, height, rgb)?),
        max_side,
    )
    .into_rgba8();
    Some(Thumbnail {
        width: small.width(),
        height: small.height(),
        rgba: small.into_raw(),
    })
}

fn cdr_package(
    file: impl Read + Seek,
    max_side: u32,
    accept: impl Fn(&Thumbnail) -> bool,
) -> Option<Thumbnail> {
    let mut zip = zip::ZipArchive::new(file).ok()?;
    if zip.len() > MAX_BLOCKS {
        return None;
    }
    let mut paths = [
        "metadata/thumbnails/thumbnail.bmp",
        "metadata/thumbnails/thumbnail.png",
        "previews/thumbnail.png",
        "previews/page1.png",
    ];
    if max_side > 512 {
        // Prefer the larger page image when CorelDRAW stored a usable one.
        paths.rotate_right(1);
    }
    let mut decode = |name| {
        let part = zip.by_name(name).ok()?;
        if part.size() > MAX_PREVIEW {
            return None;
        }
        let mut data = Vec::new();
        part.take(MAX_PREVIEW + 1).read_to_end(&mut data).ok()?;
        if data.len() as u64 > MAX_PREVIEW {
            return None;
        }
        decode_preview(&data, max_side)
            .filter(Thumbnail::has_visible_pixels)
            .filter(&accept)
    };
    // An empty but opaque first page can hide a usable thumbnail.
    let mut solid = None;
    for path in paths {
        if let Some(thumb) = decode(path) {
            if thumb.has_visible_detail() {
                return Some(thumb);
            }
            solid.get_or_insert(thumb);
        }
    }
    solid
}

impl Thumbnail {
    /// Whether any pixel can be displayed, ignoring RGB values hidden behind zero alpha.
    pub fn has_visible_pixels(&self) -> bool {
        self.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != 0)
    }

    /// Whether the image contains more than one visible color or opacity.
    pub fn has_visible_detail(&self) -> bool {
        let Some((first, pixels)) = self.rgba.as_chunks::<4>().0.split_first() else {
            return false;
        };
        pixels
            .iter()
            .any(|pixel| pixel[3] != first[3] || (pixel[3] != 0 && pixel[..3] != first[..3]))
    }
}

fn decode_preview(data: &[u8], max_side: u32) -> Option<Thumbnail> {
    let (width, height) = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    if width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    decode_thumbnail(data, max_side).ok()
}

fn cdr_riff(mut file: impl Read + Seek, max_side: u32) -> Option<Thumbnail> {
    let header = read::<12>(&mut file)?;
    if !header[8..].starts_with(b"CDR") {
        return None;
    }
    let end = (8 + u64::from(u32::from_le_bytes(header[4..8].try_into().ok()?)))
        .min(file.seek(SeekFrom::End(0)).ok()?);
    let mut at = 12;
    for _ in 0..MAX_BLOCKS {
        if at + 8 > end {
            break;
        }
        seek(&mut file, at)?;
        let tag = read::<4>(&mut file)?;
        let len = u64::from(u32::from_le_bytes(read(&mut file)?));
        if at + 8 + len > end {
            return None;
        }
        if tag == *b"DISP" && (44..=MAX_PREVIEW).contains(&len) {
            // CF_DIB: the Windows clipboard format ID precedes the bitmap info header.
            let format = u32::from_le_bytes(read(&mut file)?);
            if format == 8 {
                let mut dib = vec![0; usize::try_from(len - 4).ok()?];
                file.read_exact(&mut dib).ok()?;
                return decode_dib(dib, max_side);
            }
        }
        at += 8 + len.next_multiple_of(2);
    }
    None
}

fn decode_dib(dib: Vec<u8>, max_side: u32) -> Option<Thumbnail> {
    let header = u32::from_le_bytes(dib.get(..4)?.try_into().ok()?);
    if matches!(header, 108 | 124) && dib.get(16..20)? == 3_u32.to_le_bytes() {
        // The V4 and V5 bitfields are already part of the header. Supply a BMP file header with
        // the exact pixel offset so the decoder does not count those fields a second time.
        let colors = u32::from_le_bytes(dib.get(32..36)?.try_into().ok()?);
        let offset = 14_u32
            .checked_add(header)?
            .checked_add(colors.checked_mul(4)?)?;
        if offset as usize >= 14 + dib.len() {
            return None;
        }
        let mut bmp = Vec::with_capacity(14 + dib.len());
        bmp.extend(b"BM");
        bmp.extend(((14 + dib.len()) as u32).to_le_bytes());
        bmp.extend([0; 4]);
        bmp.extend(offset.to_le_bytes());
        bmp.extend(dib);
        return decode_preview(&bmp, max_side);
    }
    let decoder = image::codecs::bmp::BmpDecoder::new_without_file_header(Cursor::new(dib)).ok()?;
    let (width, height) = decoder.dimensions();
    if width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    let thumb = fit(DynamicImage::from_decoder(decoder).ok()?, max_side).into_rgba8();
    Some(Thumbnail {
        width: thumb.width(),
        height: thumb.height(),
        rgba: thumb.into_raw(),
    })
}
