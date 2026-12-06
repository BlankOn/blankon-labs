//! A minimal VNC (RFB, RFC 6143) client and the GTK widget that shows it.
//!
//! The protocol runs over any async byte stream (a Unix socket, or a gRPC
//! proxy stream) on the tokio runtime from [`crate::rt`]. It owns the
//! framebuffer and, after every complete FramebufferUpdate, hands a snapshot
//! to the GTK thread. Frames are coalesced: if the UI falls behind, only the
//! newest snapshot is drawn. Keyboard and pointer input from the widget go
//! back to the server through a channel.
//!
//! Supported: protocol 3.3/3.7/3.8, security type None, Raw and CopyRect
//! encodings, the DesktopSize and Cursor pseudo-encodings. The guest's
//! pointer shape is shown as the widget's own cursor, so it moves without
//! lag; until the guest sends one (e.g. on a text console) it is an arrow.

use anyhow::{anyhow, bail, Context, Result};
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::glib::translate::IntoGlib;
use gtk::{gdk, glib, graphene, gsk};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

// ---------------------------------------------------------------------------
// Protocol: pure parts
// ---------------------------------------------------------------------------

const ENC_RAW: i32 = 0;
const ENC_COPYRECT: i32 = 1;
const ENC_DESKTOP_SIZE: i32 = -223;
const ENC_CURSOR: i32 = -239;

/// Bytes per pixel of the format we ask the server for.
const BPP: usize = 4;

/// Keysyms used by [`VncView::send_ctrl_alt_del`].
const XK_CONTROL_L: u32 = 0xffe3;
const XK_ALT_L: u32 = 0xffe9;
const XK_DELETE: u32 = 0xffff;

/// What the server told us in ServerInit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInit {
    pub width: u16,
    pub height: u16,
    pub name: String,
}

/// The client's copy of the remote screen: 32 bpp, memory order B,G,R,X
/// (`gdk::MemoryFormat::B8g8r8x8`), stride = width * 4.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Framebuffer {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl Framebuffer {
    pub fn new(width: u32, height: u32) -> Self {
        Framebuffer { width, height, data: vec![0; width as usize * height as usize * BPP] }
    }

    pub fn stride(&self) -> usize {
        self.width as usize * BPP
    }

    /// Resizes to `width`×`height`, clearing to black.
    pub fn resize(&mut self, width: u32, height: u32) {
        *self = Framebuffer::new(width, height);
    }

    /// Clips a rectangle to the framebuffer; returns the visible width/height.
    fn clip(&self, x: u32, y: u32, w: u32, h: u32) -> (usize, usize) {
        let cw = w.min(self.width.saturating_sub(x)) as usize;
        let ch = h.min(self.height.saturating_sub(y)) as usize;
        (cw, ch)
    }

    /// Writes `w`×`h` pixels of `data` (tightly packed, 4 bytes per pixel)
    /// at (`x`,`y`). Parts outside the framebuffer are dropped.
    pub fn apply_raw(&mut self, x: u32, y: u32, w: u32, h: u32, data: &[u8]) {
        let src_stride = w as usize * BPP;
        debug_assert!(data.len() >= src_stride * h as usize);
        let (cw, ch) = self.clip(x, y, w, h);
        let stride = self.stride();
        for row in 0..ch {
            let dst = (y as usize + row) * stride + x as usize * BPP;
            let src = row * src_stride;
            self.data[dst..dst + cw * BPP].copy_from_slice(&data[src..src + cw * BPP]);
        }
    }

    /// Copies the `w`×`h` rectangle at (`sx`,`sy`) to (`dx`,`dy`). Source and
    /// destination may overlap.
    pub fn copy_rect(&mut self, sx: u32, sy: u32, dx: u32, dy: u32, w: u32, h: u32) {
        let (sw, sh) = self.clip(sx, sy, w, h);
        let (dw, dh) = self.clip(dx, dy, w, h);
        let (cw, ch) = (sw.min(dw), sh.min(dh));
        if cw == 0 || ch == 0 {
            return;
        }
        let stride = self.stride();
        let row_copy = |data: &mut Vec<u8>, row: usize| {
            let src = (sy as usize + row) * stride + sx as usize * BPP;
            let dst = (dy as usize + row) * stride + dx as usize * BPP;
            data.copy_within(src..src + cw * BPP, dst);
        };
        // Moving down: copy bottom rows first so sources aren't overwritten.
        if dy > sy {
            for row in (0..ch).rev() {
                row_copy(&mut self.data, row);
            }
        } else {
            for row in 0..ch {
                row_copy(&mut self.data, row);
            }
        }
    }
}

/// SetPixelFormat: 32 bpp, depth 24, little endian, true colour, max 255,
/// shifts r16 g8 b0, so pixels arrive as B,G,R,X bytes.
pub fn encode_set_pixel_format() -> Vec<u8> {
    let mut m = vec![0u8, 0, 0, 0];
    m.extend_from_slice(&[32, 24, 0, 1]); // bpp, depth, big-endian=0, true-colour=1
    m.extend_from_slice(&255u16.to_be_bytes());
    m.extend_from_slice(&255u16.to_be_bytes());
    m.extend_from_slice(&255u16.to_be_bytes());
    m.extend_from_slice(&[16, 8, 0, 0, 0, 0]); // shifts r g b + 3 padding
    m
}

pub fn encode_set_encodings(encodings: &[i32]) -> Vec<u8> {
    let mut m = vec![2u8, 0];
    m.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
    for e in encodings {
        m.extend_from_slice(&e.to_be_bytes());
    }
    m
}

pub fn encode_update_request(incremental: bool, x: u16, y: u16, w: u16, h: u16) -> Vec<u8> {
    let mut m = vec![3u8, incremental as u8];
    for v in [x, y, w, h] {
        m.extend_from_slice(&v.to_be_bytes());
    }
    m
}

pub fn encode_key(down: bool, keysym: u32) -> Vec<u8> {
    let mut m = vec![4u8, down as u8, 0, 0];
    m.extend_from_slice(&keysym.to_be_bytes());
    m
}

pub fn encode_pointer(mask: u8, x: u16, y: u16) -> Vec<u8> {
    let mut m = vec![5u8, mask];
    m.extend_from_slice(&x.to_be_bytes());
    m.extend_from_slice(&y.to_be_bytes());
    m
}

/// Maps a framebuffer of `fw`×`fh` into a `ww`×`wh` area, keeping the
/// aspect ratio and centring it. Returns (offset x, offset y, scale).
pub fn fit(ww: f64, wh: f64, fw: f64, fh: f64) -> (f64, f64, f64) {
    if fw <= 0.0 || fh <= 0.0 || ww <= 0.0 || wh <= 0.0 {
        return (0.0, 0.0, 1.0);
    }
    let scale = (ww / fw).min(wh / fh);
    ((ww - fw * scale) / 2.0, (wh - fh * scale) / 2.0, scale)
}

/// Widget coordinates → framebuffer pixel, clamped to the screen.
pub fn widget_to_fb(x: f64, y: f64, ww: f64, wh: f64, fw: u32, fh: u32) -> (u16, u16) {
    let (ox, oy, s) = fit(ww, wh, fw as f64, fh as f64);
    let clamp = |v: f64, max: u32| v.floor().clamp(0.0, max.saturating_sub(1) as f64) as u16;
    (clamp((x - ox) / s, fw), clamp((y - oy) / s, fh))
}

// ---------------------------------------------------------------------------
// Protocol: I/O
// ---------------------------------------------------------------------------

async fn read_u8<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<u8> {
    r.read_u8().await
}

async fn read_reason<R: AsyncRead + Unpin>(r: &mut R) -> String {
    let Ok(len) = r.read_u32().await else { return "no reason given".into() };
    let mut buf = vec![0; len.min(64 * 1024) as usize];
    if r.read_exact(&mut buf).await.is_err() {
        return "no reason given".into();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

async fn skip<R: AsyncRead + Unpin>(r: &mut R, n: u64) -> std::io::Result<()> {
    let copied = tokio::io::copy(&mut r.take(n), &mut tokio::io::sink()).await?;
    if copied != n {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// Runs the RFB handshake up to and including ServerInit.
pub async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S) -> Result<ServerInit> {
    let mut ver = [0u8; 12];
    s.read_exact(&mut ver).await.context("reading the server's protocol version")?;
    let text = std::str::from_utf8(&ver).unwrap_or("");
    let (major, minor) = text
        .strip_prefix("RFB ")
        .and_then(|v| v.trim_end().split_once('.'))
        .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
        .ok_or_else(|| anyhow!("not a VNC server (got {:?})", String::from_utf8_lossy(&ver)))?;
    if major < 3 {
        bail!("unsupported RFB version {major}.{minor}");
    }
    let minor = match (major, minor) {
        (3, m) if m < 7 => 3,
        (3, 7) => 7,
        _ => 8,
    };
    s.write_all(format!("RFB 003.00{minor}\n").as_bytes()).await?;

    if minor == 3 {
        match s.read_u32().await? {
            0 => bail!("server refused the connection: {}", read_reason(s).await),
            1 => {}
            2 => bail!("the VNC server wants a password, which is not supported"),
            t => bail!("unsupported VNC security type {t}"),
        }
    } else {
        let n = read_u8(s).await?;
        if n == 0 {
            bail!("server refused the connection: {}", read_reason(s).await);
        }
        let mut types = vec![0u8; n as usize];
        s.read_exact(&mut types).await?;
        if !types.contains(&1) {
            bail!("the VNC server offers no supported security type (offered {types:?}; only None is supported)");
        }
        s.write_all(&[1]).await?;
        if minor == 8 {
            let result = s.read_u32().await?;
            if result != 0 {
                bail!("VNC security handshake failed: {}", read_reason(s).await);
            }
        }
    }

    s.write_all(&[1]).await?; // ClientInit: shared
    let width = s.read_u16().await?;
    let height = s.read_u16().await?;
    let mut pf = [0u8; 16];
    s.read_exact(&mut pf).await?;
    let len = s.read_u32().await?;
    let mut name = vec![0u8; len.min(64 * 1024) as usize];
    s.read_exact(&mut name).await?;
    skip(s, len as u64 - name.len() as u64).await?;
    Ok(ServerInit { width, height, name: String::from_utf8_lossy(&name).into_owned() })
}

/// What [`read_message`] found.
/// The guest's pointer: RGBA pixels (straight alpha), and its hotspot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub rgba: Vec<u8>,
}

impl CursorImage {
    /// A cursor with nothing to show (the guest hid its pointer).
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0 || self.rgba.chunks(4).all(|p| p[3] == 0)
    }
}

/// Decodes a Cursor pseudo-encoding rectangle: `w*h` pixels in our pixel
/// format (B,G,R,X), then a 1-bit mask, rows padded to whole bytes, MSB
/// first.
pub fn decode_cursor(w: u32, h: u32, hot_x: u32, hot_y: u32, pixels: &[u8], mask: &[u8]) -> CursorImage {
    let row = (w as usize).div_ceil(8);
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h as usize {
        for x in 0..w as usize {
            let p = &pixels[(y * w as usize + x) * BPP..][..BPP];
            let on = mask[y * row + x / 8] & (0x80 >> (x % 8)) != 0;
            rgba.extend_from_slice(&[p[2], p[1], p[0], if on { 255 } else { 0 }]);
        }
    }
    CursorImage { width: w, height: h, hot_x, hot_y, rgba }
}

#[derive(Debug, PartialEq, Eq)]
enum ServerMsg {
    /// A complete FramebufferUpdate; `resized` if it contained DesktopSize,
    /// `cursor` the last pointer shape it contained.
    Update { resized: bool, cursor: Option<CursorImage> },
    Other,
    Eof,
}

/// Reads one server message, applying framebuffer updates to `fb`.
async fn read_message<R: AsyncRead + Unpin>(r: &mut R, fb: &mut Framebuffer, buf: &mut Vec<u8>) -> Result<ServerMsg> {
    let mut t = [0u8; 1];
    if r.read(&mut t).await? == 0 {
        return Ok(ServerMsg::Eof);
    }
    match t[0] {
        0 => {
            read_u8(r).await?;
            let n = r.read_u16().await?;
            let mut resized = false;
            let mut cursor = None;
            for _ in 0..n {
                let x = r.read_u16().await? as u32;
                let y = r.read_u16().await? as u32;
                let w = r.read_u16().await? as u32;
                let h = r.read_u16().await? as u32;
                match r.read_i32().await? {
                    ENC_RAW => {
                        buf.resize(w as usize * h as usize * BPP, 0);
                        r.read_exact(buf).await?;
                        fb.apply_raw(x, y, w, h, buf);
                    }
                    ENC_COPYRECT => {
                        let sx = r.read_u16().await? as u32;
                        let sy = r.read_u16().await? as u32;
                        fb.copy_rect(sx, sy, x, y, w, h);
                    }
                    ENC_DESKTOP_SIZE => {
                        fb.resize(w, h);
                        resized = true;
                    }
                    ENC_CURSOR => {
                        // x, y are the hotspot.
                        let mut pixels = vec![0; w as usize * h as usize * BPP];
                        r.read_exact(&mut pixels).await?;
                        let mut mask = vec![0; (w as usize).div_ceil(8) * h as usize];
                        r.read_exact(&mut mask).await?;
                        cursor = Some(decode_cursor(w, h, x.min(w.saturating_sub(1)), y.min(h.saturating_sub(1)), &pixels, &mask));
                    }
                    e => bail!("server sent unsupported encoding {e}"),
                }
            }
            Ok(ServerMsg::Update { resized, cursor })
        }
        1 => {
            // SetColourMapEntries: padding, first colour, count, 6 bytes each.
            read_u8(r).await?;
            r.read_u16().await?;
            let n = r.read_u16().await?;
            skip(r, n as u64 * 6).await?;
            Ok(ServerMsg::Other)
        }
        2 => Ok(ServerMsg::Other), // Bell
        3 => {
            // ServerCutText: 3 padding bytes, length, text.
            skip(r, 3).await?;
            let len = r.read_u32().await?;
            skip(r, len as u64).await?;
            Ok(ServerMsg::Other)
        }
        t => bail!("server sent unknown message type {t}"),
    }
}

/// Runs a whole session over `stream`: handshake, setup, then reads server
/// messages and writes client messages (from `cmds`) until either side
/// stops. `cmd_tx` is a sender for `cmds`, used to request updates.
/// `on_frame` is called with the framebuffer after setup and after every
/// complete FramebufferUpdate; `on_cursor` when the guest's pointer changes.
///
/// Returns Ok when the server closes the stream between messages or `cmds`
/// is closed (a local disconnect).
pub async fn run_session<S, F, C>(
    stream: S,
    cmds: async_channel::Receiver<Vec<u8>>,
    cmd_tx: async_channel::Sender<Vec<u8>>,
    mut on_frame: F,
    mut on_cursor: C,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut(&Framebuffer),
    C: FnMut(CursorImage),
{
    let mut stream = stream;
    let init = tokio::select! {
        r = handshake(&mut stream) => r?,
        _ = closed(&cmds) => return Ok(()),
    };
    let mut fb = Framebuffer::new(init.width as u32, init.height as u32);
    let mut setup = encode_set_pixel_format();
    setup.extend(encode_set_encodings(&[ENC_RAW, ENC_COPYRECT, ENC_DESKTOP_SIZE, ENC_CURSOR]));
    setup.extend(encode_update_request(false, 0, 0, init.width, init.height));
    stream.write_all(&setup).await?;
    stream.flush().await?;
    on_frame(&fb);

    let (r, mut w) = tokio::io::split(stream);
    let reader = async {
        let mut r = tokio::io::BufReader::with_capacity(256 * 1024, r);
        let mut buf = Vec::new();
        loop {
            match read_message(&mut r, &mut fb, &mut buf).await? {
                ServerMsg::Update { resized, cursor } => {
                    if let Some(c) = cursor {
                        on_cursor(c);
                    }
                    on_frame(&fb);
                    let req = encode_update_request(!resized, 0, 0, fb.width as u16, fb.height as u16);
                    if cmd_tx.send(req).await.is_err() {
                        return Ok(());
                    }
                }
                ServerMsg::Other => {}
                ServerMsg::Eof => return Ok(()),
            }
        }
    };
    let writer = async {
        while let Ok(mut msg) = cmds.recv().await {
            while let Ok(more) = cmds.try_recv() {
                msg.extend(more);
            }
            w.write_all(&msg).await.context("sending to the VNC server")?;
            w.flush().await?;
        }
        Ok(())
    };
    tokio::select! {
        r = reader => r,
        r = writer => r,
    }
}

/// Resolves when `rx`'s channel is closed (without consuming messages).
async fn closed(rx: &async_channel::Receiver<Vec<u8>>) {
    while !rx.is_closed() {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

// ---------------------------------------------------------------------------
// GTK side
// ---------------------------------------------------------------------------

/// A framebuffer snapshot on its way to the GTK thread.
struct Frame {
    width: u32,
    height: u32,
    stride: usize,
    data: glib::Bytes,
}

enum Event {
    /// A new frame is waiting in the slot.
    Frame,
    Cursor(CursorImage),
    Closed(Option<String>),
}

#[derive(Default)]
struct Input {
    /// Pressed hardware keycodes and the keysym sent for each, so releases
    /// match presses even if modifiers changed in between.
    keys: Vec<(u32, u32)>,
    mask: u8,
    pos: (u16, u16),
    scroll: (f64, f64),
}

mod imp {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    pub type ClosedCb = Rc<dyn Fn(Option<String>)>;

    #[derive(Default)]
    pub struct Screen {
        pub(super) texture: RefCell<Option<gdk::Texture>>,
        pub(super) size: Cell<Option<(u32, u32)>>,
        pub(super) cmd: RefCell<Option<async_channel::Sender<Vec<u8>>>>,
        pub(super) generation: Cell<u64>,
        pub(super) closed_cbs: RefCell<Vec<ClosedCb>>,
        pub(super) input: RefCell<Input>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Screen {
        const NAME: &'static str = "LabVncScreen";
        type Type = super::Screen;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Screen {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().setup_input();
        }

        fn dispose(&self) {
            if let Some(tx) = self.cmd.take() {
                tx.close();
            }
        }
    }

    impl WidgetImpl for Screen {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            let nat = if orientation == gtk::Orientation::Horizontal { 640 } else { 400 };
            (1, nat, -1, -1)
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let (ww, wh) = (obj.width() as f32, obj.height() as f32);
            snapshot.append_color(&gdk::RGBA::BLACK, &graphene::Rect::new(0.0, 0.0, ww, wh));
            if let Some(tex) = self.texture.borrow().as_ref() {
                let (fw, fh) = (tex.width() as f64, tex.height() as f64);
                let (ox, oy, s) = fit(ww as f64, wh as f64, fw, fh);
                let filter = if (s - 1.0).abs() < 1e-6 { gsk::ScalingFilter::Nearest } else { gsk::ScalingFilter::Linear };
                let bounds = graphene::Rect::new(ox as f32, oy as f32, (fw * s) as f32, (fh * s) as f32);
                snapshot.append_scaled_texture(tex, filter, &bounds);
            }
        }
    }
}

glib::wrapper! {
    /// The drawing/input widget behind [`VncView`].
    pub struct Screen(ObjectSubclass<imp::Screen>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Screen {
    fn send(&self, msg: Vec<u8>) {
        if let Some(tx) = self.imp().cmd.borrow().as_ref() {
            let _ = tx.try_send(msg);
        }
    }

    fn map(&self, x: f64, y: f64) -> Option<(u16, u16)> {
        let (fw, fh) = self.imp().size.get()?;
        Some(widget_to_fb(x, y, self.width() as f64, self.height() as f64, fw, fh))
    }

    fn pointer_at(&self, x: f64, y: f64) {
        let Some(pos) = self.map(x, y) else { return };
        let mask = {
            let mut input = self.imp().input.borrow_mut();
            input.pos = pos;
            input.mask
        };
        self.send(encode_pointer(mask, pos.0, pos.1));
    }

    fn button(&self, button: u32, down: bool, x: f64, y: f64) {
        let bit = match button {
            1 => 1u8,
            2 => 2,
            3 => 4,
            _ => return,
        };
        {
            let mut input = self.imp().input.borrow_mut();
            if down {
                input.mask |= bit;
            } else {
                input.mask &= !bit;
            }
        }
        self.pointer_at(x, y);
    }

    fn scroll(&self, dx: f64, dy: f64) {
        if self.imp().size.get().is_none() {
            return;
        }
        let mut clicks = Vec::new();
        let (mask, pos) = {
            let mut guard = self.imp().input.borrow_mut();
            let input = &mut *guard;
            input.scroll.0 += dx;
            input.scroll.1 += dy;
            for (acc, neg, pos) in [(&mut input.scroll.1, 8u8, 16u8), (&mut input.scroll.0, 32, 64)] {
                while *acc >= 1.0 {
                    clicks.push(pos);
                    *acc -= 1.0;
                }
                while *acc <= -1.0 {
                    clicks.push(neg);
                    *acc += 1.0;
                }
            }
            (input.mask, input.pos)
        };
        for bit in clicks {
            self.send(encode_pointer(mask | bit, pos.0, pos.1));
            self.send(encode_pointer(mask, pos.0, pos.1));
        }
    }

    fn key(&self, keyval: gdk::Key, keycode: u32, down: bool) {
        let keysym = {
            let mut input = self.imp().input.borrow_mut();
            if down {
                let keysym = keyval.into_glib();
                if !input.keys.iter().any(|&(c, _)| c == keycode) {
                    input.keys.push((keycode, keysym));
                }
                keysym
            } else if let Some(i) = input.keys.iter().position(|&(c, _)| c == keycode) {
                input.keys.remove(i).1
            } else {
                keyval.into_glib()
            }
        };
        if keysym != 0 {
            self.send(encode_key(down, keysym));
        }
    }

    /// Releases every key and button we think is held (on focus loss).
    fn release_all(&self) {
        let (keys, mask, pos) = {
            let mut input = self.imp().input.borrow_mut();
            let keys = std::mem::take(&mut input.keys);
            let mask = std::mem::take(&mut input.mask);
            (keys, mask, input.pos)
        };
        for (_, keysym) in keys {
            self.send(encode_key(false, keysym));
        }
        if mask != 0 {
            self.send(encode_pointer(0, pos.0, pos.1));
        }
    }

    fn setup_input(&self) {
        self.set_focusable(true);
        self.set_overflow(gtk::Overflow::Hidden);

        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = s)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, keyval, keycode, _| {
                s.key(keyval, keycode, true);
                glib::Propagation::Stop
            }
        ));
        keys.connect_key_released(glib::clone!(
            #[weak(rename_to = s)]
            self,
            move |_, keyval, keycode, _| s.key(keyval, keycode, false)
        ));
        self.add_controller(keys);

        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(glib::clone!(
            #[weak(rename_to = s)]
            self,
            move |_| s.release_all()
        ));
        self.add_controller(focus);

        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion(glib::clone!(
            #[weak(rename_to = s)]
            self,
            move |_, x, y| s.pointer_at(x, y)
        ));
        self.add_controller(motion);

        let click = gtk::GestureClick::new();
        click.set_button(0);
        click.connect_pressed(glib::clone!(
            #[weak(rename_to = s)]
            self,
            move |g, _, x, y| {
                s.grab_focus();
                s.button(g.current_button(), true, x, y);
            }
        ));
        click.connect_released(glib::clone!(
            #[weak(rename_to = s)]
            self,
            move |g, _, x, y| s.button(g.current_button(), false, x, y)
        ));
        self.add_controller(click);

        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        scroll.connect_scroll(glib::clone!(
            #[weak(rename_to = s)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, dx, dy| {
                s.scroll(dx, dy);
                glib::Propagation::Stop
            }
        ));
        self.add_controller(scroll);
    }

    fn set_frame(&self, f: Frame) {
        let tex = gdk::MemoryTexture::new(f.width as i32, f.height as i32, gdk::MemoryFormat::B8g8r8x8, &f.data, f.stride);
        self.imp().texture.replace(Some(tex.upcast()));
        self.imp().size.set(Some((f.width, f.height)));
        self.queue_draw();
    }

    /// Shows the guest's pointer as this widget's cursor; an arrow when the
    /// guest has none to show, so the pointer never disappears.
    fn set_guest_cursor(&self, c: Option<CursorImage>) {
        let arrow = gdk::Cursor::from_name("default", None);
        let cursor = match c {
            Some(c) if !c.is_empty() => {
                let bytes = glib::Bytes::from_owned(c.rgba);
                let tex = gdk::MemoryTexture::new(
                    c.width as i32,
                    c.height as i32,
                    gdk::MemoryFormat::R8g8b8a8,
                    &bytes,
                    c.width as usize * 4,
                );
                Some(gdk::Cursor::from_texture(&tex, c.hot_x as i32, c.hot_y as i32, arrow.as_ref()))
            }
            _ => arrow,
        };
        self.set_cursor(cursor.as_ref());
    }

    fn on_closed(&self, err: Option<String>) {
        let imp = self.imp();
        imp.cmd.take();
        imp.texture.take();
        imp.size.set(None);
        *imp.input.borrow_mut() = Input::default();
        self.queue_draw();
        let cbs = imp.closed_cbs.borrow().clone();
        for cb in cbs {
            cb(err.clone());
        }
    }
}

/// A VNC screen: a focusable widget showing the remote framebuffer scaled to
/// fit (letterboxed), forwarding keyboard and pointer input.
///
/// Cheap to clone; all clones refer to the same widget and connection. The
/// connection lives as long as the widget (or until [`disconnect`]).
///
/// [`disconnect`]: VncView::disconnect
#[derive(Clone)]
pub struct VncView {
    screen: Screen,
}

impl Default for VncView {
    fn default() -> Self {
        Self::new()
    }
}

impl VncView {
    pub fn new() -> Self {
        VncView { screen: glib::Object::new() }
    }

    pub fn widget(&self) -> gtk::Widget {
        self.screen.clone().upcast()
    }

    /// Starts a session over `stream` (replacing any current one). The
    /// protocol runs on [`crate::rt`]'s runtime.
    pub fn connect<S>(&self, stream: S)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let imp = self.screen.imp();
        if let Some(old) = imp.cmd.take() {
            old.close();
        }
        let generation = imp.generation.get() + 1;
        imp.generation.set(generation);
        imp.texture.take();
        imp.size.set(None);
        *imp.input.borrow_mut() = Input::default();
        self.screen.set_guest_cursor(None);
        self.screen.queue_draw();

        let (cmd_tx, cmd_rx) = async_channel::unbounded::<Vec<u8>>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<Event>();
        let slot: Arc<Mutex<Option<Frame>>> = Arc::default();
        imp.cmd.replace(Some(cmd_tx.clone()));

        let task_slot = slot.clone();
        crate::rt::spawn(async move {
            let frame_tx = ev_tx.clone();
            let on_frame = move |fb: &Framebuffer| {
                let frame = Frame {
                    width: fb.width,
                    height: fb.height,
                    stride: fb.stride(),
                    data: glib::Bytes::from_owned(fb.data.clone()),
                };
                // Coalesce: notify only if the UI took the previous frame.
                let was_empty = task_slot.lock().unwrap().replace(frame).is_none();
                if was_empty {
                    let _ = frame_tx.try_send(Event::Frame);
                }
            };
            let cursor_tx = ev_tx.clone();
            let on_cursor = move |c| {
                let _ = cursor_tx.try_send(Event::Cursor(c));
            };
            let result = run_session(stream, cmd_rx, cmd_tx, on_frame, on_cursor).await;
            let _ = ev_tx.send(Event::Closed(result.err().map(|e| format!("{e:#}")))).await;
        });

        let weak = self.screen.downgrade();
        glib::spawn_future_local(async move {
            while let Ok(ev) = ev_rx.recv().await {
                let Some(screen) = weak.upgrade() else { break };
                if screen.imp().generation.get() != generation {
                    break;
                }
                match ev {
                    Event::Frame => {
                        let frame = slot.lock().unwrap().take();
                        if let Some(f) = frame {
                            screen.set_frame(f);
                        }
                    }
                    Event::Cursor(c) => screen.set_guest_cursor(Some(c)),
                    Event::Closed(err) => {
                        screen.on_closed(err);
                        break;
                    }
                }
            }
        });
    }

    /// Ends the session; the closed callbacks then run with `None`.
    pub fn disconnect(&self) {
        if let Some(tx) = self.screen.imp().cmd.borrow().as_ref() {
            tx.close();
        }
    }

    pub fn send_ctrl_alt_del(&self) {
        for down in [true, false] {
            for k in [XK_CONTROL_L, XK_ALT_L, XK_DELETE] {
                self.screen.send(encode_key(down, k));
            }
        }
    }

    /// `f` runs whenever a session ends: `None` if it closed normally
    /// (server closed the stream, or [`disconnect`](Self::disconnect)),
    /// `Some(message)` on error.
    pub fn connect_closed<F: Fn(Option<String>) + 'static>(&self, f: F) {
        self.screen.imp().closed_cbs.borrow_mut().push(std::rc::Rc::new(f));
    }

    /// The remote screen size, once known.
    #[allow(dead_code)]
    pub fn screen_size(&self) -> Option<(u32, u32)> {
        self.screen.imp().size.get()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    fn px(v: u8) -> [u8; 4] {
        [v, v, v, 0]
    }

    fn fb_from(w: u32, h: u32, f: impl Fn(u32, u32) -> u8) -> Framebuffer {
        let mut fb = Framebuffer::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                fb.data[i..i + 4].copy_from_slice(&px(f(x, y)));
            }
        }
        fb
    }

    fn at(fb: &Framebuffer, x: u32, y: u32) -> u8 {
        fb.data[((y * fb.width + x) * 4) as usize]
    }

    #[test]
    fn encodes_client_messages() {
        assert_eq!(
            encode_set_pixel_format(),
            [0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]
        );
        assert_eq!(
            encode_set_encodings(&[0, 1, -223]),
            [2, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, 0xff, 0xff, 0x21]
        );
        assert_eq!(encode_update_request(true, 1, 2, 640, 480), [3, 1, 0, 1, 0, 2, 2, 128, 1, 224]);
        assert_eq!(encode_key(true, 0xff0d), [4, 1, 0, 0, 0, 0, 0xff, 0x0d]);
        assert_eq!(encode_pointer(5, 300, 2), [5, 5, 1, 44, 0, 2]);
    }

    #[test]
    fn raw_rect_is_clipped() {
        let mut fb = Framebuffer::new(4, 3);
        let data: Vec<u8> = (1..=6u8).flat_map(px).collect(); // 3x2
        fb.apply_raw(2, 2, 3, 2, &data);
        assert_eq!(at(&fb, 2, 2), 1);
        assert_eq!(at(&fb, 3, 2), 2);
        assert_eq!(at(&fb, 1, 2), 0);
        assert_eq!(at(&fb, 2, 1), 0);
        fb.apply_raw(0, 0, 3, 2, &data);
        assert_eq!((at(&fb, 0, 0), at(&fb, 2, 0), at(&fb, 0, 1), at(&fb, 2, 1)), (1, 3, 4, 6));
    }

    #[test]
    fn copy_rect_handles_overlap() {
        let f = |x: u32, y: u32| (y * 10 + x) as u8;
        // Down-right by one.
        let mut fb = fb_from(5, 5, f);
        fb.copy_rect(0, 0, 1, 1, 3, 3);
        for y in 0..3 {
            for x in 0..3 {
                assert_eq!(at(&fb, x + 1, y + 1), f(x, y), "down-right {x},{y}");
            }
        }
        assert_eq!(at(&fb, 0, 0), f(0, 0));
        // Up-left by one.
        let mut fb = fb_from(5, 5, f);
        fb.copy_rect(1, 1, 0, 0, 3, 3);
        for y in 0..3 {
            for x in 0..3 {
                assert_eq!(at(&fb, x, y), f(x + 1, y + 1), "up-left {x},{y}");
            }
        }
        // Same row, shifted right (scrolling text).
        let mut fb = fb_from(5, 2, f);
        fb.copy_rect(0, 0, 2, 0, 3, 2);
        assert_eq!((at(&fb, 2, 0), at(&fb, 3, 0), at(&fb, 4, 1)), (f(0, 0), f(1, 0), f(2, 1)));
        // Out-of-range source is clipped, not a panic.
        let mut fb = fb_from(5, 5, f);
        fb.copy_rect(4, 4, 0, 0, 3, 3);
        assert_eq!(at(&fb, 0, 0), f(4, 4));
        assert_eq!(at(&fb, 1, 0), f(1, 0));
    }

    #[test]
    fn maps_widget_to_framebuffer() {
        // 800x600 screen in a 1000x600 widget: scale 1, 100px bars left/right.
        assert_eq!(fit(1000.0, 600.0, 800.0, 600.0), (100.0, 0.0, 1.0));
        assert_eq!(widget_to_fb(100.0, 0.0, 1000.0, 600.0, 800, 600), (0, 0));
        assert_eq!(widget_to_fb(50.0, 300.0, 1000.0, 600.0, 800, 600), (0, 300));
        assert_eq!(widget_to_fb(999.0, 599.0, 1000.0, 600.0, 800, 600), (799, 599));
        // Half size, letterboxed top/bottom.
        assert_eq!(fit(400.0, 400.0, 800.0, 600.0), (0.0, 50.0, 0.5));
        assert_eq!(widget_to_fb(200.0, 200.0, 400.0, 400.0, 800, 600), (400, 300));
    }

    async fn read_n(s: &mut DuplexStream, n: usize) -> Vec<u8> {
        let mut b = vec![0; n];
        s.read_exact(&mut b).await.unwrap();
        b
    }

    /// Fake server side of the handshake (3.8, security None).
    async fn server_handshake(s: &mut DuplexStream, w: u16, h: u16) {
        s.write_all(b"RFB 003.008\n").await.unwrap();
        assert_eq!(read_n(s, 12).await, b"RFB 003.008\n");
        s.write_all(&[2, 2, 1]).await.unwrap(); // offers VNC auth and None
        assert_eq!(read_n(s, 1).await, [1]);
        s.write_all(&0u32.to_be_bytes()).await.unwrap();
        assert_eq!(read_n(s, 1).await, [1], "ClientInit shared");
        let mut init = Vec::new();
        init.extend(w.to_be_bytes());
        init.extend(h.to_be_bytes());
        init.extend([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
        init.extend(4u32.to_be_bytes());
        init.extend(b"test");
        s.write_all(&init).await.unwrap();
    }

    fn rect_header(x: u16, y: u16, w: u16, h: u16, enc: i32) -> Vec<u8> {
        let mut m = Vec::new();
        for v in [x, y, w, h] {
            m.extend(v.to_be_bytes());
        }
        m.extend(enc.to_be_bytes());
        m
    }

    #[tokio::test]
    async fn full_session_against_fake_server() {
        let (client, mut server) = tokio::io::duplex(1 << 16);
        let (tx, rx) = async_channel::unbounded();
        let frames = Arc::new(Mutex::new(Vec::<Framebuffer>::new()));
        let fr = frames.clone();
        let cursors = Arc::new(Mutex::new(Vec::<CursorImage>::new()));
        let cur = cursors.clone();
        let input_tx = tx.clone();
        let session = tokio::spawn(run_session(client, rx, tx, move |fb| fr.lock().unwrap().push(fb.clone()), move |c| cur.lock().unwrap().push(c)));

        server_handshake(&mut server, 4, 2).await;
        assert_eq!(read_n(&mut server, 20).await, encode_set_pixel_format());
        assert_eq!(read_n(&mut server, 20).await, encode_set_encodings(&[0, 1, -223, -239]));
        assert_eq!(read_n(&mut server, 10).await, encode_update_request(false, 0, 0, 4, 2));

        // Update: raw 2x1 at (0,0), then CopyRect of it to (2,1).
        let mut m = vec![0, 0, 0, 2];
        m.extend(rect_header(0, 0, 2, 1, 0));
        m.extend([1, 2, 3, 0, 4, 5, 6, 0]);
        m.extend(rect_header(2, 1, 2, 1, 1));
        m.extend([0, 0, 0, 0]);
        server.write_all(&m).await.unwrap();
        assert_eq!(read_n(&mut server, 10).await, encode_update_request(true, 0, 0, 4, 2));
        {
            let f = frames.lock().unwrap();
            assert_eq!(f.len(), 2, "initial black frame + one update");
            let fb = &f[1];
            assert_eq!(&fb.data[0..8], &[1, 2, 3, 0, 4, 5, 6, 0]);
            assert_eq!(&fb.data[24..32], &[1, 2, 3, 0, 4, 5, 6, 0]);
            assert_eq!(&fb.data[8..24], &[0; 16]);
        }

        // Noise the client must consume: colour map, bell, cut text.
        let mut m = vec![1, 0, 0, 0, 0, 2];
        m.extend([0; 12]);
        m.push(2);
        m.extend([3, 0, 0, 0, 0, 0, 0, 5]);
        m.extend(b"hello");
        // Then the server resizes the desktop.
        m.extend([0, 0, 0, 1]);
        m.extend(rect_header(0, 0, 3, 3, -223));
        server.write_all(&m).await.unwrap();
        assert_eq!(read_n(&mut server, 10).await, encode_update_request(false, 0, 0, 3, 3));
        {
            let f = frames.lock().unwrap();
            assert_eq!(f.len(), 3);
            assert_eq!((f[2].width, f[2].height, f[2].data.len()), (3, 3, 36));
        }

        // A 9x2 pointer with its hotspot at (1,1): red pixels, mask rows
        // padded to 2 bytes; only (0,0), (8,0) and (1,1) are visible.
        let mut m = vec![0, 0, 0, 1];
        m.extend(rect_header(1, 1, 9, 2, -239));
        for _ in 0..18 {
            m.extend([0, 0, 255, 0]);
        }
        m.extend([0b1000_0000, 0b1000_0000, 0b0100_0000, 0]);
        server.write_all(&m).await.unwrap();
        assert_eq!(read_n(&mut server, 10).await, encode_update_request(true, 0, 0, 3, 3));
        {
            let c = cursors.lock().unwrap();
            assert_eq!(c.len(), 1);
            let c = &c[0];
            assert_eq!((c.width, c.height, c.hot_x, c.hot_y), (9, 2, 1, 1));
            let alpha: Vec<u8> = c.rgba.chunks(4).map(|p| p[3]).collect();
            let visible: Vec<usize> = alpha.iter().enumerate().filter(|(_, a)| **a == 255).map(|(i, _)| i).collect();
            assert_eq!(visible, vec![0, 8, 10]);
            assert_eq!(&c.rgba[0..4], &[255, 0, 0, 255]);
            assert!(!c.is_empty());
        }

        // Input travels through the command channel.
        input_tx.send(encode_key(true, 0xff52)).await.unwrap();
        assert_eq!(read_n(&mut server, 8).await, encode_key(true, 0xff52));

        // Server hangs up between messages: a normal close.
        drop(server);
        session.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn local_disconnect_ends_session() {
        let (client, mut server) = tokio::io::duplex(1 << 16);
        let (tx, rx) = async_channel::unbounded();
        let closer = tx.clone();
        let session = tokio::spawn(run_session(client, rx, tx, |_| {}, |_| {}));
        server_handshake(&mut server, 2, 2).await;
        read_n(&mut server, 46).await;
        closer.close();
        session.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn handshake_3_3_and_failures() {
        // 3.3: server picks the security type.
        let (mut client, mut server) = tokio::io::duplex(1024);
        let srv = tokio::spawn(async move {
            server.write_all(b"RFB 003.003\n").await.unwrap();
            assert_eq!(read_n(&mut server, 12).await, b"RFB 003.003\n");
            server.write_all(&1u32.to_be_bytes()).await.unwrap();
            assert_eq!(read_n(&mut server, 1).await, [1]);
            server.write_all(&[0, 10, 0, 5]).await.unwrap();
            server.write_all(&[0; 16]).await.unwrap();
            server.write_all(&[0, 0, 0, 0]).await.unwrap();
            server
        });
        let init = handshake(&mut client).await.unwrap();
        assert_eq!(init, ServerInit { width: 10, height: 5, name: String::new() });
        srv.await.unwrap();

        // 3.8 with only VNC auth: a clear error.
        let (mut client, mut server) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            server.write_all(b"RFB 003.008\n").await.unwrap();
            read_n(&mut server, 12).await;
            server.write_all(&[1, 2]).await.unwrap();
            let _ = read_n(&mut server, 1).await;
        });
        let err = handshake(&mut client).await.unwrap_err().to_string();
        assert!(err.contains("no supported security type"), "{err}");

        // Refusal with a reason.
        let (mut client, mut server) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            server.write_all(b"RFB 003.008\n").await.unwrap();
            read_n(&mut server, 12).await;
            server.write_all(&[0, 0, 0, 0, 4]).await.unwrap();
            server.write_all(b"busy").await.unwrap();
        });
        let err = handshake(&mut client).await.unwrap_err().to_string();
        assert!(err.contains("busy"), "{err}");

        // Not VNC at all.
        let (mut client, mut server) = tokio::io::duplex(1024);
        tokio::spawn(async move { server.write_all(b"HTTP/1.1 400").await.unwrap() });
        assert!(handshake(&mut client).await.is_err());
    }

    #[tokio::test]
    async fn unsupported_encoding_is_an_error() {
        let (client, mut server) = tokio::io::duplex(1 << 16);
        let (tx, rx) = async_channel::unbounded();
        let session = tokio::spawn(run_session(client, rx, tx, |_| {}, |_| {}));
        server_handshake(&mut server, 2, 2).await;
        read_n(&mut server, 46).await;
        let mut m = vec![0, 0, 0, 1];
        m.extend(rect_header(0, 0, 1, 1, 16)); // ZRLE
        server.write_all(&m).await.unwrap();
        let err = session.await.unwrap().unwrap_err().to_string();
        assert!(err.contains("unsupported encoding 16"), "{err}");
    }
}
