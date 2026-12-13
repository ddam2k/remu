use crate::machine::video::Frame;
use anyhow::{Result, ensure};

const TILE: usize = 64;
const MAX_TILES: usize = 570; // ceil(1920/64) * ceil(1200/64)
const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

#[derive(Clone)]
pub(super) struct Manifest {
    width: u16,
    height: u16,
    hashes: Vec<u64>,
}

impl Manifest {
    pub(super) fn initial() -> Self {
        Self {
            width: 0,
            height: 0,
            hashes: Vec::new(),
        }
    }
}

pub(super) fn parse_request(data: &[u8]) -> Result<Manifest> {
    ensure!(
        data.len() >= 10 && &data[..4] == b"RDR1",
        "invalid screen delta request"
    );
    let width = u16::from_be_bytes([data[4], data[5]]);
    let height = u16::from_be_bytes([data[6], data[7]]);
    let count = u16::from_be_bytes([data[8], data[9]]) as usize;
    ensure!(
        count <= MAX_TILES && data.len() == 10 + count * 8,
        "invalid screen delta manifest"
    );
    if width == 0 || height == 0 {
        ensure!(
            width == 0 && height == 0 && count == 0,
            "invalid initial screen delta request"
        );
    } else {
        ensure!(
            (64..=1920).contains(&width) && (64..=1200).contains(&height),
            "invalid screen dimensions"
        );
        let expected = (usize::from(width).div_ceil(TILE)) * (usize::from(height).div_ceil(TILE));
        ensure!(count == expected, "invalid screen delta tile count");
    }
    let hashes = data[10..]
        .chunks_exact(8)
        .map(|part| u64::from_be_bytes(part.try_into().unwrap()))
        .collect();
    Ok(Manifest {
        width,
        height,
        hashes,
    })
}

fn png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    Ok(bytes)
}

fn tile_hashes(frame: &Frame) -> Vec<u64> {
    let width = frame.width as usize;
    let height = frame.height as usize;
    let mut hashes = Vec::with_capacity(width.div_ceil(TILE) * height.div_ceil(TILE));
    for y in (0..height).step_by(TILE) {
        for x in (0..width).step_by(TILE) {
            let mut hash = FNV_OFFSET;
            for row in y..(y + TILE).min(height) {
                for &byte in
                    &frame.rgba[(row * width + x) * 4..(row * width + (x + TILE).min(width)) * 4]
                {
                    hash = (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME);
                }
            }
            hashes.push(hash);
        }
    }
    hashes
}

fn full_packet(frame: &Frame) -> Result<Vec<u8>> {
    let mut packet = Vec::with_capacity(9 + frame.rgba.len() / 4);
    packet.extend_from_slice(b"RSD1");
    packet.push(0);
    packet.extend_from_slice(&(frame.width as u16).to_be_bytes());
    packet.extend_from_slice(&(frame.height as u16).to_be_bytes());
    packet.extend_from_slice(&png(frame.width, frame.height, &frame.rgba)?);
    Ok(packet)
}

pub(super) fn render(frame: &Frame, previous: &Manifest) -> Result<Option<Vec<u8>>> {
    let Some((manifest, packet)) = render_packet(frame, previous)? else {
        return Ok(None);
    };
    let mut response = Vec::with_capacity(10 + manifest.hashes.len() * 8 + packet.len());
    response.extend_from_slice(b"RDM1");
    response.extend_from_slice(&manifest.width.to_be_bytes());
    response.extend_from_slice(&manifest.height.to_be_bytes());
    response.extend_from_slice(&(manifest.hashes.len() as u16).to_be_bytes());
    for hash in manifest.hashes {
        response.extend_from_slice(&hash.to_be_bytes());
    }
    response.extend_from_slice(&packet);
    Ok(Some(response))
}

pub(super) fn render_packet(
    frame: &Frame,
    previous: &Manifest,
) -> Result<Option<(Manifest, Vec<u8>)>> {
    let width = frame.width as usize;
    let height = frame.height as usize;
    ensure!(
        (64..=1920).contains(&width) && (64..=1200).contains(&height),
        "invalid frame dimensions"
    );
    ensure!(
        frame.rgba.len() == width * height * 4,
        "invalid frame buffer"
    );
    let hashes = tile_hashes(frame);
    let same_dimensions =
        previous.width == frame.width as u16 && previous.height == frame.height as u16;
    let changed: Vec<usize> = if same_dimensions {
        hashes
            .iter()
            .enumerate()
            .filter_map(|(i, hash)| (*hash != previous.hashes[i]).then_some(i))
            .collect()
    } else {
        Vec::new()
    };
    if same_dimensions && changed.is_empty() {
        return Ok(None);
    }
    let packet = if !same_dimensions || changed.len() > hashes.len() / 3 {
        full_packet(frame)?
    } else {
        let mut packet = Vec::new();
        packet.extend_from_slice(b"RSD1");
        packet.push(1);
        packet.extend_from_slice(&(frame.width as u16).to_be_bytes());
        packet.extend_from_slice(&(frame.height as u16).to_be_bytes());
        packet.extend_from_slice(&(changed.len() as u16).to_be_bytes());
        let columns = width.div_ceil(TILE);
        for i in changed {
            let x = (i % columns) * TILE;
            let y = (i / columns) * TILE;
            let tw = TILE.min(width - x);
            let th = TILE.min(height - y);
            let mut rgba = Vec::with_capacity(tw * th * 4);
            for row in y..y + th {
                rgba.extend_from_slice(
                    &frame.rgba[(row * width + x) * 4..(row * width + x + tw) * 4],
                );
            }
            let image = png(tw as u32, th as u32, &rgba)?;
            for value in [x, y, tw, th] {
                packet.extend_from_slice(&(value as u16).to_be_bytes());
            }
            packet.extend_from_slice(&(image.len() as u32).to_be_bytes());
            packet.extend_from_slice(&image);
        }
        packet
    };
    Ok(Some((
        Manifest {
            width: frame.width as u16,
            height: frame.height as u16,
            hashes,
        },
        packet,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame() -> Frame {
        let mut rgba = vec![0; 128 * 128 * 4];
        for (i, pixel) in rgba.chunks_exact_mut(4).enumerate() {
            pixel.copy_from_slice(&[(i & 255) as u8, (i >> 4) as u8, 31, 255]);
        }
        Frame {
            width: 128,
            height: 128,
            rgba,
        }
    }

    fn request(response: &[u8]) -> Vec<u8> {
        let count = u16::from_be_bytes([response[8], response[9]]) as usize;
        let mut data = b"RDR1".to_vec();
        data.extend_from_slice(&response[4..10 + count * 8]);
        data
    }

    #[test]
    fn full_then_changed_tile_then_no_content() {
        let initial = b"RDR1\0\0\0\0\0\0";
        let mut image = frame();
        let first = render(&image, &parse_request(initial).unwrap())
            .unwrap()
            .unwrap();
        let manifest = parse_request(&request(&first)).unwrap();
        assert_eq!(&first[..4], b"RDM1");
        let packet = &first[10 + manifest.hashes.len() * 8..];
        assert_eq!(&packet[..5], b"RSD1\0");
        assert_eq!(render(&image, &manifest).unwrap(), None);

        image.rgba[0] ^= 255;
        let second = render(&image, &manifest).unwrap().unwrap();
        let next = parse_request(&request(&second)).unwrap();
        let packet = &second[10 + next.hashes.len() * 8..];
        assert_eq!(&packet[..5], b"RSD1\x01");
        assert_eq!(u16::from_be_bytes([packet[9], packet[10]]), 1);
        let size = u32::from_be_bytes(packet[19..23].try_into().unwrap()) as usize;
        let decoder = png::Decoder::new(Cursor::new(&packet[23..23 + size]));
        let mut reader = decoder.read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let output = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((output.width, output.height), (64, 64));
        assert_eq!(&pixels[..4], &image.rgba[..4]);
        assert_eq!(render(&image, &next).unwrap(), None);
    }

    #[test]
    fn rejects_invalid_manifest() {
        for request in [
            b"bad".as_slice(),
            b"RDR1\0\0\0\0\0\x01",
            b"RDR1\0\x80\0\x80\0\x04",
        ] {
            assert!(parse_request(request).is_err());
        }
    }
}
