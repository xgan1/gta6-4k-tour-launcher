//! Session-scoped launcher controls. Disk access and trace formatting run on a worker,
//! never on the submitting thread. Only menu items declared live can be changed.
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration;

pub(super) struct Request {
    pub key: String,
    pub value: String,
    pub reply: mpsc::SyncSender<&'static str>,
}

pub(super) struct Reading {
    pub lines: Vec<String>,
    pub cause: &'static str,
    pub compiling: u64,
    pub times_us: Vec<u64>,
    pub fg_ready: bool,
}

pub(super) struct Bridge {
    requests: Mutex<mpsc::Receiver<Request>>,
    readings: mpsc::SyncSender<Reading>,
}

pub(super) fn bridge() -> Option<&'static Bridge> {
    static BRIDGE: OnceLock<Option<Bridge>> = OnceLock::new();
    BRIDGE.get_or_init(|| {
        let dir = PathBuf::from(std::env::var_os("VICTORY_LAUNCHER_SESSION")?);
        let (commands, requests) = mpsc::sync_channel(1);
        let (readings, samples) = mpsc::sync_channel(8);
        std::thread::Builder::new().name("launcher-status".into())
            .spawn(move || serve(dir, commands, samples)).ok()?;
        Some(Bridge { requests: Mutex::new(requests), readings })
    }).as_ref()
}

impl Bridge {
    pub fn request(&self) -> Option<Request> {
        self.requests.try_lock().ok()?.try_recv().ok()
    }

    pub fn report(&self, reading: Reading) {
        let _ = self.readings.try_send(reading);
    }
}

fn publish(dir: &Path, name: &str, text: &str) -> io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    fs::write(&tmp, text)?;
    fs::rename(tmp, dir.join(name))
}

fn parse_request(text: &str) -> Option<(&str, &str, &str)> {
    let (id, cmd) = text.trim_end_matches(['\r', '\n']).split_once(' ')?;
    let (key, value) = cmd.split_once('=')?;
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || key.len() > 64
        || !key.starts_with("VICTORY_") || !key.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
        || value.len() > 12 || !value.bytes().all(|b| b.is_ascii_digit() || b == b'.') { return None }
    Some((id, key, value))
}

fn serve(dir: PathBuf, commands: mpsc::SyncSender<Request>, samples: mpsc::Receiver<Reading>) {
    let mut last = String::new();
    let mut waiting: Option<mpsc::Receiver<&str>> = None;
    let mut sequence = 0u64;
    loop {
        match samples.recv_timeout(Duration::from_millis(150)) {
            Ok(reading) => {
                sequence += 1;
                let rows = reading.lines.join("\n");
                let times = reading.times_us.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
                tracing::info!(target: "launcher_meter", sample=sequence, cause=reading.cause, compiling=reading.compiling,
                    base_frame_us=%times, "{}", rows.replace('\n', " | "));
                let _ = publish(&dir, "live.status", &format!("{}\n{}\n{}\n{}\n{}", reading.cause, reading.compiling, u8::from(reading.fg_ready), sequence, rows));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if let Some(receiver) = &waiting {
            if let Ok(result) = receiver.try_recv() {
                if publish(&dir, "live.ack", &format!("{last} {result}")).is_ok() { waiting = None; }
                else { waiting = None; last.clear(); }
            }
        }
        if waiting.is_some() { continue }
        let Ok(file) = File::open(dir.join("live.request")) else { continue };
        let mut text = String::new();
        if file.take(257).read_to_string(&mut text).is_err() || text.len() > 256 { continue }
        let Some((id, key, value)) = parse_request(&text) else { continue };
        if id == last { continue }
        let (reply, receiver) = mpsc::sync_channel(1);
        if commands.try_send(Request { key: key.into(), value: value.into(), reply }).is_ok() {
            last = id.into();
            waiting = Some(receiver);
        }
    }
}
