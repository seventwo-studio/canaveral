//! The RFB 3.8 subset in RFC 6143. All server-supplied sizes are checked
//! before allocating, indexing or reading a variable-length body.
use canaveral_domain::ErrorCode;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

pub(super) const MAX_WIDTH: u16 = 1280;
pub(super) const MAX_HEIGHT: u16 = 1024;
const MAX_NAME: u32 = 4096;
const MAX_RECTANGLES: u16 = 256;
const MAX_CUT_TEXT: u32 = 64 * 1024;
const MAX_NOTICE_MESSAGES: u32 = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const VERSION: &[u8; 12] = b"RFB 003.008\n";
const RAW: i32 = 0;
const COPY_RECT: i32 = 1;
const DESKTOP_SIZE: i32 = -223;

type Result<T> = std::result::Result<T, ErrorCode>;

fn invalid() -> ErrorCode {
    ErrorCode::CapabilityIo
}

async fn read(reader: &mut (impl AsyncRead + Unpin), bytes: &mut [u8]) -> Result<()> {
    timeout(IO_TIMEOUT, reader.read_exact(bytes))
        .await
        .map_err(|_| ErrorCode::CapabilityDeadlineExceeded)?
        .map_err(|_| invalid())?;
    Ok(())
}

pub(super) async fn write(writer: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
    timeout(IO_TIMEOUT, writer.write_all(bytes))
        .await
        .map_err(|_| ErrorCode::CapabilityDeadlineExceeded)?
        .map_err(|_| invalid())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Size {
    pub width: u16,
    pub height: u16,
}

impl Size {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if width == 0
            || height == 0
            || width > u32::from(MAX_WIDTH)
            || height > u32::from(MAX_HEIGHT)
        {
            return Err(ErrorCode::CapabilityLimitExceeded);
        }
        Ok(Self {
            width: width as u16,
            height: height as u16,
        })
    }

    fn pixels(self) -> usize {
        usize::from(self.width) * usize::from(self.height)
    }

    fn contains(self, area: Rect) -> bool {
        area.width != 0
            && area.height != 0
            && area
                .x
                .checked_add(area.width)
                .is_some_and(|end| end <= self.width)
            && area
                .y
                .checked_add(area.height)
                .is_some_and(|end| end <= self.height)
    }

    fn offset(self, x: u16, y: u16) -> usize {
        3 * (usize::from(x) + usize::from(y) * usize::from(self.width))
    }
}

#[derive(Clone, Copy)]
struct Rect {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}

pub(super) struct Framebuffer {
    pub size: Size,
    pub pixels: Vec<u8>,
    allowed: Size,
}

fn be16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn valid_pixel_format(format: &[u8]) -> bool {
    let (bpp, depth) = (format[0], format[1]);
    if !matches!(bpp, 8 | 16 | 32) || depth == 0 || depth > bpp || format[2] > 1 || format[3] > 1 {
        return false;
    }
    if format[3] == 0 {
        return true;
    }
    let mut used = 0u32;
    for (offset, shift) in [4, 6, 8].into_iter().zip(&format[10..13]) {
        let max = u32::from(be16(&format[offset..]));
        if max == 0
            || !(max + 1).is_power_of_two()
            || max.ilog2() + 1 + u32::from(*shift) > u32::from(bpp)
        {
            return false;
        }
        let mask = max << shift;
        if used & mask != 0 {
            return false;
        }
        used |= mask;
    }
    used.count_ones() <= u32::from(depth)
}

impl Framebuffer {
    pub async fn handshake(
        socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
        allowed: Size,
    ) -> Result<Self> {
        timeout(IO_TIMEOUT, async {
            let mut version = [0; 12];
            read(socket, &mut version).await?;
            if &version != VERSION {
                return Err(invalid());
            }
            write(socket, VERSION).await?;
            let mut count = [0];
            read(socket, &mut count).await?;
            if count[0] == 0 {
                return Err(invalid());
            }
            // The one-byte count bounds even an unrecognized security offer.
            let mut offered = [0; 255];
            read(socket, &mut offered[..usize::from(count[0])]).await?;
            if !offered[..usize::from(count[0])].contains(&1) {
                return Err(invalid());
            }
            write(socket, &[1]).await?;
            let mut result = [0; 4];
            read(socket, &mut result).await?;
            if result != [0; 4] {
                return Err(invalid());
            }
            write(socket, &[1]).await?; // shared ClientInit
            let mut init = [0; 24];
            read(socket, &mut init).await?;
            let size = Size::new(u32::from(be16(&init)), u32::from(be16(&init[2..])))?;
            if !valid_pixel_format(&init[4..20]) {
                return Err(invalid());
            }
            let name = be32(&init[20..]);
            if size.width > allowed.width || size.height > allowed.height || name > MAX_NAME {
                return Err(ErrorCode::CapabilityLimitExceeded);
            }
            let mut scratch = [0; MAX_NAME as usize];
            read(socket, &mut scratch[..name as usize]).await?;
            // 32bpp, depth 24, little-endian true colour, R:G:B shifts 16:8:0.
            write(
                socket,
                &[
                    0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0,
                ],
            )
            .await?;
            let mut encodings = [0; 16];
            encodings[..4].copy_from_slice(&[2, 0, 0, 3]);
            for (slot, format) in
                encodings[4..]
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip([RAW, COPY_RECT, DESKTOP_SIZE])
            {
                slot.copy_from_slice(&format.to_be_bytes());
            }
            write(socket, &encodings).await?;
            Ok(Self {
                size,
                pixels: vec![0; 3 * size.pixels()],
                allowed,
            })
        })
        .await
        .map_err(|_| ErrorCode::CapabilityDeadlineExceeded)?
    }

    pub fn request(&self, incremental: bool) -> [u8; 10] {
        let [w1, w2] = self.size.width.to_be_bytes();
        let [h1, h2] = self.size.height.to_be_bytes();
        [3, u8::from(incremental), 0, 0, 0, 0, w1, w2, h1, h2]
    }

    /// An unchanged incremental screen can stay silent indefinitely. Once a
    /// message starts, its complete body must arrive within the I/O deadline.
    pub async fn update(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
        incremental: bool,
    ) -> Result<bool> {
        let first_frame = tokio::time::Instant::now() + IO_TIMEOUT;
        for _ in 0..MAX_NOTICE_MESSAGES {
            let tag = if incremental {
                reader.read_u8().await
            } else {
                tokio::time::timeout_at(first_frame, reader.read_u8())
                    .await
                    .map_err(|_| ErrorCode::CapabilityDeadlineExceeded)?
            };
            match tag.map_err(|_| invalid())? {
                0 => {
                    return timeout(IO_TIMEOUT, self.read_update(reader))
                        .await
                        .map_err(|_| ErrorCode::CapabilityDeadlineExceeded)?
                }
                2 => {} // Bell
                3 => timeout(IO_TIMEOUT, discard_cut_text(reader))
                    .await
                    .map_err(|_| ErrorCode::CapabilityDeadlineExceeded)??,
                _ => return Err(invalid()),
            }
        }
        Err(ErrorCode::CapabilityLimitExceeded)
    }

    async fn read_update(&mut self, reader: &mut (impl AsyncRead + Unpin)) -> Result<bool> {
        let mut header = [0; 3];
        read(reader, &mut header).await?;
        let count = be16(&header[1..]);
        if count > MAX_RECTANGLES {
            return Err(ErrorCode::CapabilityLimitExceeded);
        }
        let mut remaining = self.size.pixels();
        let mut row = [0; 4 * MAX_WIDTH as usize];
        for index in 0..count {
            let mut bytes = [0; 12];
            read(reader, &mut bytes).await?;
            let area = Rect {
                x: be16(&bytes),
                y: be16(&bytes[2..]),
                width: be16(&bytes[4..]),
                height: be16(&bytes[6..]),
            };
            let format = be32(&bytes[8..]) as i32;
            if format == DESKTOP_SIZE {
                if index + 1 != count || area.x != 0 || area.y != 0 {
                    return Err(invalid());
                }
                let size = Size::new(u32::from(area.width), u32::from(area.height))
                    .map_err(|_| ErrorCode::CapabilityDisplaySizeExceeded)?;
                if size.width > self.allowed.width || size.height > self.allowed.height {
                    return Err(ErrorCode::CapabilityDisplaySizeExceeded);
                }
                self.size = size;
                self.pixels = vec![0; 3 * size.pixels()];
                return Ok(true);
            }
            if !self.size.contains(area) {
                return Err(invalid());
            }
            let pixels = usize::from(area.width) * usize::from(area.height);
            remaining = remaining
                .checked_sub(pixels)
                .ok_or(ErrorCode::CapabilityLimitExceeded)?;
            match format {
                RAW => {
                    let source = &mut row[..4 * usize::from(area.width)];
                    for dy in 0..area.height {
                        read(reader, source).await?;
                        let start = self.size.offset(area.x, area.y + dy);
                        let destination =
                            &mut self.pixels[start..start + 3 * usize::from(area.width)];
                        for (rgb, bgrx) in destination
                            .as_chunks_mut::<3>()
                            .0
                            .iter_mut()
                            .zip(source.as_chunks::<4>().0)
                        {
                            rgb.copy_from_slice(&[bgrx[2], bgrx[1], bgrx[0]]);
                        }
                    }
                }
                COPY_RECT => {
                    let mut source = [0; 4];
                    read(reader, &mut source).await?;
                    let source = Rect {
                        x: be16(&source),
                        y: be16(&source[2..]),
                        ..area
                    };
                    if !self.size.contains(source) {
                        return Err(invalid());
                    }
                    for row in 0..area.height {
                        let dy = if area.y > source.y {
                            area.height - 1 - row
                        } else {
                            row
                        };
                        let from = self.size.offset(source.x, source.y + dy);
                        let to = self.size.offset(area.x, area.y + dy);
                        self.pixels
                            .copy_within(from..from + 3 * usize::from(area.width), to);
                    }
                }
                _ => return Err(invalid()),
            }
        }
        Ok(false)
    }
}

async fn discard_cut_text(reader: &mut (impl AsyncRead + Unpin)) -> Result<()> {
    let mut header = [0; 7];
    read(reader, &mut header).await?;
    let mut len = be32(&header[3..]);
    if len > MAX_CUT_TEXT {
        return Err(ErrorCode::CapabilityLimitExceeded);
    }
    let mut scratch = [0; 1024];
    while len > 0 {
        let take = len.min(scratch.len() as u32);
        read(reader, &mut scratch[..take as usize]).await?;
        len -= take;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    fn framebuffer(width: u32, height: u32) -> Framebuffer {
        let size = Size::new(width, height).unwrap();
        Framebuffer {
            size,
            pixels: vec![0; size.pixels() * 3],
            allowed: Size::new(8, 8).unwrap(),
        }
    }

    fn header(x: u16, y: u16, width: u16, height: u16, encoding: i32) -> Vec<u8> {
        let mut bytes = vec![0, 0, 0, 1];
        for field in [x, y, width, height] {
            bytes.extend(field.to_be_bytes());
        }
        bytes.extend(encoding.to_be_bytes());
        bytes
    }

    async fn init_packet(init: &[u8]) -> Result<Framebuffer> {
        let (mut client, mut server) = tokio::io::duplex(8192);
        let server = async move {
            server.write_all(VERSION).await.unwrap();
            let mut version = [0; 12];
            server.read_exact(&mut version).await.unwrap();
            assert_eq!(&version, VERSION);
            server.write_all(&[1, 1]).await.unwrap();
            assert_eq!(server.read_u8().await.unwrap(), 1);
            server.write_all(&[0; 4]).await.unwrap();
            assert_eq!(server.read_u8().await.unwrap(), 1);
            server.write_all(init).await.unwrap();
            server.shutdown().await.unwrap();
            server.read_to_end(&mut Vec::new()).await.unwrap();
        };
        let (frame, ()) = tokio::join!(
            async move { Framebuffer::handshake(&mut client, Size::new(8, 8).unwrap()).await },
            server,
        );
        frame
    }

    #[tokio::test]
    async fn handshake_validates_dimensions_pixel_format_and_name_before_allocation() {
        let valid = [
            0, 4, 0, 2, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        let frame = init_packet(&valid).await.unwrap();
        assert_eq!(frame.pixels.capacity(), 24);
        for (offset, value, expected) in [
            (1, 0, ErrorCode::CapabilityLimitExceeded),
            (0, 255, ErrorCode::CapabilityLimitExceeded),
            (2, 255, ErrorCode::CapabilityLimitExceeded),
            (3, 10, ErrorCode::CapabilityLimitExceeded),
            (4, 31, ErrorCode::CapabilityIo),
            (5, 33, ErrorCode::CapabilityIo),
            (6, 2, ErrorCode::CapabilityIo),
            (7, 2, ErrorCode::CapabilityIo),
            (9, 254, ErrorCode::CapabilityIo),
            (14, 255, ErrorCode::CapabilityIo),
            (14, 8, ErrorCode::CapabilityIo),
            (20, 255, ErrorCode::CapabilityLimitExceeded),
        ] {
            let mut invalid = valid;
            invalid[offset] = value;
            assert_eq!(
                init_packet(&invalid).await.err(),
                Some(expected),
                "offset {offset}"
            );
        }
        assert_eq!(
            init_packet(&valid[..23]).await.err(),
            Some(ErrorCode::CapabilityIo)
        );
        let mut invalid = valid;
        invalid[23] = 1;
        assert_eq!(
            init_packet(&invalid).await.err(),
            Some(ErrorCode::CapabilityIo)
        );
    }

    #[tokio::test]
    async fn handshake_refuses_other_versions_security_and_failed_authentication() {
        for (version, offer, result) in [
            (b"RFB 003.003\n", &[1, 1][..], 0u8),
            (VERSION, &[0], 0),
            (VERSION, &[1, 2], 0),
            (VERSION, &[4, 2], 0),
            (VERSION, &[1, 1], 1),
        ] {
            let (mut client, mut server) = tokio::io::duplex(256);
            let mut bytes = version.to_vec();
            bytes.extend(offer);
            bytes.extend([0, 0, 0, result]);
            server.write_all(&bytes).await.unwrap();
            server.shutdown().await.unwrap();
            assert_eq!(
                Framebuffer::handshake(&mut client, Size::new(8, 8).unwrap())
                    .await
                    .err(),
                Some(ErrorCode::CapabilityIo)
            );
        }
    }

    #[tokio::test]
    async fn raw_copy_rect_and_desktop_size_are_bounded() {
        let mut frame = framebuffer(2, 2);
        let mut raw = header(0, 0, 2, 1, RAW);
        raw.extend([1, 2, 3, 0, 0, 0, 255, 0]);
        assert!(!frame.update(&mut raw.as_slice(), true).await.unwrap());
        assert_eq!(&frame.pixels[..6], &[3, 2, 1, 255, 0, 0]);
        let mut copy = header(0, 1, 2, 1, COPY_RECT);
        copy.extend([0; 4]);
        frame.update(&mut copy.as_slice(), true).await.unwrap();
        assert_eq!(&frame.pixels[..6], &frame.pixels[6..]);
        assert!(frame
            .update(&mut header(0, 0, 3, 2, DESKTOP_SIZE).as_slice(), true)
            .await
            .unwrap());
        assert_eq!(frame.size, Size::new(3, 2).unwrap());
        assert_eq!(frame.pixels, vec![0; 18]);
    }

    #[tokio::test]
    async fn refuses_oversized_count_sizes_copy_source_and_unrequested_encodings() {
        let mut frame = framebuffer(2, 2);
        assert_eq!(
            frame.update(&mut [0, 0, 1, 1].as_slice(), true).await,
            Err(ErrorCode::CapabilityLimitExceeded)
        );
        let mut invalid_copy = header(0, 0, 2, 2, COPY_RECT);
        invalid_copy.extend([255, 255, 255, 255]);
        for bytes in [
            vec![3],
            header(65535, 0, 2, 2, RAW),
            header(0, 0, 0, 2, RAW),
            header(0, 0, 2, 2, 16),
            header(0, 0, 65535, 65535, DESKTOP_SIZE),
            header(0, 0, 9, 8, DESKTOP_SIZE),
            invalid_copy,
        ] {
            assert!(frame.update(&mut bytes.as_slice(), true).await.is_err());
            assert_eq!(frame.pixels.capacity(), 12);
            assert_eq!(frame.size, Size::new(2, 2).unwrap());
        }
    }

    #[tokio::test]
    async fn cumulative_rectangles_cannot_cover_more_than_one_surface() {
        let mut frame = framebuffer(2, 2);
        let mut packet = vec![0, 0, 0, 2];
        let rect = header(0, 0, 2, 2, RAW);
        for _ in 0..2 {
            packet.extend(&rect[4..]);
            packet.extend([0; 16]);
        }
        assert_eq!(
            frame.update(&mut packet.as_slice(), true).await,
            Err(ErrorCode::CapabilityLimitExceeded),
        );
        assert_eq!(frame.pixels.capacity(), 12);
    }

    #[tokio::test(start_paused = true)]
    async fn silent_full_frame_times_out_even_after_bell() {
        let (mut client, mut peer) = tokio::io::duplex(128);
        peer.write_all(&[2]).await.unwrap();
        let mut frame = framebuffer(1, 1);
        let start = tokio::time::Instant::now();
        assert_eq!(
            timeout(IO_TIMEOUT * 2, frame.update(&mut client, false))
                .await
                .expect("full-frame deadline must expire"),
            Err(ErrorCode::CapabilityDeadlineExceeded)
        );
        assert_eq!(start.elapsed(), IO_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn incremental_idle_can_stay_silent_and_interleaved_notices_are_discarded() {
        let (mut client, mut server) = tokio::io::duplex(128);
        let mut frame = framebuffer(1, 1);
        let update = frame.update(&mut client, true);
        tokio::pin!(update);
        assert!(timeout(Duration::from_secs(30), &mut update).await.is_err());
        let mut packet = vec![2, 3, 0, 0, 0, 0, 0, 0, 3, b'a', b'b', b'c', 2];
        packet.extend(header(0, 0, 1, 1, RAW));
        packet.extend([3, 2, 1, 0]);
        server.write_all(&packet).await.unwrap();
        assert_eq!(update.await, Ok(false));
        let oversized_notice = [3, 0, 0, 0, 0, 1, 0, 1];
        let mut frame = framebuffer(1, 1);
        assert_eq!(
            frame.update(&mut oversized_notice.as_slice(), true).await,
            Err(ErrorCode::CapabilityLimitExceeded),
        );
    }

    #[test]
    fn png_uses_rgb24_and_stays_within_the_maximum_frame() {
        let size = Size::new(MAX_WIDTH.into(), MAX_HEIGHT.into()).unwrap();
        let mut frame = Framebuffer {
            size,
            allowed: size,
            pixels: vec![0; 3 * size.pixels()],
        };
        frame.pixels[..3].copy_from_slice(&[0x11, 0x22, 0x33]);
        let png = super::super::png::encode(&frame);
        assert!(png.len() <= super::super::MAX_FRAME_BYTES);
        assert_eq!(png.len(), png.capacity());
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[24..29], &[8, 2, 0, 0, 0]);
        assert_eq!(&png[37..41], b"IDAT");
        assert_eq!(&png[43..48], &[0, 255, 255, 0, 0]);
        assert_eq!(&png[48..52], &[0, 0x11, 0x22, 0x33]);
        assert_eq!(&png[png.len() - 8..], b"IEND\xaeB\x60\x82");
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_stalled_mid_rectangle_hits_the_total_read_deadline() {
        let (mut client, mut server) = tokio::io::duplex(128);
        let mut packet = header(0, 0, 2, 2, RAW);
        packet.extend([0; 3]);
        server.write_all(&packet).await.unwrap();
        let mut frame = framebuffer(2, 2);
        let start = tokio::time::Instant::now();
        assert_eq!(
            frame.update(&mut client, true).await,
            Err(ErrorCode::CapabilityDeadlineExceeded)
        );
        assert_eq!(start.elapsed(), IO_TIMEOUT);
        drop(server);
    }

    #[tokio::test]
    async fn seeded_hostile_frames_stay_within_the_allocated_surface() {
        const SEED: u64 = 0x6114_0308;
        eprintln!("RFB frame parser seed {SEED:#x}");
        let mut seed = SEED;
        let valid = [
            0, 4, 0, 2, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        for _ in 0..2048 {
            let mut rng = || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed
            };
            let mut init = valid;
            let field = rng() as usize % init.len();
            init[field] ^= rng() as u8;
            if let Ok(frame) = init_packet(&init).await {
                assert!(frame.pixels.capacity() <= 8 * 8 * 3);
            }
            let mut frame = framebuffer(4, 4);
            let count = (1 + rng() % 6) as u16;
            let mut packet = vec![0, 0, 0, count as u8];
            for _ in 0..count {
                let encoding = [RAW, COPY_RECT, DESKTOP_SIZE, i32::MAX][rng() as usize % 4];
                let width = (1 + rng() % 8) as u16;
                let height = (1 + rng() % 8) as u16;
                let rect = header(
                    if rng().is_multiple_of(3) {
                        rng() as u16
                    } else {
                        (rng() % 8) as u16
                    },
                    (rng() % 8) as u16,
                    width,
                    height,
                    encoding,
                );
                packet.extend(&rect[4..]);
                match encoding {
                    RAW => packet.extend(vec![0; usize::from(width * height) * 4]),
                    COPY_RECT => packet.extend([0; 4]),
                    _ => {}
                }
            }
            let _ = frame.update(&mut packet.as_slice(), true).await;
            assert!(frame.pixels.capacity() <= 8 * 8 * 3, "seed {SEED:#x}");
        }
    }
}
