//! Generates the app icon PNG at build time. The icon is not committed as a
//! binary; cargo-packager needs it for AppImage/NSIS/DMG packaging.

use std::io::Write;
use std::path::Path;

fn main() {
    let icon = Path::new("icons/icon.png");
    if icon.exists() {
        return;
    }
    if let Some(parent) = icon.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::File::create(icon) {
        let _ = file.write_all(&render_icon_png(512));
    }
}

fn pixel(x: u32, y: u32, size: u32) -> [u8; 4] {
    let center = size as f32 / 2.0;
    let dx = x as f32 - center;
    let dy = y as f32 - center;
    let distance = (dx * dx + dy * dy).sqrt();
    let radius = 96.0 * size as f32 / 512.0;
    let qx = (dx.abs() - (center - radius)).max(0.0);
    let qy = (dy.abs() - (center - radius)).max(0.0);
    if (qx * qx + qy * qy).sqrt() > radius {
        return [0, 0, 0, 0];
    }
    let scale = size as f32 / 512.0;
    if distance < 70.0 * scale {
        [10, 48, 95, 255]
    } else if distance < 118.0 * scale {
        [168, 199, 250, 255]
    } else if distance < 150.0 * scale {
        [208, 188, 255, 255]
    } else {
        let t = (x + y) as f32 / (2 * size) as f32;
        [
            (19.0 + 30.0 * t) as u8,
            (19.0 + 18.0 * t) as u8,
            (24.0 + 52.0 * t) as u8,
            255,
        ]
    }
}

fn render_icon_png(size: u32) -> Vec<u8> {
    let mut raw = Vec::with_capacity((size * (1 + size * 4)) as usize);
    for y in 0..size {
        raw.push(0);
        for x in 0..size {
            raw.extend_from_slice(&pixel(x, y, size));
        }
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &zlib_stored(&raw));
    chunk(&mut png, b"IEND", &[]);
    png
}

fn chunk(png: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    png.extend_from_slice(tag);
    png.extend_from_slice(data);
    let mut crc_data = tag.to_vec();
    crc_data.extend_from_slice(data);
    png.extend_from_slice(&crc32(&crc_data).to_be_bytes());
}

/// zlib stream with stored (uncompressed) blocks: valid, dependency-free.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    for (index, block) in data.chunks(65_535).enumerate() {
        let last = (index + 1) * 65_535 >= data.len();
        out.push(if last { 1 } else { 0 });
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + byte as u32) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}
