//! Reads Photoshop's merged image while skipping the layer data.

use std::io::{Read, Seek, SeekFrom};

use flate2::read::ZlibDecoder;

use super::{Thumbnail, read};

const MAX_SIDE: usize = 30_000;
const MAX_CHANNEL_BYTES: usize = 384 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Color {
    Gray,
    Rgb,
    Cmyk,
}

impl Color {
    const fn channels(self) -> usize {
        match self {
            Self::Gray => 1,
            Self::Rgb => 3,
            Self::Cmyk => 4,
        }
    }

    fn set(self, pixel: &mut [u8; 4], channel: usize, value: u8) {
        match (self, channel) {
            (Self::Gray, 0) => pixel[..3].fill(value),
            (Self::Cmyk, 3) => {
                // PSD stores CMYK samples inverted (255 means no ink).
                for component in &mut pixel[..3] {
                    *component = ((u16::from(*component) * u16::from(value) + 127) / 255) as u8;
                }
            }
            _ if channel == self.channels() => pixel[3] = value,
            _ => pixel[channel] = value,
        }
    }
}

/// A PSD composite is planar, so only one source row and the fitted output have to stay in RAM.
struct Composite {
    width: usize,
    height: usize,
    bytes: usize,
    channels: usize,
    color: Color,
    alpha: bool,
    version: u16,
}

impl Composite {
    fn open(file: &mut (impl Read + Seek)) -> Option<Self> {
        file.rewind().ok()?;
        let header = read::<26>(file)?;
        let version = u16::from_be_bytes(header[4..6].try_into().ok()?);
        if &header[..4] != b"8BPS" || !matches!(version, 1 | 2) {
            return None;
        }
        let channels = usize::from(u16::from_be_bytes(header[12..14].try_into().ok()?));
        let height = u32::from_be_bytes(header[14..18].try_into().ok()?) as usize;
        let width = u32::from_be_bytes(header[18..22].try_into().ok()?) as usize;
        let bytes = match u16::from_be_bytes(header[22..24].try_into().ok()?) {
            8 => 1,
            16 => 2,
            _ => return None,
        };
        let color = match u16::from_be_bytes(header[24..26].try_into().ok()?) {
            1 => Color::Gray,
            3 => Color::Rgb,
            4 => Color::Cmyk,
            _ => return None,
        };
        if !(1..=MAX_SIDE).contains(&width)
            || !(1..=MAX_SIDE).contains(&height)
            || !(color.channels()..=56).contains(&channels)
            || width
                .checked_mul(height)?
                .checked_mul(bytes * channels.min(5))?
                > MAX_CHANNEL_BYTES
        {
            return None;
        }
        // Color mode data and image resources are both length-prefixed, even in PSB.
        for _ in 0..2 {
            let len = i64::from(u32::from_be_bytes(read(file)?));
            file.seek(SeekFrom::Current(len)).ok()?;
        }
        let size = section_len(file, version)?;
        let start = file.stream_position().ok()?;
        let mut alpha = channels > color.channels() && size == 0;
        if channels > color.channels() && size >= if version == 1 { 6 } else { 10 } {
            let layer_data = section_len(file, version)?;
            let length_size = if version == 1 { 4 } else { 8 };
            if layer_data >= 2 && layer_data <= size - length_size {
                alpha = i16::from_be_bytes(read(file)?) < 0;
            }
        }
        file.seek(SeekFrom::Start(start.checked_add(size)?)).ok()?;
        Some(Self {
            width,
            height,
            bytes,
            channels,
            color,
            alpha,
            version,
        })
    }

    fn decode(self, mut file: impl Read, max_side: u32) -> Option<Thumbnail> {
        let max_side = max_side.clamp(1, 4096) as usize;
        let longest = self.width.max(self.height);
        let width = (self.width * max_side.min(longest) / longest).max(1);
        let height = (self.height * max_side.min(longest) / longest).max(1);
        let compression = u16::from_be_bytes(read(&mut file)?);
        let mut rows = Vec::new();
        if compression == 1 {
            rows.try_reserve_exact(self.channels * self.height).ok()?;
            for _ in 0..self.channels * self.height {
                let len = if self.version == 1 {
                    u32::from(u16::from_be_bytes(read(&mut file)?))
                } else {
                    u32::from_be_bytes(read(&mut file)?)
                };
                rows.push(len);
            }
        }

        let mut zipped;
        let input: &mut dyn Read = match compression {
            0 | 1 => &mut file,
            2 | 3 => {
                zipped = ZlibDecoder::new(file);
                &mut zipped
            }
            _ => return None,
        };
        let mut pixels = vec![255_u8; width * height * 4];
        let mut line = vec![0_u8; self.width * self.bytes];
        let mut packed = Vec::new();
        for channel in 0..self.color.channels() + usize::from(self.alpha) {
            let mut out_y = 0;
            for y in 0..self.height {
                if compression == 1 {
                    let len = rows[channel * self.height + y] as usize;
                    if len > line.len() * 2 + 1024 {
                        return None;
                    }
                    packed.resize(len, 0);
                    input.read_exact(&mut packed).ok()?;
                    unpack_bits(&packed, &mut line)?;
                } else {
                    input.read_exact(&mut line).ok()?;
                    if compression == 3 {
                        undo_prediction(&mut line, self.bytes);
                    }
                }
                if out_y < height && sample(out_y, height, self.height) == y {
                    let row = &mut pixels[out_y * width * 4..(out_y + 1) * width * 4];
                    for (out_x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let value = line[sample(out_x, width, self.width) * self.bytes];
                        self.color.set(pixel, channel, value);
                    }
                    out_y += 1;
                }
            }
        }
        Some(Thumbnail {
            width: width as u32,
            height: height as u32,
            rgba: pixels,
        })
    }
}

/// The source pixel nearest the center of each output pixel.
const fn sample(at: usize, output: usize, source: usize) -> usize {
    (2 * at + 1) * source / (2 * output)
}

fn section_len(file: &mut impl Read, version: u16) -> Option<u64> {
    if version == 1 {
        Some(u64::from(u32::from_be_bytes(read(file)?)))
    } else {
        Some(u64::from_be_bytes(read(file)?))
    }
}

fn unpack_bits(mut source: &[u8], mut row: &mut [u8]) -> Option<()> {
    while !row.is_empty() {
        let (marker, rest) = source.split_first()?;
        source = rest;
        match *marker {
            0..=127 => {
                let count = usize::from(*marker) + 1;
                let (head, tail) = row.split_at_mut_checked(count)?;
                head.copy_from_slice(source.get(..count)?);
                row = tail;
                source = source.get(count..)?;
            }
            128 => {}
            repeat => {
                let count = 257 - usize::from(repeat);
                let (head, tail) = row.split_at_mut_checked(count)?;
                let (value, rest) = source.split_first()?;
                head.fill(*value);
                row = tail;
                source = rest;
            }
        }
    }
    Some(())
}

fn undo_prediction(row: &mut [u8], bytes: usize) {
    if bytes == 1 {
        let mut previous = 0_u8;
        for value in row {
            previous = previous.wrapping_add(*value);
            *value = previous;
        }
    } else {
        let mut previous = 0_u16;
        for value in row.as_chunks_mut::<2>().0 {
            previous = previous.wrapping_add(u16::from_be_bytes(*value));
            *value = previous.to_be_bytes();
        }
    }
}

/// Decodes a stored RGB, grayscale or CMYK composite, if Photoshop saved one.
pub fn decode_psd_composite(mut file: impl Read + Seek, max_side: u32) -> Option<Thumbnail> {
    let header = Composite::open(&mut file)?;
    header.decode(file, max_side)
}
