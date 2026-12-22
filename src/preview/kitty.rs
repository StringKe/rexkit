use anyhow::{Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use std::io::Write;

const KITTY_CHUNK_BYTES: usize = 4096;

/// Terminal geometry in both character cells and pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalGeometry {
    pub cols: u16,
    pub rows: u16,
    pub width_px: u16,
    pub height_px: u16,
}

impl TerminalGeometry {
    pub fn query() -> Self {
        #[cfg(unix)]
        {
            if let Some(g) = query_tiocgwinsz() {
                if g.cols > 0 && g.rows > 0 {
                    return g;
                }
            }
        }
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        Self {
            cols: cols.max(1),
            rows: rows.max(1),
            width_px: 0,
            height_px: 0,
        }
    }

    pub fn cell_pixel_size(&self) -> (f64, f64) {
        if self.width_px > 0 && self.height_px > 0 && self.cols > 0 && self.rows > 0 {
            let cw = self.width_px as f64 / self.cols as f64;
            let ch = self.height_px as f64 / self.rows as f64;
            if cw >= 4.0 && ch >= 6.0 {
                return (cw, ch);
            }
        }
        // Sensible Retina/standard monospace fallback ratio (~1:2)
        (9.0, 18.0)
    }
}

#[cfg(unix)]
fn query_tiocgwinsz() -> Option<TerminalGeometry> {
    #[repr(C)]
    struct WinSize {
        ws_row: u16,
        ws_col: u16,
        ws_xpixel: u16,
        ws_ypixel: u16,
    }

    #[cfg(target_os = "macos")]
    const TIOCGWINSZ: u64 = 0x4008_7468;
    #[cfg(all(unix, not(target_os = "macos")))]
    const TIOCGWINSZ: u64 = 0x5413;

    unsafe extern "C" {
        fn ioctl(fd: i32, request: u64, ...) -> i32;
    }

    let mut ws = WinSize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe { ioctl(1, TIOCGWINSZ, &mut ws as *mut WinSize) };
    if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        Some(TerminalGeometry {
            cols: ws.ws_col,
            rows: ws.ws_row,
            width_px: ws.ws_xpixel,
            height_px: ws.ws_ypixel,
        })
    } else {
        None
    }
}

/// Extract `(width, height)` in pixels from a PNG IHDR chunk.
pub fn png_dimensions(png_bytes: &[u8]) -> Result<(u32, u32)> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if png_bytes.len() < 24 || &png_bytes[0..8] != PNG_SIG {
        return Err(anyhow!("invalid PNG header"));
    }
    if &png_bytes[12..16] != b"IHDR" {
        return Err(anyhow!("missing PNG IHDR chunk"));
    }
    let width = u32::from_be_bytes([png_bytes[16], png_bytes[17], png_bytes[18], png_bytes[19]]);
    let height = u32::from_be_bytes([png_bytes[20], png_bytes[21], png_bytes[22], png_bytes[23]]);
    if width == 0 || height == 0 {
        return Err(anyhow!("invalid zero PNG dimension"));
    }
    Ok((width, height))
}

/// Compute aspect-ratio-preserving cell placement `(offset_col, offset_row, cols, rows)`
/// inside an available rectangle `(avail_cols, avail_rows)`.
pub fn fit_image_cells(
    img_w_px: u32,
    img_h_px: u32,
    avail_cols: u16,
    avail_rows: u16,
    geom: TerminalGeometry,
) -> (u16, u16, u16, u16) {
    let avail_c = avail_cols.max(1);
    let avail_r = avail_rows.max(1);
    let (cell_w, cell_h) = geom.cell_pixel_size();

    let max_w_px = avail_c as f64 * cell_w;
    let max_h_px = avail_r as f64 * cell_h;

    let scale = (max_w_px / img_w_px as f64)
        .min(max_h_px / img_h_px as f64)
        .min(1.0);

    // If the image is small (e.g. rendered at 1x) allow gentle scale-up up to filling 85%
    // only if it doesn't distort; otherwise keep crisp native/downscaled dimensions.
    let effective_scale = if scale < 1.0 {
        scale
    } else {
        (max_w_px / img_w_px as f64)
            .min(max_h_px / img_h_px as f64)
            .min(1.5)
    };

    let draw_w_px = (img_w_px as f64 * effective_scale).max(cell_w);
    let draw_h_px = (img_h_px as f64 * effective_scale).max(cell_h);

    let cols = ((draw_w_px / cell_w).round() as u16).clamp(1, avail_c);
    let rows = ((draw_h_px / cell_h).round() as u16).clamp(1, avail_r);

    let off_col = (avail_c.saturating_sub(cols)) / 2;
    let off_row = (avail_r.saturating_sub(rows)) / 2;

    (off_col, off_row, cols, rows)
}

/// Encode PNG bytes into Kitty Graphics Protocol direct base64 chunks (`a=T,f=100,t=d,q=2`).
/// Each chunk payload is at most 4096 bytes so both local terminals and remote SSH/Tailscale
/// sessions transmit cleanly.
pub fn encode_kitty_png(png_bytes: &[u8], cols: u16, rows: u16) -> Vec<String> {
    let b64 = BASE64.encode(png_bytes);
    if b64.is_empty() {
        return Vec::new();
    }

    let chunks: Vec<&str> = b64
        .as_bytes()
        .chunks(KITTY_CHUNK_BYTES)
        .map(|c| std::str::from_utf8(c).expect("base64 is valid ASCII"))
        .collect();

    let total = chunks.len();
    let mut seqs = Vec::with_capacity(total);

    for (idx, chunk) in chunks.into_iter().enumerate() {
        let is_first = idx == 0;
        let is_last = idx + 1 == total;
        let m = if is_last { 0 } else { 1 };

        let seq = if is_first {
            format!(
                "\x1b_Ga=T,f=100,t=d,q=2,C=1,c={},r={},m={};{}\x1b\\",
                cols.max(1),
                rows.max(1),
                m,
                chunk
            )
        } else {
            format!("\x1b_Gm={};{}\x1b\\", m, chunk)
        };
        seqs.push(seq);
    }

    seqs
}

/// Kitty Graphics Protocol escape sequence that deletes all visible images silently (`q=2`).
pub fn clear_kitty_images_seq() -> &'static str {
    "\x1b_Ga=d,d=A,q=2\x1b\\"
}

/// Write clear-images sequence directly to stdout/writer.
pub fn clear_kitty_images<W: Write>(out: &mut W) -> Result<()> {
    out.write_all(clear_kitty_images_seq().as_bytes())?;
    out.flush()?;
    Ok(())
}

/// Transmit and display a PNG image at cursor position `(col, row)` (0-indexed)
/// sized to `(cols, rows)` terminal cells.
pub fn draw_kitty_png<W: Write>(
    out: &mut W,
    png_bytes: &[u8],
    col: u16,
    row: u16,
    cols: u16,
    rows: u16,
) -> Result<()> {
    write!(out, "\x1b[{};{}H", row + 1, col + 1)?;
    for chunk in encode_kitty_png(png_bytes, cols, rows) {
        out.write_all(chunk.as_bytes())?;
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_fake_png(width: u32, height: u32, extra_len: usize) -> Vec<u8> {
        let mut buf = Vec::with_capacity(24 + extra_len);
        buf.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        buf.extend_from_slice(&13u32.to_be_bytes());
        buf.extend_from_slice(b"IHDR");
        buf.extend_from_slice(&width.to_be_bytes());
        buf.extend_from_slice(&height.to_be_bytes());
        buf.resize(24 + extra_len, 0xAB);
        buf
    }

    #[test]
    fn png_dimensions_parses_ihdr_and_rejects_invalid() {
        let png = make_fake_png(1280, 720, 16);
        assert_eq!(png_dimensions(&png).unwrap(), (1280, 720));
        assert!(png_dimensions(b"not a png").is_err());
        assert!(png_dimensions(&make_fake_png(0, 100, 0)).is_err());
    }

    #[test]
    fn encode_kitty_png_single_chunk_format() {
        let png = make_fake_png(200, 100, 32);
        let chunks = encode_kitty_png(&png, 40, 12);
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].starts_with("\x1b_Ga=T,f=100,t=d,q=2,C=1,c=40,r=12,m=0;"));
        assert!(chunks[0].ends_with("\x1b\\"));
    }

    #[test]
    fn encode_kitty_png_multi_chunk_roundtrips_payload() {
        // 10KB binary -> ~13.6KB base64 -> 4 chunks (4096 + 4096 + 4096 + rem)
        let png = make_fake_png(800, 600, 10_000);
        let chunks = encode_kitty_png(&png, 60, 20);
        assert!(chunks.len() >= 3);

        let mut reassembled = String::new();
        for (i, seq) in chunks.iter().enumerate() {
            assert!(seq.starts_with("\x1b_G"));
            assert!(seq.ends_with("\x1b\\"));
            let inner = &seq[3..seq.len() - 2];
            let (ctrl, payload) = inner.split_once(';').expect("control;payload");
            assert!(payload.len() <= KITTY_CHUNK_BYTES);
            if i == 0 {
                assert!(ctrl.contains("a=T,f=100,t=d,q=2,C=1,c=60,r=20,m=1"));
            } else if i + 1 == chunks.len() {
                assert_eq!(ctrl, "m=0");
            } else {
                assert_eq!(ctrl, "m=1");
            }
            reassembled.push_str(payload);
        }

        let decoded = BASE64.decode(reassembled).unwrap();
        assert_eq!(decoded, png);
    }

    #[test]
    fn fit_image_cells_preserves_bounds_and_aspect_ratio() {
        let geom = TerminalGeometry {
            cols: 100,
            rows: 40,
            width_px: 1000,
            height_px: 800,
        };
        // Wide image 2000x500 in 80x30 area (800x600 px) -> fits width 80 cols, height ~10 rows
        let (off_c, off_r, cols, rows) = fit_image_cells(2000, 500, 80, 30, geom);
        assert!(cols <= 80);
        assert!(rows <= 30);
        assert_eq!(cols, 80);
        assert!((9..=11).contains(&rows));
        assert_eq!(off_c, 0);
        assert!(off_r > 0);

        // Tall image 400x1600 in 80x30 area -> fits height 30 rows
        let (off_c2, _off_r2, cols2, rows2) = fit_image_cells(400, 1600, 80, 30, geom);
        assert_eq!(rows2, 30);
        assert!(cols2 < 30);
        assert!(off_c2 > 0);
    }
}
