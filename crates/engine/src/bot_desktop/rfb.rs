//! A small RFB (VNC) 3.8 client for a bot's screen: Xvnc on a private 0600 Unix socket with no
//! VNC password (the socket's owner is the boundary), so only security type None is spoken.
//! Pixels are asked for as 32-bit true colour and kept as RGBA; Raw, CopyRect and DesktopSize
//! are the encodings asked for, which is all a local socket needs. Upstream's renderer speaks
//! the same protocol through noVNC; here it is read straight from the socket.
use anyhow::{Context, Result, bail, ensure};
use std::io::{Read, Write};

const RAW: i32 = 0;
const COPY_RECT: i32 = 1;
const DESKTOP_SIZE: i32 = -223;
/// Larger than any real screen; a bigger claim is a broken or hostile server.
const MAX_SIDE: u16 = 8192;

/// The screen as last drawn: RGBA, row-major.
#[derive(Clone, Debug, Default)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Frame {
    fn new(width: u16, height: u16) -> Self {
        let mut rgba = vec![0; width as usize * height as usize * 4];
        for pixel in rgba.chunks_exact_mut(4) { pixel[3] = 255; }
        Self { width: width.into(), height: height.into(), rgba }
    }
    fn contains(&self, x: u16, y: u16, w: u16, h: u16) -> bool {
        u32::from(x) + u32::from(w) <= self.width && u32::from(y) + u32::from(h) <= self.height
    }
}

/// What one server message changed.
#[derive(Debug, PartialEq)]
pub enum Update { Drawn, Resized, Other }

fn u8_(r: &mut impl Read) -> Result<u8> { let mut b = [0; 1]; r.read_exact(&mut b)?; Ok(b[0]) }
fn u16_(r: &mut impl Read) -> Result<u16> { let mut b = [0; 2]; r.read_exact(&mut b)?; Ok(u16::from_be_bytes(b)) }
fn u32_(r: &mut impl Read) -> Result<u32> { let mut b = [0; 4]; r.read_exact(&mut b)?; Ok(u32::from_be_bytes(b)) }
fn skip(r: &mut impl Read, n: u64) -> Result<()> { std::io::copy(&mut r.take(n), &mut std::io::sink())?; Ok(()) }
fn reason(r: &mut impl Read) -> Result<String> {
    let len = u32_(r)?.min(4096);
    let mut text = vec![0; len as usize];
    r.read_exact(&mut text)?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// Version, security None, shared init, then the pixel format and encodings this client reads.
/// Returns the blank frame at the server's size.
pub fn handshake(stream: &mut (impl Read + Write)) -> Result<Frame> {
    let mut version = [0; 12];
    stream.read_exact(&mut version).context("the screen did not answer")?;
    ensure!(version.starts_with(b"RFB 003."), "not a VNC server");
    stream.write_all(b"RFB 003.008\n")?;
    let count = u8_(stream)?;
    if count == 0 { bail!("the screen refused the connection: {}", reason(stream)?); }
    let mut types = vec![0; count as usize];
    stream.read_exact(&mut types)?;
    ensure!(types.contains(&1), "the screen asks for a password, which a bot's screen never has");
    stream.write_all(&[1])?;
    if u32_(stream)? != 0 { bail!("the screen refused the connection: {}", reason(stream).unwrap_or_default()); }
    stream.write_all(&[1])?; // shared: the agent and the viewer see one screen
    let (width, height) = (u16_(stream)?, u16_(stream)?);
    ensure!(width > 0 && height > 0 && width <= MAX_SIDE && height <= MAX_SIDE, "the screen reported a size of {width}×{height}");
    skip(stream, 16)?; // its own pixel format; replaced below
    let name = u32_(stream)?;
    skip(stream, u64::from(name))?;
    // 32 bpp, depth 24, little-endian, true colour, 8 bits each: memory order B, G, R, unused.
    stream.write_all(&[0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])?;
    let mut encodings = vec![2, 0, 0, 3];
    for encoding in [COPY_RECT, RAW, DESKTOP_SIZE] { encodings.extend(encoding.to_be_bytes()); }
    stream.write_all(&encodings)?;
    stream.flush()?;
    Ok(Frame::new(width, height))
}

pub fn request(frame: &Frame, incremental: bool) -> [u8; 10] {
    let (w, h) = (frame.width as u16, frame.height as u16);
    [3, incremental.into(), 0, 0, 0, 0, (w >> 8) as u8, w as u8, (h >> 8) as u8, h as u8]
}

pub fn pointer(buttons: u8, x: u16, y: u16) -> [u8; 6] { [5, buttons, (x >> 8) as u8, x as u8, (y >> 8) as u8, y as u8] }

pub fn key(down: bool, keysym: u32) -> [u8; 8] {
    let k = keysym.to_be_bytes();
    [4, down.into(), 0, 0, k[0], k[1], k[2], k[3]]
}

/// Reads one server message into `frame`.
pub fn read(stream: &mut impl Read, frame: &mut Frame) -> Result<Update> {
    match u8_(stream)? {
        0 => {
            skip(stream, 1)?;
            let mut result = Update::Other;
            for _ in 0..u16_(stream)? {
                let (x, y, w, h) = (u16_(stream)?, u16_(stream)?, u16_(stream)?, u16_(stream)?);
                let encoding = u32_(stream)? as i32;
                match encoding {
                    RAW => {
                        ensure!(frame.contains(x, y, w, h), "the screen drew outside itself");
                        let mut row = vec![0; w as usize * 4];
                        for line in 0..h as usize {
                            stream.read_exact(&mut row)?;
                            let start = ((y as usize + line) * frame.width as usize + x as usize) * 4;
                            for (to, from) in frame.rgba[start..start + row.len()].chunks_exact_mut(4).zip(row.chunks_exact(4)) {
                                to.copy_from_slice(&[from[2], from[1], from[0], 255]);
                            }
                        }
                        result = Update::Drawn;
                    }
                    COPY_RECT => {
                        let (sx, sy) = (u16_(stream)?, u16_(stream)?);
                        ensure!(frame.contains(x, y, w, h) && frame.contains(sx, sy, w, h), "the screen copied outside itself");
                        let source = frame.rgba.clone();
                        let stride = frame.width as usize * 4;
                        for line in 0..h as usize {
                            let from = (sy as usize + line) * stride + sx as usize * 4;
                            let to = (y as usize + line) * stride + x as usize * 4;
                            frame.rgba[to..to + w as usize * 4].copy_from_slice(&source[from..from + w as usize * 4]);
                        }
                        result = Update::Drawn;
                    }
                    DESKTOP_SIZE => {
                        ensure!(w > 0 && h > 0 && w <= MAX_SIDE && h <= MAX_SIDE, "the screen resized to {w}×{h}");
                        *frame = Frame::new(w, h);
                        result = Update::Resized;
                    }
                    other => bail!("the screen sent encoding {other}, which was not asked for"),
                }
            }
            Ok(result)
        }
        1 => { skip(stream, 3)?; let n = u16_(stream)?; skip(stream, u64::from(n) * 6)?; Ok(Update::Other) }
        2 => Ok(Update::Other),
        3 => { skip(stream, 3)?; let n = u32_(stream)?.min(1 << 20); skip(stream, u64::from(n))?; Ok(Update::Other) }
        other => bail!("unknown message {other} from the screen"),
    }
}

/// One whole frame: asks for everything and reads until it has been drawn.
pub fn grab(stream: &mut (impl Read + Write)) -> Result<Frame> {
    let mut frame = handshake(stream)?;
    stream.write_all(&request(&frame, false))?;
    loop {
        match read(stream, &mut frame)? {
            Update::Drawn => return Ok(frame),
            Update::Resized => stream.write_all(&request(&frame, false))?,
            Update::Other => {}
        }
    }
}
