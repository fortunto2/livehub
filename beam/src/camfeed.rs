//! Camera feed: the phone streams its camera over SRT (the same stream it would send to a
//! hardware encoder), beam listens, demuxes MPEG-TS and hands H.264 access units to the
//! `vt-decode` Swift helper (VideoToolbox). Decoded BGRA frames come back over its stdout;
//! the UI uploads the latest one as the preview texture.
//!
//! One stream from the phone: when this feed is live, beam stops asking for the MJPEG
//! preview, so the phone encodes once.

use futures::StreamExt;
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The SRT port beam listens on; the phone's "beam" target uses it.
pub const SRT_PORT: u16 = 14000;

pub struct Frame {
    pub w: usize,
    pub h: usize,
    pub bgra: Vec<u8>,
}

#[derive(Default)]
struct Shared {
    latest: Mutex<Option<Frame>>,
    seq: AtomicU32,
    connected: AtomicBool,
    bytes: AtomicU64,
    status: Mutex<String>,
    /// Woken on every decoded frame, so the UI shows it at once instead of on its next tick.
    ctx: OnceLock<egui::Context>,
}

pub struct CamFeed {
    shared: Arc<Shared>,
    child: Option<Child>,
    last_frame_at: Option<Instant>,
    seen_seq: u32,
    rate: (Instant, u64, f32),
}

impl CamFeed {
    /// Start listening on `SRT_PORT` and spawn the decoder. Never fails the app: a missing
    /// helper or a busy port shows up in `status()`.
    pub fn start() -> Self {
        let shared = Arc::new(Shared::default());
        let mut child = None;
        match Command::new(helper_path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(mut c) => {
                let stdin = c.stdin.take();
                let stdout = c.stdout.take();
                if let Some(mut err) = c.stderr.take() {
                    let sh = shared.clone();
                    std::thread::spawn(move || {
                        let mut buf = String::new();
                        let _ = err.read_to_string(&mut buf); // only on exit
                        if !buf.is_empty() {
                            set_status(
                                &sh,
                                &format!("decoder: {}", buf.lines().last().unwrap_or("")),
                            );
                        }
                    });
                }
                if let Some(out) = stdout {
                    let sh = shared.clone();
                    std::thread::spawn(move || read_frames(out, sh));
                }
                if let Some(stdin) = stdin {
                    let (tx, rx) = sync_channel::<Vec<u8>>(8);
                    std::thread::spawn(move || write_units(stdin, rx));
                    let sh = shared.clone();
                    std::thread::spawn(move || run_listener(sh, tx));
                }
                child = Some(c);
            }
            Err(e) => set_status(&shared, &format!("vt-decode missing: {e}")),
        }
        CamFeed {
            shared,
            child,
            last_frame_at: None,
            seen_seq: 0,
            rate: (Instant::now(), 0, 0.0),
        }
    }

    /// A new decoded frame since the last call, if any. Also binds the UI context so the
    /// decoder thread can request a repaint per frame.
    pub fn take_new(&mut self, ctx: &egui::Context) -> Option<Frame> {
        let _ = self.shared.ctx.set(ctx.clone());
        let seq = self.shared.seq.load(Ordering::Acquire);
        if seq == self.seen_seq {
            return None;
        }
        self.seen_seq = seq;
        let f = self.shared.latest.lock().ok()?.take();
        if f.is_some() {
            self.last_frame_at = Some(Instant::now());
        }
        f
    }

    /// Frames arrived within the last 2 s.
    pub fn live(&self) -> bool {
        self.last_frame_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
    }

    pub fn connected(&self) -> bool {
        self.shared.connected.load(Ordering::Relaxed)
    }

    /// Received rate in Mb/s, refreshed about once a second.
    pub fn mbps(&mut self) -> f32 {
        let (t, b, r) = self.rate;
        if t.elapsed() >= Duration::from_secs(1) {
            let now = self.shared.bytes.load(Ordering::Relaxed);
            let r2 = (now.saturating_sub(b)) as f32 * 8.0 / t.elapsed().as_secs_f32() / 1e6;
            self.rate = (Instant::now(), now, r2);
            return r2;
        }
        r
    }

    pub fn status(&self) -> String {
        self.shared
            .status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }
}

impl Drop for CamFeed {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn set_status(sh: &Shared, s: &str) {
    if let Ok(mut g) = sh.status.lock() {
        *g = s.to_string();
    }
}

/// SRT listener loop: one phone at a time; after it leaves, listen again.
fn run_listener(sh: Arc<Shared>, tx: SyncSender<Vec<u8>>) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return set_status(&sh, &format!("runtime: {e}")),
    };
    rt.block_on(async move {
        loop {
            set_status(&sh, &format!("listening on SRT :{SRT_PORT}"));
            let sock = srt_tokio::SrtSocket::builder()
                .latency(Duration::from_millis(80))
                .listen_on(SRT_PORT)
                .await;
            let mut sock = match sock {
                Ok(s) => s,
                Err(e) => {
                    set_status(&sh, &format!("SRT :{SRT_PORT}: {e}"));
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    continue;
                }
            };
            sh.connected.store(true, Ordering::Relaxed);
            set_status(&sh, "phone connected (SRT)");
            let mut demux = TsDemux::default();
            while let Some(Ok((_, data))) = sock.next().await {
                sh.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                for au in demux.push(&data) {
                    // Decoder behind? Drop this frame rather than add latency.
                    if let Err(TrySendError::Disconnected(_)) = tx.try_send(au) {
                        return set_status(&sh, "decoder exited");
                    }
                }
            }
            sh.connected.store(false, Ordering::Relaxed);
        }
    });
}

fn write_units(mut stdin: std::process::ChildStdin, rx: Receiver<Vec<u8>>) {
    for au in rx {
        let len = (au.len() as u32).to_le_bytes();
        if stdin
            .write_all(&len)
            .and_then(|_| stdin.write_all(&au))
            .is_err()
        {
            return;
        }
    }
}

fn read_frames(mut out: std::process::ChildStdout, sh: Arc<Shared>) {
    let mut hdr = [0u8; 8];
    while out.read_exact(&mut hdr).is_ok() {
        let w = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let h = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if w == 0 || h == 0 || w * h > 4096 * 4096 {
            return;
        }
        let mut bgra = vec![0u8; w * h * 4];
        if out.read_exact(&mut bgra).is_err() {
            return;
        }
        if let Ok(mut g) = sh.latest.lock() {
            *g = Some(Frame { w, h, bgra });
        }
        sh.seq.fetch_add(1, Ordering::Release);
        if let Some(ctx) = sh.ctx.get() {
            ctx.request_repaint();
        }
    }
}

fn helper_path() -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sib = dir.join("vt-decode");
            if sib.exists() {
                return sib;
            }
        }
    }
    // Dev run from the cargo target dir: borrow the installed app's helper.
    let installed = std::path::Path::new("/Applications/beam.app/Contents/MacOS/vt-decode");
    if installed.exists() {
        return installed.to_path_buf();
    }
    std::path::PathBuf::from("vt-decode")
}

/// Minimal MPEG-TS demux: PAT → PMT → the first H.264 stream (type 0x1B); every PES on
/// that PID is one access unit (HaishinKit writes one frame per PES).
#[derive(Default)]
pub struct TsDemux {
    pmt_pid: Option<u16>,
    video_pid: Option<u16>,
    pes: Vec<u8>,
    carry: Vec<u8>,
}

impl TsDemux {
    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        self.carry.extend_from_slice(data);
        let mut i = 0;
        while i + 188 <= self.carry.len() {
            if self.carry[i] != 0x47 {
                i += 1; // resync
                continue;
            }
            let pkt: [u8; 188] = self.carry[i..i + 188].try_into().unwrap_or([0; 188]);
            self.packet(&pkt, &mut out);
            i += 188;
        }
        self.carry.drain(..i);
        out
    }

    fn packet(&mut self, p: &[u8; 188], out: &mut Vec<Vec<u8>>) {
        let pid = (((p[1] & 0x1F) as u16) << 8) | p[2] as u16;
        let pusi = p[1] & 0x40 != 0;
        let afc = (p[3] >> 4) & 3;
        if afc & 1 == 0 {
            return; // no payload
        }
        let mut off = 4;
        if afc & 2 != 0 {
            off += 1 + p[4] as usize;
        }
        if off >= 188 {
            return;
        }
        let payload = &p[off..];
        if pid == 0 && pusi {
            self.pmt_pid = parse_pat(payload);
        } else if Some(pid) == self.pmt_pid && pusi {
            if let Some(v) = parse_pmt(payload) {
                self.video_pid = Some(v);
            }
        } else if Some(pid) == self.video_pid {
            if pusi {
                if let Some(au) = pes_payload(&self.pes) {
                    out.push(au);
                }
                self.pes.clear();
            }
            self.pes.extend_from_slice(payload);
        }
    }
}

/// PSI section start after the pointer field.
fn section(payload: &[u8]) -> Option<&[u8]> {
    let ptr = *payload.first()? as usize;
    payload.get(1 + ptr..)
}

fn parse_pat(payload: &[u8]) -> Option<u16> {
    let s = section(payload)?;
    let len = (((*s.get(1)? & 0x0F) as usize) << 8) | *s.get(2)? as usize;
    let end = (3 + len).saturating_sub(4).min(s.len()); // minus CRC
    let mut i = 8;
    while i + 4 <= end {
        let prog = ((s[i] as u16) << 8) | s[i + 1] as u16;
        let pid = (((s[i + 2] & 0x1F) as u16) << 8) | s[i + 3] as u16;
        if prog != 0 {
            return Some(pid);
        }
        i += 4;
    }
    None
}

fn parse_pmt(payload: &[u8]) -> Option<u16> {
    let s = section(payload)?;
    let len = (((*s.get(1)? & 0x0F) as usize) << 8) | *s.get(2)? as usize;
    let end = (3 + len).saturating_sub(4).min(s.len());
    let info = (((*s.get(10)? & 0x0F) as usize) << 8) | *s.get(11)? as usize;
    let mut i = 12 + info;
    while i + 5 <= end {
        let stype = s[i];
        let pid = (((s[i + 1] & 0x1F) as u16) << 8) | s[i + 2] as u16;
        let es_len = (((s[i + 3] & 0x0F) as usize) << 8) | s[i + 4] as usize;
        if stype == 0x1B {
            return Some(pid);
        }
        i += 5 + es_len;
    }
    None
}

/// ES bytes of a complete PES packet.
fn pes_payload(pes: &[u8]) -> Option<Vec<u8>> {
    if pes.len() < 9 || pes[0] != 0 || pes[1] != 0 || pes[2] != 1 {
        return None;
    }
    let start = 9 + pes[8] as usize;
    (start < pes.len()).then(|| pes[start..].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(pid: u16, pusi: bool, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0xFFu8; 188];
        p[0] = 0x47;
        p[1] = ((pid >> 8) as u8 & 0x1F) | if pusi { 0x40 } else { 0 };
        p[2] = pid as u8;
        // Adaptation field stuffing so the payload ends exactly at 188.
        let room = 184 - payload.len();
        if room == 0 {
            p[3] = 0x10;
            p[4..].copy_from_slice(payload);
        } else {
            p[3] = 0x30;
            p[4] = (room - 1) as u8;
            if room > 1 {
                p[5] = 0;
            }
            p[4 + room..].copy_from_slice(payload);
        }
        p
    }

    #[test]
    fn pat_pmt_pes_to_access_units() {
        let pat = [
            0u8, 0x00, 0xB0, 13, 0, 1, 0xC1, 0, 0, 0, 1, 0xF0, 0x00, 0, 0, 0, 0,
        ];
        let pmt = [
            0u8, 0x02, 0xB0, 18, 0, 1, 0xC1, 0, 0, 0xE1, 0x00, 0xF0, 0x00, 0x1B, 0xE1, 0x00, 0xF0,
            0x00, 0, 0, 0, 0,
        ];
        let au1 = [0u8, 0, 0, 1, 0x65, 1, 2, 3];
        let mut pes1 = vec![0, 0, 1, 0xE0, 0, 0, 0x80, 0x80, 5, 0, 0, 0, 0, 0];
        pes1.extend_from_slice(&au1);
        let pes2 = vec![0, 0, 1, 0xE0, 0, 0, 0x80, 0x00, 0, 0, 0, 0, 1, 0x41, 9];
        let mut stream = ts(0, true, &pat);
        stream.extend(ts(0x1000, true, &pmt));
        stream.extend(ts(0x100, true, &pes1));
        stream.extend(ts(0x100, true, &pes2)); // closes pes1
        let mut d = TsDemux::default();
        // Split mid-packet: the carry buffer must reassemble it.
        let mut got = d.push(&stream[..300]);
        got.extend(d.push(&stream[300..]));
        assert_eq!(d.video_pid, Some(0x100));
        assert_eq!(got, vec![au1.to_vec()]);
    }
}
