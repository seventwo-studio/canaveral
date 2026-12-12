//! Encode the fixed RGB24 framebuffer as PNG with stored DEFLATE blocks.
//! This accepts only the checked framebuffer representation.
use super::protocol::Framebuffer;

const BLOCK: usize = 65_535;
const MODULUS: u32 = 65_521;

const fn table() -> [u32; 256] {
    let mut entries = [0; 256];
    let mut n = 0;
    while n < entries.len() {
        let mut crc = n as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            bit += 1;
        }
        entries[n] = crc;
        n += 1;
    }
    entries
}

const CRC: [u32; 256] = table();

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc = (crc >> 8) ^ CRC[((crc as u8) ^ byte) as usize];
    }
    !crc
}

fn end_chunk(png: &mut Vec<u8>, start: usize) {
    let length = (png.len() - start - 8) as u32;
    png[start..start + 4].copy_from_slice(&length.to_be_bytes());
    png.extend(crc32(&png[start + 4..]).to_be_bytes());
}

pub(super) fn encode(frame: &Framebuffer) -> Vec<u8> {
    let stride = usize::from(frame.size.width) * 3;
    let raw = (stride + 1) * usize::from(frame.size.height);
    let mut png = Vec::with_capacity(raw + 5 * raw.div_ceil(BLOCK) + 63);
    png.extend(b"\x89PNG\r\n\x1a\n");
    let start = png.len();
    png.extend(b"\0\0\0\0IHDR");
    png.extend(u32::from(frame.size.width).to_be_bytes());
    png.extend(u32::from(frame.size.height).to_be_bytes());
    png.extend([8, 2, 0, 0, 0]);
    end_chunk(&mut png, start);

    let start = png.len();
    png.extend(b"\0\0\0\0IDAT\x78\x01");
    let mut left = raw;
    let mut block = 0;
    let (mut a, mut b) = (1, 0);
    for row in frame.pixels.chunks_exact(stride) {
        for byte in std::iter::once(0).chain(row.iter().copied()) {
            if block == 0 {
                block = left.min(BLOCK);
                let length = block as u16;
                png.push(u8::from(left == block));
                png.extend(length.to_le_bytes());
                png.extend((!length).to_le_bytes());
            }
            png.push(byte);
            a = (a + u32::from(byte)) % MODULUS;
            b = (b + a) % MODULUS;
            block -= 1;
            left -= 1;
        }
    }
    png.extend(((b << 16) | a).to_be_bytes());
    end_chunk(&mut png, start);
    let start = png.len();
    png.extend(b"\0\0\0\0IEND");
    end_chunk(&mut png, start);
    png
}
