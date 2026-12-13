use crate::machine::video::Frame;
use anyhow::{Result, ensure};

const TILE: usize = 64;
const MAX_TILES: usize = 2040; // ceil(3840/64) * ceil(2160/64)
const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

#[derive(Clone)]
pub(super) struct Manifest {
    width: u16,
    height: u16,
    hashes: Vec<u64>,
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
            (64..=3840).contains(&width) && (64..=2160).contains(&height),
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

fn changed_pixels(frame: &Frame, previous: &Frame) -> Vec<usize> {
    let width = frame.width as usize;
    let height = frame.height as usize;
    let mut changed = Vec::new();
    let columns = width.div_ceil(TILE);
    for y in (0..height).step_by(TILE) {
        for x in (0..width).step_by(TILE) {
            let end = (x + TILE).min(width);
            if (y..(y + TILE).min(height)).any(|row| {
                let start = (row * width + x) * 4;
                let stop = (row * width + end) * 4;
                frame.rgba[start..stop] != previous.rgba[start..stop]
            }) {
                changed.push(y / TILE * columns + x / TILE);
            }
        }
    }
    changed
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
        (64..=3840).contains(&width) && (64..=2160).contains(&height),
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
    let packet = packet_for_changes(frame, !same_dimensions, &changed)?;
    Ok(Some((
        Manifest {
            width: frame.width as u16,
            height: frame.height as u16,
            hashes,
        },
        packet,
    )))
}

pub(super) fn render_frame_packet(
    frame: &Frame,
    previous: Option<&Frame>,
) -> Result<Option<Vec<u8>>> {
    let width = frame.width as usize;
    let height = frame.height as usize;
    ensure!(
        (64..=3840).contains(&width)
            && (64..=2160).contains(&height)
            && frame.rgba.len() == width * height * 4,
        "invalid frame buffer"
    );
    let prior = previous.filter(|old| {
        old.width == frame.width && old.height == frame.height && old.rgba.len() == frame.rgba.len()
    });
    let changed = prior
        .map(|old| changed_pixels(frame, old))
        .unwrap_or_default();
    if prior.is_some() && changed.is_empty() {
        return Ok(None);
    }
    Ok(Some(packet_for_changes(frame, prior.is_none(), &changed)?))
}

fn packet_for_changes(
    frame: &Frame,
    changed_dimensions: bool,
    changed: &[usize],
) -> Result<Vec<u8>> {
    let width = frame.width as usize;
    let height = frame.height as usize;
    let tile_count = width.div_ceil(TILE) * height.div_ceil(TILE);
    let packet = if changed_dimensions || changed.len() > tile_count / 3 {
        full_packet(frame)?
    } else {
        let mut packet = Vec::new();
        packet.extend_from_slice(b"RSD1");
        packet.push(1);
        packet.extend_from_slice(&(frame.width as u16).to_be_bytes());
        packet.extend_from_slice(&(frame.height as u16).to_be_bytes());
        packet.extend_from_slice(&(changed.len() as u16).to_be_bytes());
        let columns = width.div_ceil(TILE);
        for &i in changed {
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
    Ok(packet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hint::black_box;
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

    #[test]
    fn full_frame_supports_configured_4k_limit() {
        let frame = Frame {
            width: 3840,
            height: 2160,
            rgba: vec![0; 3840 * 2160 * 4],
        };
        let packet = render_frame_packet(&frame, None).unwrap().unwrap();
        assert_eq!(&packet[..9], b"RSD1\0\x0f\x00\x08\x70");
    }

    #[test]
    fn pixel_comparison_matches_hash_packets() {
        let previous = frame();
        let manifest = Manifest {
            width: previous.width as u16,
            height: previous.height as u16,
            hashes: tile_hashes(&previous),
        };
        let initial = render_frame_packet(&previous, None).unwrap().unwrap();
        assert_eq!(
            initial,
            render_packet(
                &previous,
                &Manifest {
                    width: 0,
                    height: 0,
                    hashes: Vec::new()
                }
            )
            .unwrap()
            .unwrap()
            .1
        );
        assert!(
            render_frame_packet(&previous, Some(&previous))
                .unwrap()
                .is_none()
        );

        let mut sparse = previous.clone();
        sparse.rgba[0] ^= 1;
        let direct = render_frame_packet(&sparse, Some(&previous))
            .unwrap()
            .unwrap();
        let hashed = render_packet(&sparse, &manifest).unwrap().unwrap().1;
        assert_eq!(direct, hashed);
        assert_eq!(direct[4], 1);

        let mut dense = previous.clone();
        for (x, y) in [(0, 0), (64, 0), (0, 64)] {
            dense.rgba[(y * dense.width as usize + x) * 4] ^= 1;
        }
        let direct = render_frame_packet(&dense, Some(&previous))
            .unwrap()
            .unwrap();
        assert_eq!(direct, render_packet(&dense, &manifest).unwrap().unwrap().1);
        assert_eq!(direct[4], 0);

        let mut edge = Frame {
            width: 96,
            height: 65,
            rgba: vec![0; 96 * 65 * 4],
        };
        let before = edge.clone();
        edge.rgba.last_mut().map(|byte| *byte = 255);
        assert_eq!(changed_pixels(&edge, &before), vec![3]);
        assert_eq!(
            render_frame_packet(&edge, Some(&before)).unwrap().unwrap()[4],
            1
        );
        assert_eq!(
            render_frame_packet(&edge, Some(&previous))
                .unwrap()
                .unwrap()[4],
            0
        );
    }

    fn thread_cpu_ns() -> u64 {
        let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
        assert_eq!(
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) },
            0
        );
        let time = unsafe { time.assume_init() };
        time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
    }

    fn median(mut samples: Vec<u64>) -> u64 {
        samples.sort_unstable();
        samples[samples.len() / 2]
    }

    #[test]
    #[ignore = "run with cargo test --release --lib benchmark_screen_comparison -- --ignored --nocapture"]
    fn benchmark_screen_comparison() {
        for &(width, height, iterations) in &[(1024usize, 768usize, 80usize), (1920, 1200, 30)] {
            let mut pixels = vec![0; width * height * 4];
            for (i, pixel) in pixels.chunks_exact_mut(4).enumerate() {
                pixel.copy_from_slice(&[(i as u8).wrapping_mul(17), (i >> 5) as u8, 37, 255]);
            }
            let previous = Frame {
                width: width as u32,
                height: height as u32,
                rgba: pixels,
            };
            let manifest = Manifest {
                width: width as u16,
                height: height as u16,
                hashes: tile_hashes(&previous),
            };
            for changed in [false, true] {
                let mut current = previous.clone();
                if changed {
                    current.rgba[0] ^= 1;
                }
                let hash_packet = render_packet(&current, &manifest)
                    .unwrap()
                    .map(|(_, packet)| packet);
                assert_eq!(
                    hash_packet,
                    render_frame_packet(&current, Some(&previous)).unwrap()
                );
                let mut hash_samples = Vec::new();
                let mut pixel_samples = Vec::new();
                for round in 0..7 {
                    let hash = || {
                        let start = thread_cpu_ns();
                        for _ in 0..iterations {
                            black_box(
                                render_packet(black_box(&current), black_box(&manifest)).unwrap(),
                            );
                        }
                        thread_cpu_ns() - start
                    };
                    let pixel = || {
                        let start = thread_cpu_ns();
                        for _ in 0..iterations {
                            black_box(
                                render_frame_packet(
                                    black_box(&current),
                                    Some(black_box(&previous)),
                                )
                                .unwrap(),
                            );
                        }
                        thread_cpu_ns() - start
                    };
                    if round % 2 == 0 {
                        hash_samples.push(hash());
                        pixel_samples.push(pixel());
                    } else {
                        pixel_samples.push(pixel());
                        hash_samples.push(hash());
                    }
                }
                let hash_ns = median(hash_samples) as f64 / iterations as f64;
                let pixel_ns = median(pixel_samples) as f64 / iterations as f64;
                println!(
                    "screen {width}x{height} {}: hash {:.3} ms/frame, pixels {:.3} ms/frame, reduction {:.1}% ({:.2}x)",
                    if changed {
                        "one tile changed"
                    } else {
                        "unchanged"
                    },
                    hash_ns / 1e6,
                    pixel_ns / 1e6,
                    (1.0 - pixel_ns / hash_ns) * 100.0,
                    hash_ns / pixel_ns
                );
            }
        }
    }
}
