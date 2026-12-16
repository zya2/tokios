//! Local GUI: SabaOS-style window system drawn directly on
//! /dev/fb0 (no X11) with a broadcast master-clock / lab-instrument
//! face: deep-navy desktop with icons, ivory windows (drag /
//! resize / minimize / maximize / close, focus + z-order), taskbar
//! with start menu and tray LOCK clock. Apps: master clock, sync
//! status, history graph, GPS/satellites, NTP clients, settings,
//! log, about, fullscreen clock, installer. Every control is
//! wired to a real action.
//!
//! Display accuracy: frames are scheduled on 50 ms boundaries of the
//! disciplined system clock, the scene is pre-rendered into a back
//! buffer and blitted in one go, so the digital second flips within
//! one frame of the true boundary. fb0 gives no vsync guarantee, so
//! millisecond digits come from the system clock at draw time
//! (framebuffer refresh limits their true accuracy); measured offset
//! statistics are shown as numbers instead. The GUI thread runs at
//! nice +10 and only reads cached snapshots: it cannot disturb
//! chronyd. Every button is wired to a real action.

use crate::font;
use crate::jpfont;
use crate::state;
use std::io::{self, Read};
use std::os::unix::io::AsRawFd;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

fn errno() -> io::Error {
    io::Error::last_os_error()
}


// ------------------------------------------------------------------ FFI ----

#[allow(non_camel_case_types)]
type c_int = i32;
#[allow(non_camel_case_types)]
type c_ulong = u64;
#[allow(non_camel_case_types)]
type c_void = std::ffi::c_void;

extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
    fn statvfs(path: *const u8, buf: *mut c_void) -> c_int;
}


// Master-clock palette: ivory face, ink black, navy, signal red.
const FACE: u32 = 0xf4_f1_ea;
const FACE_LIGHT: u32 = 0xff_ff_ff;
const HILIGHT: u32 = 0xff_ff_ff;
const SHADOW: u32 = 0xb8_b0_a0;
const DKSHADOW: u32 = 0x55_55_55;
const TEXT: u32 = 0x1a_1a_2e;
const MUTED: u32 = 0x5a_5a_6a;
const NAVY: u32 = 0x1d_35_57;
const FIELD_BG: u32 = 0xff_ff_ff;
const LED_GREEN: u32 = 0x13_73_33;
const LED_GREEN_HI: u32 = 0x7d_d8_8a;
const LED_AMBER: u32 = 0xd9_7a_06;
const LED_RED: u32 = 0xb3_26_1e;
const SEG_GREEN: u32 = 0x13_73_33;
const SEG_YELLOW: u32 = 0xd9_7a_06;
const SEG_RED: u32 = 0xb3_26_1e;
const SIGNAL_RED: u32 = 0xc0_39_2b;
const CLOCK_FACE: u32 = 0xff_fe_f8;
const PANEL: u32 = 0xff_ff_ff;
const PANEL_EDGE: u32 = 0xd8_d2_c4;
// Window-system palette: deep-navy desktop (broadcast studio wall),
// ivory window chrome, navy active title, warm gray inactive title.
const DESKTOP: u32 = 0x16_2c_47;
const DESKTOP_GRID: u32 = 0x1e_3a_5c;
const TITLE_ACTIVE: u32 = 0x1d_35_57;
const TITLE_ACTIVE_END: u32 = 0x2e_54_86;
const TITLE_INACTIVE: u32 = 0x8a_84_74;
const TITLE_TEXT: u32 = 0xff_ff_ff;
const WIN_FACE: u32 = 0xf4_f1_ea;
const SELECT_BG: u32 = 0x1d_35_57;

const FBIOGET_VSCREENINFO: u64 = 0x4600;
const FBIOPUT_VSCREENINFO: u64 = 0x4601;
const FBIOGET_FSCREENINFO: u64 = 0x4602;
const FBIOBLANK: u64 = 0x4611;
const KDSETMODE: u64 = 0x4B3A;
const KD_TEXT: u64 = 0x00;
const KD_GRAPHICS: u64 = 0x01;
const EVIOCGABS: u64 = 0x8018_4540;

// Mouse cursor sprite (classic arrow), composited as its own layer
// directly on the framebuffer so mouse motion never re-renders the
// scene (v0.3.3). 'X' = black outline, 'o' = white fill.
const CURSOR_W: i32 = 9;
const CURSOR_H: i32 = 16;
const CURSOR_SHAPE: [&str; 16] = [
    "X........",
    "XX.......",
    "XoX......",
    "XooX.....",
    "XoooX....",
    "XooooX...",
    "XoooooX..",
    "XooooooX.",
    "XoooooooX",
    "XooooXXXX",
    "XooXoX...",
    "XoX.XoX..",
    "XX..XoX..",
    "X....XoX.",
    ".....XoX.",
    "......XX.",
];

fn lerp_color(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |shift: u32| {
        let (x, y) = (((a >> shift) & 0xff) as f32, ((b >> shift) & 0xff) as f32);
        (x + (y - x) * t) as u32
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

// ---------------------------------------------------------- framebuffer ----

struct Fb {
    _file: std::fs::File,
    ptr: *mut u8,
    map_len: usize,
    w: usize,
    h: usize,
    stride: usize, // bytes per line
    bpp: usize,
    red: (u32, u32),   // (offset, length)
    green: (u32, u32),
    blue: (u32, u32),
}

// The GUI thread owns the Fb exclusively; raw pointer never leaves it.
unsafe impl Send for Fb {}

impl Fb {
    fn open() -> io::Result<Fb> {
        // The fb device may appear a moment after module autoload.
        let deadline = Instant::now() + Duration::from_secs(8);
        let file = loop {
            match std::fs::OpenOptions::new().read(true).write(true).open("/dev/fb0") {
                Ok(f) => break f,
                Err(e) => {
                    if Instant::now() > deadline {
                        return Err(e);
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        };
        let fd = file.as_raw_fd();
        // struct fb_var_screeninfo is 160 bytes; fb_fix_screeninfo 80.
        let mut var = [0u8; 160];
        let mut fix = [0u8; 80];
        if unsafe { ioctl(fd, FBIOGET_VSCREENINFO, var.as_mut_ptr()) } < 0 {
            return Err(errno());
        }
        if unsafe { ioctl(fd, FBIOGET_FSCREENINFO, fix.as_mut_ptr()) } < 0 {
            return Err(errno());
        }
        let u32at = |b: &[u8], off: usize| u32::from_ne_bytes(b[off..off + 4].try_into().unwrap());
        let w = u32at(&var, 0) as usize;
        let h = u32at(&var, 4) as usize;
        let bpp = u32at(&var, 24) as usize;
        let field = |off: usize| (u32at(&var, off), u32at(&var, off + 4));
        let red = field(32);
        let green = field(44);
        let blue = field(56);
        let smem_len = u32at(&fix, 24) as usize;
        let stride = u32at(&fix, 48) as usize;
        if w == 0 || h == 0 || stride == 0 || !matches!(bpp, 16 | 24 | 32) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported framebuffer {w}x{h} {bpp}bpp"),
            ));
        }
        let map_len = smem_len.max(stride * h);
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                map_len,
                0x1 | 0x2,       // PROT_READ | PROT_WRITE
                0x01,            // MAP_SHARED
                fd,
                0,
            )
        };
        if ptr as isize == -1 || ptr.is_null() {
            return Err(errno());
        }
        // Unblank and re-activate the current mode: some fbdev drivers
        // (and deferred fbcon takeover) leave the display dark until
        // the mode is explicitly put back.
        unsafe {
            ioctl(fd, FBIOBLANK, 0u64); // FB_BLANK_UNBLANK
            ioctl(fd, FBIOPUT_VSCREENINFO, var.as_mut_ptr());
        }
        println!("[gui] framebuffer /dev/fb0: {w}x{h} {bpp}bpp stride {stride}");
        Ok(Fb {
            _file: file,
            ptr: ptr as *mut u8,
            map_len,
            w,
            h,
            stride,
            bpp,
            red,
            green,
            blue,
        })
    }

    /// Pack one canvas pixel (0x00RRGGBB) into the framebuffer format,
    /// applying the screensaver dim factor.
    fn pack(&self, px: u32, dim: f32) -> u32 {
        let scale = |v: u32, len: u32| -> u32 {
            if len >= 8 {
                v << (len - 8)
            } else {
                (v >> (8 - len)) & ((1u32 << len) - 1)
            }
        };
        let (mut r, mut g, mut b) = ((px >> 16) & 0xff, (px >> 8) & 0xff, px & 0xff);
        if dim < 0.999 {
            r = (r as f32 * dim) as u32;
            g = (g as f32 * dim) as u32;
            b = (b as f32 * dim) as u32;
        }
        (scale(r, self.red.1) << self.red.0)
            | (scale(g, self.green.1) << self.green.0)
            | (scale(b, self.blue.1) << self.blue.0)
    }

    fn put_pixel(&mut self, x: i32, y: i32, px: u32, dim: f32) {
        if x < 0 || y < 0 || x as usize >= self.w || y as usize >= self.h {
            return;
        }
        let bytes_pp = self.bpp / 8;
        let value = self.pack(px, dim);
        let dst = unsafe { self.ptr.add(y as usize * self.stride + x as usize * bytes_pp) };
        for i in 0..bytes_pp {
            unsafe { *dst.add(i) = (value >> (8 * i)) as u8 };
        }
    }

    fn blit(&mut self, canvas: &Canvas, dim: f32) {
        self.blit_rect(canvas, 0, 0, self.w as i32, self.h as i32, dim);
    }

    /// Copy a rectangle of the back buffer to the framebuffer. Used
    /// for the full-screen scene blit and for restoring the small
    /// rectangle under the old cursor position (cursor layer).
    fn blit_rect(&mut self, canvas: &Canvas, x: i32, y: i32, w: i32, h: i32, dim: f32) {
        let bytes_pp = self.bpp / 8;
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = (x + w).min(self.w as i32).min(canvas.w as i32).max(0) as usize;
        let y1 = (y + h).min(self.h as i32).min(canvas.h as i32).max(0) as usize;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let fast = self.bpp == 32
            && dim >= 0.999
            && self.red.0 == 16
            && self.green.0 == 8
            && self.blue.0 == 0;
        for yy in y0..y1 {
            let row = unsafe { self.ptr.add(yy * self.stride + x0 * bytes_pp) };
            let src = &canvas.px[yy * canvas.w + x0..yy * canvas.w + x1];
            if fast {
                // Fast path: xrgb8888, our canvas format already matches.
                unsafe {
                    std::ptr::copy_nonoverlapping(src.as_ptr() as *const u8, row, src.len() * 4);
                }
                continue;
            }
            for (i, &px) in src.iter().enumerate() {
                let value = self.pack(px, dim);
                let dst = unsafe { row.add(i * bytes_pp) };
                for b in 0..bytes_pp {
                    unsafe { *dst.add(b) = (value >> (8 * b)) as u8 };
                }
            }
        }
    }

    /// Cursor-layer update: restore the scene under the old cursor
    /// rectangle from the back buffer, then draw the cursor at the
    /// new position directly on the framebuffer. The scene itself
    /// never contains the cursor, so pure mouse motion costs two
    /// ~9x16 rect operations instead of a full render + blit.
    /// Positions are screen coords (pixel-orbit offset included).
    fn update_cursor(
        &mut self,
        canvas: &Canvas,
        old: Option<(i32, i32)>,
        new: Option<(i32, i32)>,
        dim: f32,
    ) {
        if let Some((ox, oy)) = old {
            self.blit_rect(canvas, ox, oy, CURSOR_W, CURSOR_H, dim);
        }
        if let Some((nx, ny)) = new {
            for (row, line) in CURSOR_SHAPE.iter().enumerate() {
                for (col, ch) in line.chars().enumerate() {
                    let color = match ch {
                        'X' => TEXT,
                        'o' => HILIGHT,
                        _ => continue,
                    };
                    self.put_pixel(nx + col as i32, ny + row as i32, color, dim);
                }
            }
        }
    }
}

impl Drop for Fb {
    fn drop(&mut self) {
        unsafe { munmap(self.ptr as *mut c_void, self.map_len) };
    }
}

/// Switch the VT to graphics mode so fbcon text does not overwrite the
/// GUI. Returns a handle whose drop restores text mode.
struct VtGraphics {
    file: Option<std::fs::File>,
}

impl VtGraphics {
    fn acquire() -> VtGraphics {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty0")
            .ok();
        if let Some(f) = &file {
            let rc = unsafe { ioctl(f.as_raw_fd(), KDSETMODE, KD_GRAPHICS) };
            if rc < 0 {
                eprintln!("[gui] KD_GRAPHICS failed: {} (continuing anyway)", errno());
            }
        }
        VtGraphics { file }
    }
    fn restore(&self) {
        if let Some(f) = &self.file {
            unsafe { ioctl(f.as_raw_fd(), KDSETMODE, KD_TEXT) };
        }
    }
}

impl Drop for VtGraphics {
    fn drop(&mut self) {
        self.restore();
    }
}

// --------------------------------------------------------------- canvas ----

struct Canvas {
    w: usize,
    h: usize,
    px: Vec<u32>,
    ox: i32, // pixel-orbit offset
    oy: i32,
    tx: i32, // translation (window position in windowed mode)
    ty: i32,
    /// Clip rectangle in final screen coords (window content must
    /// never paint outside its window). None = whole screen.
    clip: Option<(i32, i32, i32, i32)>,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Canvas {
        Canvas { w, h, px: vec![FACE; w * h], ox: 0, oy: 0, tx: 0, ty: 0, clip: None }
    }

    fn set(&mut self, x: i32, y: i32, color: u32) {
        let (x, y) = (x + self.ox + self.tx, y + self.oy + self.ty);
        if let Some((cx, cy, cw, ch)) = self.clip {
            if x < cx || y < cy || x >= cx + cw || y >= cy + ch {
                return;
            }
        }
        if x >= 0 && y >= 0 && (x as usize) < self.w && (y as usize) < self.h {
            self.px[y as usize * self.w + x as usize] = color;
        }
    }

    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        // Clip once, then fill row slices (much faster than per-pixel
        // set() under QEMU TCG; scene render is mostly big fills).
        let mut x0 = (x + self.ox + self.tx).max(0);
        let mut y0 = (y + self.oy + self.ty).max(0);
        let mut x1 = (x + w + self.ox + self.tx).min(self.w as i32);
        let mut y1 = (y + h + self.oy + self.ty).min(self.h as i32);
        if let Some((cx, cy, cw, ch)) = self.clip {
            x0 = x0.max(cx);
            y0 = y0.max(cy);
            x1 = x1.min(cx + cw);
            y1 = y1.min(cy + ch);
        }
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        for yy in y0..y1 {
            let start = yy as usize * self.w + x0 as usize;
            self.px[start..start + (x1 - x0) as usize].fill(color);
        }
    }

    /// Checkerboard dither over the whole canvas (modal dialog dim),
    /// written directly into the pixel buffer.
    fn dither(&mut self, color: u32) {
        for y in 0..self.h {
            let start = y * self.w;
            let row = &mut self.px[start..start + self.w];
            let mut x = (y + self.oy as usize) % 2;
            // Pattern parity is in logical coords; orbit offset shifts it.
            if self.ox % 2 != 0 {
                x = 1 - x;
            }
            while x < self.w {
                row[x] = color;
                x += 2;
            }
        }
    }

    fn border(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        self.fill(x, y, w, 1, color);
        self.fill(x, y + h - 1, w, 1, color);
        self.fill(x, y, 1, h, color);
        self.fill(x + w - 1, y, 1, h, color);
    }

    /// Raised 3D frame (classic bevel): white/light top-left edges,
    /// gray/black bottom-right edges. `thick` = 2px double bevel.
    fn bevel_raised(&mut self, x: i32, y: i32, w: i32, h: i32, thick: bool) {
        // outer edge
        self.fill(x, y, w, 1, HILIGHT);
        self.fill(x, y, 1, h, HILIGHT);
        self.fill(x, y + h - 1, w, 1, DKSHADOW);
        self.fill(x + w - 1, y, 1, h, DKSHADOW);
        if thick && w > 4 && h > 4 {
            self.fill(x + 1, y + 1, w - 2, 1, FACE_LIGHT);
            self.fill(x + 1, y + 1, 1, h - 2, FACE_LIGHT);
            self.fill(x + 1, y + h - 2, w - 2, 1, SHADOW);
            self.fill(x + w - 2, y + 1, 1, h - 2, SHADOW);
        }
    }

    /// Sunken 3D frame (inverse bevel) around an inset field.
    fn bevel_sunken(&mut self, x: i32, y: i32, w: i32, h: i32, thick: bool) {
        self.fill(x, y, w, 1, SHADOW);
        self.fill(x, y, 1, h, SHADOW);
        self.fill(x, y + h - 1, w, 1, HILIGHT);
        self.fill(x + w - 1, y, 1, h, HILIGHT);
        if thick && w > 4 && h > 4 {
            self.fill(x + 1, y + 1, w - 2, 1, DKSHADOW);
            self.fill(x + 1, y + 1, 1, h - 2, DKSHADOW);
            self.fill(x + 1, y + h - 2, w - 2, 1, FACE_LIGHT);
            self.fill(x + w - 2, y + 1, 1, h - 2, FACE_LIGHT);
        }
    }

    /// Etched group box with a label sitting on the top border,
    /// the way old HMI / Win32 dialog group boxes look.
    fn group_box(&mut self, x: i32, y: i32, w: i32, h: i32, title: &str) {
        // Etched border: shadow line offset by a highlight line.
        self.fill(x, y, w, 1, SHADOW);
        self.fill(x, y + 1, w, 1, HILIGHT);
        self.fill(x, y + h - 2, w, 1, SHADOW);
        self.fill(x, y + h - 1, w, 1, HILIGHT);
        self.fill(x, y, 1, h, SHADOW);
        self.fill(x + 1, y, 1, h, HILIGHT);
        self.fill(x + w - 2, y, 1, h, SHADOW);
        self.fill(x + w - 1, y, 1, h, HILIGHT);
        if !title.is_empty() {
            let label = format!(" {title} ");
            let tw = text_width(&label, 1);
            self.fill(x + 10, y - 2, tw, 5, FACE);
            self.text(x + 10, y - 10, &label, TEXT, 1);
        }
    }

    /// Sunken readout field (white inset with inverse bevel).
    fn field(&mut self, x: i32, y: i32, w: i32, h: i32, bg: u32) {
        self.fill(x, y, w, h, bg);
        self.bevel_sunken(x, y, w, h, true);
    }

    /// Panel LED lamp: dark bezel ring, coloured lens, specular dot.
    fn led(&mut self, cx: i32, cy: i32, r: i32, color: u32, hi: u32) {
        for dy in -r - 2..=r + 2 {
            for dx in -r - 2..=r + 2 {
                let d2 = dx * dx + dy * dy;
                if d2 <= (r + 2) * (r + 2) {
                    self.set(cx + dx, cy + dy, DKSHADOW);
                }
            }
        }
        for dy in -r..=r {
            for dx in -r..=r {
                if dx * dx + dy * dy <= r * r {
                    self.set(cx + dx, cy + dy, color);
                }
            }
        }
        // Specular highlight, upper-left.
        let hr = (r / 3).max(1);
        for dy in -hr..=hr {
            for dx in -hr..=hr {
                if dx * dx + dy * dy <= hr * hr {
                    self.set(cx - r / 3 + dx, cy - r / 3 + dy, hi);
                }
            }
        }
    }

    /// Bold text the old way: draw twice, 1px apart.
    fn text_bold(&mut self, x: i32, y: i32, s: &str, color: u32, scale: i32) -> i32 {
        self.text(x, y, s, color, scale);
        self.text(x + 1, y, s, color, scale)
    }

    /// Draw UTF-8 text (ASCII 10x20 Share Tech Mono + 16x16 Japanese).
    /// Returns the drawn width in pixels.
    fn text(&mut self, x: i32, y: i32, s: &str, color: u32, scale: i32) -> i32 {
        let bytes = s.as_bytes();
        let mut cx = x;
        let mut i = 0;
        while i < bytes.len() {
            let (cp, consumed) = jpfont::decode_utf8(&bytes[i..]);
            i += consumed.max(1);
            if cp < 0x80 {
                let idx = if (0x20..=0x7e).contains(&cp) { (cp - 0x20) as usize } else { 0 };
                if scale == 2 {
                    // Dedicated bold 20x40 glyphs: smooth big text,
                    // not pixel-doubled small text.
                    let glyph = &font::FONT_L[idx];
                    for (row, bits) in glyph.iter().enumerate() {
                        for col in 0..20 {
                            if bits & (1 << (19 - col)) != 0 {
                                self.set(cx + col, y + row as i32, color);
                            }
                        }
                    }
                } else {
                    let glyph = &font::FONT[idx];
                    for (row, bits) in glyph.iter().enumerate() {
                        for col in 0..10 {
                            if bits & (1 << (9 - col)) != 0 {
                                if scale == 1 {
                                    self.set(cx + col, y + row as i32, color);
                                } else {
                                    self.fill(cx + col * scale, y + row as i32 * scale,
                                              scale, scale, color);
                                }
                            }
                        }
                    }
                }
                cx += 10 * scale;
            } else if let Some(glyph) = jpfont::glyph(cp) {
                for row in 0..16 {
                    let bits = u16::from_be_bytes([glyph[row * 2], glyph[row * 2 + 1]]);
                    for col in 0..16 {
                        if bits & (1 << (15 - col)) != 0 {
                            if scale == 1 {
                                self.set(cx + col, y + 2 + row as i32, color);
                            } else {
                                self.fill(cx + col * scale, y + (2 + row as i32) * scale,
                                          scale, scale, color);
                            }
                        }
                    }
                }
                cx += 16 * scale;
            } else {
                self.border(cx + 1, y + 2 * scale, 14 * scale, 16 * scale, color);
                cx += 16 * scale;
            }
        }
        cx - x
    }

    fn text_right(&mut self, right: i32, y: i32, s: &str, color: u32, scale: i32) {
        let w = text_width(s, scale);
        self.text(right - w, y, s, color, scale);
    }

    /// Segmented LED bar meter: discrete blocks, green -> yellow ->
    /// red by segment position, unlit segments in dull gray.
    fn bar(&mut self, x: i32, y: i32, w: i32, frac: f32, _color: u32) {
        let h = 14;
        self.field(x, y, w, h, 0x30_30_30);
        let inner_x = x + 3;
        let inner_w = w - 6;
        let seg_w = 9;
        let gap = 3;
        let n = (inner_w / (seg_w + gap)).max(1);
        let lit = (n as f32 * frac.clamp(0.0, 1.0)).round() as i32;
        for i in 0..n {
            let sx = inner_x + i * (seg_w + gap);
            let color = if i < lit {
                let t = i as f32 / n.max(1) as f32;
                if t < 0.65 {
                    SEG_GREEN
                } else if t < 0.85 {
                    SEG_YELLOW
                } else {
                    SEG_RED
                }
            } else {
                0x4a_4a_4a
            };
            self.fill(sx, y + 3, seg_w, h - 6, color);
        }
    }
}

fn text_width(s: &str, scale: i32) -> i32 {
    jpfont::text_width(s.as_bytes()) as i32 * scale
}

enum Input {
    Key(u16),
    KeyUp(u16),
    MouseRel(i32, i32),
    MouseAbs(i32, i32, i32, i32), // x, y, max_x, max_y
    MouseButton(bool),            // left button down/up
}

const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const BTN_LEFT: u16 = 0x110;
const KEY_ESC: u16 = 1;
const KEY_ENTER: u16 = 28;
const KEY_R: u16 = 19;
const KEY_Y: u16 = 21;
const KEY_S: u16 = 31;
const KEY_N: u16 = 49;
const KEY_A: u16 = 30;
const KEY_C: u16 = 46;
const KEY_D: u16 = 32;
const KEY_F: u16 = 33;
const KEY_H: u16 = 35;
const KEY_K: u16 = 37;
const KEY_L: u16 = 38;
const KEY_M: u16 = 50;
const KEY_T: u16 = 20;
const KEY_P: u16 = 25;
const KEY_E: u16 = 18;
const KEY_V: u16 = 47;
const KEY_B: u16 = 48;
const KEY_G: u16 = 34;
const KEY_W: u16 = 17;
const KEY_I: u16 = 23;
const KEY_U: u16 = 22;
const KEY_SPACE: u16 = 57;
const KEY_F6: u16 = 64;
const KEY_F10: u16 = 68;
const KEY_UP: u16 = 103;
const KEY_LEFT: u16 = 105;
const KEY_RIGHT: u16 = 106;
const KEY_DOWN: u16 = 108;
const KEY_LEFTALT: u16 = 56;
const KEY_RIGHTALT: u16 = 100;
const KEY_TAB: u16 = 15;
const KEY_F4: u16 = 62;
const KEY_F9: u16 = 67;
const KEY_F11: u16 = 87;
// KEY_1..KEY_8 are codes 2..=9 (open apps 1-8).

fn spawn_input(tx: Sender<Input>) {
    std::thread::spawn(move || {
        let mut seen = std::collections::HashSet::new();
        loop {
            if let Ok(entries) = std::fs::read_dir("/dev/input") {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !name.starts_with("event") || seen.contains(&name) {
                        continue;
                    }
                    seen.insert(name.clone());
                    let path = entry.path();
                    let tx = tx.clone();
                    std::thread::spawn(move || input_reader(path, tx));
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

fn input_reader(path: std::path::PathBuf, tx: Sender<Input>) {
    let mut file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(_) => return,
    };
    // Absolute axis ranges (USB tablet); (0,0) means relative-only.
    let abs_range = |axis: u16| -> (i32, i32) {
        let mut info = [0i32; 6]; // value, min, max, fuzz, flat, resolution
        let rc = unsafe {
            ioctl(
                file.as_raw_fd(),
                EVIOCGABS + axis as u64,
                info.as_mut_ptr(),
            )
        };
        if rc < 0 {
            (0, 0)
        } else {
            (info[1], info[2])
        }
    };
    let (min_x, max_x) = abs_range(ABS_X);
    let (min_y, max_y) = abs_range(ABS_Y);
    let has_abs = max_x > min_x && max_y > min_y;
    println!(
        "[gui] input device {} ({})",
        path.display(),
        if has_abs { "absolute pointer" } else { "keyboard/relative" }
    );

    // struct input_event: timeval(16) + type u16 + code u16 + value i32.
    let mut buf = [0u8; 24];
    let (mut abs_x, mut abs_y) = (0i32, 0i32);
    let (mut rel_x, mut rel_y) = (0i32, 0i32);
    let mut abs_dirty = false;
    loop {
        let mut filled = 0;
        while filled < buf.len() {
            match file.read(&mut buf[filled..]) {
                Ok(0) => return,
                Ok(n) => filled += n,
                Err(_) => return,
            }
        }
        let ty = u16::from_ne_bytes(buf[16..18].try_into().unwrap());
        let code = u16::from_ne_bytes(buf[18..20].try_into().unwrap());
        let value = i32::from_ne_bytes(buf[20..24].try_into().unwrap());
        // Coalesce pointer axes until EV_SYN: X and Y arrive as
        // separate events, and emitting each one would move the
        // cursor in an L shape (crossing neighbouring menu titles
        // and switching menus by accident).
        let event = match (ty, code) {
            (EV_KEY, BTN_LEFT) => Some(Input::MouseButton(value != 0)),
            (EV_KEY, _) if value == 1 => Some(Input::Key(code)),
            (EV_KEY, _) if value == 0 => Some(Input::KeyUp(code)),
            (EV_REL, REL_X) => {
                rel_x += value;
                None
            }
            (EV_REL, REL_Y) => {
                rel_y += value;
                None
            }
            (EV_ABS, ABS_X) if has_abs => {
                abs_x = value;
                abs_dirty = true;
                None
            }
            (EV_ABS, ABS_Y) if has_abs => {
                abs_y = value;
                abs_dirty = true;
                None
            }
            (0, 0) => {
                // EV_SYN / SYN_REPORT: flush coalesced pointer motion.
                if abs_dirty {
                    abs_dirty = false;
                    Some(Input::MouseAbs(
                        abs_x - min_x,
                        abs_y - min_y,
                        max_x - min_x,
                        max_y - min_y,
                    ))
                } else if rel_x != 0 || rel_y != 0 {
                    let e = Input::MouseRel(rel_x, rel_y);
                    rel_x = 0;
                    rel_y = 0;
                    Some(e)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(event) = event {
            if tx.send(event).is_err() {
                return;
            }
        }
    }
}

fn inside(x: i32, y: i32, r: (i32, i32, i32, i32)) -> bool {
    x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3
}

impl Canvas {
    fn panel(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.fill(x, y, w, h, PANEL);
        self.border(x, y, w, h, PANEL_EDGE);
    }

    fn disc(&mut self, cx: i32, cy: i32, r: i32, color: u32) {
        for dy in -r..=r {
            let dx = ((r * r - dy * dy) as f64).sqrt() as i32;
            self.fill(cx - dx, cy + dy, dx * 2 + 1, 1, color);
        }
    }

    fn ring(&mut self, cx: i32, cy: i32, r: i32, thickness: i32, color: u32) {
        // Row-based: two sqrt per row instead of per pixel (the
        // clock face ring was the single hottest draw under TCG).
        let inner = (r - thickness).max(0);
        for dy in -r..=r {
            let outer_dx = ((r * r - dy * dy).max(0) as f64).sqrt() as i32;
            if dy.abs() >= inner {
                self.fill(cx - outer_dx, cy + dy, outer_dx * 2 + 1, 1, color);
            } else {
                let inner_dx = ((inner * inner - dy * dy).max(0) as f64).sqrt() as i32;
                self.fill(cx - outer_dx, cy + dy, outer_dx - inner_dx + 1, 1, color);
                self.fill(cx + inner_dx, cy + dy, outer_dx - inner_dx + 1, 1, color);
            }
        }
    }

    fn thick_line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, width: i32, color: u32) {
        let steps = ((x1 - x0).abs().max((y1 - y0).abs())).max(1);
        for i in 0..=steps {
            let x = x0 + (x1 - x0) * i / steps;
            let y = y0 + (y1 - y0) * i / steps;
            self.disc(x, y, width / 2, color);
        }
    }
}

fn hand(canvas: &mut Canvas, cx: i32, cy: i32, angle: f64, len: i32, width: i32, color: u32) {
    let x = cx + (angle.sin() * len as f64) as i32;
    let y = cy - (angle.cos() * len as f64) as i32;
    canvas.thick_line(cx, cy, x, y, width, color);
}

fn draw_clock(canvas: &mut Canvas, cx: i32, cy: i32, r: i32, local_secs: f64) {
    // Static face (disc/ring/ticks/numerals) is cached per radius:
    // at 20 fps under TCG re-drawing it dominated the frame cost.
    thread_local! {
        static FACE_CACHE: std::cell::RefCell<Option<(i32, Vec<u32>)>> =
            const { std::cell::RefCell::new(None) };
    }
    let size = (r * 2 + 1) as usize;
    FACE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let stale = cache.as_ref().map(|(cr, _)| *cr != r).unwrap_or(true);
        if stale {
            let mut face = Canvas::new(size, size);
            face.px.iter_mut().for_each(|p| *p = WIN_FACE);
            let (fcx, fcy) = (r, r);
            face.disc(fcx, fcy, r, CLOCK_FACE);
            face.ring(fcx, fcy, r, 6, NAVY);
            face.ring(fcx, fcy, r - 10, 1, PANEL_EDGE);
            for i in 0..60 {
                let a = i as f64 * std::f64::consts::TAU / 60.0;
                let hour = i % 5 == 0;
                let inner = if hour { r - 34 } else { r - 22 };
                let x0 = fcx + (a.sin() * inner as f64) as i32;
                let y0 = fcy - (a.cos() * inner as f64) as i32;
                let x1 = fcx + (a.sin() * (r - 14) as f64) as i32;
                let y1 = fcy - (a.cos() * (r - 14) as f64) as i32;
                face.thick_line(x0, y0, x1, y1, if hour { 7 } else { 3 }, TEXT);
            }
            for (label, dx, dy) in [
                ("12", -20, -r + 44),
                ("3", r - 52, -10),
                ("6", -10, r - 66),
                ("9", -r + 36, -10),
            ] {
                face.text(fcx + dx, fcy + dy, label, TEXT, 2);
            }
            *cache = Some((r, face.px));
        }
        let (_, px) = cache.as_ref().unwrap();
        // Copy only the circular span of each face row, so the
        // corners outside the rim keep whatever background the
        // caller drew (deep navy fullscreen, ivory window, ...).
        // Copying the whole cached square left ivory corners
        // sticking out on the fullscreen clock.
        let blend = |a: u32, b: u32| -> u32 {
            let mix = |s: u32| (((a >> s) & 0xff) + ((b >> s) & 0xff)) / 2 << s;
            mix(16) | mix(8) | mix(0)
        };
        for row in 0..size {
            let dy_off = row as i32 - r;
            let dx = ((r * r - dy_off * dy_off).max(0) as f64).sqrt() as i32;
            let span_start = (r - dx) as usize;
            let span_end = (r + dx + 1) as usize;
            let src = &px[row * size..row * size + size];
            let x0 = cx - r + canvas.ox + canvas.tx;
            let y0 = cy - r + row as i32 + canvas.oy + canvas.ty;
            if y0 < 0 || y0 as usize >= canvas.h {
                continue;
            }
            let (mut lo, mut hi) = (0i32, canvas.w as i32);
            if let Some((clx, cly, clw, clh)) = canvas.clip {
                if y0 < cly || y0 >= cly + clh {
                    continue;
                }
                lo = lo.max(clx);
                hi = hi.min(clx + clw);
            }
            let start = (span_start as i32).max(lo - x0);
            let end = (span_end as i32).min(hi - x0);
            if end <= start {
                continue;
            }
            let (start, end) = (start as usize, end as usize);
            let dst = y0 as usize * canvas.w + (x0 + start as i32) as usize;
            let (edge_l, edge_r) = (canvas.px[dst], canvas.px[dst + (end - start) - 1]);
            canvas.px[dst..dst + (end - start)].copy_from_slice(&src[start..end]);
            // Soften the rim edge against the background (cheap AA).
            if end - start > 2 {
                if start == span_start {
                    canvas.px[dst] = blend(src[start], edge_l);
                }
                if end == span_end {
                    let i = dst + (end - start) - 1;
                    canvas.px[i] = blend(src[end - 1], edge_r);
                }
            }
        }
    });
    let secs = local_secs.rem_euclid(60.0);
    let mins = (local_secs / 60.0).rem_euclid(60.0);
    let hours = (local_secs / 3600.0).rem_euclid(12.0);
    hand(canvas, cx, cy, hours * std::f64::consts::TAU / 12.0, r * 52 / 100, 13, TEXT);
    hand(canvas, cx, cy, mins * std::f64::consts::TAU / 60.0, r * 76 / 100, 9, TEXT);
    // Smooth red second hand with counterweight (broadcast style).
    let sa = secs * std::f64::consts::TAU / 60.0;
    hand(canvas, cx, cy, sa, r * 86 / 100, 4, SIGNAL_RED);
    hand(canvas, cx, cy, sa + std::f64::consts::PI, r * 22 / 100, 7, SIGNAL_RED);
    canvas.disc(cx, cy, 11, SIGNAL_RED);
    canvas.disc(cx, cy, 5, CLOCK_FACE);
}

// ------------------------------------------------------ window system ----

type Rect = (i32, i32, i32, i32);

const TASKBAR_H: i32 = 44;
const TITLE_H: i32 = 30;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum App {
    Clock,
    Sync,
    History,
    Gps,
    Clients,
    Settings,
    Log,
    About,
    Fullscreen,
    Installer,
}

const APPS: [App; 10] = [
    App::Clock,
    App::Sync,
    App::History,
    App::Gps,
    App::Clients,
    App::Settings,
    App::Log,
    App::About,
    App::Fullscreen,
    App::Installer,
];

impl App {
    fn title(self) -> &'static str {
        match self {
            App::Clock => "マスタークロック",
            App::Sync => "同期状態",
            App::History => "履歴グラフ",
            App::Gps => "GPS・衛星",
            App::Clients => "クライアント",
            App::Settings => "設定",
            App::Log => "ログ",
            App::About => "バージョン情報",
            App::Fullscreen => "フルスクリーン時計",
            App::Installer => "インストーラー",
        }
    }
    fn icon_label(self) -> [&'static str; 2] {
        match self {
            App::Clock => ["マスター", "クロック"],
            App::Sync => ["同期状態", ""],
            App::History => ["履歴グラフ", ""],
            App::Gps => ["GPS・衛星", ""],
            App::Clients => ["クライアント", ""],
            App::Settings => ["設定", ""],
            App::Log => ["ログ", ""],
            App::About => ["バージョン", "情報"],
            App::Fullscreen => ["フルスクリーン", "時計"],
            App::Installer => ["インストーラー", ""],
        }
    }
    fn key_name(self) -> &'static str {
        match self {
            App::Clock => "clock",
            App::Sync => "sync",
            App::History => "history",
            App::Gps => "gps",
            App::Clients => "clients",
            App::Settings => "settings",
            App::Log => "log",
            App::About => "about",
            App::Fullscreen => "fullscreen",
            App::Installer => "installer",
        }
    }
    fn from_key_name(s: &str) -> Option<App> {
        APPS.iter().copied().find(|a| a.key_name() == s)
    }
    fn min_size(self) -> (i32, i32) {
        match self {
            App::Clock => (380, 400),
            _ => (340, 260),
        }
    }
    fn default_rect(self, sw: i32, sh: i32) -> Rect {
        let avail_h = sh - TASKBAR_H;
        let (x, y, w, h) = match self {
            App::Clock => (140, 24, 780, 640),
            App::Sync => (700, 56, 540, 460),
            App::History => (330, 120, 660, 430),
            App::Gps => (790, 130, 460, 500),
            App::Clients => (440, 190, 540, 390),
            App::Settings => (540, 90, 540, 500),
            App::Log => (260, 210, 700, 410),
            App::About => ((sw - 500) / 2, (avail_h - 380) / 2, 500, 380),
            App::Fullscreen => ((sw - 560) / 2, (avail_h - 420) / 2, 560, 420),
            App::Installer => (300, 70, 680, 560),
        };
        clamp_rect((x, y, w.min(sw - 16), h.min(avail_h - 12)), sw, sh)
    }
}

fn clamp_rect(r: Rect, sw: i32, sh: i32) -> Rect {
    let avail_h = (sh - TASKBAR_H).max(120);
    let w = r.2.clamp(240, sw.max(240));
    let h = r.3.clamp(180, avail_h);
    let x = r.0.clamp(-w + 120, (sw - 80).max(0));
    let y = r.1.clamp(0, (avail_h - 40).max(0));
    (x, y, w, h)
}

#[derive(Clone, Debug)]
struct Window {
    app: App,
    rect: Rect,
    restore: Rect,
    open: bool,
    minimized: bool,
    maximized: bool,
}

impl Window {
    fn new(app: App, sw: i32, sh: i32) -> Window {
        let rect = app.default_rect(sw, sh);
        Window { app, rect, restore: rect, open: false, minimized: false, maximized: false }
    }
    fn display_rect(&self, sw: i32, sh: i32) -> Rect {
        if self.maximized {
            (0, 0, sw, sh - TASKBAR_H)
        } else {
            self.rect
        }
    }
}

/// Window manager state. `wins` is in z-order, bottom first; the
/// focused window is the topmost open, non-minimized one unless
/// explicitly tracked otherwise.
struct Wm {
    wins: Vec<Window>,
    focus: Option<App>,
    start_open: bool,
    start_sel: usize,
    icon_sel: Option<App>,
    /// Fullscreen clock overlay (covers desktop/taskbar).
    fullscreen: bool,
    fs_dim: bool,
    /// Installer wizard state.
    inst_sel: Option<String>,
    inst_migrate: bool,
    inst_ack: bool,
}

impl Wm {
    fn new(sw: i32, sh: i32) -> Wm {
        let mut wm = Wm {
            wins: APPS.iter().map(|a| Window::new(*a, sw, sh)).collect(),
            focus: None,
            start_open: false,
            start_sel: 0,
            icon_sel: None,
            fullscreen: false,
            fs_dim: false,
            inst_sel: None,
            inst_migrate: true,
            inst_ack: false,
        };
        wm.open_app(App::Clock);
        wm
    }

    fn win(&self, app: App) -> &Window {
        self.wins.iter().find(|w| w.app == app).unwrap()
    }
    fn win_mut(&mut self, app: App) -> &mut Window {
        self.wins.iter_mut().find(|w| w.app == app).unwrap()
    }

    fn raise(&mut self, app: App) {
        if let Some(i) = self.wins.iter().position(|w| w.app == app) {
            let w = self.wins.remove(i);
            self.wins.push(w);
        }
        self.focus = Some(app);
    }

    fn open_app(&mut self, app: App) {
        {
            let w = self.win_mut(app);
            w.open = true;
            w.minimized = false;
        }
        self.raise(app);
        self.start_open = false;
        if app == App::Fullscreen {
            self.fullscreen = true;
            println!("[gui] fullscreen clock on");
        }
    }

    fn close_app(&mut self, app: App) {
        {
            let w = self.win_mut(app);
            w.open = false;
            w.minimized = false;
            w.maximized = false;
            w.rect = w.restore;
        }
        self.refocus();
    }

    fn minimize_app(&mut self, app: App) {
        self.win_mut(app).minimized = true;
        self.refocus();
    }

    fn toggle_max(&mut self, app: App) {
        let w = self.win_mut(app);
        if w.maximized {
            w.maximized = false;
            w.rect = w.restore;
        } else {
            w.restore = w.rect;
            w.maximized = true;
        }
        w.minimized = false;
        self.raise(app);
    }

    fn refocus(&mut self) {
        self.focus = self
            .wins
            .iter()
            .rev()
            .find(|w| w.open && !w.minimized)
            .map(|w| w.app);
    }

    /// Alt+Tab / Tab: cycle focus through open windows.
    fn cycle_focus(&mut self) {
        let open: Vec<App> = self
            .wins
            .iter()
            .filter(|w| w.open)
            .map(|w| w.app)
            .collect();
        if open.is_empty() {
            return;
        }
        let next = match self.focus {
            Some(f) => {
                let i = open.iter().position(|a| *a == f).unwrap_or(0);
                open[(i + 1) % open.len()]
            }
            None => open[0],
        };
        self.open_app(next);
    }

    fn clock_visible(&self) -> bool {
        let w = self.win(App::Clock);
        w.open && !w.minimized
    }
}

// Window layout persistence (/data/windows.conf, key=value lines:
// app=x,y,w,h,open,min,max ; z-order is line order, bottom first).
fn render_windows_conf(wm: &Wm) -> String {
    let mut out = String::from("# TokiOS window layout\n");
    for w in &wm.wins {
        let r = if w.maximized { w.restore } else { w.rect };
        out.push_str(&format!(
            "{}={},{},{},{},{},{},{}\n",
            w.app.key_name(),
            r.0, r.1, r.2, r.3,
            w.open as u8, w.minimized as u8, w.maximized as u8
        ));
    }
    out
}

fn apply_windows_conf(wm: &mut Wm, text: &str, sw: i32, sh: i32) {
    let mut order: Vec<App> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let Some(app) = App::from_key_name(key.trim()) else { continue };
        let nums: Vec<i32> = value
            .split(',')
            .map(|v| v.trim().parse().unwrap_or(0))
            .collect();
        if nums.len() < 7 {
            continue;
        }
        let rect = clamp_rect((nums[0], nums[1], nums[2], nums[3]), sw, sh);
        let w = wm.win_mut(app);
        w.rect = rect;
        w.restore = rect;
        w.open = nums[4] != 0;
        w.minimized = nums[5] != 0;
        w.maximized = nums[6] != 0;
        order.push(app);
    }
    if !order.is_empty() {
        wm.wins.sort_by_key(|w| order.iter().position(|a| *a == w.app).unwrap_or(usize::MAX));
        if !wm.wins.iter().any(|w| w.open) {
            wm.open_app(App::Clock);
        } else {
            wm.refocus();
        }
    }
}

// ------------------------------------------------------------- snapshot ----

/// 1 Hz cached snapshot of everything the windows display. The GUI
/// never touches chrony directly; it reads these clones.
struct Snap {
    tracking: state::Tracking,
    sources: Vec<state::Source>,
    clients: Vec<state::Client>,
    gps: state::GpsState,
    ip: String,
    settings: crate::settings::Settings,
    lock: state::LockState,
    pin: String,
    history: Vec<crate::history::Point>,
    history_len: usize,
    log: Vec<String>,
    selfcheck: Option<(u32, f64, f64, i64)>,
    persistence: bool,
    chrony_running: bool,
    cert_fp: String,
    update: crate::update::UpdateStatus,
    install: crate::installer::InstallStatus,
    disks: Vec<crate::installer::DiskInfo>,
}

impl Snap {
    fn take(prev: Option<&Snap>, want_history: bool, want_log: bool, want_disks: bool) -> Snap {
        let shared = state::shared();
        let history_len = crate::history::len();
        let history = if want_history
            && prev.map(|p| p.history.len() != history_len).unwrap_or(true)
        {
            crate::history::snapshot()
        } else {
            prev.map(|p| p.history.clone()).unwrap_or_default()
        };
        // Bind each clone to a local first: lock guards created
        // inside a struct literal live until the end of the whole
        // expression, so lock_state() below would self-deadlock
        // trying to re-lock tracking/sources/gps.
        let tracking = shared.tracking.lock().unwrap().clone();
        let sources = shared.sources.lock().unwrap().clone();
        let clients = shared.clients.lock().unwrap().clone();
        let gps = shared.gps.lock().unwrap().clone();
        let ip = shared.ip.lock().unwrap().clone().unwrap_or_else(|| "-".into());
        let settings = crate::settings::get();
        let lock = state::lock_state();
        let pin = crate::web::pin();
        let log = if want_log {
            shared.log.lock().unwrap().clone()
        } else {
            prev.map(|p| p.log.clone()).unwrap_or_default()
        };
        let selfcheck = *shared.selfcheck.lock().unwrap();
        let persistence = *shared.persistence_data.lock().unwrap();
        let chrony_running = *shared.chrony_running.lock().unwrap();
        let cert_fp = crate::tls::fingerprint();
        let update = crate::update::status_cached();
        let install = crate::installer::status();
        let disks = if want_disks {
            crate::installer::list_disks()
        } else {
            prev.map(|p| p.disks.clone()).unwrap_or_default()
        };
        Snap {
            tracking,
            sources,
            clients,
            gps,
            ip,
            settings,
            lock,
            pin,
            history,
            history_len,
            log,
            selfcheck,
            persistence,
            chrony_running,
            cert_fp,
            update,
            install,
            disks,
        }
    }
}

fn lock_colors(lock: &state::LockState) -> (u32, u32) {
    match lock {
        state::LockState::GpsLock | state::LockState::UpstreamLock => {
            (LED_GREEN, LED_GREEN_HI)
        }
        state::LockState::Holdover => (LED_AMBER, 0xff_d8_80),
        state::LockState::Unlock => (LED_RED, 0xff_9a_90),
    }
}

fn local_time(snap: &Snap) -> (f64, i64, i32, i32, i32) {
    // (local seconds-of-day float, days, hh, mm, ss)
    let local_f = state::unix_now_f64() + snap.settings.tz_offset_min as f64 * 60.0;
    let days = (local_f.floor() as i64).div_euclid(86400);
    let sod = local_f.rem_euclid(86400.0);
    (sod, days, (sod / 3600.0) as i32, ((sod % 3600.0) / 60.0) as i32, (sod % 60.0) as i32)
}

fn fmt_us(s: f64) -> String {
    state::fmt_offset(s).replace('\u{b5}', "u")
}

/// Truncate to a pixel width with an ellipsis marker.
fn truncate_px(s: &str, max_w: i32) -> String {
    if text_width(s, 1) <= max_w {
        return s.to_string();
    }
    let mut out = String::new();
    for ch in s.chars() {
        if text_width(&out, 1) + text_width(&ch.to_string(), 1) + 10 > max_w {
            break;
        }
        out.push(ch);
    }
    out.push_str("..");
    out
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Action {
    RegenPin,
    ToggleWeb,
    RegenCert,
    Install,
    Reboot,
    Shutdown,
}

// ---------------------------------------------------------------- icons ----

/// Line with a square stamp of `stamp` px (1 = hairline). The
/// disc-stamped thick_line cannot go below 3 px, which swamps a
/// 26 px icon, so the logo mark uses this instead.
fn icon_line(c: &mut Canvas, x0: i32, y0: i32, x1: i32, y1: i32, stamp: i32, color: u32) {
    let steps = ((x1 - x0).abs().max((y1 - y0).abs())).max(1);
    let off = stamp / 2;
    for i in 0..=steps {
        let x = x0 + (x1 - x0) * i / steps;
        let y = y0 + (y1 - y0) * i / steps;
        c.fill(x - off, y - off, stamp, stamp, color);
    }
}

/// TokiOS logo mark: a broadcast master clock (ivory face, navy
/// rim, tick marks, black 10:10 hands, red second hand on 12) with
/// a red PPS pulse (dot + radiating arcs) at the upper right, so it
/// reads as Stratum 1 / PPS and not a generic clock. Drawn in code
/// at any size; stroke widths are tuned to stay legible at the
/// 26 px start-button size. Transparent background: callers
/// provide the surface colour.
fn draw_tokios_icon(c: &mut Canvas, x: i32, y: i32, s: i32) {
    let sf = s as f64;
    // Clock sits slightly low-left, leaving the upper-right corner
    // for the PPS pulse.
    let cx = x as f64 + sf * 0.43;
    let cy = y as f64 + sf * 0.55;
    let r = sf * 0.40;
    let (icx, icy) = (cx.round() as i32, cy.round() as i32);
    let stamp = |frac: f64, min: i32| ((sf * frac).round() as i32).max(min);
    // Rim and face.
    c.disc(icx, icy, r.round() as i32, NAVY);
    c.disc(icx, icy, (r * 0.80).round() as i32, CLOCK_FACE);
    if s >= 44 {
        c.ring(icx, icy, (r * 0.72).round() as i32, 1, PANEL_EDGE);
    }
    // Tick marks: bold cardinals, small others.
    for i in 0..12 {
        let a = i as f64 * std::f64::consts::TAU / 12.0;
        let cardinal = i % 3 == 0;
        let inner = if cardinal { r * 0.56 } else { r * 0.64 };
        let outer = r * 0.76;
        let x0 = (cx + a.sin() * inner).round() as i32;
        let y0 = (cy - a.cos() * inner).round() as i32;
        let x1 = (cx + a.sin() * outer).round() as i32;
        let y1 = (cy - a.cos() * outer).round() as i32;
        let w = if cardinal { stamp(0.055, 2) } else { stamp(0.028, 1) };
        icon_line(c, x0, y0, x1, y1, w, TEXT);
    }
    // Hands at 10:10, red second hand straight up on 12 with a
    // short counterweight (broadcast master-clock style).
    let hand_to = |c: &mut Canvas, angle_deg: f64, len: f64, w: i32, color: u32| {
        let a = angle_deg.to_radians();
        let x1 = (cx + a.sin() * len).round() as i32;
        let y1 = (cy - a.cos() * len).round() as i32;
        icon_line(c, icx, icy, x1, y1, w, color);
    };
    let hand_w = stamp(0.085, 2);
    hand_to(c, 305.0, r * 0.50, hand_w, TEXT);
    hand_to(c, 60.0, r * 0.68, hand_w, TEXT);
    let sec_w = stamp(0.018, 1);
    hand_to(c, 0.0, r * 0.80, sec_w, SIGNAL_RED);
    hand_to(c, 180.0, r * 0.24, if s >= 44 { sec_w + 1 } else { sec_w }, SIGNAL_RED);
    c.disc(icx, icy, stamp(0.045, 1), SIGNAL_RED);
    if s >= 44 {
        c.disc(icx, icy, stamp(0.02, 1), CLOCK_FACE);
    }
    // PPS pulse: red dot at upper right with arcs radiating from
    // the clock rim toward it (one arc at small sizes, where two
    // would merge into a blob).
    let pulse_a = 45.0_f64.to_radians(); // measured from 12, clockwise
    let arc_w = stamp(0.016, 1);
    let arcs: &[f64] = if s >= 44 { &[1.14, 1.34] } else { &[1.16] };
    for &arc_frac in arcs {
        let arc_r = r * arc_frac;
        let steps = 24;
        let mut prev: Option<(i32, i32)> = None;
        for i in 0..=steps {
            let a = pulse_a + (-0.62 + 1.24 * i as f64 / steps as f64);
            let px = (cx + a.sin() * arc_r).round() as i32;
            let py = (cy - a.cos() * arc_r).round() as i32;
            if let Some((qx, qy)) = prev {
                icon_line(c, qx, qy, px, py, arc_w, SIGNAL_RED);
            }
            prev = Some((px, py));
        }
    }
    let dot_r = stamp(0.07, 2);
    let dx = (cx + pulse_a.sin() * r * 1.55).round() as i32;
    let dy = (cy - pulse_a.cos() * r * 1.55).round() as i32;
    c.disc(dx, dy, dot_r, SIGNAL_RED);
    if s >= 44 {
        c.disc(dx - dot_r / 3, dy - dot_r / 3, (dot_r / 3).max(1), 0xff_d9_d4);
    }
}

/// Small original glyph per app, drawn in a square tile at (x,y,s).
fn draw_app_icon(c: &mut Canvas, app: App, x: i32, y: i32, s: i32) {
    c.fill(x, y, s, s, CLOCK_FACE);
    c.bevel_raised(x, y, s, s, false);
    let (cx, cy) = (x + s / 2, y + s / 2);
    match app {
        App::Clock => {
            c.ring(cx, cy, s / 2 - 4, 3, NAVY);
            c.thick_line(cx, cy, cx, cy - s / 4, 3, TEXT);
            c.thick_line(cx, cy, cx + s / 5, cy + s / 8, 3, TEXT);
            c.thick_line(cx, cy, cx - s / 6, cy - s / 5, 2, SIGNAL_RED);
            c.disc(cx, cy, 2, SIGNAL_RED);
        }
        App::Sync => {
            // Two opposing arrows (sync).
            c.thick_line(x + 7, cy - 6, x + s - 10, cy - 6, 3, NAVY);
            c.thick_line(x + s - 10, cy - 6, x + s - 16, cy - 11, 3, NAVY);
            c.thick_line(x + s - 10, cy - 6, x + s - 16, cy - 1, 3, NAVY);
            c.thick_line(x + s - 7, cy + 7, x + 10, cy + 7, 3, SIGNAL_RED);
            c.thick_line(x + 10, cy + 7, x + 16, cy + 2, 3, SIGNAL_RED);
            c.thick_line(x + 10, cy + 7, x + 16, cy + 12, 3, SIGNAL_RED);
        }
        App::History => {
            c.fill(x + 6, y + 6, 2, s - 12, MUTED);
            c.fill(x + 6, y + s - 8, s - 12, 2, MUTED);
            let pts = [(8, 24), (14, 16), (20, 20), (26, 10), (32, 14)];
            let scale = s as f32 / 40.0;
            for pair in pts.windows(2) {
                let (x0, y0) = (x + (pair[0].0 as f32 * scale) as i32, y + (pair[0].1 as f32 * scale) as i32);
                let (x1, y1) = (x + (pair[1].0 as f32 * scale) as i32, y + (pair[1].1 as f32 * scale) as i32);
                c.thick_line(x0, y0, x1, y1, 3, NAVY);
            }
            c.disc(x + s - 8, y + 12, 3, SIGNAL_RED);
        }
        App::Gps => {
            c.ring(cx, cy, s / 3, 2, NAVY);
            c.disc(cx, cy, 4, SIGNAL_RED);
            for (dx, dy) in [(-1, -1), (1, -1), (-1, 1), (1, 1)] {
                c.disc(cx + dx * s / 3, cy + dy * s / 3, 3, LED_GREEN);
            }
            c.fill(cx - 1, y + 4, 2, 6, NAVY);
        }
        App::Clients => {
            for (dx, col) in [(-s / 5, NAVY), (s / 5, SIGNAL_RED)] {
                c.disc(cx + dx, cy - s / 6, s / 7, col);
                c.fill(cx + dx - s / 6, cy + 2, s / 3, s / 4, col);
            }
        }
        App::Settings => {
            c.ring(cx, cy, s / 4, 4, NAVY);
            for i in 0..8 {
                let a = i as f64 * std::f64::consts::TAU / 8.0;
                let x0 = cx + (a.sin() * (s / 4) as f64) as i32;
                let y0 = cy - (a.cos() * (s / 4) as f64) as i32;
                let x1 = cx + (a.sin() * (s / 2 - 5) as f64) as i32;
                let y1 = cy - (a.cos() * (s / 2 - 5) as f64) as i32;
                c.thick_line(x0, y0, x1, y1, 4, NAVY);
            }
            c.disc(cx, cy, 3, SIGNAL_RED);
        }
        App::Log => {
            for i in 0..4 {
                let ly = y + 9 + i * (s - 16) / 3;
                c.fill(x + 8, ly, s - 16 - (i % 2) * 7, 3, if i == 0 { SIGNAL_RED } else { MUTED });
            }
        }
        App::About => {
            c.ring(cx, cy, s / 2 - 5, 3, NAVY);
            c.disc(cx, cy - s / 5, 3, SIGNAL_RED);
            c.fill(cx - 2, cy - s / 12, 5, s / 3, NAVY);
        }
        App::Fullscreen => {
            // Corner brackets + clock hands.
            for (dx, dy) in [(-1, -1), (1, -1), (-1, 1), (1, 1)] {
                let x0 = cx + dx * (s / 2 - 6);
                let y0 = cy + dy * (s / 2 - 6);
                c.thick_line(x0, y0, x0 - dx * 8, y0, 3, NAVY);
                c.thick_line(x0, y0, x0, y0 - dy * 8, 3, NAVY);
            }
            c.thick_line(cx, cy, cx, cy - s / 5, 3, TEXT);
            c.thick_line(cx, cy, cx + s / 6, cy + s / 8, 3, SIGNAL_RED);
            c.disc(cx, cy, 2, SIGNAL_RED);
        }
        App::Installer => {
            // Disk platter + down arrow.
            c.ring(cx, cy + 3, s / 3, 3, NAVY);
            c.disc(cx, cy + 3, 3, NAVY);
            c.thick_line(cx, y + 5, cx, cy - 2, 4, SIGNAL_RED);
            c.thick_line(cx - 6, cy - 8, cx, cy - 1, 3, SIGNAL_RED);
            c.thick_line(cx + 6, cy - 8, cx, cy - 1, 3, SIGNAL_RED);
        }
    }
}

fn desktop_icon_rect(i: usize, sh: i32) -> Rect {
    // Two columns if the screen is short.
    let per_col = ((sh - TASKBAR_H - 16) / 88).max(1) as usize;
    let col = i / per_col;
    let row = i % per_col;
    (10 + col as i32 * 112, 12 + row as i32 * 88, 104, 84)
}

fn draw_desktop(c: &mut Canvas, wm: &Wm, snap: &Snap) {
    // Background cache: grid + watermark + icons only change with
    // icon selection, so cache the rendered desktop rows and copy
    // them each frame instead of re-drawing thousands of fills.
    thread_local! {
        static CACHE: std::cell::RefCell<Option<(usize, usize, Option<App>, Vec<u32>)>> =
            const { std::cell::RefCell::new(None) };
    }
    let rows = (c.h as i32 - TASKBAR_H).max(0) as usize;
    let hit = CACHE.with(|cache| {
        let cache = cache.borrow();
        match &*cache {
            Some((w, h, sel, px)) if *w == c.w && *h == c.h && *sel == wm.icon_sel => {
                c.px[..rows * c.w].copy_from_slice(&px[..rows * c.w]);
                true
            }
            _ => false,
        }
    });
    if hit {
        return;
    }
    draw_desktop_uncached(c, wm, snap);
    CACHE.with(|cache| {
        *cache.borrow_mut() = Some((
            c.w,
            c.h,
            wm.icon_sel,
            c.px[..rows * c.w].to_vec(),
        ));
    });
}

fn draw_desktop_uncached(c: &mut Canvas, wm: &Wm, snap: &Snap) {
    let (sw, sh) = (c.w as i32, c.h as i32);
    // Deep-navy studio wall with a subtle grid and a big 時 watermark.
    c.fill(0, 0, sw, sh - TASKBAR_H, DESKTOP);
    let mut gx = 0;
    while gx < sw {
        c.fill(gx, 0, 1, sh - TASKBAR_H, DESKTOP_GRID);
        gx += 48;
    }
    let mut gy = 0;
    while gy < sh - TASKBAR_H {
        c.fill(0, gy, sw, 1, DESKTOP_GRID);
        gy += 48;
    }
    // Watermark: large 時 glyph, slightly lighter than the wall.
    let wm_x = sw - 210;
    let wm_y = sh - TASKBAR_H - 210;
    if wm_x > 200 {
        c.text(wm_x, wm_y, "時", 0x1d_38_5a, 11);
    }
    c.text(sw - 330, 18, "TokiOS（時OS）", 0x9f_b8_d8, 1);
    c.text_right(sw - 24, 18, &format!("v{}", state::VERSION), 0x9f_b8_d8, 1);
    let _ = snap;
    for (i, app) in APPS.iter().enumerate() {
        let r = desktop_icon_rect(i, sh);
        let selected = wm.icon_sel == Some(*app);
        if selected {
            c.fill(r.0, r.1, r.2, r.3, SELECT_BG);
            c.border(r.0, r.1, r.2, r.3, 0x7d_a8_d8);
        }
        draw_app_icon(c, *app, r.0 + (r.2 - 40) / 2, r.1 + 2, 40);
        for (j, line) in app.icon_label().iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let tw = text_width(line, 1);
            let tx = r.0 + (r.2 - tw) / 2;
            let ty = r.1 + 44 + j as i32 * 20;
            if !selected {
                c.text(tx + 1, ty + 1, line, 0x08_14_24, 1);
            }
            c.text(tx, ty, line, TITLE_TEXT, 1);
        }
    }
}

// --------------------------------------------------------------- taskbar ----

fn start_button_rect(sh: i32) -> Rect {
    (4, sh - TASKBAR_H + 4, 132, TASKBAR_H - 8)
}

fn tray_rect(sw: i32, sh: i32) -> Rect {
    (sw - 236, sh - TASKBAR_H + 5, 230, TASKBAR_H - 10)
}

fn task_button_rects(wm: &Wm, sw: i32, sh: i32) -> Vec<(App, Rect)> {
    let open: Vec<App> = APPS
        .iter()
        .copied()
        .filter(|a| wm.win(*a).open)
        .collect();
    if open.is_empty() {
        return Vec::new();
    }
    let x0 = 144;
    let avail = (tray_rect(sw, sh).0 - 8 - x0).max(80);
    let bw = (avail / open.len() as i32).clamp(64, 210);
    open.iter()
        .enumerate()
        .map(|(i, app)| {
            (
                *app,
                (x0 + i as i32 * (bw + 4), sh - TASKBAR_H + 4, bw, TASKBAR_H - 8),
            )
        })
        .collect()
}

fn draw_button(c: &mut Canvas, r: Rect, label: &str, pressed: bool, hover: bool) {
    c.fill(r.0, r.1, r.2, r.3, if hover && !pressed { FACE_LIGHT } else { WIN_FACE });
    if pressed {
        c.bevel_sunken(r.0, r.1, r.2, r.3, true);
    } else {
        c.bevel_raised(r.0, r.1, r.2, r.3, true);
    }
    let off = if pressed { 1 } else { 0 };
    let label = truncate_px(label, r.2 - 14);
    let tw = text_width(&label, 1);
    c.text(r.0 + (r.2 - tw) / 2 + off, r.1 + (r.3 - 20) / 2 + off, &label, TEXT, 1);
}

fn draw_taskbar(c: &mut Canvas, wm: &Wm, snap: &Snap, mouse: (i32, i32), mouse_down: bool) {
    let (sw, sh) = (c.w as i32, c.h as i32);
    let ty = sh - TASKBAR_H;
    c.fill(0, ty, sw, TASKBAR_H, WIN_FACE);
    c.fill(0, ty, sw, 1, HILIGHT);
    c.fill(0, ty + 1, sw, 1, FACE_LIGHT);
    c.fill(0, ty + 2, sw, 1, PANEL_EDGE);
    // Start button: master-clock icon + スタート.
    let sr = start_button_rect(sh);
    let hover = inside(mouse.0, mouse.1, sr);
    let pressed = wm.start_open || (hover && mouse_down);
    c.fill(sr.0, sr.1, sr.2, sr.3, WIN_FACE);
    if pressed {
        c.bevel_sunken(sr.0, sr.1, sr.2, sr.3, true);
    } else {
        c.bevel_raised(sr.0, sr.1, sr.2, sr.3, true);
    }
    let off = if pressed { 1 } else { 0 };
    draw_tokios_icon(c, sr.0 + 6 + off, sr.1 + 5 + off, 26);
    c.text_bold(sr.0 + 40 + off, sr.1 + (sr.3 - 20) / 2 + off, "スタート", TEXT, 1);
    // Task buttons.
    for (app, r) in task_button_rects(wm, sw, sh) {
        let w = wm.win(app);
        let focused = wm.focus == Some(app) && !w.minimized;
        let hover = inside(mouse.0, mouse.1, r);
        let pressed = focused || (hover && mouse_down);
        c.fill(r.0, r.1, r.2, r.3, if hover && !pressed { FACE_LIGHT } else { WIN_FACE });
        if pressed {
            c.bevel_sunken(r.0, r.1, r.2, r.3, true);
        } else {
            c.bevel_raised(r.0, r.1, r.2, r.3, true);
        }
        let off = if pressed { 1 } else { 0 };
        draw_app_icon(c, app, r.0 + 5 + off, r.1 + 5 + off, 26);
        let label = truncate_px(app.title(), r.2 - 42);
        let col = if w.minimized { MUTED } else { TEXT };
        if focused {
            c.text_bold(r.0 + 37 + off, r.1 + (r.3 - 20) / 2 + off, &label, col, 1);
        } else {
            c.text(r.0 + 37 + off, r.1 + (r.3 - 20) / 2 + off, &label, col, 1);
        }
    }
    draw_tray(c, snap);
}

fn draw_tray(c: &mut Canvas, snap: &Snap) {
    let (sw, sh) = (c.w as i32, c.h as i32);
    // Tray: LOCK LED + stratum + clock (seconds flip on the boundary
    // because frames are scheduled on 50 ms boundaries).
    let tr = tray_rect(sw, sh);
    c.field(tr.0, tr.1, tr.2, tr.3, FACE);
    let (led, led_hi) = lock_colors(&snap.lock);
    c.led(tr.0 + 16, tr.1 + tr.3 / 2, 6, led, led_hi);
    let (_sod, _d, hh, mm, ss) = local_time(snap);
    let tray = format!(
        "{} S{}  {:02}:{:02}:{:02}",
        snap.lock.label(),
        snap.tracking.stratum,
        hh, mm, ss
    );
    c.text(tr.0 + 30, tr.1 + (tr.3 - 20) / 2, &tray, TEXT, 1);
}

// ------------------------------------------------------------ start menu ----

#[derive(Clone, Copy, PartialEq)]
enum StartAction {
    Open(App),
    Reboot,
    Shutdown,
    Separator,
}

fn start_items() -> Vec<(String, Option<App>, StartAction)> {
    let mut items: Vec<(String, Option<App>, StartAction)> = APPS
        .iter()
        .map(|a| (a.title().to_string(), Some(*a), StartAction::Open(*a)))
        .collect();
    items.push((String::new(), None, StartAction::Separator));
    items.push(("再起動".into(), None, StartAction::Reboot));
    items.push(("シャットダウン".into(), None, StartAction::Shutdown));
    items
}

const START_W: i32 = 330;
const START_BANNER_W: i32 = 40;
const START_ITEM_H: i32 = 40;

fn start_menu_rect(sh: i32) -> Rect {
    let mh: i32 = start_items()
        .iter()
        .map(|(_, _, a)| if *a == StartAction::Separator { 13 } else { START_ITEM_H })
        .sum::<i32>()
        + 8;
    (2, sh - TASKBAR_H - mh, START_W, mh)
}

fn start_item_rects(sh: i32) -> Vec<Rect> {
    let menu = start_menu_rect(sh);
    let mut rects = Vec::new();
    let mut iy = menu.1 + 4;
    for (_, _, a) in start_items() {
        let ih = if a == StartAction::Separator { 13 } else { START_ITEM_H };
        rects.push((menu.0 + START_BANNER_W, iy, menu.2 - START_BANNER_W - 4, ih));
        iy += ih;
    }
    rects
}

fn draw_start_menu(c: &mut Canvas, wm: &Wm) {
    if !wm.start_open {
        return;
    }
    let sh = c.h as i32;
    let menu = start_menu_rect(sh);
    c.fill(menu.0 + 5, menu.1 + 5, menu.2, menu.3, 0x08_14_24);
    c.fill(menu.0, menu.1, menu.2, menu.3, WIN_FACE);
    c.bevel_raised(menu.0, menu.1, menu.2, menu.3, true);
    for i in 0..START_BANNER_W - 4 {
        let t = i as f32 / START_BANNER_W as f32;
        c.fill(menu.0 + 3 + i, menu.1 + 3, 1, menu.3 - 6, lerp_color(NAVY, TITLE_ACTIVE_END, t));
    }
    draw_tokios_icon(c, menu.0 + 8, menu.1 + menu.3 - 44, 26);
    for (i, ch) in "TokiOS".chars().enumerate() {
        let ty = menu.1 + menu.3 - 78 - i as i32 * 22;
        if ty < menu.1 + 6 {
            break;
        }
        c.text_bold(menu.0 + 14, ty, &ch.to_string(), TITLE_TEXT, 1);
    }
    let rects = start_item_rects(sh);
    for (i, ((label, app, action), r)) in start_items().iter().zip(rects.iter()).enumerate() {
        if *action == StartAction::Separator {
            c.fill(r.0 + 6, r.1 + 6, r.2 - 12, 1, SHADOW);
            c.fill(r.0 + 6, r.1 + 7, r.2 - 12, 1, HILIGHT);
            continue;
        }
        let selected = i == wm.start_sel;
        if selected {
            c.fill(r.0, r.1, r.2, r.3, SELECT_BG);
        }
        if let Some(app) = app {
            draw_app_icon(c, *app, r.0 + 6, r.1 + 4, 32);
        } else {
            // Power glyph for reboot/shutdown.
            let (cx, cy) = (r.0 + 22, r.1 + r.3 / 2);
            c.ring(cx, cy, 11, 3, if selected { TITLE_TEXT } else { SIGNAL_RED });
            c.fill(cx - 2, cy - 15, 4, 12, if selected { TITLE_TEXT } else { SIGNAL_RED });
        }
        let color = if selected { TITLE_TEXT } else { TEXT };
        c.text(r.0 + 50, r.1 + (r.3 - 20) / 2, label, color, 1);
    }
}

// ---------------------------------------------------------- window frame ----

fn title_btn_rects(win: Rect) -> [Rect; 3] {
    let (bw, bh) = (26, 22);
    let mut out = [(0, 0, 0, 0); 3];
    for i in 0..3 {
        out[i] = (
            win.0 + win.2 - 6 - (3 - i as i32) * (bw + 2),
            win.1 + (TITLE_H - bh) / 2,
            bw,
            bh,
        );
    }
    out
}

fn draw_window_frame(
    c: &mut Canvas,
    win: &Window,
    rect: Rect,
    focused: bool,
    mouse: (i32, i32),
    mouse_down: bool,
) {
    if !win.maximized {
        c.fill(rect.0 + 6, rect.1 + 6, rect.2, rect.3, 0x08_14_24);
    }
    c.fill(rect.0, rect.1, rect.2, rect.3, WIN_FACE);
    c.bevel_raised(rect.0, rect.1, rect.2, rect.3, true);
    // Title bar.
    let (tx, ty, tw) = (rect.0 + 4, rect.1 + 4, rect.2 - 8);
    if focused {
        for i in 0..tw {
            let t = i as f32 / tw.max(1) as f32;
            c.fill(tx + i, ty, 1, TITLE_H - 4, lerp_color(TITLE_ACTIVE, TITLE_ACTIVE_END, t));
        }
    } else {
        c.fill(tx, ty, tw, TITLE_H - 4, TITLE_INACTIVE);
    }
    draw_app_icon(c, win.app, tx + 3, ty + 2, 22);
    let title = truncate_px(win.app.title(), tw - 130);
    c.text_bold(tx + 32, ty + 3, &title, TITLE_TEXT, 1);
    // Min / max-restore / close buttons.
    for (i, r) in title_btn_rects(rect).iter().enumerate() {
        let hover = inside(mouse.0, mouse.1, *r);
        let pressed = hover && mouse_down;
        let bg = if i == 2 && hover { SIGNAL_RED } else { WIN_FACE };
        c.fill(r.0, r.1, r.2, r.3, bg);
        if pressed {
            c.bevel_sunken(r.0, r.1, r.2, r.3, false);
        } else {
            c.bevel_raised(r.0, r.1, r.2, r.3, false);
        }
        let glyph = if i == 2 && hover { TITLE_TEXT } else { TEXT };
        let (cx, cy) = (r.0 + r.2 / 2, r.1 + r.3 / 2);
        match i {
            0 => c.fill(cx - 5, cy + 4, 10, 3, glyph),
            1 => {
                if win.maximized {
                    c.border(cx - 2, cy - 7, 9, 9, glyph);
                    c.fill(cx - 2, cy - 7, 9, 2, glyph);
                    c.border(cx - 7, cy - 2, 9, 9, glyph);
                    c.fill(cx - 7, cy - 2, 9, 2, glyph);
                } else {
                    c.border(cx - 6, cy - 6, 12, 12, glyph);
                    c.fill(cx - 6, cy - 6, 12, 3, glyph);
                }
            }
            _ => {
                c.thick_line(cx - 5, cy - 5, cx + 5, cy + 5, 3, glyph);
                c.thick_line(cx + 5, cy - 5, cx - 5, cy + 5, 3, glyph);
            }
        }
    }
    // Resize grip (bottom-right corner).
    if !win.maximized {
        for i in 0..3 {
            let o = 4 + i * 5;
            c.thick_line(
                rect.0 + rect.2 - o,
                rect.1 + rect.3 - 4,
                rect.0 + rect.2 - 4,
                rect.1 + rect.3 - o,
                2,
                SHADOW,
            );
        }
    }
}

fn content_rect(rect: Rect) -> Rect {
    (rect.0 + 6, rect.1 + TITLE_H + 2, rect.2 - 12, rect.3 - TITLE_H - 8)
}

// ------------------------------------------------------------ app views ----
// Each view draws inside `r` (content rect, screen coords). The
// canvas clip is set to `r` by the caller.

fn rows(c: &mut Canvas, x: i32, y: i32, w: i32, items: &[(&str, String)], row_h: i32) {
    rows_lw(c, x, y, w, items, row_h, 190);
}

fn rows_lw(c: &mut Canvas, x: i32, y: i32, w: i32, items: &[(&str, String)], row_h: i32,
           label_w: i32) {
    for (i, (k, v)) in items.iter().enumerate() {
        let ry = y + i as i32 * row_h;
        c.text(x, ry, k, MUTED, 1);
        c.text(x + label_w, ry, &truncate_px(v, w - label_w), TEXT, 1);
    }
}

fn view_clock(c: &mut Canvas, r: Rect, snap: &Snap) {
    let (sod, days, hh, mm, ss) = local_time(snap);
    let (yy, mo, dd) = crate::nmea::civil_from_days(days);
    let weekday = ["日", "月", "火", "水", "木", "金", "土"][((days % 7 + 4) % 7) as usize];
    let side = r.2 >= 560;
    let (cx, cy, rad) = if side {
        // Reserve ~310 px for the info column on the right.
        let rad = ((r.3 / 2 - 16).min((r.2 - 330) / 2).min(250)).max(70);
        (r.0 + rad + 18, r.1 + r.3 / 2, rad)
    } else {
        let rad = ((r.2 / 2 - 24).min(r.3 / 2 - 60)).max(60);
        (r.0 + r.2 / 2, r.1 + rad + 12, rad)
    };
    draw_clock(c, cx, cy, rad, sod);
    let ix = if side { cx + rad + 26 } else { r.0 + 18 };
    let iw = r.0 + r.2 - ix - 10;
    let mut iy = if side { r.1 + 22 } else { cy + rad + 14 };
    let ms = ((sod.fract()) * 1000.0) as i32;
    let digital = format!("{hh:02}:{mm:02}:{ss:02}.{ms:03}");
    c.text(ix, iy, &digital, TEXT, 2);
    iy += 46;
    c.text(ix, iy, &format!("{yy}年{mo}月{dd}日（{weekday}） JST"), MUTED, 1);
    iy += 34;
    let (led, led_hi) = lock_colors(&snap.lock);
    c.led(ix + 11, iy + 10, 9, led, led_hi);
    c.text_bold(
        ix + 30,
        iy,
        &format!("{}  Stratum {}", snap.lock.label(), snap.tracking.stratum),
        TEXT,
        1,
    );
    iy += 32;
    let items: Vec<(&str, String)> = vec![
        ("参照源", if snap.tracking.ref_name.is_empty() { "-".into() } else { snap.tracking.ref_name.clone() }),
        ("オフセット", fmt_us(snap.tracking.system_offset_s)),
        ("周波数補正", format!("{:.3} ppm", snap.tracking.freq_ppm)),
    ];
    // Narrow info column: stack label/value tighter.
    for (k, v) in &items {
        c.text(ix, iy, k, MUTED, 1);
        c.text(ix + 120, iy, &truncate_px(v, iw - 120), TEXT, 1);
        iy += 24;
    }
    iy += 8;
    if snap.settings.web_enabled {
        c.text(ix, iy, "Web GUI", MUTED, 1);
        iy += 24;
        c.text(ix, iy, &truncate_px(&format!("https://{}:{}/", snap.ip, snap.settings.https_port), iw), NAVY, 1);
        iy += 24;
        c.text(ix, iy, &format!("PIN {}", snap.pin), NAVY, 1);
    } else {
        c.text(ix, iy, "Web GUI 無効", MUTED, 1);
    }
    if snap.settings.mock_upstream {
        c.text(ix, iy + 26, "[MOCK上流ON]", SIGNAL_RED, 1);
    }
}

fn view_sync(c: &mut Canvas, r: Rect, snap: &Snap) {
    let t = &snap.tracking;
    let (led, led_hi) = lock_colors(&snap.lock);
    c.led(r.0 + 16, r.1 + 16, 9, led, led_hi);
    c.text_bold(
        r.0 + 34,
        r.1 + 6,
        &format!("{}  Stratum {}  参照源 {}", snap.lock.label(), t.stratum,
                  if t.ref_name.is_empty() { "-" } else { &t.ref_name }),
        TEXT,
        1,
    );
    let items: Vec<(&str, String)> = vec![
        ("システムオフセット", fmt_us(t.system_offset_s)),
        ("RMSオフセット", fmt_us(t.rms_offset_s)),
        ("最終オフセット", fmt_us(t.last_offset_s)),
        ("周波数補正", format!("{:.3} ppm (skew {:.3})", t.freq_ppm, t.skew_ppm)),
        ("Root delay", fmt_us(t.root_delay_s)),
        ("Root dispersion", fmt_us(t.root_dispersion_s)),
        ("更新間隔", format!("{:.1} s", t.update_interval_s)),
        ("うるう秒", if t.leap.is_empty() { "-".into() } else { t.leap.clone() }),
        ("chronyd", if snap.chrony_running { "稼働中".into() } else { "停止".into() }),
        ("NTP自己診断", match snap.selfcheck {
            Some((s, off, delay, _)) => format!("Stratum {s} / {} / delay {}", fmt_us(off), fmt_us(delay)),
            None => "未実施".into(),
        }),
    ];
    rows(c, r.0 + 14, r.1 + 42, r.2 - 28, &items, 23);
    let sy = r.1 + 42 + items.len() as i32 * 23 + 14;
    c.text_bold(r.0 + 14, sy, "同期源一覧", NAVY, 1);
    let hy = sy + 26;
    c.fill(r.0 + 10, hy, r.2 - 20, 22, NAVY);
    for (dx, label) in [(8, "状態"), (52, "名前"), (250, "Stratum"), (340, "Reach"), (420, "オフセット")] {
        if r.0 + dx < r.0 + r.2 - 40 {
            c.text(r.0 + 10 + dx, hy + 1, label, TITLE_TEXT, 1);
        }
    }
    let mut y = hy + 26;
    if snap.sources.is_empty() {
        c.text(r.0 + 18, y, "（同期源なし）", MUTED, 1);
    }
    for s in &snap.sources {
        if y > r.1 + r.3 - 24 {
            break;
        }
        let state_col = if s.state == "*" { LED_GREEN } else { TEXT };
        c.text(r.0 + 18, y, &format!("{}{}", s.mode, s.state), state_col, 1);
        c.text(r.0 + 62, y, &truncate_px(&s.name, 180), TEXT, 1);
        c.text(r.0 + 260, y, &s.stratum.to_string(), TEXT, 1);
        c.text(r.0 + 350, y, &format!("{:o}", s.reach), TEXT, 1);
        c.text(r.0 + 430, y, &fmt_us(s.offset_s), TEXT, 1);
        y += 22;
    }
    if snap.settings.mock_upstream {
        c.text(r.0 + 14, r.1 + r.3 - 24, "[MOCK上流ON: 試験用モックに同期中]", SIGNAL_RED, 1);
    }
}

fn view_history(c: &mut Canvas, r: Rect, snap: &Snap) {
    let points = &snap.history;
    c.text_bold(r.0 + 14, r.1 + 8, "オフセット履歴（10秒間隔・24時間）", NAVY, 1);
    let (gx, gy, gw, gh) = (r.0 + 14, r.1 + 40, r.2 - 28, (r.3 - 130).max(60));
    c.fill(gx, gy, gw, gh, 0xfb_fa_f6);
    c.border(gx, gy, gw, gh, PANEL_EDGE);
    for f in [0.25f32, 0.5, 0.75] {
        let ly = gy + (gh as f32 * f) as i32;
        c.fill(gx, ly, gw, 1, if f == 0.5 { SHADOW } else { PANEL_EDGE });
    }
    if points.len() >= 2 {
        let max_abs = points.iter().map(|p| p.offset_s.abs()).fold(1e-6f64, f64::max) * 1.2;
        let mut prev: Option<(i32, i32)> = None;
        for (i, p) in points.iter().enumerate() {
            let px = gx + (i as i32 * gw / (points.len() - 1).max(1) as i32);
            let py = gy + gh / 2 - (p.offset_s / max_abs * (gh / 2 - 4) as f64) as i32;
            if let Some((ox, oy)) = prev {
                c.thick_line(ox, oy, px, py, 2, NAVY);
            }
            prev = Some((px, py));
        }
        c.text(gx + 6, gy + 4, &fmt_us(max_abs), MUTED, 1);
        c.text(gx + 6, gy + gh - 24, &fmt_us(-max_abs), MUTED, 1);
        let n = points.len() as f64;
        let avg = points.iter().map(|p| p.offset_s).sum::<f64>() / n;
        let rms = (points.iter().map(|p| p.offset_s * p.offset_s).sum::<f64>() / n).sqrt();
        let last = points[points.len() - 1];
        let stats = format!(
            "点数 {}  現在 {}  平均 {}  RMS {}  Stratum {}",
            points.len(),
            fmt_us(last.offset_s),
            fmt_us(avg),
            fmt_us(rms),
            last.stratum
        );
        c.text(r.0 + 14, gy + gh + 12, &truncate_px(&stats, r.2 - 28), TEXT, 1);
        c.text(
            r.0 + 14,
            gy + gh + 38,
            &format!("周波数補正 {:.3} ppm", last.freq_ppm),
            MUTED,
            1,
        );
    } else {
        c.text(gx + 12, gy + gh / 2 - 10, "記録中…（10秒間隔）", MUTED, 1);
        c.text(r.0 + 14, gy + gh + 12, &format!("点数 {}", points.len()), TEXT, 1);
    }
}

fn view_gps(c: &mut Canvas, r: Rect, snap: &Snap) {
    let gps = &snap.gps;
    let (title, title_col) = match &gps.mode {
        state::GpsMode::None => ("GPS未接続".to_string(), LED_RED),
        state::GpsMode::Mock => ("モックGPS（試験用）".to_string(), SIGNAL_RED),
        state::GpsMode::Real(dev) => (format!("GPS接続中 {dev}"), LED_GREEN),
    };
    c.led(r.0 + 16, r.1 + 16, 9, title_col, 0xff_ff_ff);
    c.text_bold(r.0 + 34, r.1 + 6, &title, TEXT, 1);
    if matches!(gps.mode, state::GpsMode::None) {
        let lines = [
            "上流NTPのみで同期しています。",
            "PPSピン付きGPSモジュールを接続すると",
            "Stratum 1 になります。",
            "",
            "推奨: 秋月 GT-502MGG-N（1PPS出力）",
            "      + AE-UM232R（FTDI・DCD#）",
            "配線は HARDWARE.md を参照。",
        ];
        for (i, line) in lines.iter().enumerate() {
            c.text(r.0 + 18, r.1 + 52 + i as i32 * 26, line, TEXT, 1);
        }
        return;
    }
    let items: Vec<(&str, String)> = vec![
        ("fix", if gps.fix_valid { "有効".into() } else { "無効".into() }),
        ("衛星 使用/可視", format!("{}/{}", gps.sats_used, gps.sats_visible)),
        ("HDOP", gps.hdop.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".into())),
        ("緯度", gps.lat_deg.map(|v| format!("{v:.6}")).unwrap_or_else(|| "-".into())),
        ("経度", gps.lon_deg.map(|v| format!("{v:.6}")).unwrap_or_else(|| "-".into())),
        ("PPS", if gps.pps_present { "あり (/dev/pps0)".into() } else { "なし".into() }),
    ];
    let info_w = (r.2 * 45 / 100).max(240);
    rows_lw(c, r.0 + 14, r.1 + 48, info_w, &items, 25, 128);
    if matches!(gps.mode, state::GpsMode::Mock) {
        c.text(r.0 + 14, r.1 + 48 + items.len() as i32 * 25 + 10,
               "MOCK: chronyには未接続", SIGNAL_RED, 1);
        c.text(r.0 + 14, r.1 + 48 + items.len() as i32 * 25 + 36,
               "Stratum 1ではありません", SIGNAL_RED, 1);
    }
    // Sky plot (polar): centre = zenith, edge = horizon, N up.
    let plot_r = ((r.3 - 90) / 2).min((r.2 - info_w - 40) / 2).max(50);
    let pcx = r.0 + info_w + 20 + plot_r;
    let pcy = r.1 + 48 + plot_r;
    c.disc(pcx, pcy, plot_r, 0xfb_fa_f6);
    for f in [1.0f32, 0.66, 0.33] {
        c.ring(pcx, pcy, (plot_r as f32 * f) as i32, 1, PANEL_EDGE);
    }
    c.fill(pcx - plot_r, pcy, plot_r * 2, 1, PANEL_EDGE);
    c.fill(pcx, pcy - plot_r, 1, plot_r * 2, PANEL_EDGE);
    c.text(pcx - 5, pcy - plot_r - 22, "N", NAVY, 1);
    c.text(pcx + plot_r + 4, pcy - 10, "E", NAVY, 1);
    c.text(pcx - 5, pcy + plot_r + 2, "S", NAVY, 1);
    c.text(pcx - plot_r - 14, pcy - 10, "W", NAVY, 1);
    for sat in &gps.sats {
        let az = sat.az_deg.to_radians();
        let rr = (90.0 - sat.el_deg.clamp(0.0, 90.0)) / 90.0 * plot_r as f64;
        let sx = pcx + (az.sin() * rr) as i32;
        let sy = pcy - (az.cos() * rr) as i32;
        let col = if sat.used { LED_GREEN } else { SHADOW };
        c.disc(sx, sy, 7, col);
        c.ring(sx, sy, 7, 1, NAVY);
        let label = sat.prn.to_string();
        c.text(sx + 9, sy - 9, &label, if sat.used { TEXT } else { MUTED }, 1);
    }
    c.text(pcx - plot_r, pcy + plot_r + 24, "緑=使用中 灰=可視のみ", MUTED, 1);
}

fn view_clients(c: &mut Canvas, r: Rect, snap: &Snap) {
    c.text_bold(
        r.0 + 14,
        r.1 + 8,
        &format!("NTPクライアント（{}件）", snap.clients.len()),
        NAVY,
        1,
    );
    let hy = r.1 + 40;
    c.fill(r.0 + 10, hy, r.2 - 20, 22, NAVY);
    for (dx, label) in [(8, "IPアドレス"), (220, "リクエスト"), (350, "ドロップ"), (450, "最終")] {
        if r.0 + dx < r.0 + r.2 - 60 {
            c.text(r.0 + 10 + dx, hy + 1, label, TITLE_TEXT, 1);
        }
    }
    let mut y = hy + 28;
    if snap.clients.is_empty() {
        c.text(r.0 + 18, y, "まだクライアントはいません。", MUTED, 1);
        c.text(r.0 + 18, y + 26,
               &truncate_px(&format!("他のPCのNTPサーバーを {} に設定してください。", snap.ip), r.2 - 36),
               MUTED, 1);
    }
    for cl in &snap.clients {
        if y > r.1 + r.3 - 24 {
            break;
        }
        c.text(r.0 + 18, y, &cl.ip, TEXT, 1);
        c.text(r.0 + 230, y, &cl.requests.to_string(), TEXT, 1);
        c.text(r.0 + 360, y, &cl.drops.to_string(), TEXT, 1);
        c.text(r.0 + 460, y, &format!("{}s前", cl.last_s), TEXT, 1);
        y += 23;
    }
}

fn settings_buttons(r: Rect) -> Vec<(Rect, Action, String)> {
    let bw = ((r.2 - 44) / 3).max(120);
    vec![
        ((r.0 + 14, r.1 + r.3 - 58, bw, 42), Action::RegenPin, "PIN再発行 [P]".into()),
        ((r.0 + 22 + bw, r.1 + r.3 - 58, bw, 42), Action::ToggleWeb, "Web GUI ON/OFF [W]".into()),
        ((r.0 + 30 + bw * 2, r.1 + r.3 - 58, bw, 42), Action::RegenCert, "証明書再生成".into()),
    ]
}

fn view_settings(c: &mut Canvas, r: Rect, snap: &Snap, mouse: (i32, i32), mouse_down: bool) {
    let s = &snap.settings;
    let items: Vec<(&str, String)> = vec![
        ("ホスト名", s.hostname.clone()),
        ("IPアドレス", snap.ip.clone()),
        ("上流NTP", s.upstream.join(", ")),
        ("許可LAN", s.allow_lan.join(", ")),
        ("GPSデバイス", s.gps_device.clone()),
        ("PPSオフセット校正", format!("{} us", s.pps_offset_us)),
        ("アンテナ遅延", format!("{} ns", s.antenna_delay_ns)),
        ("Web GUI", if s.web_enabled {
            format!("有効 https://{}:{}/  PIN {}", snap.ip, s.https_port, snap.pin)
        } else {
            "無効".into()
        }),
        ("HWタイムスタンプ", if s.hwtimestamp { "有効".into() } else { "無効".into() }),
        ("モック上流", if s.mock_upstream { "ON（試験用）".into() } else { "OFF".into() }),
        ("永続化", if snap.persistence { "TOKIDATA（ディスク）".into() } else { "RAMのみ".into() }),
        ("証明書SHA-256", snap.cert_fp.clone()),
        ("起動スロット", format!("{} (A:v{} B:v{})",
            if snap.update.booted_slot.is_empty() { "?".into() } else { snap.update.booted_slot.to_ascii_uppercase() },
            if snap.update.version_a.is_empty() { "-".into() } else { snap.update.version_a.clone() },
            if snap.update.version_b.is_empty() { "-".into() } else { snap.update.version_b.clone() })),
    ];
    rows(c, r.0 + 14, r.1 + 14, r.2 - 28, &items, 25);
    let note_y = r.1 + 14 + items.len() as i32 * 25 + 12;
    c.text(r.0 + 14, note_y, "詳細設定（上流・校正など）はWeb GUIで編集できます。", MUTED, 1);
    for (br, _action, label) in settings_buttons(r) {
        let hover = inside(mouse.0, mouse.1, br);
        draw_button(c, br, &label, hover && mouse_down, hover);
    }
}

fn view_log(c: &mut Canvas, r: Rect, snap: &Snap) {
    c.fill(r.0 + 8, r.1 + 8, r.2 - 16, r.3 - 16, 0x14_1c_28);
    c.bevel_sunken(r.0 + 8, r.1 + 8, r.2 - 16, r.3 - 16, true);
    let line_h = 21;
    let max_lines = ((r.3 - 32) / line_h).max(1) as usize;
    let start = snap.log.len().saturating_sub(max_lines);
    for (i, line) in snap.log[start..].iter().enumerate() {
        let text = truncate_px(line, r.2 - 40);
        c.text(r.0 + 16, r.1 + 14 + i as i32 * line_h, &text, 0xc8_e6_c8, 1);
    }
    if snap.log.is_empty() {
        c.text(r.0 + 16, r.1 + 14, "（ログなし）", MUTED, 1);
    }
}

fn view_about(c: &mut Canvas, r: Rect, snap: &Snap) {
    draw_tokios_icon(c, r.0 + 18, r.1 + 14, 56);
    c.text(r.0 + 90, r.1 + 14, "TokiOS（時OS）", TEXT, 2);
    c.text(r.0 + 90, r.1 + 58, &format!("v{}  NTP特化OS", state::VERSION), MUTED, 1);
    let uptime = (state::unix_now() - state::shared().boot_unix).max(0);
    let items: Vec<(&str, String)> = vec![
        ("構成", "最小Linux + 自作Rust init/GUI".into()),
        ("時刻規律", "chrony 4.9 / gpsd 3.27".into()),
        ("稼働時間", format!("{}時間{}分{}秒", uptime / 3600, (uptime % 3600) / 60, uptime % 60)),
        ("永続化", if snap.persistence { "TOKIDATA".into() } else { "RAMのみ".into() }),
        ("起動スロット", format!("{} (A:v{} B:v{})",
            if snap.update.booted_slot.is_empty() { "?".into() } else { snap.update.booted_slot.to_ascii_uppercase() },
            if snap.update.version_a.is_empty() { "-".into() } else { snap.update.version_a.clone() },
            if snap.update.version_b.is_empty() { "-".into() } else { snap.update.version_b.clone() })),
        ("証明書SHA-256", snap.cert_fp.clone()),
        ("ライセンス", "MIT (c) 2026 zya2".into()),
    ];
    rows(c, r.0 + 18, r.1 + 96, r.2 - 36, &items, 25);
    let ky = r.1 + 96 + items.len() as i32 * 25 + 16;
    c.text_bold(r.0 + 18, ky, "ショートカット", NAVY, 1);
    let keys = [
        "1-9,0: アプリを開く  Tab: ウィンドウ切替",
        "F4: 閉じる  F9: 最小化  F11: 最大化",
        "P: PIN再発行  W: Web GUI  R: 再起動  S: 終了",
        "アイコンはダブルクリックで起動",
    ];
    for (i, line) in keys.iter().enumerate() {
        c.text(r.0 + 18, ky + 28 + i as i32 * 24, line, TEXT, 1);
    }
}


/// Fullscreen clock preview window: the real display is the
/// overlay (draw_fullscreen); this window explains + launches it.
fn view_fullscreen(c: &mut Canvas, r: Rect, snap: &Snap, wm: &Wm, mouse: (i32, i32), mouse_down: bool) {
    let (sod, days, hh, mm, ss) = local_time(snap);
    let ms = (sod.fract() * 1000.0) as i32;
    let (yy, mo, dd) = crate::nmea::civil_from_days(days);
    c.fill(r.0 + 10, r.1 + 10, r.2 - 20, 150, DESKTOP);
    c.border(r.0 + 10, r.1 + 10, r.2 - 20, 150, NAVY);
    let digital = format!("{hh:02}:{mm:02}:{ss:02}.{ms:03}");
    let tw = text_width(&digital, 3);
    c.text(r.0 + (r.2 - tw) / 2, r.1 + 34, &digital, CLOCK_FACE, 3);
    let date = format!("{yy}年{mo}月{dd}日  {} Stratum {}", snap.lock.label(), snap.tracking.stratum);
    let tw = text_width(&date, 1);
    c.text(r.0 + (r.2 - tw) / 2, r.1 + 112, &date, 0x9f_b8_d8, 1);
    let lines = [
        "画面全体に時刻を表示します（タスクバーも覆います）。",
        "終了: Esc / クリック / 任意のキー",
        "D: 減光切替（焼き付き対策に数分ごとに数pxずれます）",
    ];
    for (i, line) in lines.iter().enumerate() {
        c.text(r.0 + 18, r.1 + 182 + i as i32 * 26, line, TEXT, 1);
    }
    for (br, label) in fullscreen_buttons(r, wm.fs_dim) {
        let hover = inside(mouse.0, mouse.1, br);
        draw_button(c, br, &label, hover && mouse_down, hover);
    }
}

fn fullscreen_buttons(r: Rect, dim: bool) -> Vec<(Rect, String)> {
    vec![
        ((r.0 + 18, r.1 + r.3 - 62, 260, 46), "フルスクリーン表示 [Enter]".into()),
        ((r.0 + 292, r.1 + r.3 - 62, 220, 46),
         if dim { "減光: ON [D]".into() } else { "減光: OFF [D]".into() }),
    ]
}

/// True fullscreen overlay: deep-navy field, huge ivory digital
/// time with ms, analog master clock, date + LOCK status line.
/// Content shifts a few px every minute (burn-in mitigation);
/// dim mode lowers brightness. Drawn every 50 ms frame.
fn draw_fullscreen(c: &mut Canvas, snap: &Snap, dim: bool) {
    let (sw, sh) = (c.w as i32, c.h as i32);
    let (sod, days, hh, mm, ss) = local_time(snap);
    let ms = (sod.fract() * 1000.0) as i32;
    let (yy, mo, dd) = crate::nmea::civil_from_days(days);
    let weekday = ["日", "月", "火", "水", "木", "金", "土"][((days % 7 + 4) % 7) as usize];
    // Burn-in orbit: shift by up to +-6 px, changing each minute.
    let minute = (sod / 60.0) as i64;
    let ox = ((minute % 5) - 2) as i32 * 3;
    let oy = (((minute / 5) % 5) - 2) as i32 * 3;
    let bg = if dim { 0x0a_16_26 } else { DESKTOP };
    let fg = if dim { 0x8a_94_a8 } else { CLOCK_FACE };
    let sub = if dim { 0x5a_6a_82 } else { 0x9f_b8_d8 };
    c.fill(0, 0, sw, sh, bg);
    // Analog master clock on the left when there is room.
    let analog = sw >= 1000;
    let text_x0 = if analog { sw * 42 / 100 } else { 0 };
    if analog {
        let rad = (sh / 2 - 70).min(sw * 20 / 100).max(90);
        draw_clock(c, sw * 21 / 100 + ox, sh / 2 + oy, rad, sod);
    }
    let cx = text_x0 + (sw - text_x0) / 2 + ox;
    // Huge digital time: pick scale to fit the text area.
    let digital = format!("{hh:02}:{mm:02}:{ss:02}");
    let ms_text = format!(".{ms:03}");
    let avail = sw - text_x0 - 40;
    let mut scale = 9;
    while scale > 3 && text_width(&digital, scale) + text_width(&ms_text, scale - 3) > avail {
        scale -= 1;
    }
    let dw = text_width(&digital, scale) + text_width(&ms_text, scale - 3);
    let dy = sh / 2 - scale * 14 + oy;
    let mut x = cx - dw / 2;
    x += c.text(x, dy, &digital, fg, scale);
    c.text(x, dy + scale * 8, &ms_text, SIGNAL_RED, scale - 3);
    // Red second-progress bar under the digits.
    let bar_w = dw;
    let bar_x = cx - bar_w / 2;
    let bar_y = dy + scale * 22 + 18;
    c.fill(bar_x, bar_y, bar_w, 5, 0x2a_44_66);
    c.fill(bar_x, bar_y, (bar_w as f64 * (ss as f64 + sod.fract()) / 60.0) as i32, 5, SIGNAL_RED);
    let date = format!("{yy}年{mo}月{dd}日（{weekday}） JST");
    let tw = text_width(&date, 2);
    c.text(cx - tw / 2, bar_y + 26, &date, fg, 2);
    let (led, led_hi) = lock_colors(&snap.lock);
    let status = format!(
        "{}  Stratum {}  オフセット {}  周波数補正 {:.3} ppm",
        snap.lock.label(),
        snap.tracking.stratum,
        fmt_us(snap.tracking.system_offset_s),
        snap.tracking.freq_ppm
    );
    let tw = text_width(&status, 1);
    c.led(cx - tw / 2 - 22, bar_y + 92, 8, led, led_hi);
    c.text(cx - tw / 2, bar_y + 82, &status, sub, 1);
    if snap.settings.mock_upstream {
        let warn = "[MOCK上流ON: 試験用モックに同期中]";
        let tw = text_width(warn, 1);
        c.text(cx - tw / 2, bar_y + 112, warn, SIGNAL_RED, 1);
    }
    let hint = "Esc / クリックで戻る   D: 減光";
    let tw = text_width(hint, 1);
    c.text(sw - tw - 18, sh - 34, hint, sub, 1);
    draw_tokios_icon(c, 16 + ox, sh - 52 + oy, 36);
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum InstAction {
    SelectDisk(usize),
    ToggleMigrate,
    ToggleAck,
    Install,
    Refresh,
}

fn installer_disk_rect(r: Rect, i: usize) -> Rect {
    (r.0 + 14, r.1 + 64 + i as i32 * 34, r.2 - 28, 32)
}

fn installer_buttons(r: Rect) -> Vec<(Rect, InstAction, String)> {
    vec![
        ((r.0 + 14, r.1 + r.3 - 118, 300, 34), InstAction::ToggleMigrate, String::new()),
        ((r.0 + 14, r.1 + r.3 - 78, 420, 34), InstAction::ToggleAck, String::new()),
        ((r.0 + 14, r.1 + r.3 - 40, 240, 36), InstAction::Install, "インストール".into()),
        ((r.0 + 268, r.1 + r.3 - 40, 160, 36), InstAction::Refresh, "再読込".into()),
    ]
}

fn view_installer(c: &mut Canvas, r: Rect, snap: &Snap, wm: &Wm, mouse: (i32, i32), mouse_down: bool) {
    c.text_bold(r.0 + 14, r.1 + 8, "内蔵ディスクへインストール", NAVY, 1);
    c.text(r.0 + 14, r.1 + 34,
           "対象ディスクは全消去されます。起動ディスクは選択できません。",
           SIGNAL_RED, 1);
    if snap.disks.is_empty() {
        c.text(r.0 + 18, r.1 + 76, "ディスクが見つかりません（再読込してください）", MUTED, 1);
    }
    for (i, disk) in snap.disks.iter().take(6).enumerate() {
        let dr = installer_disk_rect(r, i);
        let selected = wm.inst_sel.as_deref() == Some(disk.name.as_str());
        c.fill(dr.0, dr.1, dr.2, dr.3, if selected { SELECT_BG } else { FACE_LIGHT });
        c.border(dr.0, dr.1, dr.2, dr.3, PANEL_EDGE);
        let col = if selected { TITLE_TEXT } else if disk.eligible() { TEXT } else { MUTED };
        let label = format!(
            "/dev/{}  {}  {}{}",
            disk.name,
            disk.model,
            disk.size_label(),
            if disk.removable { " (リムーバブル)" } else { "" }
        );
        c.text(dr.0 + 10, dr.1 + 6, &truncate_px(&label, dr.2 - 20), col, 1);
        if let Some(reason) = &disk.blocked {
            c.text_right(dr.0 + dr.2 - 10, dr.1 + 6, reason, if selected { TITLE_TEXT } else { SIGNAL_RED }, 1);
        }
    }
    let st = &snap.install;
    let info_y = r.1 + 64 + 6 * 34 + 8;
    if st.phase == "running" || st.phase == "done" || st.phase == "failed" {
        c.text(r.0 + 14, info_y, &format!("{} ({}%)", st.stage, st.percent), TEXT, 1);
        let bar_w = r.2 - 28;
        c.fill(r.0 + 14, info_y + 26, bar_w, 12, 0x30_30_30);
        c.fill(r.0 + 14, info_y + 26, bar_w * st.percent as i32 / 100, 12,
               if st.phase == "failed" { SIGNAL_RED } else { LED_GREEN });
        for (i, line) in st.message.lines().take(3).enumerate() {
            c.text(r.0 + 14, info_y + 46 + i as i32 * 22,
                   &truncate_px(line, r.2 - 28), TEXT, 1);
        }
    } else if let Some(sel) = &wm.inst_sel {
        if let Some(disk) = snap.disks.iter().find(|d| &d.name == sel) {
            c.text(r.0 + 14, info_y,
                   &format!("構成: {}", crate::installer::layout_summary(disk.size_bytes)),
                   MUTED, 1);
        }
    }
    // Checkbox rows + buttons.
    for (br, action, label) in installer_buttons(r) {
        let hover = inside(mouse.0, mouse.1, br);
        match action {
            InstAction::ToggleMigrate | InstAction::ToggleAck => {
                let checked = if action == InstAction::ToggleMigrate { wm.inst_migrate } else { wm.inst_ack };
                c.fill(br.0, br.1 + 4, 22, 22, FACE_LIGHT);
                c.bevel_sunken(br.0, br.1 + 4, 22, 22, false);
                if checked {
                    c.thick_line(br.0 + 4, br.1 + 15, br.0 + 9, br.1 + 21, 3, LED_GREEN);
                    c.thick_line(br.0 + 9, br.1 + 21, br.0 + 18, br.1 + 7, 3, LED_GREEN);
                }
                let text = if action == InstAction::ToggleMigrate {
                    "設定・履歴・証明書を引き継ぐ [M]"
                } else {
                    "対象ディスクの全データ消去を理解した [C]"
                };
                c.text(br.0 + 32, br.1 + 6, text, TEXT, 1);
            }
            _ => draw_button(c, br, &label, hover && mouse_down, hover),
        }
    }
}

fn draw_app(c: &mut Canvas, app: App, r: Rect, snap: &Snap, wm: &Wm, mouse: (i32, i32), mouse_down: bool) {
    match app {
        App::Clock => view_clock(c, r, snap),
        App::Sync => view_sync(c, r, snap),
        App::History => view_history(c, r, snap),
        App::Gps => view_gps(c, r, snap),
        App::Clients => view_clients(c, r, snap),
        App::Settings => view_settings(c, r, snap, mouse, mouse_down),
        App::Log => view_log(c, r, snap),
        App::About => view_about(c, r, snap),
        App::Fullscreen => view_fullscreen(c, r, snap, wm, mouse, mouse_down),
        App::Installer => view_installer(c, r, snap, wm, mouse, mouse_down),
    }
}

// ------------------------------------------------------------- rendering ----

fn render_screen(
    c: &mut Canvas,
    wm: &Wm,
    snap: &Snap,
    mouse: (i32, i32),
    mouse_down: bool,
    confirm: Option<Action>,
    status_msg: &str,
) {
    let (sw, sh) = (c.w as i32, c.h as i32);
    c.tx = 0;
    c.ty = 0;
    c.clip = None;
    if wm.fullscreen {
        draw_fullscreen(c, snap, wm.fs_dim);
        return;
    }
    draw_desktop(c, wm, snap);
    for win in &wm.wins {
        if !win.open || win.minimized {
            continue;
        }
        let rect = win.display_rect(sw, sh);
        let focused = wm.focus == Some(win.app);
        draw_window_frame(c, win, rect, focused, mouse, mouse_down);
        let cr = content_rect(rect);
        c.clip = Some(cr);
        draw_app(c, win.app, cr, snap, wm, mouse, mouse_down);
        c.clip = None;
    }
    draw_taskbar(c, wm, snap, mouse, mouse_down);
    draw_start_menu(c, wm);
    if !status_msg.is_empty() {
        let tw = text_width(status_msg, 1) + 28;
        let r = ((sw - tw) / 2, sh - TASKBAR_H - 52, tw, 40);
        c.fill(r.0 + 4, r.1 + 4, r.2, r.3, 0x08_14_24);
        c.fill(r.0, r.1, r.2, r.3, WIN_FACE);
        c.bevel_raised(r.0, r.1, r.2, r.3, true);
        c.led(r.0 + 18, r.1 + r.3 / 2, 6, LED_GREEN, LED_GREEN_HI);
        c.text(r.0 + 32, r.1 + 10, status_msg, TEXT, 1);
    }
    if let Some(action) = confirm {
        c.dither(0x10_1c_2c);
        let (dw, dh) = (460, 180);
        let (dx, dy) = ((sw - dw) / 2, (sh - dh) / 2);
        c.fill(dx + 6, dy + 6, dw, dh, 0x08_14_24);
        c.fill(dx, dy, dw, dh, WIN_FACE);
        c.bevel_raised(dx, dy, dw, dh, true);
        for i in 0..dw - 8 {
            let t = i as f32 / (dw - 8) as f32;
            c.fill(dx + 4 + i, dy + 4, 1, 30, lerp_color(TITLE_ACTIVE, TITLE_ACTIVE_END, t));
        }
        c.text_bold(dx + 16, dy + 9, "確認", TITLE_TEXT, 1);
        draw_app_icon(c, App::About, dx + 22, dy + 56, 40);
        let msg = match action {
            Action::Reboot => "再起動しますか？",
            Action::Shutdown => "シャットダウンしますか？",
            Action::Install => "対象ディスクを全消去してインストールしますか？",
            _ => "",
        };
        c.text(dx + 84, dy + 66, msg, TEXT, 1);
        let (yes, no) = confirm_buttons(sw, sh);
        draw_button(c, yes, "はい [Y]", inside(mouse.0, mouse.1, yes) && mouse_down,
                    inside(mouse.0, mouse.1, yes));
        draw_button(c, no, "いいえ [N]", inside(mouse.0, mouse.1, no) && mouse_down,
                    inside(mouse.0, mouse.1, no));
    }
}

/// Clock-only frame: redraw just the master-clock window and the
/// taskbar (tray seconds) into the back buffer. Used for the 50 ms
/// smooth-second-hand frames when nothing else changed; the caller
/// blits only those two rectangles. Returns the rectangles, or
/// None when a full render is required (something overlaps the
/// clock window from above).
fn render_clock_only(
    c: &mut Canvas,
    wm: &Wm,
    snap: &Snap,
    mouse: (i32, i32),
    mouse_down: bool,
) -> Option<(Rect, Rect)> {
    let (sw, sh) = (c.w as i32, c.h as i32);
    let clock = wm.win(App::Clock);
    if !clock.open || clock.minimized {
        return None;
    }
    let rect = clock.display_rect(sw, sh);
    // Any window above the clock overlapping it forces full render.
    let mut above_clock = false;
    for win in &wm.wins {
        if win.app == App::Clock {
            above_clock = true;
            continue;
        }
        if !above_clock || !win.open || win.minimized {
            continue;
        }
        let r = win.display_rect(sw, sh);
        let overlap = r.0 < rect.0 + rect.2
            && r.0 + r.2 > rect.0
            && r.1 < rect.1 + rect.3
            && r.1 + r.3 > rect.1;
        if overlap {
            return None;
        }
    }
    let _ = (mouse, mouse_down);
    c.tx = 0;
    c.ty = 0;
    let cr = content_rect(rect);
    c.clip = Some(cr);
    c.fill(cr.0, cr.1, cr.2, cr.3, WIN_FACE);
    draw_app(c, App::Clock, cr, snap, wm, mouse, mouse_down);
    c.clip = None;
    draw_tray(c, snap);
    Some((cr, tray_rect(sw, sh)))
}

fn confirm_buttons(sw: i32, sh: i32) -> (Rect, Rect) {
    let (dw, dh) = (460, 180);
    let (dx, dy) = ((sw - dw) / 2, (sh - dh) / 2);
    (
        (dx + 70, dy + 118, 150, 42),
        (dx + 250, dy + 118, 150, 42),
    )
}

/// Signature of mouse-dependent visuals (hover highlights). Pure
/// cursor motion that does not change it must not re-render.
fn hover_signature(wm: &Wm, sw: i32, sh: i32, mouse: (i32, i32), mouse_down: bool,
                   confirm: Option<Action>) -> u64 {
    let mut sig: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |v: u64| {
        sig ^= v.wrapping_add(0x9e37_79b9_7f4a_7c15);
        sig = sig.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(mouse_down as u64);
    mix(wm.start_open as u64);
    mix(wm.start_sel as u64);
    mix(inside(mouse.0, mouse.1, start_button_rect(sh)) as u64);
    for (_app, r) in task_button_rects(wm, sw, sh) {
        mix(inside(mouse.0, mouse.1, r) as u64);
    }
    if wm.start_open {
        for r in start_item_rects(sh) {
            mix(inside(mouse.0, mouse.1, r) as u64);
        }
    }
    if let Some(_a) = confirm {
        let (yes, no) = confirm_buttons(sw, sh);
        mix(inside(mouse.0, mouse.1, yes) as u64);
        mix(inside(mouse.0, mouse.1, no) as u64);
        return sig;
    }
    // Topmost window under the cursor: title buttons + settings buttons.
    for win in wm.wins.iter().rev() {
        if !win.open || win.minimized {
            continue;
        }
        let rect = win.display_rect(sw, sh);
        if inside(mouse.0, mouse.1, rect) {
            mix(win.app as u64 + 1);
            for r in title_btn_rects(rect) {
                mix(inside(mouse.0, mouse.1, r) as u64);
            }
            if win.app == App::Settings {
                for (r, _, _) in settings_buttons(content_rect(rect)) {
                    mix(inside(mouse.0, mouse.1, r) as u64);
                }
            }
            if win.app == App::Fullscreen {
                for (r, _) in fullscreen_buttons(content_rect(rect), false) {
                    mix(inside(mouse.0, mouse.1, r) as u64);
                }
            }
            if win.app == App::Installer {
                for (r, _, _) in installer_buttons(content_rect(rect)) {
                    mix(inside(mouse.0, mouse.1, r) as u64);
                }
            }
            break;
        }
    }
    sig
}

// ------------------------------------------------------------------- run ----

enum Drag {
    Move { app: App, dx: i32, dy: i32 },
    Resize { app: App, start_mouse: (i32, i32), start_rect: Rect, right: bool, bottom: bool },
}

pub fn run() -> io::Result<()> {
    crate::sys::set_thread_nice(10);
    let mut fb = Fb::open()?;
    let vt = VtGraphics::acquire();
    let (tx, rx): (Sender<Input>, Receiver<Input>) = channel();
    spawn_input(tx);
    let (sw, sh) = (fb.w as i32, fb.h as i32);
    let mut canvas = Canvas::new(fb.w, fb.h);
    let mut wm = Wm::new(sw, sh);
    // Restore window layout from /data if present.
    let layout_path = crate::settings::data_dir().join("windows.conf");
    if let Ok(text) = std::fs::read_to_string(&layout_path) {
        apply_windows_conf(&mut wm, &text, sw, sh);
        println!("[gui] window layout restored from {}", layout_path.display());
    }
    let mut mouse = (sw / 2, sh / 2);
    let mut mouse_down = false;
    let mut abs_pointer = false;
    let mut alt_down = false;
    let mut confirm: Option<Action> = None;
    let mut status_msg = String::new();
    let mut status_until = Instant::now();
    let mut cursor_drawn: Option<(i32, i32)> = None;
    let mut drag: Option<Drag> = None;
    let mut last_icon_click: Option<(App, Instant)> = None;
    let mut last_title_click: Option<(App, Instant)> = None;
    let mut snap = Snap::take(None, true, true, true);
    let mut last_snap = Instant::now();
    let mut full_dirty = true;
    let mut save_layout_at: Option<Instant> = None;
    let mut hover_sig = 0u64;
    // Perf counters: scene render+blit vs cursor-layer update.
    let (mut perf_scene_us, mut perf_scene_n) = (0u64, 0u64);
    let (mut perf_cursor_us, mut perf_cursor_n) = (0u64, 0u64);
    let (mut perf_full_us, mut perf_full_n) = (0u64, 0u64);
    let mut last_perf_log = Instant::now();
    println!("[gui] window system running ({sw}x{sh}); 1-9,0=open Tab=switch F4=close P=PIN W=web R=reboot S=shutdown");

    loop {
        // Frame scheduling: 50 ms boundaries of the disciplined
        // clock while the master clock is visible (second flip +
        // smooth hand); otherwise wake at most every 250 ms (tray
        // clock still flips within a frame of the boundary via the
        // 1 Hz snapshot + boundary-aligned wait below).
        let now_f = state::unix_now_f64();
        let wait = if wm.clock_visible() || wm.fullscreen {
            let next = ((now_f * 20.0).floor() + 1.0) / 20.0;
            Duration::from_secs_f64((next - now_f).clamp(0.001, 0.05))
        } else {
            let next = now_f.floor() + 1.0;
            Duration::from_secs_f64((next - now_f).clamp(0.005, 0.25))
        };
        let mut events = Vec::new();
        if let Ok(e) = rx.recv_timeout(wait) {
            events.push(e);
        }
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }

        let mut acted: Option<Action> = None;
        let mut layout_changed = false;
        for event in events {
            match event {
                Input::MouseRel(dx, dy) => {
                    if !abs_pointer {
                        mouse.0 = (mouse.0 + dx).clamp(0, sw - 1);
                        mouse.1 = (mouse.1 + dy).clamp(0, sh - 1);
                    }
                }
                Input::MouseAbs(x, y, max_x, max_y) => {
                    abs_pointer = true;
                    if max_x > 0 && max_y > 0 {
                        mouse.0 = ((x as i64 * sw as i64 / max_x as i64) as i32).clamp(0, sw - 1);
                        mouse.1 = ((y as i64 * sh as i64 / max_y as i64) as i32).clamp(0, sh - 1);
                    }
                }
                Input::MouseButton(true) => {
                    mouse_down = true;
                    println!("[gui] click at {},{}", mouse.0, mouse.1);
                    if wm.fullscreen {
                        wm.fullscreen = false;
                        println!("[gui] fullscreen clock off (click)");
                        full_dirty = true;
                        continue;
                    }
                    if let Some(action) = confirm {
                        let (yes, no) = confirm_buttons(sw, sh);
                        if inside(mouse.0, mouse.1, yes) {
                            acted = Some(action);
                            confirm = None;
                        } else if inside(mouse.0, mouse.1, no) {
                            confirm = None;
                        }
                        full_dirty = true;
                        continue;
                    }
                    // Start button / taskbar.
                    if inside(mouse.0, mouse.1, start_button_rect(sh)) {
                        wm.start_open = !wm.start_open;
                        wm.start_sel = 0;
                        full_dirty = true;
                        continue;
                    }
                    if wm.start_open {
                        let items = start_items();
                        let mut handled = false;
                        for (i, r) in start_item_rects(sh).iter().enumerate() {
                            if inside(mouse.0, mouse.1, *r) {
                                handled = true;
                                match items[i].2 {
                                    StartAction::Open(app) => {
                                        wm.open_app(app);
                                        println!("[gui] open app={}", app.key_name());
                                        layout_changed = true;
                                    }
                                    StartAction::Reboot => {
                                        wm.start_open = false;
                                        confirm = Some(Action::Reboot);
                                    }
                                    StartAction::Shutdown => {
                                        wm.start_open = false;
                                        confirm = Some(Action::Shutdown);
                                    }
                                    StartAction::Separator => {}
                                }
                                break;
                            }
                        }
                        if !handled && mouse.1 < sh - TASKBAR_H {
                            wm.start_open = false;
                        }
                        full_dirty = true;
                        if handled {
                            continue;
                        }
                        // Click fell through to desktop/windows below
                        // only when it closed the menu; still process
                        // it as a normal click.
                    }
                    let mut on_task = false;
                    for (app, r) in task_button_rects(&wm, sw, sh) {
                        if inside(mouse.0, mouse.1, r) {
                            on_task = true;
                            let w = wm.win(app);
                            if w.minimized {
                                wm.open_app(app);
                                println!("[gui] restore app={}", app.key_name());
                            } else if wm.focus == Some(app) {
                                wm.minimize_app(app);
                                println!("[gui] minimize app={}", app.key_name());
                            } else {
                                wm.raise(app);
                                println!("[gui] focus app={}", app.key_name());
                            }
                            layout_changed = true;
                            full_dirty = true;
                            break;
                        }
                    }
                    if on_task || mouse.1 >= sh - TASKBAR_H {
                        continue;
                    }
                    // Windows, topmost first.
                    let mut hit_window = false;
                    let apps_top_first: Vec<App> =
                        wm.wins.iter().rev().map(|w| w.app).collect();
                    for app in apps_top_first {
                        let (open, minimized, maximized, rect) = {
                            let w = wm.win(app);
                            (w.open, w.minimized, w.maximized, w.display_rect(sw, sh))
                        };
                        if !open || minimized || !inside(mouse.0, mouse.1, rect) {
                            continue;
                        }
                        hit_window = true;
                        wm.raise(app);
                        // Title buttons.
                        let btns = title_btn_rects(rect);
                        if inside(mouse.0, mouse.1, btns[0]) {
                            wm.minimize_app(app);
                            println!("[gui] minimize app={}", app.key_name());
                            layout_changed = true;
                        } else if inside(mouse.0, mouse.1, btns[1]) {
                            wm.toggle_max(app);
                            println!("[gui] toggle-max app={}", app.key_name());
                            layout_changed = true;
                        } else if inside(mouse.0, mouse.1, btns[2]) {
                            wm.close_app(app);
                            println!("[gui] close app={}", app.key_name());
                            layout_changed = true;
                        } else if mouse.1 < rect.1 + TITLE_H + 2 {
                            // Title bar: drag, double-click = maximize.
                            let now = Instant::now();
                            let dbl = last_title_click
                                .map(|(a, t)| a == app && now.duration_since(t) < Duration::from_millis(450))
                                .unwrap_or(false);
                            last_title_click = Some((app, now));
                            if dbl && !maximized {
                                wm.toggle_max(app);
                                println!("[gui] toggle-max app={} (title dblclick)", app.key_name());
                                layout_changed = true;
                            } else if !maximized {
                                drag = Some(Drag::Move {
                                    app,
                                    dx: mouse.0 - rect.0,
                                    dy: mouse.1 - rect.1,
                                });
                            }
                        } else if !maximized
                            && (mouse.0 >= rect.0 + rect.2 - 8 || mouse.1 >= rect.1 + rect.3 - 8)
                        {
                            drag = Some(Drag::Resize {
                                app,
                                start_mouse: mouse,
                                start_rect: rect,
                                right: mouse.0 >= rect.0 + rect.2 - 8,
                                bottom: mouse.1 >= rect.1 + rect.3 - 8,
                            });
                        } else if app == App::Settings {
                            for (br, action, _label) in settings_buttons(content_rect(rect)) {
                                if inside(mouse.0, mouse.1, br) {
                                    acted = Some(action);
                                    break;
                                }
                            }
                        } else if app == App::Fullscreen {
                            let btns = fullscreen_buttons(content_rect(rect), wm.fs_dim);
                            if inside(mouse.0, mouse.1, btns[0].0) {
                                wm.fullscreen = true;
                                println!("[gui] fullscreen clock on");
                            } else if inside(mouse.0, mouse.1, btns[1].0) {
                                wm.fs_dim = !wm.fs_dim;
                                println!("[gui] fullscreen dim={}", wm.fs_dim);
                            }
                        } else if app == App::Installer {
                            let cr = content_rect(rect);
                            for (i, disk) in snap.disks.iter().take(6).enumerate() {
                                if inside(mouse.0, mouse.1, installer_disk_rect(cr, i)) {
                                    if disk.eligible() {
                                        wm.inst_sel = Some(disk.name.clone());
                                        wm.inst_ack = false;
                                        println!("[gui] installer select /dev/{}", disk.name);
                                    } else {
                                        println!("[gui] installer disk /dev/{} blocked", disk.name);
                                    }
                                }
                            }
                            for (br, iaction, _label) in installer_buttons(cr) {
                                if inside(mouse.0, mouse.1, br) {
                                    match iaction {
                                        InstAction::ToggleMigrate => wm.inst_migrate = !wm.inst_migrate,
                                        InstAction::ToggleAck => wm.inst_ack = !wm.inst_ack,
                                        InstAction::Refresh => {
                                            snap = Snap::take(Some(&snap), false, false, true);
                                        }
                                        InstAction::Install => {
                                            if wm.inst_sel.is_some() && wm.inst_ack {
                                                confirm = Some(Action::Install);
                                            } else {
                                                status_msg = "ディスク選択と消去確認チェックが必要です".into();
                                                status_until = Instant::now() + Duration::from_secs(6);
                                            }
                                        }
                                        InstAction::SelectDisk(_) => {}
                                    }
                                }
                            }
                        }
                        full_dirty = true;
                        break;
                    }
                    if hit_window {
                        continue;
                    }
                    // Desktop icons.
                    let mut hit_icon = false;
                    for (i, app) in APPS.iter().enumerate() {
                        if inside(mouse.0, mouse.1, desktop_icon_rect(i, sh)) {
                            hit_icon = true;
                            let now = Instant::now();
                            let dbl = last_icon_click
                                .map(|(a, t)| a == *app && now.duration_since(t) < Duration::from_millis(500))
                                .unwrap_or(false);
                            last_icon_click = Some((*app, now));
                            wm.icon_sel = Some(*app);
                            if dbl {
                                wm.open_app(*app);
                                println!("[gui] open app={} (icon dblclick)", app.key_name());
                                layout_changed = true;
                            }
                            full_dirty = true;
                            break;
                        }
                    }
                    if !hit_icon {
                        wm.icon_sel = None;
                        full_dirty = true;
                    }
                }
                Input::MouseButton(false) => {
                    mouse_down = false;
                    if let Some(d) = drag.take() {
                        let (app, kind) = match d {
                            Drag::Move { app, .. } => (app, "moved"),
                            Drag::Resize { app, .. } => (app, "resized"),
                        };
                        let r = wm.win(app).rect;
                        println!(
                            "[gui] {kind} app={} rect={},{},{},{}",
                            app.key_name(), r.0, r.1, r.2, r.3
                        );
                        layout_changed = true;
                        full_dirty = true;
                    }
                }
                Input::Key(code) => {
                    match code {
                        KEY_LEFTALT | KEY_RIGHTALT => alt_down = true,
                        _ => {}
                    }
                    if let Some(action) = confirm {
                        match code {
                            KEY_Y | KEY_ENTER => {
                                acted = Some(action);
                                confirm = None;
                                full_dirty = true;
                            }
                            KEY_N | KEY_ESC => {
                                confirm = None;
                                full_dirty = true;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if wm.fullscreen {
                        if code == KEY_D {
                            wm.fs_dim = !wm.fs_dim;
                            println!("[gui] fullscreen dim={}", wm.fs_dim);
                        } else {
                            wm.fullscreen = false;
                            println!("[gui] fullscreen clock off (key {code})");
                        }
                        full_dirty = true;
                        continue;
                    }
                    if wm.focus == Some(App::Installer) && !wm.start_open {
                        match code {
                            KEY_UP | KEY_DOWN => {
                                let eligible: Vec<String> = snap.disks.iter()
                                    .filter(|d| d.eligible())
                                    .map(|d| d.name.clone())
                                    .collect();
                                if !eligible.is_empty() {
                                    let cur = wm.inst_sel.as_ref()
                                        .and_then(|s| eligible.iter().position(|n| n == s));
                                    let next = match cur {
                                        Some(i) if code == KEY_DOWN => (i + 1) % eligible.len(),
                                        Some(i) => (i + eligible.len() - 1) % eligible.len(),
                                        None => 0,
                                    };
                                    wm.inst_sel = Some(eligible[next].clone());
                                    wm.inst_ack = false;
                                    println!("[gui] installer select /dev/{}", eligible[next]);
                                }
                                full_dirty = true;
                                continue;
                            }
                            KEY_M => {
                                wm.inst_migrate = !wm.inst_migrate;
                                full_dirty = true;
                                continue;
                            }
                            KEY_C => {
                                wm.inst_ack = !wm.inst_ack;
                                full_dirty = true;
                                continue;
                            }
                            KEY_ENTER => {
                                if wm.inst_sel.is_some() && wm.inst_ack {
                                    confirm = Some(Action::Install);
                                } else {
                                    status_msg = "ディスク選択と消去確認チェックが必要です".into();
                                    status_until = Instant::now() + Duration::from_secs(6);
                                }
                                full_dirty = true;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if wm.focus == Some(App::Fullscreen) && !wm.start_open {
                        match code {
                            KEY_ENTER => {
                                wm.fullscreen = true;
                                println!("[gui] fullscreen clock on");
                                full_dirty = true;
                                continue;
                            }
                            KEY_D => {
                                wm.fs_dim = !wm.fs_dim;
                                full_dirty = true;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if wm.fullscreen {
                        if code == KEY_D {
                            wm.fs_dim = !wm.fs_dim;
                            println!("[gui] fullscreen dim={}", wm.fs_dim);
                        } else {
                            wm.fullscreen = false;
                            println!("[gui] fullscreen clock off (key {code})");
                        }
                        full_dirty = true;
                        continue;
                    }
                    if wm.focus == Some(App::Installer) && !wm.start_open {
                        match code {
                            KEY_UP | KEY_DOWN => {
                                let eligible: Vec<String> = snap.disks.iter()
                                    .filter(|d| d.eligible())
                                    .map(|d| d.name.clone())
                                    .collect();
                                if !eligible.is_empty() {
                                    let cur = wm.inst_sel.as_ref()
                                        .and_then(|s| eligible.iter().position(|n| n == s));
                                    let next = match cur {
                                        Some(i) if code == KEY_DOWN => (i + 1) % eligible.len(),
                                        Some(i) => (i + eligible.len() - 1) % eligible.len(),
                                        None => 0,
                                    };
                                    wm.inst_sel = Some(eligible[next].clone());
                                    wm.inst_ack = false;
                                    println!("[gui] installer select /dev/{}", eligible[next]);
                                }
                                full_dirty = true;
                                continue;
                            }
                            KEY_M => {
                                wm.inst_migrate = !wm.inst_migrate;
                                full_dirty = true;
                                continue;
                            }
                            KEY_C => {
                                wm.inst_ack = !wm.inst_ack;
                                full_dirty = true;
                                continue;
                            }
                            KEY_ENTER => {
                                if wm.inst_sel.is_some() && wm.inst_ack {
                                    confirm = Some(Action::Install);
                                } else {
                                    status_msg = "ディスク選択と消去確認チェックが必要です".into();
                                    status_until = Instant::now() + Duration::from_secs(6);
                                }
                                full_dirty = true;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if wm.focus == Some(App::Fullscreen) && !wm.start_open {
                        match code {
                            KEY_ENTER => {
                                wm.fullscreen = true;
                                println!("[gui] fullscreen clock on");
                                full_dirty = true;
                                continue;
                            }
                            KEY_D => {
                                wm.fs_dim = !wm.fs_dim;
                                full_dirty = true;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if wm.start_open {
                        let items = start_items();
                        match code {
                            KEY_ESC => wm.start_open = false,
                            KEY_UP | KEY_DOWN => {
                                let delta: i32 = if code == KEY_DOWN { 1 } else { -1 };
                                let mut sel = wm.start_sel as i32;
                                loop {
                                    sel = (sel + delta).rem_euclid(items.len() as i32);
                                    if items[sel as usize].2 != StartAction::Separator {
                                        break;
                                    }
                                }
                                wm.start_sel = sel as usize;
                            }
                            KEY_ENTER => match items[wm.start_sel].2 {
                                StartAction::Open(app) => {
                                    wm.open_app(app);
                                    println!("[gui] open app={} (start menu)", app.key_name());
                                    layout_changed = true;
                                }
                                StartAction::Reboot => {
                                    wm.start_open = false;
                                    confirm = Some(Action::Reboot);
                                }
                                StartAction::Shutdown => {
                                    wm.start_open = false;
                                    confirm = Some(Action::Shutdown);
                                }
                                StartAction::Separator => {}
                            },
                            _ => {}
                        }
                        full_dirty = true;
                        continue;
                    }
                    match code {
                        KEY_TAB => {
                            wm.cycle_focus();
                            if let Some(f) = wm.focus {
                                println!("[gui] focus app={} (tab)", f.key_name());
                            }
                            layout_changed = true;
                            full_dirty = true;
                        }
                        KEY_F4 => {
                            if let Some(f) = wm.focus {
                                wm.close_app(f);
                                println!("[gui] close app={} (F4)", f.key_name());
                                layout_changed = true;
                                full_dirty = true;
                            }
                        }
                        KEY_F9 => {
                            if let Some(f) = wm.focus {
                                wm.minimize_app(f);
                                println!("[gui] minimize app={} (F9)", f.key_name());
                                layout_changed = true;
                                full_dirty = true;
                            }
                        }
                        KEY_F11 => {
                            if let Some(f) = wm.focus {
                                wm.toggle_max(f);
                                println!("[gui] toggle-max app={} (F11)", f.key_name());
                                layout_changed = true;
                                full_dirty = true;
                            }
                        }
                        2..=11 => {
                            let app = APPS[(code - 2) as usize];
                            wm.open_app(app);
                            println!("[gui] open app={} (key {})", app.key_name(), code - 1);
                            layout_changed = true;
                            full_dirty = true;
                        }
                        KEY_P => acted = Some(Action::RegenPin),
                        KEY_W => acted = Some(Action::ToggleWeb),
                        KEY_R => {
                            confirm = Some(Action::Reboot);
                            full_dirty = true;
                        }
                        KEY_S => {
                            confirm = Some(Action::Shutdown);
                            full_dirty = true;
                        }
                        _ => {}
                    }
                    let _ = alt_down;
                }
                Input::KeyUp(code) => {
                    if code == KEY_LEFTALT || code == KEY_RIGHTALT {
                        alt_down = false;
                    }
                }
            }
        }

        // Drag / resize follow the mouse.
        match &drag {
            Some(Drag::Move { app, dx, dy }) => {
                let (app, dx, dy) = (*app, *dx, *dy);
                let w = wm.win_mut(app);
                let nr = clamp_rect(
                    (mouse.0 - dx, mouse.1 - dy, w.rect.2, w.rect.3),
                    sw,
                    sh,
                );
                if nr != w.rect {
                    w.rect = nr;
                    full_dirty = true;
                }
            }
            Some(Drag::Resize { app, start_mouse, start_rect, right, bottom }) => {
                let (app, sm, sr, right, bottom) =
                    (*app, *start_mouse, *start_rect, *right, *bottom);
                let (min_w, min_h) = app.min_size();
                let w = wm.win_mut(app);
                let mut nr = sr;
                if right {
                    nr.2 = (sr.2 + mouse.0 - sm.0).max(min_w);
                }
                if bottom {
                    nr.3 = (sr.3 + mouse.1 - sm.1).max(min_h);
                }
                nr = clamp_rect(nr, sw, sh);
                if nr != w.rect {
                    w.rect = nr;
                    full_dirty = true;
                }
            }
            None => {}
        }

        if let Some(action) = acted {
            match action {
                Action::RegenPin => {
                    let p = crate::web::regenerate_pin();
                    status_msg = format!("PINを再発行しました: {p}");
                    status_until = Instant::now() + Duration::from_secs(6);
                    full_dirty = true;
                }
                Action::ToggleWeb => {
                    let mut s = crate::settings::get();
                    s.web_enabled = !s.web_enabled;
                    let enabled = s.web_enabled;
                    match crate::settings::update(s) {
                        Ok(()) => {
                            status_msg = format!(
                                "Web GUIを{}にしました",
                                if enabled { "有効" } else { "無効" }
                            );
                            state::log_line(format!("[gui] web GUI enabled={enabled}"));
                        }
                        Err(e) => status_msg = e,
                    }
                    status_until = Instant::now() + Duration::from_secs(6);
                    full_dirty = true;
                }
                Action::RegenCert => {
                    match crate::tls::regenerate() {
                        Ok(info) => {
                            status_msg = format!("証明書を再生成しました: {}", &info.fingerprint[..23]);
                        }
                        Err(e) => status_msg = e,
                    }
                    status_until = Instant::now() + Duration::from_secs(6);
                    full_dirty = true;
                }
                Action::Install => {
                    match wm.inst_sel.clone() {
                        Some(disk) => match crate::installer::start(&disk, wm.inst_migrate) {
                            Ok(()) => {
                                status_msg = format!("/dev/{disk} へインストール中…");
                                println!("[gui] installer start /dev/{disk} migrate={}", wm.inst_migrate);
                            }
                            Err(e) => status_msg = e,
                        },
                        None => status_msg = "対象ディスクが選択されていません".into(),
                    }
                    status_until = Instant::now() + Duration::from_secs(6);
                    full_dirty = true;
                }
                Action::Reboot | Action::Shutdown => {
                    // Persist layout before power action.
                    let _ = std::fs::write(&layout_path, render_windows_conf(&wm));
                    vt.restore();
                    println!("[gui] {action:?} requested from GUI");
                    crate::history::flush();
                    crate::sys::sync_disks();
                    let rc = if action == Action::Reboot {
                        crate::sys::reboot()
                    } else {
                        crate::sys::poweroff()
                    };
                    eprintln!("[gui] power action failed: {rc}");
                }
            }
        }

        if layout_changed {
            save_layout_at = Some(Instant::now() + Duration::from_millis(800));
        }
        if let Some(at) = save_layout_at {
            if Instant::now() >= at {
                save_layout_at = None;
                if std::fs::write(&layout_path, render_windows_conf(&wm)).is_ok() {
                    crate::sys::sync_disks();
                }
            }
        }

        // 1 Hz snapshot refresh (stats cache; chrony untouched).
        if last_snap.elapsed() >= Duration::from_secs(1) {
            last_snap = Instant::now();
            let want_history = wm.win(App::History).open;
            let want_log = wm.win(App::Log).open;
            snap = Snap::take(Some(&snap), want_history, want_log, wm.win(App::Installer).open);
            full_dirty = true;
        }
        // Smooth second hand: clock-only frame at 50 ms boundaries
        // (full render only when something else changed).
        if wm.fullscreen {
            full_dirty = true;
        }
        let clock_frame = wm.clock_visible()
            && !wm.fullscreen
            && confirm.is_none()
            && !wm.start_open
            && status_msg.is_empty();
        if !status_msg.is_empty() && Instant::now() > status_until {
            status_msg.clear();
            full_dirty = true;
        }
        // Start-menu selection follows hover.
        if wm.start_open {
            for (i, r) in start_item_rects(sh).iter().enumerate() {
                if inside(mouse.0, mouse.1, *r)
                    && start_items()[i].2 != StartAction::Separator
                    && wm.start_sel != i
                {
                    wm.start_sel = i;
                    full_dirty = true;
                }
            }
        }
        let sig = hover_signature(&wm, sw, sh, mouse, mouse_down, confirm);
        if sig != hover_sig {
            hover_sig = sig;
            full_dirty = true;
        }

        if full_dirty {
            full_dirty = false;
            let t0 = Instant::now();
            render_screen(
                &mut canvas,
                &wm,
                &snap,
                mouse,
                mouse_down,
                confirm,
                &status_msg,
            );
            fb.blit(&canvas, 1.0);
            perf_scene_us += t0.elapsed().as_micros() as u64;
            perf_scene_n += 1;
            perf_full_us += t0.elapsed().as_micros() as u64;
            perf_full_n += 1;
            cursor_drawn = None; // scene blit erased the cursor layer
        } else if clock_frame {
            let t0 = Instant::now();
            match render_clock_only(&mut canvas, &wm, &snap, mouse, mouse_down) {
                Some((clock_rect, task_rect)) => {
                    fb.blit_rect(&canvas, clock_rect.0, clock_rect.1,
                                 clock_rect.2, clock_rect.3, 1.0);
                    fb.blit_rect(&canvas, task_rect.0, task_rect.1,
                                 task_rect.2, task_rect.3, 1.0);
                    if let Some(cp) = cursor_drawn {
                        if inside(cp.0, cp.1, clock_rect) || inside(cp.0, cp.1, task_rect) {
                            cursor_drawn = None;
                        }
                    }
                }
                None => {
                    // Overlapped clock: full render this frame.
                    render_screen(&mut canvas, &wm, &snap, mouse, mouse_down,
                                  confirm, &status_msg);
                    fb.blit(&canvas, 1.0);
                    cursor_drawn = None;
                }
            }
            perf_scene_us += t0.elapsed().as_micros() as u64;
            perf_scene_n += 1;
        }
        // Cursor layer: pure mouse motion costs two small rects.
        if cursor_drawn != Some(mouse) {
            let t0 = Instant::now();
            fb.update_cursor(&canvas, cursor_drawn, Some(mouse), 1.0);
            perf_cursor_us += t0.elapsed().as_micros() as u64;
            perf_cursor_n += 1;
            cursor_drawn = Some(mouse);
        }
        if last_perf_log.elapsed() >= Duration::from_secs(30) && perf_scene_n > 0 {
            println!(
                "[gui] perf scene_avg_us={} frames={} full_avg_us={} full_frames={} cursor_avg_us={} cursor_updates={}",
                perf_scene_us / perf_scene_n.max(1),
                perf_scene_n,
                perf_full_us / perf_full_n.max(1),
                perf_full_n,
                perf_cursor_us / perf_cursor_n.max(1),
                perf_cursor_n
            );
            perf_scene_us = 0;
            perf_scene_n = 0;
            perf_cursor_us = 0;
            perf_cursor_n = 0;
            perf_full_us = 0;
            perf_full_n = 0;
            last_perf_log = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wm_open_close_focus_cycle() {
        let mut wm = Wm::new(1280, 800);
        assert_eq!(wm.focus, Some(App::Clock));
        wm.open_app(App::Sync);
        wm.open_app(App::Gps);
        assert_eq!(wm.focus, Some(App::Gps));
        wm.close_app(App::Gps);
        assert_eq!(wm.focus, Some(App::Sync));
        wm.minimize_app(App::Sync);
        assert_eq!(wm.focus, Some(App::Clock));
        wm.cycle_focus();
        assert_eq!(wm.focus, Some(App::Sync));
        assert!(!wm.win(App::Sync).minimized);
    }

    #[test]
    fn wm_maximize_restore() {
        let mut wm = Wm::new(1280, 800);
        let orig = wm.win(App::Clock).rect;
        wm.toggle_max(App::Clock);
        assert!(wm.win(App::Clock).maximized);
        assert_eq!(wm.win(App::Clock).display_rect(1280, 800), (0, 0, 1280, 800 - TASKBAR_H));
        wm.toggle_max(App::Clock);
        assert_eq!(wm.win(App::Clock).rect, orig);
    }

    #[test]
    fn wm_z_order_raise() {
        let mut wm = Wm::new(1280, 800);
        wm.open_app(App::Sync);
        wm.open_app(App::History);
        wm.raise(App::Sync);
        assert_eq!(wm.wins.last().unwrap().app, App::Sync);
        assert_eq!(wm.focus, Some(App::Sync));
    }

    #[test]
    fn windows_conf_roundtrip() {
        let mut wm = Wm::new(1280, 800);
        wm.open_app(App::History);
        wm.win_mut(App::History).rect = (200, 150, 640, 420);
        wm.minimize_app(App::Clock);
        let text = render_windows_conf(&wm);
        let mut wm2 = Wm::new(1280, 800);
        apply_windows_conf(&mut wm2, &text, 1280, 800);
        assert!(wm2.win(App::History).open);
        assert_eq!(wm2.win(App::History).rect, (200, 150, 640, 420));
        assert!(wm2.win(App::Clock).minimized);
        assert_eq!(wm2.focus, Some(App::History));
    }

    #[test]
    fn clamp_rect_keeps_title_visible() {
        let r = clamp_rect((-5000, -100, 640, 480), 1280, 800);
        assert!(r.0 + r.2 >= 120);
        assert_eq!(r.1, 0);
        let r = clamp_rect((100, 100, 5000, 5000), 1280, 800);
        assert!(r.2 <= 1280 && r.3 <= 800 - TASKBAR_H);
    }

    #[test]
    fn tokios_icon_renders_at_start_button_size() {
        // 26 px is the real start-button size: face, rim, red
        // second hand/PPS accent must all survive at that size.
        let mut c = Canvas::new(26, 26);
        c.fill(0, 0, 26, 26, WIN_FACE);
        draw_tokios_icon(&mut c, 0, 0, 26);
        let count = |col: u32| c.px.iter().filter(|&&p| p == col).count();
        assert!(count(NAVY) > 20, "navy rim visible");
        assert!(count(CLOCK_FACE) > 40, "ivory face visible");
        assert!(count(SIGNAL_RED) > 8, "red second hand + PPS visible");
        assert!(count(TEXT) > 8, "black hands/ticks visible");
    }

    #[test]
    fn clock_face_corners_keep_background() {
        // Fullscreen regression: the cached square face must not
        // paint ivory corners outside the rim on a navy field.
        let mut c = Canvas::new(400, 400);
        c.fill(0, 0, 400, 400, DESKTOP);
        draw_clock(&mut c, 200, 200, 180, 3723.5);
        for (x, y) in [(22, 22), (378, 22), (22, 378), (378, 378)] {
            assert_eq!(c.px[y * 400 + x], DESKTOP, "corner ({x},{y}) stays navy");
        }
        // Face interior and rim are still drawn.
        assert_eq!(c.px[200 * 400 + 200], CLOCK_FACE, "centre ivory");
        let count = |col: u32| c.px.iter().filter(|&&p| p == col).count();
        assert!(count(CLOCK_FACE) > 50_000, "ivory face visible");
        assert!(count(SIGNAL_RED) > 100, "red second hand visible");
    }

    /// Renders docs/start-icon.ppm: the icon large (256 px, same
    /// drawing code) next to the real 26 px start-button rendering
    /// scaled up nearest-neighbour, so legibility at actual size
    /// can be judged honestly. Run manually:
    ///   cargo test render_start_icon_preview -- --ignored
    /// then convert the PPM to docs/start-icon.png.
    #[test]
    #[ignore]
    fn render_start_icon_preview() {
        let (w, h) = (760usize, 380usize);
        let mut c = Canvas::new(w, h);
        c.fill(0, 0, w as i32, h as i32, 0xe8_e4_da);
        // Large render on ivory panel.
        c.fill(24, 24, 304, 304, WIN_FACE);
        c.border(24, 24, 304, 304, PANEL_EDGE);
        draw_tokios_icon(&mut c, 48, 48, 256);
        c.text(24, 340, "256px", TEXT, 1);
        // Real 26 px render on taskbar ivory, scaled x10 nearest.
        let mut small = Canvas::new(26, 26);
        small.fill(0, 0, 26, 26, WIN_FACE);
        draw_tokios_icon(&mut small, 0, 0, 26);
        c.fill(392, 24, 284, 304, WIN_FACE);
        c.border(392, 24, 284, 304, PANEL_EDGE);
        for sy in 0..26 {
            for sx in 0..26 {
                let p = small.px[sy * 26 + sx];
                c.fill(404 + sx as i32 * 10, 48 + sy as i32 * 10, 10, 10, p);
            }
        }
        c.text(392, 340, "26px actual, x10", TEXT, 1);
        // Actual size, unscaled, on navy (start-menu banner).
        c.fill(700, 24, 36, 36, NAVY);
        draw_tokios_icon(&mut c, 705, 29, 26);
        c.text(692, 68, "26px", TEXT, 1);
        let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
        for p in &c.px {
            out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
        }
        std::fs::write("docs/start-icon.ppm", out).unwrap();
    }

    #[test]
    fn title_buttons_inside_window() {
        let win = (100, 50, 640, 480);
        for r in title_btn_rects(win) {
            assert!(inside(r.0 + 1, r.1 + 1, win));
        }
    }
}
