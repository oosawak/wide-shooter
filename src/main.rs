//! FJ1 wide shooter - scaffold.
//!
//! A Darius-like side-scrolling shooter sized for the FJ1's 1920x480
//! framebuffer. No LVGL: draws straight into /dev/fb0 with an mmap'ed
//! back buffer, reads touch from evdev, and runs a fixed game loop.
//!
//! Controls (decided 2026-11-29): touch drag steers the ship, and the
//! FJ1's own faders steer it too - crossfader for left/right, channel
//! fader for up/down - via fj1controld CONTROL_VALUE events. Touch
//! wins while a finger is down; faders take over once they have
//! actually been moved.
//!
//! Sound (added 2026-11-29): synthesized effects (shot / hit /
//! explosion) rendered at 48 kHz and played through the ALSA kernel
//! interface directly, since a static musl binary cannot link the
//! machine's glibc libasound. The ALSA path is unverified on real
//! hardware; `--wav out.wav` renders the same effects offline.
//!
//! Run modes:
//!   (no args)      normal: open /dev/fb0 and /dev/input/event2
//!   --headless N   run the game logic for N frames without a display
//!                  (build/smoke tests on a PC)
//!   --selftest     check the fj1controld codec and client against a
//!                  mock server on 127.0.0.1:4771, then exit

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- fbdev

// ioctl request numbers; the parameter type differs between glibc
// (c_ulong) and musl (c_int), so keep them untyped and cast at the call.
const FBIOGET_VSCREENINFO: u64 = 0x4600;
const FBIOGET_FSCREENINFO: u64 = 0x4602;

struct Fb {
    ptr: *mut u8,
    len: usize,
    xres: usize,
    yres: usize,
    bpp: usize,
    line_length: usize,
    rotated: bool, // physical panel is 480x1920, logical view is 1920x480
}

impl Fb {
    fn open(path: &str) -> std::io::Result<Fb> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let fd = file.as_raw_fd();
        let mut vinfo = [0u32; 40];
        let mut finfo = [0u8; 80];
        unsafe {
            if libc::ioctl(fd, FBIOGET_VSCREENINFO as _, vinfo.as_mut_ptr()) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(fd, FBIOGET_FSCREENINFO as _, finfo.as_mut_ptr()) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        let xres = vinfo[0] as usize;
        let yres = vinfo[1] as usize;
        let bpp = vinfo[6] as usize;
        // fb_fix_screeninfo: line_length is a __u32 at byte offset 48.
        let line_length = u32::from_ne_bytes(finfo[48..52].try_into().unwrap()) as usize;
        let smem_len = u32::from_ne_bytes(finfo[24..28].try_into().unwrap()) as usize;
        let len = if smem_len > 0 { smem_len } else { line_length * yres };
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        // Keep the fd alive for the lifetime of the mapping.
        std::mem::forget(file);
        Ok(Fb {
            ptr: ptr as *mut u8,
            len,
            xres,
            yres,
            bpp,
            line_length,
            rotated: xres == 480 && yres == 1920,
        })
    }

    fn logical_size(&self) -> (usize, usize) {
        if self.rotated {
            (1920, 480)
        } else {
            (self.xres, self.yres)
        }
    }

    /// Copy the logical XRGB8888 back buffer to the panel.
    fn flush(&self, back: &[u32]) {
        let (lw, lh) = self.logical_size();
        unsafe {
            for y in 0..lh {
                for x in 0..lw {
                    let px = back[y * lw + x];
                    let (fx, fy) = if self.rotated {
                        (y, lw - 1 - x)
                    } else {
                        (x, y)
                    };
                    let off = fy * self.line_length + fx * (self.bpp / 8);
                    if off + 4 > self.len {
                        continue;
                    }
                    match self.bpp {
                        32 => {
                            let dst = self.ptr.add(off) as *mut u32;
                            *dst = px;
                        }
                        16 => {
                            let r = ((px >> 16) & 0xff) as u16;
                            let g = ((px >> 8) & 0xff) as u16;
                            let b = (px & 0xff) as u16;
                            let v = ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3);
                            let dst = self.ptr.add(off) as *mut u16;
                            *dst = v;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- canvas

struct Canvas {
    w: usize,
    h: usize,
    px: Vec<u32>,
}

fn rgb(r: u32, g: u32, b: u32) -> u32 {
    (r << 16) | (g << 8) | b
}

impl Canvas {
    fn new(w: usize, h: usize) -> Canvas {
        Canvas { w, h, px: vec![0; w * h] }
    }
    fn set(&mut self, x: i32, y: i32, c: u32) {
        if x >= 0 && y >= 0 && (x as usize) < self.w && (y as usize) < self.h {
            self.px[y as usize * self.w + x as usize] = c;
        }
    }
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: u32) {
        for yy in y..y + h {
            for xx in x..x + w {
                self.set(xx, yy, c);
            }
        }
    }
    fn circle(&mut self, cx: i32, cy: i32, r: i32, c: u32) {
        for yy in (cy - r)..=(cy + r) {
            for xx in (cx - r)..=(cx + r) {
                let dx = xx - cx;
                let dy = yy - cy;
                if dx * dx + dy * dy <= r * r {
                    self.set(xx, yy, c);
                }
            }
        }
    }
    fn ellipse(&mut self, cx: i32, cy: i32, rx: i32, ry: i32, c: u32) {
        if rx <= 0 || ry <= 0 {
            return;
        }
        for yy in (cy - ry)..=(cy + ry) {
            for xx in (cx - rx)..=(cx + rx) {
                let dx = (xx - cx) as i64;
                let dy = (yy - cy) as i64;
                let v = dx * dx * (ry as i64) * (ry as i64)
                    + dy * dy * (rx as i64) * (rx as i64);
                if v <= (rx as i64) * (rx as i64) * (ry as i64) * (ry as i64) {
                    self.set(xx, yy, c);
                }
            }
        }
    }
    fn triangle(&mut self, a: (i32, i32), b: (i32, i32), c: (i32, i32), col: u32) {
        let minx = a.0.min(b.0).min(c.0);
        let maxx = a.0.max(b.0).max(c.0);
        let miny = a.1.min(b.1).min(c.1);
        let maxy = a.1.max(b.1).max(c.1);
        let area = (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
        if area == 0 {
            return;
        }
        for y in miny..=maxy {
            for x in minx..=maxx {
                let w0 = (b.0 - x) * (c.1 - y) - (b.1 - y) * (c.0 - x);
                let w1 = (c.0 - x) * (a.1 - y) - (c.1 - y) * (a.0 - x);
                let w2 = (a.0 - x) * (b.1 - y) - (a.1 - y) * (b.0 - x);
                let inside = if area > 0 {
                    w0 >= 0 && w1 >= 0 && w2 >= 0
                } else {
                    w0 <= 0 && w1 <= 0 && w2 <= 0
                };
                if inside {
                    self.set(x, y, col);
                }
            }
        }
    }
    /// 3x5 pixel font, scale factor s.
    fn text(&mut self, x: i32, y: i32, s: i32, c: u32, text: &str) {
        let mut cx = x;
        for ch in text.chars() {
            let glyph = glyph(ch);
            for row in 0..5 {
                for col in 0..3 {
                    if (glyph[row as usize] >> (2 - col)) & 1 == 1 {
                        self.rect(cx + col * s, y + row * s, s, s, c);
                    }
                }
            }
            cx += 4 * s;
        }
    }
}

fn glyph(ch: char) -> [u8; 5] {
    match ch {
        'A' => [0b010, 0b101, 0b111, 0b101, 0b101],
        'B' => [0b110, 0b101, 0b110, 0b101, 0b110],
        'C' => [0b011, 0b100, 0b100, 0b100, 0b011],
        'D' => [0b110, 0b101, 0b101, 0b101, 0b110],
        'E' => [0b111, 0b100, 0b110, 0b100, 0b111],
        'F' => [0b111, 0b100, 0b110, 0b100, 0b100],
        'G' => [0b011, 0b100, 0b101, 0b101, 0b011],
        'H' => [0b101, 0b101, 0b111, 0b101, 0b101],
        'I' => [0b111, 0b010, 0b010, 0b010, 0b111],
        'J' => [0b001, 0b001, 0b001, 0b101, 0b010],
        'K' => [0b101, 0b101, 0b110, 0b101, 0b101],
        'L' => [0b100, 0b100, 0b100, 0b100, 0b111],
        'M' => [0b101, 0b111, 0b101, 0b101, 0b101],
        'N' => [0b101, 0b111, 0b111, 0b101, 0b101],
        'O' => [0b010, 0b101, 0b101, 0b101, 0b010],
        'P' => [0b110, 0b101, 0b110, 0b100, 0b100],
        'Q' => [0b010, 0b101, 0b101, 0b010, 0b001],
        'R' => [0b110, 0b101, 0b110, 0b101, 0b101],
        'S' => [0b011, 0b100, 0b010, 0b001, 0b110],
        'T' => [0b111, 0b010, 0b010, 0b010, 0b010],
        'U' => [0b101, 0b101, 0b101, 0b101, 0b111],
        'V' => [0b101, 0b101, 0b101, 0b101, 0b010],
        'W' => [0b101, 0b101, 0b111, 0b111, 0b101],
        'X' => [0b101, 0b101, 0b010, 0b101, 0b101],
        'Y' => [0b101, 0b101, 0b010, 0b010, 0b010],
        'Z' => [0b111, 0b001, 0b010, 0b100, 0b111],
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b010, 0b010, 0b010, 0b010],
        '2' => [0b110, 0b001, 0b010, 0b100, 0b111],
        '3' => [0b110, 0b001, 0b010, 0b001, 0b110],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b110, 0b001, 0b110],
        '6' => [0b011, 0b100, 0b110, 0b101, 0b010],
        '7' => [0b111, 0b001, 0b001, 0b010, 0b010],
        '8' => [0b010, 0b101, 0b010, 0b101, 0b010],
        '9' => [0b010, 0b101, 0b011, 0b001, 0b110],
        '-' => [0b000, 0b000, 0b111, 0b000, 0b000],
        ':' => [0b000, 0b010, 0b000, 0b010, 0b000],
        '!' => [0b010, 0b010, 0b010, 0b000, 0b010],
        _ => [0b000, 0b000, 0b000, 0b000, 0b000],
    }
}

// ---------------------------------------------------------------- input

/// evdev touch reader (Protocol A/B mix): tracks the latest touch point.
/// The FJ1 touch driver reports logical 1920x480 coordinates.
struct Touch {
    file: Option<File>,
    x: i32,
    y: i32,
    down: bool,
    cur_x: i32,
    cur_y: i32,
    cur_down: bool,
}

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const BTN_TOUCH: u16 = 330;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_MT_POSITION_X: u16 = 53;
const ABS_MT_POSITION_Y: u16 = 54;

impl Touch {
    fn open(path: &str) -> Touch {
        let file = OpenOptions::new().read(true).open(path).ok();
        if let Some(f) = &file {
            let fd = f.as_raw_fd();
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
        Touch { file, x: -1, y: -1, down: false, cur_x: -1, cur_y: -1, cur_down: false }
    }

    fn poll(&mut self) {
        let Some(f) = &mut self.file else { return };
        let mut buf = [0u8; 24 * 64];
        let Ok(n) = f.read(&mut buf) else { return };
        let events = n / 24;
        for i in 0..events {
            let e = &buf[i * 24..(i + 1) * 24];
            let ty = u16::from_ne_bytes(e[16..18].try_into().unwrap());
            let code = u16::from_ne_bytes(e[18..20].try_into().unwrap());
            let value = i32::from_ne_bytes(e[20..24].try_into().unwrap());
            match (ty, code) {
                (EV_ABS, ABS_MT_POSITION_X) | (EV_ABS, ABS_X) => self.cur_x = value,
                (EV_ABS, ABS_MT_POSITION_Y) | (EV_ABS, ABS_Y) => self.cur_y = value,
                (EV_KEY, BTN_TOUCH) => self.cur_down = value != 0,
                (EV_SYN, 0) => {
                    if self.cur_x >= 0 {
                        self.x = self.cur_x;
                    }
                    if self.cur_y >= 0 {
                        self.y = self.cur_y;
                    }
                    self.down = self.cur_down;
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------- fj1controld

/// Minimal fj1controld client (127.0.0.1:4771). Frames are a 4-byte
/// big-endian length plus a Protocol Buffers ControlMessage; field
/// numbers follow docs/control_protocol.proto: kind=1, event=4,
/// target=5, value=6 (sint32, zigzag). Only CONTROL_VALUE events are
/// consumed here. ADC targets: 1 = crossfader, 2 / 3 = channel
/// faders L / R. The value direction on the real hardware is the
/// opposite of the SDK document: crossfader left 4095 .. right 0,
/// channel faders near 4095 .. far 0 (confirmed on the machine,
/// 2026-11-30).
mod fj1 {
    use std::io::Read;
    use std::net::TcpStream;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    pub const ADC_CROSSFADER: u32 = 1;
    pub const ADC_VOL_L: u32 = 2;
    pub const ADC_VOL_R: u32 = 3;

    const KIND_EVENT: u32 = 3;
    const EVENT_CONTROL_VALUE: u32 = 1;
    /// A fader counts as "in use" once it moves this far from the
    /// value it had when the connection started (the service resends
    /// all current ADC values on connect, so a resting fader must not
    /// grab the ship on its own).
    const ENGAGE_DELTA: i32 = 60; // ~1.5% of the 0..4095 range

    #[derive(Default)]
    pub struct State {
        pub connected: bool,
        pub cross: Option<i32>,
        pub vol_l: Option<i32>,
        pub vol_r: Option<i32>,
        base_cross: Option<i32>,
        base_vol_l: Option<i32>,
        base_vol_r: Option<i32>,
        pub cross_engaged: bool,
        pub vol_engaged: bool,
        vol_from_r: bool,
    }

    impl State {
        fn on_control_value(&mut self, target: u32, value: i32) {
            let value = value.clamp(0, 4095);
            match target {
                ADC_CROSSFADER => {
                    let base = *self.base_cross.get_or_insert(value);
                    if (value - base).abs() > ENGAGE_DELTA {
                        self.cross_engaged = true;
                    }
                    self.cross = Some(value);
                }
                ADC_VOL_L | ADC_VOL_R => {
                    let from_r = target == ADC_VOL_R;
                    let base = if from_r {
                        *self.base_vol_r.get_or_insert(value)
                    } else {
                        *self.base_vol_l.get_or_insert(value)
                    };
                    if (value - base).abs() > ENGAGE_DELTA {
                        self.vol_engaged = true;
                        self.vol_from_r = from_r;
                    }
                    if from_r {
                        self.vol_r = Some(value);
                    } else {
                        self.vol_l = Some(value);
                    }
                }
                _ => {}
            }
        }

        /// Ship target x from the crossfader, once it has been moved.
        pub fn target_x(&self, w: i32) -> Option<i32> {
            if !self.cross_engaged {
                return None;
            }
            // Real hardware: right end is 0, left end is 4095.
            self.cross.map(|v| 40 + (4095 - v) * (w - 120) / 4095)
        }

        /// Ship target y from the most recently moved channel fader
        /// (far end 0 = top of the screen on the real hardware),
        /// once one has moved.
        pub fn target_y(&self, h: i32) -> Option<i32> {
            if !self.vol_engaged {
                return None;
            }
            let v = if self.vol_from_r { self.vol_r } else { self.vol_l }?;
            Some(30 + v * (h - 60) / 4095)
        }
    }

    #[derive(Default, Debug, PartialEq)]
    pub struct Message {
        pub kind: u32,
        pub event: u32,
        pub target: u32,
        pub value: i32,
    }

    fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
        let mut result: u64 = 0;
        let mut shift = 0;
        loop {
            let b = *buf.get(*pos)?;
            *pos += 1;
            result |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Some(result);
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
    }

    /// Decode one ControlMessage payload. Unknown fields are skipped.
    pub fn decode(buf: &[u8]) -> Message {
        let mut m = Message::default();
        let mut pos = 0;
        while pos < buf.len() {
            let Some(key) = read_varint(buf, &mut pos) else { break };
            let field = (key >> 3) as u32;
            match key & 7 {
                0 => {
                    let Some(v) = read_varint(buf, &mut pos) else { break };
                    match field {
                        1 => m.kind = v as u32,
                        4 => m.event = v as u32,
                        5 => m.target = v as u32,
                        6 => m.value = ((v >> 1) as i64 ^ -((v & 1) as i64)) as i32,
                        _ => {}
                    }
                }
                2 => {
                    let Some(len) = read_varint(buf, &mut pos) else { break };
                    pos = pos.saturating_add(len as usize);
                }
                1 => pos += 8,
                5 => pos += 4,
                _ => break,
            }
        }
        m
    }

    /// Run the receive loop forever, reconnecting after a drop.
    pub fn run(state: Arc<Mutex<State>>) {
        loop {
            if let Ok(mut stream) = TcpStream::connect("127.0.0.1:4771") {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                {
                    let mut s = state.lock().unwrap();
                    *s = State::default();
                    s.connected = true;
                }
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 2048];
                'recv: loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break 'recv,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            loop {
                                if buf.len() < 4 {
                                    break;
                                }
                                let len = u32::from_be_bytes(buf[0..4].try_into().unwrap()) as usize;
                                if len == 0 || len > 4096 {
                                    buf.clear();
                                    break;
                                }
                                if buf.len() < 4 + len {
                                    break;
                                }
                                let msg = decode(&buf[4..4 + len]);
                                buf.drain(..4 + len);
                                if msg.kind == KIND_EVENT && msg.event == EVENT_CONTROL_VALUE {
                                    state.lock().unwrap().on_control_value(msg.target, msg.value);
                                }
                            }
                        }
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut =>
                        {
                            continue 'recv;
                        }
                        Err(_) => break 'recv,
                    }
                }
                let mut s = state.lock().unwrap();
                *s = State::default();
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    pub fn spawn() -> Arc<Mutex<State>> {
        let state = Arc::new(Mutex::new(State::default()));
        let worker = state.clone();
        std::thread::spawn(move || run(worker));
        state
    }
}

// ---------------------------------------------------------------- sound

/// Synthesized sound effects plus an ALSA output thread.
///
/// The synth/mixer is plain sample math (48 kHz stereo) and is also
/// used offline by `--wav`. Playback on the FJ1 goes straight to the
/// ALSA kernel interface (/dev/snd/pcmC*n*D0p + PCM ioctls) because
/// the binary is a static musl build and cannot link the machine's
/// glibc libasound. If no usable device is found, the game simply
/// runs silent. Speaker card is S32_LE, the other outputs S16_LE
/// (per the SDK's audio-test).
mod sound {
    use std::collections::VecDeque;
    use std::fs::File;
    use std::io::Read;
    use std::os::unix::io::AsRawFd;
    use std::sync::{Arc, Mutex};

    pub const RATE: u32 = 48_000;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Sfx {
        Shot,
        Hit,
        Explosion,
        BossExplosion,
    }

    #[derive(Clone, Copy)]
    struct Voice {
        kind: Sfx,
        pos: u32, // samples since start
        seed: u32,
    }

    impl Voice {
        fn duration(&self) -> u32 {
            match self.kind {
                Sfx::Shot => RATE / 10,          // 0.10 s
                Sfx::Hit => RATE / 25,           // 0.04 s
                Sfx::Explosion => RATE / 3,      // 0.33 s
                Sfx::BossExplosion => RATE,      // 1.0 s
            }
        }
        fn sample(&mut self) -> f32 {
            let t = self.pos as f32 / RATE as f32;
            let dur = self.duration() as f32 / RATE as f32;
            let k = (t / dur).min(1.0); // 0..1 (voices may be sampled past their end within a chunk)
            let mut rng = self.seed;
            let mut noise = || {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                self.seed = rng;
                (rng % 20000) as f32 / 10000.0 - 1.0
            };
            let v = match self.kind {
                Sfx::Shot => {
                    let f = 900.0 - 650.0 * k;
                    let ph = 2.0 * std::f32::consts::PI * f * t;
                    let sq = if ph.sin() >= 0.0 { 1.0 } else { -1.0 };
                    sq * 0.22 * (1.0 - k).powf(1.5)
                }
                Sfx::Hit => noise() * 0.16 * (1.0 - k) * (1.0 - k),
                Sfx::Explosion | Sfx::BossExplosion => {
                    let big = self.kind == Sfx::BossExplosion;
                    let gain = if big { 0.6 } else { 0.5 };
                    let n = noise();
                    let f = 160.0 - 110.0 * k;
                    let boom = (2.0 * std::f32::consts::PI * f * t).sin() * 0.6;
                    (n * 0.7 + boom) * gain * (1.0 - k).powf(1.2)
                }
            };
            self.pos += 1;
            v
        }
    }

    // ------------------------------------------------------------ BGM

    /// Step-sequenced BGM, matching the web version: Am - F - C - G,
    /// one bar each, 84 BPM (16th-note step = 8571 samples), bass,
    /// a quiet arpeggio and a soft pad under the effects. While the
    /// boss is on screen the pattern switches to a tenser 112 BPM
    /// variant (step = 6429 samples): bass on every 8th alternating
    /// root/octave, arpeggio on every 16th.
    const STEP_NORMAL: u64 = 8_571;
    const STEP_BOSS: u64 = 6_429;
    const CHORD_ROOT: [f32; 4] = [55.00, 43.65, 65.41, 49.00]; // A1 F1 C2 G1
    const CHORD_TONES: [[f32; 3]; 4] = [
        [220.00, 261.63, 329.63], // Am
        [174.61, 220.00, 261.63], // F
        [130.81, 164.81, 196.00], // C
        [146.83, 196.00, 246.94], // G
    ];
    const ARP_PATTERN: [usize; 6] = [0, 1, 2, 1, 2, 0];

    #[derive(Clone, Copy, PartialEq)]
    enum MusicKind {
        Bass,
        Arp,
        Pad,
    }

    #[derive(Clone, Copy)]
    struct MusicVoice {
        kind: MusicKind,
        freq: f32,
        pos: u32,
        dur: u32,
        gain: f32,
    }

    impl MusicVoice {
        fn sample(&mut self) -> f32 {
            let t = self.pos as f32 / RATE as f32;
            let dur_s = self.dur as f32 / RATE as f32;
            let k = (t / dur_s).min(1.0);
            let ph = 2.0 * std::f32::consts::PI * self.freq * t;
            let v = match self.kind {
                MusicKind::Bass => {
                    let env = (k * 12.0).min(1.0) * (1.0 - 0.35 * k);
                    (ph.sin() + 0.3 * (2.0 * ph).sin()) * env
                }
                MusicKind::Arp => {
                    let env = (-4.5 * k).exp();
                    ph.sin() * env
                }
                MusicKind::Pad => {
                    let env = (k * 5.0).min(1.0) * (1.0 - (k - 0.75).max(0.0) * 4.0).max(0.0);
                    (ph.sin() + 0.2 * (3.0 * ph).sin()) * env
                }
            };
            self.pos += 1;
            v * self.gain
        }
    }

    #[derive(Default)]
    pub struct Mixer {
        voices: Vec<Voice>,
        seed: u32,
        lp: f32,
        music_on: bool,
        boss_mode: bool,
        music_time: u64,
        music_step: u64,
        music_voices: Vec<MusicVoice>,
        arp_idx: usize,
    }

    impl Mixer {
        pub fn new() -> Mixer {
            // music_step starts out of range so step 0 fires immediately.
            Mixer { music_on: true, music_step: u64::MAX, ..Mixer::default() }
        }
        pub fn trigger(&mut self, sfx: Sfx) {
            self.seed = self.seed.wrapping_mul(1664525).wrapping_add(1013904223);
            if self.voices.len() < 24 {
                self.voices.push(Voice { kind: sfx, pos: 0, seed: self.seed });
            }
        }

        fn step_len(&self) -> u64 {
            if self.boss_mode { STEP_BOSS } else { STEP_NORMAL }
        }

        /// Switch between the normal and boss patterns. The step
        /// phase restarts so the new pattern begins on a bar line.
        pub fn set_boss_mode(&mut self, on: bool) {
            if self.boss_mode != on {
                self.boss_mode = on;
                self.music_time = 0;
                self.music_step = u64::MAX;
                self.music_voices.clear();
            }
        }

        fn on_music_step(&mut self, step: u64) {
            let step_len = self.step_len();
            let s16 = (step % 16) as usize;
            let bar = ((step / 16) % 4) as usize;
            let root = CHORD_ROOT[bar];
            if s16 == 0 {
                // Pad: the whole triad for the bar.
                for f in CHORD_TONES[bar] {
                    self.music_voices.push(MusicVoice {
                        kind: MusicKind::Pad,
                        freq: f,
                        pos: 0,
                        dur: (step_len * 16) as u32,
                        gain: 0.028,
                    });
                }
            }
            if self.boss_mode {
                // Boss: driving bass on every 8th, root/octave.
                if s16 % 2 == 0 {
                    let f = if s16 % 4 == 0 { root } else { root * 2.0 };
                    self.music_voices.push(MusicVoice {
                        kind: MusicKind::Bass,
                        freq: f,
                        pos: 0,
                        dur: (step_len * 2) as u32,
                        gain: 0.17,
                    });
                }
                // Arpeggio on every 16th.
                let tone = CHORD_TONES[bar][ARP_PATTERN[self.arp_idx % ARP_PATTERN.len()]];
                self.arp_idx += 1;
                self.music_voices.push(MusicVoice {
                    kind: MusicKind::Arp,
                    freq: tone * 2.0,
                    pos: 0,
                    dur: step_len as u32,
                    gain: 0.05,
                });
            } else {
                // Bass: root on 0 and 8, fifth on 10, octave on 14.
                let bass_note = match s16 {
                    0 | 8 => Some(root),
                    10 => Some(root * 1.5),
                    14 => Some(root * 2.0),
                    _ => None,
                };
                if let Some(f) = bass_note {
                    self.music_voices.push(MusicVoice {
                        kind: MusicKind::Bass,
                        freq: f,
                        pos: 0,
                        dur: (step_len * 3) as u32,
                        gain: 0.16,
                    });
                }
                // Arpeggio on 8th notes, cycling the chord tones an octave up.
                if s16 % 2 == 0 {
                    let tone = CHORD_TONES[bar][ARP_PATTERN[self.arp_idx % ARP_PATTERN.len()]];
                    self.arp_idx += 1;
                    self.music_voices.push(MusicVoice {
                        kind: MusicKind::Arp,
                        freq: tone * 2.0,
                        pos: 0,
                        dur: (step_len * 2) as u32,
                        gain: 0.05,
                    });
                }
            }
        }

        /// Render interleaved stereo i16 samples (mono mix, both ears).
        pub fn render(&mut self, out: &mut [i16]) {
            let frames = out.len() / 2;
            for i in 0..frames {
                if self.music_on {
                    let step = self.music_time / self.step_len();
                    if step != self.music_step {
                        self.music_step = step;
                        self.on_music_step(step);
                    }
                    self.music_time += 1;
                }
                let mut acc = 0.0f32;
                for v in &mut self.voices {
                    acc += v.sample();
                }
                for v in &mut self.music_voices {
                    acc += v.sample();
                }
                // Gentle smoothing to take the edge off the noise bursts.
                self.lp += 0.5 * (acc - self.lp);
                let mixed = (acc + self.lp) * 0.5;
                let s = (mixed.clamp(-1.0, 1.0) * 32767.0) as i16;
                out[i * 2] = s;
                out[i * 2 + 1] = s;
            }
            self.voices.retain(|v| v.pos < v.duration());
            self.music_voices.retain(|v| v.pos < v.dur);
        }
    }

    /// Messages from the game loop to the audio thread.
    #[derive(Clone, Copy)]
    pub enum Cmd {
        Sfx(Sfx),
        /// Boss on screen: switch the BGM pattern.
        Boss(bool),
    }

    pub type Queue = Arc<Mutex<VecDeque<Cmd>>>;

    pub fn new_queue() -> Queue {
        Arc::new(Mutex::new(VecDeque::new()))
    }

    // ------------------------------------------------------------ ALSA raw

    #[repr(C)]
    struct HwParams {
        flags: u32,
        masks: [[u32; 8]; 3],
        mres: [[u32; 8]; 5],
        intervals: [[u32; 3]; 12], // min, max, flags
        ires: [[u32; 3]; 9],
        rmask: u32,
        cmask: u32,
        info: u32,
        msbits: u32,
        rate_num: u32,
        rate_den: u32,
        fifo_size: u64,
        reserved: [u8; 64],
    }

    #[repr(C)]
    struct SwParams {
        tstamp_mode: i32,
        period_step: u32,
        sleep_min: u32,
        avail_min: u64,
        xfer_align: u64,
        start_threshold: u64,
        stop_threshold: u64,
        silence_threshold: u64,
        silence_size: u64,
        boundary: u64,
        proto: u32,
        tstamp_type: u32,
        reserved: [u8; 56],
    }

    fn ioctl_req(dir: u64, size: u64, nr: u64) -> u64 {
        (dir << 30) | (size << 16) | ((b'A' as u64) << 8) | nr
    }

    /// Find a playback card: speaker (tas5805m, S32_LE) first, then
    /// line out (spi32766) and headphones (tlv320aic3x), both S16_LE.
    fn find_card() -> Option<(u32, bool)> {
        let mut text = String::new();
        File::open("/proc/asound/cards").ok()?.read_to_string(&mut text).ok()?;
        let mut current: Option<u32> = None;
        let mut found: Vec<(u32, i32, bool)> = Vec::new(); // card, priority, s32
        for line in text.lines() {
            let t = line.trim_start();
            if let Some(rest) = t.strip_prefix(|c: char| c.is_ascii_digit()) {
                let _ = rest;
            }
            // Card header lines look like: " 0 [id ]: driver - name"
            let mut parts = t.splitn(2, ' ');
            if let Ok(n) = parts.next().unwrap_or("").parse::<u32>() {
                if t.contains('[') {
                    current = Some(n);
                }
            }
            if let Some(card) = current {
                if line.contains("tas5805m") {
                    found.push((card, 0, true));
                } else if line.contains("spi32766") {
                    found.push((card, 1, false));
                } else if line.contains("tlv320aic3x") {
                    found.push((card, 2, false));
                }
            }
        }
        found.sort_by_key(|f| f.1);
        found.first().map(|f| (f.0, f.2))
    }

    struct AlsaOut {
        file: File,
        s32: bool,
    }

    impl AlsaOut {
        fn open() -> Option<AlsaOut> {
            let (card, s32) = find_card().or(Some((0, false)))?;
            let path = format!("/dev/snd/pcmC{card}D0p");
            let file = std::fs::OpenOptions::new().write(true).open(&path).ok()?;
            let fd = file.as_raw_fd();
            unsafe {
                // PVERSION (informational; also confirms the node talks ALSA)
                let mut version: i32 = 0;
                if libc::ioctl(fd, ioctl_req(2, 4, 0x00) as _, &mut version) < 0 {
                    return None;
                }
                let mut hw: HwParams = std::mem::zeroed();
                for m in &mut hw.masks {
                    *m = [0xffff_ffff; 8];
                }
                for iv in &mut hw.intervals {
                    *iv = [0, 0xffff_ffff, 0];
                }
                // ACCESS = RW_INTERLEAVED (3), mask index 0
                hw.masks[0] = [0; 8];
                hw.masks[0][0] = 1 << 3;
                // FORMAT: S16_LE (2) or S32_LE (10), mask index 1
                hw.masks[1] = [0; 8];
                hw.masks[1][0] = 1 << if s32 { 10 } else { 2 };
                // SUBFORMAT = STD (0), mask index 2
                hw.masks[2] = [0; 8];
                hw.masks[2][0] = 1;
                // CHANNELS interval index 2, RATE index 3 (param - 8)
                hw.intervals[2] = [2, 2, 1];
                hw.intervals[3] = [RATE, RATE, 1];
                hw.rmask = 0xffff_ffff;
                let req = ioctl_req(3, std::mem::size_of::<HwParams>() as u64, 0x11);
                if libc::ioctl(fd, req as _, &mut hw) < 0 {
                    return None;
                }
                let buffer_frames = hw.intervals[9][1].max(4096) as u64; // BUFFER_SIZE max
                let mut sw: SwParams = std::mem::zeroed();
                sw.period_step = 1;
                sw.avail_min = 1024;
                sw.start_threshold = 1;
                sw.stop_threshold = buffer_frames;
                let mut boundary = buffer_frames;
                while boundary * 2 <= (1 << 30) {
                    boundary *= 2;
                }
                sw.boundary = boundary;
                sw.proto = version as u32;
                let req = ioctl_req(3, std::mem::size_of::<SwParams>() as u64, 0x13);
                if libc::ioctl(fd, req as _, &mut sw) < 0 {
                    return None;
                }
                // PREPARE
                if libc::ioctl(fd, ioctl_req(0, 0, 0x40) as _) < 0 {
                    return None;
                }
            }
            Some(AlsaOut { file, s32 })
        }

        fn prepare(&self) {
            unsafe {
                libc::ioctl(self.file.as_raw_fd(), ioctl_req(0, 0, 0x40) as _);
            }
        }

        fn write_frames(&mut self, pcm16: &[i16]) {
            let fd = self.file.as_raw_fd();
            if self.s32 {
                let mut buf32 = Vec::with_capacity(pcm16.len());
                for s in pcm16 {
                    buf32.push((*s as i32) << 16);
                }
                self.write_all(fd, unsafe {
                    std::slice::from_raw_parts(buf32.as_ptr() as *const u8, buf32.len() * 4)
                });
            } else {
                self.write_all(fd, unsafe {
                    std::slice::from_raw_parts(pcm16.as_ptr() as *const u8, pcm16.len() * 2)
                });
            }
        }

        fn write_all(&mut self, fd: i32, mut bytes: &[u8]) {
            let mut retried = false;
            while !bytes.is_empty() {
                let n = unsafe {
                    libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len())
                };
                if n > 0 {
                    bytes = &bytes[n as usize..];
                } else if !retried {
                    // Underrun (EPIPE) or transient error: re-prepare once.
                    retried = true;
                    self.prepare();
                } else {
                    return;
                }
            }
        }
    }

    /// Playback thread: drains the effect queue into the mixer and
    /// writes 1024-frame chunks. Without a device it just drains.
    pub fn run(queue: Queue) {
        let mut out = AlsaOut::open();
        if out.is_none() {
            eprintln!("sound: no ALSA playback device, running silent");
        }
        let mut mixer = Mixer::new();
        let mut buf = vec![0i16; 1024 * 2];
        loop {
            {
                let mut q = queue.lock().unwrap();
                while let Some(cmd) = q.pop_front() {
                    match cmd {
                        Cmd::Sfx(sfx) => mixer.trigger(sfx),
                        Cmd::Boss(on) => mixer.set_boss_mode(on),
                    }
                }
            }
            mixer.render(&mut buf);
            match &mut out {
                Some(o) => o.write_frames(&buf),
                None => std::thread::sleep(std::time::Duration::from_millis(21)),
            }
        }
    }

    pub fn spawn(queue: Queue) {
        std::thread::spawn(move || run(queue));
    }

    /// Offline render for `--wav`: a short scripted sequence so the
    /// effects can be auditioned on a PC.
    pub fn render_demo_wav(path: &str) -> std::io::Result<()> {
        // 14 s: normal BGM (Am F C G at 84 BPM), the boss pattern
        // from 5 s to 10 s, then back to normal, with a few effects
        // on top so both patterns can be auditioned.
        let seconds = 14.0f32;
        let total = (RATE as f32 * seconds) as usize;
        let mut mixer = Mixer::new();
        let mut pcm = vec![0i16; total * 2];
        let script: [(f32, Sfx); 6] = [
            (1.05, Sfx::Shot),
            (1.20, Sfx::Shot),
            (1.35, Sfx::Shot),
            (2.55, Sfx::Hit),
            (3.90, Sfx::Explosion),
            (9.20, Sfx::BossExplosion),
        ];
        let boss_script: [(f32, bool); 2] = [(5.0, true), (10.0, false)];
        let chunk = 1024;
        let mut done = 0;
        let mut next = 0;
        let mut next_boss = 0;
        while done < total {
            let now_sec = done as f32 / RATE as f32;
            while next < script.len() && script[next].0 <= now_sec {
                mixer.trigger(script[next].1);
                next += 1;
            }
            while next_boss < boss_script.len() && boss_script[next_boss].0 <= now_sec {
                mixer.set_boss_mode(boss_script[next_boss].1);
                next_boss += 1;
            }
            let n = chunk.min(total - done);
            mixer.render(&mut pcm[done * 2..(done + n) * 2]);
            done += n;
        }
        let mut wav = Vec::new();
        let data_len = (pcm.len() * 2) as u32;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&RATE.to_le_bytes());
        wav.extend_from_slice(&(RATE * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for s in &pcm {
            wav.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, wav)
    }

    pub fn layout_check() -> (usize, usize) {
        (std::mem::size_of::<HwParams>(), std::mem::size_of::<SwParams>())
    }
}

// ---------------------------------------------------------------- game

const W: i32 = 1920;
const H: i32 = 480;

#[derive(Clone, Copy)]
struct Bullet {
    x: f32,
    y: f32,
    vx: f32,
    alive: bool,
}

#[derive(Clone, Copy)]
struct Fish {
    x: f32,
    y: f32,
    phase: f32,
    hp: i32,
    alive: bool,
    boss: bool,
    flash: f32,
}

#[derive(Clone, Copy)]
struct Particle {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    life: f32,
    alive: bool,
}

#[derive(Clone, Copy)]
struct Bubble {
    x: f32,
    y: f32,
    r: f32,
    speed: f32,
    layer: f32,
}

struct Game {
    t: f32,
    ship_x: f32,
    ship_y: f32,
    fire_cd: f32,
    spawn_cd: f32,
    boss_cd: f32,
    score: u32,
    bullets: Vec<Bullet>,
    fishes: Vec<Fish>,
    particles: Vec<Particle>,
    bubbles: Vec<Bubble>,
    rng: u32,
    /// Sound effects triggered since the last frame; main drains this
    /// into the audio thread's queue.
    sfx: Vec<sound::Sfx>,
    last_hit_sfx: f32,
}

impl Game {
    fn new() -> Game {
        let mut g = Game {
            t: 0.0,
            ship_x: 200.0,
            ship_y: 240.0,
            fire_cd: 0.0,
            spawn_cd: 1.0,
            boss_cd: 12.0,
            score: 0,
            bullets: Vec::new(),
            fishes: Vec::new(),
            particles: Vec::new(),
            bubbles: Vec::new(),
            rng: 0x12345678,
            sfx: Vec::new(),
            last_hit_sfx: -1.0,
        };
        for i in 0..90 {
            let layer = (i % 3) as f32;
            let x = g.rand() * W as f32;
            let y = g.rand() * H as f32;
            g.bubbles.push(Bubble { x, y, r: 1.0 + layer, speed: 30.0 + layer * 55.0, layer });
        }
        g
    }

    fn rand(&mut self) -> f32 {
        // xorshift32
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        (x % 10000) as f32 / 10000.0
    }

    fn explode(&mut self, x: f32, y: f32, n: usize, col_spread: f32) {
        for _ in 0..n {
            let a = self.rand() * std::f32::consts::TAU;
            let sp = 40.0 + self.rand() * 160.0 * col_spread;
            let life = 0.5 + self.rand() * 0.6;
            self.particles.push(Particle { x, y, vx: a.cos() * sp, vy: a.sin() * sp, life, alive: true });
        }
    }

    fn update(&mut self, dt: f32, ctrl_x: Option<i32>, ctrl_y: Option<i32>) {
        self.t += dt;

        // Ship: each axis follows its control (touch or fader) when
        // one is active, otherwise that axis flies the autopilot wave.
        let tx = ctrl_x.map(|x| x as f32).unwrap_or(220.0 + (self.t * 0.4).sin() * 60.0);
        let ty = ctrl_y.map(|y| y as f32).unwrap_or(240.0 + (self.t * 0.9).sin() * 130.0);
        let k = (dt * 10.0).min(1.0);
        self.ship_x += (tx - self.ship_x) * k;
        self.ship_y += (ty - self.ship_y) * k;
        self.ship_x = self.ship_x.clamp(40.0, W as f32 - 80.0);
        self.ship_y = self.ship_y.clamp(30.0, H as f32 - 30.0);

        // Background bubbles drift left (parallax) and wrap around.
        let wrap_y: Vec<f32> = (0..self.bubbles.len()).map(|_| self.rand() * H as f32).collect();
        for (i, b) in self.bubbles.iter_mut().enumerate() {
            b.x -= b.speed * dt;
            if b.x < -4.0 {
                b.x = W as f32 + 4.0;
                b.y = wrap_y[i];
            }
        }

        // Auto fire.
        self.fire_cd -= dt;
        if self.fire_cd <= 0.0 {
            self.fire_cd = 0.13;
            self.bullets.push(Bullet {
                x: self.ship_x + 34.0,
                y: self.ship_y,
                vx: 900.0,
                alive: true,
            });
            self.sfx.push(sound::Sfx::Shot);
        }
        for b in &mut self.bullets {
            b.x += b.vx * dt;
            if b.x > W as f32 + 20.0 {
                b.alive = false;
            }
        }

        // Spawn small fish.
        self.spawn_cd -= dt;
        if self.spawn_cd <= 0.0 {
            self.spawn_cd = 0.9 + self.rand() * 1.4;
            let fy = 60.0 + self.rand() * (H as f32 - 120.0);
            let phase = self.rand() * std::f32::consts::TAU;
            self.fishes.push(Fish {
                x: W as f32 + 60.0,
                y: fy,
                phase,
                hp: 3,
                alive: true,
                boss: false,
                flash: 0.0,
            });
        }

        // Boss cycle.
        self.boss_cd -= dt;
        if self.boss_cd <= 0.0 && !self.fishes.iter().any(|f| f.boss && f.alive) {
            self.fishes.push(Fish {
                x: W as f32 + 320.0,
                y: H as f32 / 2.0,
                phase: 0.0,
                hp: 220,
                alive: true,
                boss: true,
                flash: 0.0,
            });
            self.boss_cd = 30.0;
        }

        // Move fish, collide with bullets and the ship.
        // Explosions and score are applied after the loop (borrow rules).
        let ship = (self.ship_x, self.ship_y);
        let mut explosions: Vec<(f32, f32, usize, f32)> = Vec::new();
        let mut gained: u32 = 0;
        for f in &mut self.fishes {
            if !f.alive {
                continue;
            }
            if f.boss {
                let target_x = W as f32 - 330.0;
                if f.x > target_x {
                    f.x -= 130.0 * dt;
                } else {
                    f.y = H as f32 / 2.0 + (self.t * 0.55).sin() * 110.0;
                }
            } else {
                f.x -= 190.0 * dt;
                f.y += (self.t * 3.0 + f.phase).sin() * 34.0 * dt;
            }
            if f.x < -360.0 {
                f.alive = false;
                continue;
            }
            f.flash = (f.flash - dt).max(0.0);
            let (rx, ry) = if f.boss { (300.0, 95.0) } else { (46.0, 17.0) };
            for b in &mut self.bullets {
                if !b.alive {
                    continue;
                }
                let dx = (b.x - f.x) / rx;
                let dy = (b.y - f.y) / ry;
                if dx * dx + dy * dy <= 1.0 {
                    b.alive = false;
                    f.hp -= 1;
                    f.flash = 0.06;
                    if f.hp <= 0 {
                        f.alive = false;
                        gained += if f.boss { 5000 } else { 100 };
                        let n = if f.boss { 90 } else { 14 };
                        explosions.push((f.x, f.y, n, if f.boss { 1.6 } else { 1.0 }));
                        self.sfx.push(if f.boss {
                            sound::Sfx::BossExplosion
                        } else {
                            sound::Sfx::Explosion
                        });
                    } else if self.t - self.last_hit_sfx > 0.05 {
                        self.last_hit_sfx = self.t;
                        self.sfx.push(sound::Sfx::Hit);
                    }
                    break;
                }
            }
            // Ship contact: small push-back of the fish, no death in scaffold.
            let dx = f.x - ship.0;
            let dy = f.y - ship.1;
            if dx * dx + dy * dy < 52.0 * 52.0 && !f.boss {
                f.alive = false;
                explosions.push((f.x, f.y, 10, 1.0));
            }
        }
        self.score += gained;
        for (x, y, n, spread) in explosions {
            self.explode(x, y, n, spread);
        }

        for p in &mut self.particles {
            p.x += p.vx * dt;
            p.y += p.vy * dt;
            p.life -= dt;
            if p.life <= 0.0 {
                p.alive = false;
            }
        }

        self.bullets.retain(|b| b.alive);
        self.fishes.retain(|f| f.alive);
        self.particles.retain(|p| p.alive);
    }

    fn draw_fish(c: &mut Canvas, f: &Fish) {
        let (x, y) = (f.x as i32, f.y as i32);
        let base = if f.flash > 0.0 {
            rgb(255, 255, 255)
        } else if f.boss {
            rgb(214, 69, 65)
        } else {
            rgb(240, 145, 60)
        };
        let dark = if f.flash > 0.0 {
            rgb(255, 255, 255)
        } else if f.boss {
            rgb(150, 40, 40)
        } else {
            rgb(180, 100, 40)
        };
        if f.boss {
            // Long body: the whole point of a 1920-wide screen.
            c.ellipse(x, y, 300, 95, base);
            c.triangle((x + 260, y), (x + 390, y - 105), (x + 390, y + 105), dark);
            c.triangle((x - 40, y - 80), (x + 60, y - 150), (x + 130, y - 70), dark);
            c.circle(x - 215, y - 22, 15, rgb(255, 255, 255));
            c.circle(x - 215, y - 22, 7, rgb(20, 20, 30));
            // HP bar
            let w = 620;
            c.rect(x - w / 2, 18, w, 10, rgb(40, 40, 60));
            let hpw = (w as f32 * (f.hp as f32 / 220.0)) as i32;
            if hpw > 0 {
                c.rect(x - w / 2, 18, hpw, 10, rgb(255, 90, 80));
            }
            c.text(x - 60, 36, 3, rgb(255, 200, 180), "BOSS");
        } else {
            c.ellipse(x, y, 46, 17, base);
            c.triangle((x + 38, y), (x + 62, y - 18), (x + 62, y + 18), dark);
            c.circle(x - 30, y - 4, 4, rgb(20, 20, 30));
        }
    }

    fn draw(&self, c: &mut Canvas, ctrl_label: &str) {
        // Deep-sea gradient.
        for y in 0..H {
            let t = y as f32 / H as f32;
            let col = rgb(
                (4.0 + 6.0 * t) as u32,
                (16.0 + 22.0 * t) as u32,
                (38.0 + 30.0 * t) as u32,
            );
            c.rect(0, y, W, 1, col);
        }
        // Bubbles / particles of light.
        for b in &self.bubbles {
            let col = match b.layer as i32 {
                0 => rgb(24, 60, 96),
                1 => rgb(36, 88, 132),
                _ => rgb(60, 130, 180),
            };
            c.circle(b.x as i32, b.y as i32, b.r as i32, col);
        }

        // Ship: slim dart built from triangles.
        let (sx, sy) = (self.ship_x as i32, self.ship_y as i32);
        c.triangle((sx - 36, sy + 14), (sx + 40, sy), (sx - 36, sy - 14), rgb(120, 220, 255));
        c.triangle((sx - 30, sy + 20), (sx - 6, sy + 2), (sx - 38, sy + 2), rgb(70, 150, 210));
        c.triangle((sx - 30, sy - 20), (sx - 6, sy - 2), (sx - 38, sy - 2), rgb(70, 150, 210));
        c.circle(sx + 8, sy, 5, rgb(230, 250, 255));
        // Engine glow
        let glow = 8 + ((self.t * 20.0).sin() * 3.0) as i32;
        c.circle(sx - 42, sy, glow.max(3), rgb(255, 170, 60));

        // Bullets.
        for b in &self.bullets {
            c.rect(b.x as i32 - 8, b.y as i32 - 2, 16, 4, rgb(255, 230, 120));
        }

        // Fish.
        for f in &self.fishes {
            Self::draw_fish(c, f);
        }

        // Particles.
        for p in &self.particles {
            c.circle(p.x as i32, p.y as i32, 3, rgb(255, 190, 90));
        }

        // HUD.
        let score = format!("SCORE {:06}", self.score);
        c.text(24, 16, 4, rgb(200, 235, 255), &score);
        if !ctrl_label.is_empty() {
            c.text(24, H - 28, 3, rgb(120, 180, 220), ctrl_label);
        }
        if self.t < 4.0 {
            c.text(W / 2 - 330, 60, 9, rgb(160, 225, 255), "WIDE SHOOTER");
            c.text(W / 2 - 200, 140, 4, rgb(120, 180, 220), "FJ1 SCAFFOLD");
        }
    }
}

// ---------------------------------------------------------------- selftest

fn push_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// Encode a CONTROL_VALUE event frame the way fj1controld sends it.
fn encode_control_value_frame(target: u32, value: i32) -> Vec<u8> {
    let mut payload = Vec::new();
    push_varint(&mut payload, 1 << 3); // field 1: kind
    push_varint(&mut payload, 3); // EVENT
    push_varint(&mut payload, 4 << 3); // field 4: event
    push_varint(&mut payload, 1); // CONTROL_VALUE
    push_varint(&mut payload, 5 << 3); // field 5: target
    push_varint(&mut payload, target as u64);
    push_varint(&mut payload, 6 << 3); // field 6: value (sint32)
    push_varint(&mut payload, ((value << 1) ^ (value >> 31)) as u32 as u64); // zigzag
    let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&payload);
    frame
}

fn selftest() {
    // 0. ALSA struct layout must match the kernel ABI (608 bytes).
    let (hw_size, sw_size) = sound::layout_check();
    assert_eq!(hw_size, 608, "snd_pcm_hw_params size drifted: {hw_size}");
    println!("selftest 0/3 ok: ALSA hw_params layout = {hw_size} bytes (sw_params {sw_size})");

    // 1. Codec round trip.
    let frame = encode_control_value_frame(fj1::ADC_CROSSFADER, 2048);
    let msg = fj1::decode(&frame[4..]);
    assert_eq!(
        msg,
        fj1::Message { kind: 3, event: 1, target: 1, value: 2048 },
        "codec round trip"
    );
    println!("selftest 1/3 ok: codec round trip");

    // 2. Client against a mock fj1controld on 127.0.0.1:4771.
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:4771")
        .expect("bind mock server (is something already on 4771?)");
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().expect("accept");
        // Connect-time resend: faders at rest (crossfader near the
        // left end, which reads 4000 on the real hardware).
        s.write_all(&encode_control_value_frame(fj1::ADC_CROSSFADER, 4000)).unwrap();
        s.write_all(&encode_control_value_frame(fj1::ADC_VOL_L, 2000)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(150));
        // The player pushes the crossfader right (value falls to ~0)
        // and the channel fader far (value also falls to ~0).
        s.write_all(&encode_control_value_frame(fj1::ADC_CROSSFADER, 100)).unwrap();
        s.write_all(&encode_control_value_frame(fj1::ADC_VOL_L, 100)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
    });
    let state = fj1::spawn();
    let deadline = Instant::now() + Duration::from_secs(3);
    let ok = loop {
        {
            let s = state.lock().unwrap();
            if s.cross_engaged && s.vol_engaged && s.cross == Some(100) && s.vol_l == Some(100) {
                break true;
            }
        }
        if Instant::now() > deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(ok, "client did not pick up the mock fader moves");
    let (tx, ty) = {
        let s = state.lock().unwrap();
        (s.target_x(W), s.target_y(H))
    };
    println!("selftest 2/3 ok: mock faders engaged, target = ({:?}, {:?})", tx, ty);
    assert!(tx.unwrap() > 1700 && ty.unwrap() < 80, "fader mapping range");
    let _ = server.join();

    // 3. The ship actually flies to the fader target.
    let mut game = Game::new();
    let dt = 1.0 / 60.0;
    for _ in 0..120 {
        game.update(dt, tx, ty);
    }
    assert!(
        (game.ship_x - tx.unwrap() as f32).abs() < 5.0
            && (game.ship_y - ty.unwrap() as f32).abs() < 5.0,
        "ship did not reach the fader target: ship=({}, {}), target=({:?}, {:?})",
        game.ship_x,
        game.ship_y,
        tx,
        ty
    );
    println!("selftest 3/3 ok: ship reached the fader target");
    println!("selftest PASS");
}

// ---------------------------------------------------------------- main

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--selftest") {
        selftest();
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--wav") {
        let path = args.get(i + 1).map(|s| s.as_str()).unwrap_or("sfx-demo.wav");
        sound::render_demo_wav(path).expect("write wav");
        println!("wrote sfx demo: {path}");
        return;
    }
    let headless = args.iter().position(|a| a == "--headless").map(|i| {
        args.get(i + 1)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(600)
    });

    let mut game = Game::new();

    if let Some(frames) = headless {
        let dt = 1.0 / 60.0;
        for _ in 0..frames {
            game.update(dt, None, None);
        }
        let mut canvas = Canvas::new(W as usize, H as usize);
        game.draw(&mut canvas, "");
        if let Some(i) = args.iter().position(|a| a == "--ppm") {
            if let Some(path) = args.get(i + 1) {
                let mut out = format!("P6\n{} {}\n255\n", canvas.w, canvas.h).into_bytes();
                for p in &canvas.px {
                    out.push((p >> 16) as u8);
                    out.push((p >> 8) as u8);
                    out.push(*p as u8);
                }
                std::fs::write(path, out).expect("write ppm");
                println!("wrote screenshot: {path}");
            }
        }
        println!(
            "headless ok: {} frames, score={}, bullets={}, fishes={}, particles={}",
            frames,
            game.score,
            game.bullets.len(),
            game.fishes.len(),
            game.particles.len()
        );
        return;
    }

    let fb = match Fb::open("/dev/fb0") {
        Ok(f) => f,
        Err(e) => {
            eprintln!("cannot open /dev/fb0: {e}");
            std::process::exit(1);
        }
    };
    let (lw, lh) = fb.logical_size();
    if (lw, lh) != (1920, 480) {
        eprintln!("warning: logical size is {lw}x{lh}, game is tuned for 1920x480");
    }
    let mut canvas = Canvas::new(lw, lh);
    let mut touch = Touch::open("/dev/input/event2");
    let fj1_state = fj1::spawn();
    let sfx_queue = sound::new_queue();
    sound::spawn(sfx_queue.clone());
    let mut boss_music = false;

    let mut last = Instant::now();
    loop {
        let now = Instant::now();
        let mut dt = now.duration_since(last).as_secs_f32();
        last = now;
        if dt > 0.05 {
            dt = 0.05;
        }
        touch.poll();
        // Touch wins while a finger is down; otherwise any fader that
        // has actually been moved steers its axis.
        let (ctrl_x, ctrl_y, label) = if touch.down && touch.x >= 0 {
            (Some(touch.x), Some(touch.y), "TOUCH")
        } else {
            let s = fj1_state.lock().unwrap();
            let label = if s.cross_engaged || s.vol_engaged {
                "FADER"
            } else if s.connected {
                "AUTO - MOVE A FADER OR TOUCH"
            } else {
                "AUTO"
            };
            (s.target_x(W), s.target_y(H), label)
        };
        game.update(dt, ctrl_x, ctrl_y);
        let boss_now = game.fishes.iter().any(|f| f.boss && f.alive);
        if boss_now != boss_music {
            boss_music = boss_now;
            sfx_queue.lock().unwrap().push_back(sound::Cmd::Boss(boss_now));
        }
        if !game.sfx.is_empty() {
            let mut q = sfx_queue.lock().unwrap();
            for sfx in game.sfx.drain(..) {
                q.push_back(sound::Cmd::Sfx(sfx));
            }
        }
        game.draw(&mut canvas, label);
        fb.flush(&canvas.px);
        let elapsed = Instant::now().duration_since(now);
        let target = Duration::from_micros(16_666);
        if elapsed < target {
            std::thread::sleep(target - elapsed);
        }
    }
}
