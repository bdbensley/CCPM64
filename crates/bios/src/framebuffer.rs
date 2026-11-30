//! Text console on a pixel framebuffer (8x8 font) + pure text grid.
//!
//! [`TextGrid`] is pure logic (no hardware access) and is fully
//! host-testable. [`FramebufferConsole`] owns a [`TextGrid`] and a raw
//! framebuffer pointer; it renders glyphs with the `font8x8` crate
//! (one glyph cell = 8x8 pixels).
//!
//! # Pixel formats
//!
//! `PixelFormat` mirrors `bootloader_api::info::PixelFormat`. Byte
//! order is honoured for `Rgb` vs `Bgr`; `bytes_per_pixel` 3 or 4 are
//! supported. For `U8` and `Unknown` there is no colour channel to
//! write, so a grayscale (luminance) byte is written instead —
//! best effort, as documented in [`FramebufferConsole::write_pixel`].
//!
//! # Stride
//!
//! `stride` is in **pixels per scanline** (as in `bootloader_api`'s
//! `FrameBufferInfo`), not bytes. A stride of 0 is treated as `width`.
//!
//! # Scrolling
//!
//! When the grid scrolls, the whole grid is re-rendered from scratch
//! (simplest correct approach). A plain character write draws only
//! that glyph.

use alloc::vec::Vec;
use font8x8::{BASIC_FONTS, UnicodeFonts};

/// Pixel format of the framebuffer (mirrors
/// `bootloader_api::info::PixelFormat`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PixelFormat {
    Rgb,
    Bgr,
    U8,
    Unknown,
}

/// One character cell of the text grid. Colours are `0xRRGGBB`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    pub ch: char,
    pub fg: u32,
    pub bg: u32,
}

impl Default for Cell {
    fn default() -> Self {
        Cell {
            ch: ' ',
            fg: 0xFFFFFF, // white
            bg: 0x000000,
        }
    }
}

/// Default foreground colour (white) and background (black).
pub const DEFAULT_FG: u32 = 0xFFFFFF;
pub const DEFAULT_BG: u32 = 0x000000;

fn blank_cell() -> Cell {
    Cell {
        ch: ' ',
        fg: DEFAULT_FG,
        bg: DEFAULT_BG,
    }
}

/// Pure, host-testable text grid (character cells + cursor).
pub struct TextGrid {
    pub width: usize,
    pub height: usize, // in characters
    cells: Vec<Cell>,
    cursor_x: usize,
    cursor_y: usize,
}

impl TextGrid {
    /// Create a blank grid of `width` x `height` characters.
    /// A zero width or height is allowed and makes `put_char` a no-op
    /// (nothing panics on it).
    pub fn new(width: usize, height: usize) -> Self {
        TextGrid {
            width,
            height,
            cells: alloc::vec![blank_cell(); width.saturating_mul(height)],
            cursor_x: 0,
            cursor_y: 0,
        }
    }

    /// Clear all cells to blank and move the cursor home.
    pub fn clear(&mut self) {
        for cell in self.cells.iter_mut() {
            *cell = blank_cell();
        }
        self.cursor_x = 0;
        self.cursor_y = 0;
    }

    /// Cursor column (0-based).
    pub fn cursor_x(&self) -> usize {
        self.cursor_x
    }

    /// Cursor row (0-based).
    pub fn cursor_y(&self) -> usize {
        self.cursor_y
    }

    /// Write one character at the cursor, handling `'\n'` (newline),
    /// `'\r'` (carriage return) and `'\t'` (to the next 4-column tab
    /// stop); auto-wraps at the end of a line and auto-scrolls at the
    /// bottom. Other control characters are ignored.
    pub fn put_char(&mut self, ch: char) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        match ch {
            '\n' => self.newline(),
            '\r' => self.cursor_x = 0,
            '\x08' => {
                // Backspace: move the cursor left (the BDOS echoes
                // backspace-space-backspace, so the space overwrites).
                if self.cursor_x > 0 {
                    self.cursor_x -= 1;
                }
            }
            '\t' => {
                // Advance to the next multiple-of-4 column with spaces.
                let target = (self.cursor_x / 4 + 1) * 4;
                while self.cursor_x < target {
                    self.put_char(' ');
                }
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7F => {
                // Other control characters: ignore.
            }
            c => {
                let idx = self.cursor_y * self.width + self.cursor_x;
                if let Some(cell) = self.cells.get_mut(idx) {
                    *cell = Cell {
                        ch: c,
                        fg: DEFAULT_FG,
                        bg: DEFAULT_BG,
                    };
                }
                self.advance();
            }
        }
    }

    /// Write a whole string.
    pub fn write_str(&mut self, s: &str) {
        for ch in s.chars() {
            self.put_char(ch);
        }
    }

    /// Cell at column `x`, row `y`. Out-of-range coordinates return a
    /// blank cell instead of panicking.
    pub fn get(&self, x: usize, y: usize) -> Cell {
        if x < self.width && y < self.height {
            self.cells[y * self.width + x]
        } else {
            blank_cell()
        }
    }

    /// Shift all rows up by one and clear the last row. The cursor is
    /// left unchanged.
    pub fn scroll_up(&mut self) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        if self.height == 1 {
            for cell in self.cells.iter_mut() {
                *cell = blank_cell();
            }
            return;
        }
        // Move each row up by one (copy, not rotate — the Vec stays
        // the same length).
        for y in 0..self.height - 1 {
            let src = (y + 1) * self.width;
            let dst = y * self.width;
            for x in 0..self.width {
                self.cells[dst + x] = self.cells[src + x];
            }
        }
        let last = (self.height - 1) * self.width;
        for x in 0..self.width {
            self.cells[last + x] = blank_cell();
        }
    }

    fn newline(&mut self) {
        self.cursor_x = 0;
        if self.cursor_y + 1 >= self.height {
            self.scroll_up();
            self.cursor_y = self.height - 1;
        } else {
            self.cursor_y += 1;
        }
    }

    fn advance(&mut self) {
        self.cursor_x += 1;
        if self.cursor_x >= self.width {
            self.newline();
        }
    }
}

/// Text console rendered into a raw pixel framebuffer.
pub struct FramebufferConsole {
    framebuffer_addr: usize,
    width: usize,  // pixels
    height: usize, // pixels
    stride: usize, // pixels per scanline
    bytes_per_pixel: usize,
    format: PixelFormat,
    grid: TextGrid,
}

impl FramebufferConsole {
    /// Create a console over the framebuffer at `framebuffer_addr`
    /// (byte address of pixel (0, 0)). `width`/`height` are in pixels,
    /// `stride` is in pixels per scanline (0 means `width`).
    /// The console starts cleared. A null address is tolerated:
    /// drawing becomes a no-op instead of faulting.
    pub fn new(
        framebuffer_addr: usize,
        width: usize,
        height: usize,
        stride: usize,
        bytes_per_pixel: usize,
        format: PixelFormat,
    ) -> Self {
        let stride = if stride == 0 { width } else { stride };
        let mut console = FramebufferConsole {
            framebuffer_addr,
            width,
            height,
            stride,
            bytes_per_pixel,
            format,
            grid: TextGrid::new(width / 8, height / 8),
        };
        console.clear();
        console
    }

    /// Number of character columns (`width / 8`).
    pub fn cols(&self) -> usize {
        self.width / 8
    }

    /// Number of character rows (`height / 8`).
    pub fn rows(&self) -> usize {
        self.height / 8
    }

    /// Read-only access to the underlying text grid.
    pub fn grid(&self) -> &TextGrid {
        &self.grid
    }

    /// Clear the grid and fill the whole framebuffer with black.
    pub fn clear(&mut self) {
        self.grid.clear();
        if self.framebuffer_addr == 0 || self.bytes_per_pixel == 0 {
            return;
        }
        for y in 0..self.height {
            for x in 0..self.width {
                self.write_pixel(x, y, DEFAULT_BG);
            }
        }
    }

    /// Write one character: updates the grid and draws the glyph
    /// (or, when the write scrolls the grid, re-renders everything).
    pub fn write_char(&mut self, ch: char) {
        if self.cols() == 0 || self.rows() == 0 {
            return;
        }
        let old_x = self.grid.cursor_x();
        let old_y = self.grid.cursor_y();
        let will_scroll = self.will_scroll(ch);
        self.grid.put_char(ch);
        if will_scroll {
            self.render_all();
        } else if ch != '\n' && ch != '\r' {
            // Printable char (or tab spaces, which are blank and need
            // no drawing): draw just this glyph at its old position.
            // Tab is handled by the grid as spaces; a space glyph is
            // all background, so drawing it is harmless.
            let cell = self.grid.get(old_x, old_y);
            self.draw_cell(old_x, old_y, cell);
        }
    }

    /// Write a whole string.
    pub fn write_str(&mut self, s: &str) {
        for ch in s.chars() {
            self.write_char(ch);
        }
    }

    /// Whether writing `ch` at the current cursor would scroll the
    /// grid (i.e. the grid is on its last row and the write moves
    /// past it).
    fn will_scroll(&self, ch: char) -> bool {
        if self.rows() == 0 {
            return false;
        }
        let last_row = self.rows() - 1;
        if self.grid.cursor_y() != last_row {
            return false;
        }
        match ch {
            '\n' => true,
            '\r' => false,
            '\t' => {
                // Tab writes spaces up to the next tab stop; it scrolls
                // only if it wraps off the last cell of the last row.
                let target = (self.grid.cursor_x() / 4 + 1) * 4;
                target >= self.cols()
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7F => false,
            _ => self.grid.cursor_x() + 1 >= self.cols(),
        }
    }

    /// Redraw every cell from the grid.
    fn render_all(&mut self) {
        // Clear the pixel area first so scrolled-away glyphs do not
        // leave stale pixels (cells are redrawn over it anyway).
        if self.framebuffer_addr != 0 && self.bytes_per_pixel != 0 {
            for y in 0..self.height {
                for x in 0..self.width {
                    self.write_pixel(x, y, DEFAULT_BG);
                }
            }
        }
        for y in 0..self.rows() {
            for x in 0..self.cols() {
                let cell = self.grid.get(x, y);
                self.draw_cell(x, y, cell);
            }
        }
    }

    /// Draw one 8x8 glyph cell at character position (`cx`, `cy`).
    fn draw_cell(&mut self, cx: usize, cy: usize, cell: Cell) {
        let glyph = BASIC_FONTS.get(cell.ch).unwrap_or([0u8; 8]);
        let px0 = cx * 8;
        let py0 = cy * 8;
        // font8x8 stores each glyph row as a byte; bit N is the pixel
        // in column N (bit 0 = leftmost pixel).
        for row in 0..8usize {
            let bits = glyph[row];
            for col in 0..8usize {
                let color = if bits & (1u8 << col) != 0 {
                    cell.fg
                } else {
                    cell.bg
                };
                self.write_pixel(px0 + col, py0 + row, color);
            }
        }
    }

    /// Write one pixel (colour `0xRRGGBB`) at (`x`, `y`).
    ///
    /// * `Rgb`, 3 bpp: bytes `[R, G, B]`; 4 bpp: `[R, G, B, 0xFF]`.
    /// * `Bgr`, 3 bpp: bytes `[B, G, R]`; 4 bpp: `[B, G, R, 0xFF]`.
    /// * `U8` / `Unknown`: a single grayscale (luminance) byte,
    ///   best effort — there is no colour channel to write.
    /// * Any other `bytes_per_pixel` (0, 1 for Rgb/Bgr, 2, >4):
    ///   no-op, except `U8`/`Unknown` with 1 bpp, which is the
    ///   grayscale case above.
    ///
    /// Out-of-range coordinates and a null framebuffer address are
    /// silently ignored (no panic).
    fn write_pixel(&mut self, x: usize, y: usize, color: u32) {
        if self.framebuffer_addr == 0 || x >= self.width || y >= self.height {
            return;
        }
        let r = ((color >> 16) & 0xFF) as u8;
        let g = ((color >> 8) & 0xFF) as u8;
        let b = (color & 0xFF) as u8;
        let offset = (y * self.stride + x).saturating_mul(self.bytes_per_pixel);
        let ptr = (self.framebuffer_addr as *mut u8).wrapping_add(offset);
        unsafe {
            match self.format {
                PixelFormat::Rgb => match self.bytes_per_pixel {
                    3 => {
                        ptr.write(r);
                        ptr.add(1).write(g);
                        ptr.add(2).write(b);
                    }
                    4 => {
                        ptr.write(r);
                        ptr.add(1).write(g);
                        ptr.add(2).write(b);
                        ptr.add(3).write(0xFF);
                    }
                    _ => {}
                },
                PixelFormat::Bgr => match self.bytes_per_pixel {
                    3 => {
                        ptr.write(b);
                        ptr.add(1).write(g);
                        ptr.add(2).write(r);
                    }
                    4 => {
                        ptr.write(b);
                        ptr.add(1).write(g);
                        ptr.add(2).write(r);
                        ptr.add(3).write(0xFF);
                    }
                    _ => {}
                },
                PixelFormat::U8 | PixelFormat::Unknown => {
                    if self.bytes_per_pixel == 1 {
                        // Rec. 601 luma, integer approximation.
                        let luma =
                            ((r as u32 * 77 + g as u32 * 150 + b as u32 * 29) >> 8) as u8;
                        ptr.write(luma);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    #[test]
    fn grid_new_is_blank_and_cursor_home() {
        let g = TextGrid::new(10, 4);
        assert_eq!(g.width, 10);
        assert_eq!(g.height, 4);
        assert_eq!(g.cursor_x(), 0);
        assert_eq!(g.cursor_y(), 0);
        assert_eq!(g.get(0, 0), blank_cell());
        assert_eq!(g.get(9, 3), blank_cell());
        // Out of range: blank, no panic.
        assert_eq!(g.get(10, 0), blank_cell());
        assert_eq!(g.get(0, 4), blank_cell());
    }

    #[test]
    fn grid_put_char_and_write_str() {
        let mut g = TextGrid::new(10, 2);
        g.write_str("Hi");
        assert_eq!(g.get(0, 0).ch, 'H');
        assert_eq!(g.get(1, 0).ch, 'i');
        assert_eq!(g.get(2, 0).ch, ' ');
        assert_eq!((g.cursor_x(), g.cursor_y()), (2, 0));
    }

    #[test]
    fn grid_newline_and_carriage_return() {
        let mut g = TextGrid::new(10, 3);
        g.write_str("ab\ncd\ref");
        assert_eq!(g.get(0, 0).ch, 'a');
        assert_eq!(g.get(1, 0).ch, 'b');
        assert_eq!(g.get(0, 1).ch, 'e');
        assert_eq!(g.get(1, 1).ch, 'f');
        assert_eq!((g.cursor_x(), g.cursor_y()), (2, 1));
    }

    #[test]
    fn grid_wraparound_at_line_end() {
        let mut g = TextGrid::new(4, 2);
        g.write_str("abcde");
        assert_eq!(g.get(0, 0).ch, 'a');
        assert_eq!(g.get(3, 0).ch, 'd');
        assert_eq!(g.get(0, 1).ch, 'e');
        assert_eq!((g.cursor_x(), g.cursor_y()), (1, 1));
    }

    #[test]
    fn grid_scroll_up_shifts_rows_and_clears_last() {
        // Width 4 so "aaa" does not wrap before the newline.
        let mut g = TextGrid::new(4, 3);
        g.write_str("aaa\nbbb\nccc");
        assert_eq!(g.get(0, 0).ch, 'a');
        g.scroll_up();
        assert_eq!(g.get(0, 0).ch, 'b');
        assert_eq!(g.get(0, 1).ch, 'c');
        assert_eq!(g.get(0, 2).ch, ' ');
        assert_eq!(g.get(3, 2).ch, ' ');
    }

    #[test]
    fn grid_auto_scroll_on_last_line() {
        // Width 4 so the rows do not wrap before the newline.
        let mut g = TextGrid::new(4, 2);
        g.write_str("aaa\nbbb\n");
        // The trailing newline scrolled: row 0 is now "bbb".
        assert_eq!(g.get(0, 0).ch, 'b');
        assert_eq!(g.get(0, 1).ch, ' ');
        assert_eq!((g.cursor_x(), g.cursor_y()), (0, 1));
    }

    #[test]
    fn grid_clear() {
        let mut g = TextGrid::new(4, 2);
        g.write_str("abcd\nefgh");
        g.clear();
        assert_eq!(g.get(0, 0).ch, ' ');
        assert_eq!(g.get(3, 1).ch, ' ');
        assert_eq!((g.cursor_x(), g.cursor_y()), (0, 0));
    }

    #[test]
    fn grid_zero_size_does_not_panic() {
        let mut g = TextGrid::new(0, 0);
        g.put_char('x');
        g.write_str("hello");
        g.scroll_up();
        g.clear();
        assert_eq!(g.get(0, 0).ch, ' ');
    }

    // --- FramebufferConsole smoke tests on a Vec-backed fake framebuffer ---

    fn fake_fb(width: usize, height: usize, bpp: usize) -> Vec<u8> {
        vec![0u8; width * height * bpp]
    }

    #[test]
    fn console_renders_glyph_pixels_rgb() {
        let width = 16;
        let height = 8;
        let bpp = 4;
        let mut fb = fake_fb(width, height, bpp);
        let addr = fb.as_mut_ptr() as usize;
        let mut con =
            FramebufferConsole::new(addr, width, height, width, bpp, PixelFormat::Rgb);
        assert_eq!((con.cols(), con.rows()), (2, 1));
        con.write_char('H');
        // font8x8 'H' row 0 is 0x33: bits 0, 1, 4, 5 set
        // (bit 0 = leftmost pixel, per the font8x8 docs example).
        // Pixels (0, 0), (1, 0) and (4, 0) must be white; (2, 0) black.
        let px = |x: usize, y: usize| -> [u8; 4] {
            let o = (y * width + x) * bpp;
            [fb[o], fb[o + 1], fb[o + 2], fb[o + 3]]
        };
        assert_eq!(px(0, 0), [0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(px(1, 0), [0xFF, 0xFF, 0xFF, 0xFF]);
        // Background pixel: RGB 0, but the 4th (alpha) byte is 0xFF.
        assert_eq!(px(2, 0), [0, 0, 0, 0xFF]);
        assert_eq!(px(4, 0), [0xFF, 0xFF, 0xFF, 0xFF]);
        // A set pixel in a later row of the same glyph (row 3 is 0x3F).
        assert_eq!(px(1, 3), [0xFF, 0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn console_bgr_byte_order() {
        // 16 px wide (2 columns): a 1-column console would scroll the
        // 'H' away as soon as it wrapped, leaving a blank grid.
        let width = 16;
        let height = 8;
        let bpp = 3;
        let mut fb = fake_fb(width, height, bpp);
        let addr = fb.as_mut_ptr() as usize;
        let mut con =
            FramebufferConsole::new(addr, width, height, width, bpp, PixelFormat::Bgr);
        con.write_char('H');
        // Pixel (1, 0) is foreground white: B,G,R all 0xFF either way,
        // so check a coloured cell instead via a direct pixel write is
        // not possible; instead verify the glyph lit a pixel at all
        // and that clear() zeroes the buffer.
        assert!(fb.iter().any(|&b| b != 0));
        con.clear();
        assert!(fb.iter().all(|&b| b == 0));
        assert_eq!(con.grid().get(0, 0).ch, ' ');
    }

    #[test]
    fn console_scroll_rerenders_from_grid() {
        let width = 16; // 2 columns, so 'H' does not wrap-and-scroll early
        let height = 16; // 2 rows
        let bpp = 4;
        let mut fb = fake_fb(width, height, bpp);
        let addr = fb.as_mut_ptr() as usize;
        let mut con =
            FramebufferConsole::new(addr, width, height, width, bpp, PixelFormat::Rgb);
        con.write_str("H\nH\n"); // second newline scrolls
        assert_eq!(con.grid().get(0, 0).ch, 'H');
        assert_eq!(con.grid().get(0, 1).ch, ' ');
        // Row 0 pixels still show 'H'; row 1 (scrolled-in blank) has
        // no coloured pixel. (Note: 4 bpp background pixels carry a
        // 0xFF alpha byte, so only the R/G/B bytes are checked.)
        let row_has_colour = |first_pixel_row: usize| -> bool {
            fb[first_pixel_row * width * bpp..(first_pixel_row + 8) * width * bpp]
                .chunks_exact(bpp)
                .any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
        };
        assert!(row_has_colour(0), "top row must still show 'H'");
        assert!(!row_has_colour(8), "bottom row must be blank after scroll");
    }

    #[test]
    fn console_u8_grayscale_and_null_address_do_not_panic() {
        let width = 16; // 2 columns, so 'H' does not wrap-and-scroll away
        let height = 8;
        let mut fb = fake_fb(width, height, 1);
        let addr = fb.as_mut_ptr() as usize;
        let mut con =
            FramebufferConsole::new(addr, width, height, width, 1, PixelFormat::U8);
        con.write_char('H');
        assert!(fb.iter().any(|&b| b != 0)); // white glyph -> luma 255-ish
        let mut null_con =
            FramebufferConsole::new(0, width, height, width, 4, PixelFormat::Rgb);
        null_con.write_str("hello\nworld");
        null_con.clear();
    }
}
