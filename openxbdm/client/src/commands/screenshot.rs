//! Screenshot capture.
//!
//! Wire shape of the monitor's screenshot transfer:
//!
//! ```text
//! 203- binary response follows\r\n
//! pitch=0x... width=0x... height=0x... format=0x... offsetx=0x... offsety=0x...,
//!   framebuffersize=0x... sw=0x... sh=0x... colorspace=0x...\r\n
//! <framebuffersize bytes of front buffer tiles>
//! ```
//!
//! The body is the front buffer exactly as the GPU stores it: 4 KiB tiles
//! of 32x32 pixels, row-major, covering the displayed rectangle widened to
//! tile boundaries. `offsetx`/`offsety` locate the first displayed pixel
//! inside the first tile, and each tile row holds
//! `ceil((offsetx + width) / 32)` tiles.
//!
//! `format` is a `D3DFORMAT` value and `colorspace` a `D3DCOLORSPACE`
//! value; see [`PixelFormat`] and [`ColorSpace`]. Each pixel is a
//! little-endian 32-bit word.

mod error;

use bytes::BytesMut;
use futures_io::AsyncRead;
use futures_io::AsyncWrite;
use futures_util::io::AsyncReadExt;
use rootcause::prelude::ResultExt;

use crate::client::Client;
use crate::client::Connected;
use crate::commands::error::report_parse;
use crate::commands::kv::parse_kv_line;
use crate::commands::kv::value_u32;
use crate::error::Error;
use crate::error::FramingError;
use crate::error::ParseError;

pub use error::DecodeError;

/// Metadata XBDM emits before the framebuffer bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenshotMetadata {
    /// Bytes per pixel row of the whole front buffer surface.
    pub pitch: u32,
    /// Displayed width in pixels.
    pub width: u32,
    /// Displayed height in pixels.
    pub height: u32,
    /// Front buffer surface format.
    pub format: PixelFormat,

    /// Column of the first displayed pixel inside the first tile.
    pub offset_x: u32,
    /// Row of the first displayed pixel inside the first tile.
    pub offset_y: u32,
    /// Body size: the tiles covering the displayed rectangle, 4 KiB each.
    pub framebuffer_size: u32,

    /// "Shown" width reported separately from tile-aligned width.
    pub shown_width: u32,
    /// "Shown" height reported separately from tile-aligned height.
    pub shown_height: u32,
    /// Front buffer color space.
    pub colorspace: ColorSpace,
}

/// Front buffer surface format: the `D3DFORMAT` value the monitor
/// reports, with the `0x80000000` the monitor sets on it stripped.
///
/// The stock monitor reports [`Self::A8R8G8B8`], or [`Self::A2R10G10B10`]
/// when the display controller scans out a 10-bit surface. The other
/// variants are the remaining formats the SDK's `DmScreenShot` accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// `D3DFMT_A8R8G8B8`, `0x18280186`.
    A8R8G8B8,
    /// `D3DFMT_LIN_A8R8G8B8`, `0x18280086`.
    LinA8R8G8B8,
    /// `D3DFMT_X8R8G8B8`, `0x28280186`.
    X8R8G8B8,
    /// `D3DFMT_LIN_X8R8G8B8`, `0x28280086`.
    LinX8R8G8B8,
    /// `D3DFMT_A2R10G10B10`, `0x182801B6`.
    A2R10G10B10,
    /// `D3DFMT_X2R10G10B10`, `0x282801B6`.
    X2R10G10B10,
    Unknown(u32),
}

impl PixelFormat {
    fn from_u32(raw: u32) -> Self {
        match raw & 0x7FFF_FFFF {
            0x1828_0186 => Self::A8R8G8B8,
            0x1828_0086 => Self::LinA8R8G8B8,
            0x2828_0186 => Self::X8R8G8B8,
            0x2828_0086 => Self::LinX8R8G8B8,
            0x1828_01B6 => Self::A2R10G10B10,
            0x2828_01B6 => Self::X2R10G10B10,
            base => Self::Unknown(base),
        }
    }

    /// `D3DFORMAT` value, high bit stripped.
    pub fn raw(self) -> u32 {
        match self {
            Self::A8R8G8B8 => 0x1828_0186,
            Self::LinA8R8G8B8 => 0x1828_0086,
            Self::X8R8G8B8 => 0x2828_0186,
            Self::LinX8R8G8B8 => 0x2828_0086,
            Self::A2R10G10B10 => 0x1828_01B6,
            Self::X2R10G10B10 => 0x2828_01B6,
            Self::Unknown(raw) => raw,
        }
    }

    /// Memory layout of the body, or `None` for an unknown format.
    pub fn layout(self) -> Option<SurfaceLayout> {
        let (depth, tiling) = match self {
            Self::A8R8G8B8 | Self::X8R8G8B8 => (ChannelDepth::Bits8, Tiling::Tiled),
            Self::LinA8R8G8B8 | Self::LinX8R8G8B8 => (ChannelDepth::Bits8, Tiling::Linear),
            Self::A2R10G10B10 | Self::X2R10G10B10 => (ChannelDepth::Bits10, Tiling::Tiled),
            Self::Unknown(_) => return None,
        };

        Some(SurfaceLayout { depth, tiling })
    }
}

/// Width of the red, green, and blue fields of a pixel word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelDepth {
    /// Red in bits 16-23, green in 8-15, blue in 0-7.
    Bits8,
    /// Red in bits 20-29, green in 10-19, blue in 0-9.
    Bits10,
}

impl ChannelDepth {
    fn max(self) -> u32 {
        match self {
            Self::Bits8 => 0xFF,
            Self::Bits10 => 0x3FF,
        }
    }

    fn shift(self) -> u32 {
        match self {
            Self::Bits8 => 8,
            Self::Bits10 => 10,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tiling {
    /// 4 KiB tiles of 32x32 pixels; see [`detile_32bpp`].
    Tiled,
    /// Rows of `pitch` bytes from the start of the body.
    Linear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceLayout {
    pub depth: ChannelDepth,
    pub tiling: Tiling,
}

/// Front buffer color space, a `D3DCOLORSPACE` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorSpace {
    Rgb,
    /// Studio-range BT.601 YCbCr: Y in the green field, Cb in blue, Cr in
    /// red.
    YCbCr601,
    /// Studio-range BT.709 YCbCr, fields as for [`Self::YCbCr601`].
    YCbCr709,
    Unknown(u32),
}

impl ColorSpace {
    fn from_u32(raw: u32) -> Self {
        match raw {
            0 => Self::Rgb,
            1 => Self::YCbCr601,
            2 => Self::YCbCr709,
            other => Self::Unknown(other),
        }
    }

    pub fn raw(self) -> u32 {
        match self {
            Self::Rgb => 0,
            Self::YCbCr601 => 1,
            Self::YCbCr709 => 2,
            Self::Unknown(raw) => raw,
        }
    }
}

/// YCbCr to RGB coefficients, in the precision `DmScreenShot` uses.
struct YCbCrMatrix {
    luma: f32,
    cr_to_red: f32,
    cr_to_green: f32,
    cb_to_green: f32,
    cb_to_blue: f32,
}

const LUMA_SCALE: f32 = 255.0 / 219.0;

const BT601: YCbCrMatrix = YCbCrMatrix {
    luma: LUMA_SCALE,
    cr_to_red: 1.596_026_9,
    cr_to_green: -0.812_967_9,
    cb_to_green: -0.391_762_3,
    cb_to_blue: 2.017_232_7,
};

const BT709: YCbCrMatrix = YCbCrMatrix {
    luma: LUMA_SCALE,
    cr_to_red: 1.792_741_5,
    cr_to_green: -0.532_909_3,
    cb_to_green: -0.213_248_5,
    cb_to_blue: 2.112_401_7,
};

impl YCbCrMatrix {
    /// Convert the red, green, and blue fields of a pixel, holding Cr, Y,
    /// and Cb, to red, green, and blue at the same depth. 10-bit fields
    /// are converted on the 8-bit scale and scaled back. Results are
    /// clamped and truncated.
    fn to_rgb(&self, [cr, y, cb]: [u32; 3], depth: ChannelDepth) -> [u32; 3] {
        let unit = match depth {
            ChannelDepth::Bits8 => 1.0,
            ChannelDepth::Bits10 => 4.0,
        };
        let max = depth.max() as f32;
        let field = |value: u32| value as f32 / unit;

        let luma = (field(y) - 16.0) * self.luma;
        let cb = field(cb) - 128.0;
        let cr = field(cr) - 128.0;
        let rgb = [
            luma + cr * self.cr_to_red,
            cr * self.cr_to_green + cb * self.cb_to_green + luma,
            luma + cb * self.cb_to_blue,
        ];

        rgb.map(|value| (value * unit).clamp(0.0, max) as u32)
    }
}

/// Collected screenshot, holding both the parsed metadata and the raw
/// bytes off the wire. Converters (e.g. PNG encoders in the CLI) run on
/// top of this type.
#[derive(Debug, Clone)]
pub struct Screenshot {
    pub metadata: ScreenshotMetadata,
    pub data: Vec<u8>,
}

impl Screenshot {
    /// Decode the framebuffer into a linear `RGBA` byte buffer with
    /// `stride == width * 4`. 10-bit fields are rounded to 8 bits. The
    /// surface alpha is not part of the displayed image, so alpha is
    /// 0xFF.
    pub fn to_rgba8(&self) -> Result<Vec<u8>, DecodeError> {
        let metadata = &self.metadata;
        let format = metadata.format;
        let layout = format
            .layout()
            .ok_or(DecodeError::UnsupportedFormat { format })?;
        let matrix = match metadata.colorspace {
            ColorSpace::Rgb => None,
            ColorSpace::YCbCr601 => Some(&BT601),
            ColorSpace::YCbCr709 => Some(&BT709),
            ColorSpace::Unknown(colorspace) => {
                return Err(DecodeError::UnsupportedColorSpace { colorspace });
            }
        };

        let mut pixels = match layout.tiling {
            Tiling::Tiled => detile_32bpp(
                &self.data,
                metadata.width,
                metadata.height,
                metadata.offset_x,
                metadata.offset_y,
            ),
            Tiling::Linear => {
                linearize_rows_32bpp(&self.data, metadata.width, metadata.height, metadata.pitch)
            }
        }
        .ok_or(DecodeError::BodyTooShort {
            length: self.data.len(),
        })?;

        let depth = layout.depth;
        let max = depth.max();
        let shift = depth.shift();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            let word = u32::from_le_bytes(*pixel);
            let fields = [word >> (2 * shift), word >> shift, word].map(|field| field & max);
            let rgb = match matrix {
                Some(matrix) => matrix.to_rgb(fields, depth),
                None => fields,
            };
            let [red, green, blue] = rgb.map(|value| ((value * 0xFF + max / 2) / max) as u8);
            *pixel = [red, green, blue, 0xFF];
        }

        Ok(pixels)
    }
}

impl<T> Client<T, Connected>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    /// Take a screenshot of the front buffer. Returns the typed metadata
    /// plus the raw tile bytes.
    pub async fn screenshot(&mut self) -> Result<Screenshot, rootcause::Report<Error>> {
        // 203 head; engine parks in StreamingBody after this.
        let _head_text = self.submit_streaming("screenshot").await?;
        let (transport, engine) = self.split_streaming();
        let mut leftover = engine.take_inbox();

        // Right after the 203 head, XBDM sends a single ASCII metadata
        // line terminated by CRLF, followed by the raw framebuffer.
        // On any failure before the body is drained, the rest of the
        // framebuffer is still queued on the wire and the connection
        // can no longer be framed: fail the engine rather than return
        // it to `Idle`.
        let metadata_line = match read_line_buffered(transport, &mut leftover).await {
            Ok(line) => line,
            Err(e) => {
                engine.abort_stream(None);
                return Err(e);
            }
        };
        let metadata = match parse_metadata_line(&metadata_line) {
            Ok(metadata) => metadata,
            Err(e) => {
                engine.abort_stream(None);
                return Err(report_parse(e));
            }
        };

        let total = u64::from(metadata.framebuffer_size);
        let mut data = vec![0u8; metadata.framebuffer_size as usize];
        match read_framebuffer(transport, &mut leftover, &mut data).await {
            Ok(()) => {
                // Body drained; anything still buffered belongs to the
                // next response.
                engine.end_stream(&leftover);
            }
            Err(e) => {
                engine.abort_stream(Some(total));
                return Err(e);
            }
        }

        Ok(Screenshot { metadata, data })
    }
}

/// Linearize a screenshot body: `width * height` pixels of 4 bytes,
/// starting at (`offset_x`, `offset_y`) of the first tile. `None` when the
/// body does not hold every tile of the rectangle.
pub fn detile_32bpp(
    tiled: &[u8],
    width: u32,
    height: u32,
    offset_x: u32,
    offset_y: u32,
) -> Option<Vec<u8>> {
    const BPP_BYTES: usize = 4;

    let tiles_per_row = offset_x.checked_add(width)?.div_ceil(32);
    let tile_rows = offset_y.checked_add(height)?.div_ceil(32);
    let surface_width = tiles_per_row.checked_mul(32)?;

    // Tile offsets are computed in u32, so the whole surface must fit in it.
    let surface_bytes = tiles_per_row.checked_mul(tile_rows)?.checked_mul(0x1000)?;
    if surface_bytes as usize > tiled.len() {
        return None;
    }

    let mut out = vec![0u8; (width as usize) * (height as usize) * BPP_BYTES];
    for y in 0..height {
        for x in 0..width {
            let src = tile_offset_32bpp_bytes(x + offset_x, y + offset_y, surface_width) as usize;
            let dst = ((y as usize) * (width as usize) + (x as usize)) * BPP_BYTES;
            out[dst..dst + BPP_BYTES].copy_from_slice(&tiled[src..src + BPP_BYTES]);
        }
    }

    Some(out)
}

/// Copy `height` rows of `width` 4-byte pixels, `pitch` bytes apart, from
/// the start of a linear body. `None` when the body does not hold every
/// row.
pub fn linearize_rows_32bpp(body: &[u8], width: u32, height: u32, pitch: u32) -> Option<Vec<u8>> {
    const BPP_BYTES: usize = 4;

    let row_bytes = (width as usize).checked_mul(BPP_BYTES)?;
    let pitch = pitch as usize;
    if let Some(last_row) = (height as usize).checked_sub(1) {
        let end = last_row.checked_mul(pitch)?.checked_add(row_bytes)?;
        if end > body.len() {
            return None;
        }
    }

    let mut out = Vec::with_capacity(row_bytes.checked_mul(height as usize)?);
    for row in 0..height as usize {
        let start = row * pitch;
        out.extend_from_slice(&body[start..start + row_bytes]);
    }

    Some(out)
}

/// Byte offset of pixel `(x, y)` inside a 32-bpp tiled surface `width`
/// pixels wide: the tile index times 4 KiB plus the position inside the
/// tile.
pub fn tile_offset_32bpp_bytes(x: u32, y: u32, width: u32) -> u32 {
    const LOG_BPP: u32 = 2;

    let aligned_width = (width + 31) & !31;
    let macro_offset = ((x >> 5) + (y >> 5) * (aligned_width >> 5)) << (LOG_BPP + 7);
    let micro_offset = ((x & 7) + ((y & 6) << 2)) << LOG_BPP;
    let offset = macro_offset
        + ((micro_offset & !0xF) << 1)
        + (micro_offset & 0xF)
        + ((y & 8) << (3 + LOG_BPP))
        + ((y & 1) << 4);

    ((offset & !0x1FF) << 3)
        + ((y & 16) << 7)
        + ((offset & 0x1C0) << 2)
        + ((((y & 8) >> 2) + (x >> 3)) & 3) * 64
        + (offset & 0x3F)
}

/// Parse the ASCII metadata line emitted right after `203- binary
/// response follows`.
pub fn parse_metadata_line(line: &str) -> Result<ScreenshotMetadata, ParseError> {
    // The kernel emits a stray comma after `offsety`; strip it so our
    // KV tokenizer accepts the line cleanly.
    let cleaned = line.replace(',', "");
    let kv = parse_kv_line(&cleaned);

    let pitch = value_u32(kv.require("pitch")?, "pitch")?;
    let width = value_u32(kv.require("width")?, "width")?;
    let height = value_u32(kv.require("height")?, "height")?;
    let format = value_u32(kv.require("format")?, "format")?;
    let offset_x = value_u32(kv.require("offsetx")?, "offsetx")?;
    let offset_y = value_u32(kv.require("offsety")?, "offsety")?;
    let framebuffer_size = value_u32(kv.require("framebuffersize")?, "framebuffersize")?;
    let shown_width = value_u32(kv.require("sw")?, "sw")?;
    let shown_height = value_u32(kv.require("sh")?, "sh")?;
    let colorspace = value_u32(kv.require("colorspace")?, "colorspace")?;

    Ok(ScreenshotMetadata {
        pitch,
        width,
        height,
        format: PixelFormat::from_u32(format),
        offset_x,
        offset_y,
        framebuffer_size,
        shown_width,
        shown_height,
        colorspace: ColorSpace::from_u32(colorspace),
    })
}

async fn read_line_buffered<R>(
    reader: &mut R,
    leftover: &mut BytesMut,
) -> Result<String, rootcause::Report<Error>>
where
    R: AsyncRead + Unpin,
{
    let mut scratch = [0u8; 512];

    loop {
        if let Some(pos) = memchr::memchr(b'\n', leftover) {
            let end = if pos > 0 && leftover[pos - 1] == b'\r' {
                pos - 1
            } else {
                pos
            };
            let line = String::from_utf8(leftover[..end].to_vec())
                .map_err(|_| rootcause::Report::new(Error::from(FramingError::NonUtf8Line)))?;
            let _ = leftover.split_to(pos + 1);

            return Ok(line);
        }

        let read_len = reader
            .read(&mut scratch)
            .await
            .map_err(Error::from)
            .into_report()
            .attach("reading screenshot metadata line")?;
        if read_len == 0 {
            return Err(rootcause::Report::new(Error::ConnectionClosed));
        }

        leftover.extend_from_slice(&scratch[..read_len]);
    }
}

async fn read_framebuffer<R>(
    reader: &mut R,
    leftover: &mut BytesMut,
    dest: &mut [u8],
) -> Result<(), rootcause::Report<Error>>
where
    R: AsyncRead + Unpin,
{
    let mut filled = core::cmp::min(leftover.len(), dest.len());
    dest[..filled].copy_from_slice(&leftover[..filled]);
    let _ = leftover.split_to(filled);

    while filled < dest.len() {
        let read_len = reader
            .read(&mut dest[filled..])
            .await
            .map_err(Error::from)
            .into_report()
            .attach("reading screenshot framebuffer")?;
        if read_len == 0 {
            return Err(rootcause::Report::new(Error::ConnectionClosed));
        }

        filled += read_len;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_metadata_line() {
        let line = "pitch=0x00000a00 width=0x00000280 height=0x000001e0 format=0x98280186 offsetx=0x00000000 offsety=0x00000000, framebuffersize=0x0012c000 sw=0x00000280 sh=0x000001e0 colorspace=0x0";
        let meta = parse_metadata_line(line).unwrap();
        assert_eq!(meta.pitch, 0xa00);
        assert_eq!(meta.width, 0x280);
        assert_eq!(meta.height, 0x1e0);
        assert_eq!(meta.format, PixelFormat::A8R8G8B8);
        assert_eq!(meta.framebuffer_size, 0x12c000);
        assert_eq!(meta.colorspace, ColorSpace::Rgb);
    }

    #[test]
    fn detile_rejects_overflowing_rectangle() {
        let body = [0u8; 0x1000];
        assert_eq!(detile_32bpp(&body, 1, 1, u32::MAX, 0), None);
        assert_eq!(detile_32bpp(&body, 1, 1, 0, u32::MAX), None);
        assert_eq!(detile_32bpp(&body, 1, 1, u32::MAX - 1, 0), None);
        assert!(detile_32bpp(&body, 1, 1, 31, 31).is_some());
    }
}
