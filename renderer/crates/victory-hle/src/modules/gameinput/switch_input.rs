//! Read the player's SDL controller report without opening other desktop devices.
//! A stopped helper releases the pad. The report carries only buttons and axes.
use super::PadState;
use std::fs::File;
use std::os::windows::fs::FileExt;
use windows_sys::Win32::System::SystemInformation::GetTickCount64;

#[derive(Default)]
pub(super) struct Reader {
    file: Option<File>,
    initialized: bool,
    connected: bool,
    last_state: Option<PadState>,
    last_poll: u64,
    valid_until: u64,
}

impl Reader {
    pub(super) fn poll(&mut self) -> Option<PadState> {
        if !self.initialized {
            self.initialized = true;
            self.file = std::env::var_os("VICTORY_SWITCH_INPUT_FILE").and_then(|p| File::open(p).ok());
        }
        let f = self.file.as_ref()?;
        // SAFETY: no pointers; the producer samples the same Windows uptime clock.
        let now = unsafe { GetTickCount64() };
        if now.saturating_sub(self.last_poll) < 8 {
            return self.last_state.filter(|_| now <= self.valid_until);
        }
        self.last_poll = now;
        let mut report = [0; 32];
        if f.seek_read(&mut report, 0).ok() == Some(report.len()) {
            let start = u64::from_le_bytes(report[..8].try_into().ok()?);
            let end = u64::from_le_bytes(report[24..].try_into().ok()?);
            if start != end {
                return self.last_state.filter(|_| now <= self.valid_until);
            }
            let flags = u32::from_le_bytes(report[8..12].try_into().ok()?);
            let valid = flags & 0x8000_0000 != 0 && start <= now && now - start < 300;
            if valid != self.connected {
                tracing::info!(connected=valid, "SDL Switch Pro gamepad on slot zero");
                self.connected = valid;
            }
            self.valid_until = start.saturating_add(300);
            self.last_state = valid.then(|| {
                let axis = |n: usize| {
                    let i = 12 + n * 2;
                    let v = i16::from_le_bytes([report[i], report[i + 1]]);
                    if v.unsigned_abs() < 3000 { 0.0 } else { (f32::from(v) / 32767.0).clamp(-1.0, 1.0) }
                };
                PadState { buttons: flags & 0x3fff, left_x: axis(0), left_y: -axis(1),
                    right_x: axis(2), right_y: -axis(3), left_trigger: axis(4).max(0.0),
                    right_trigger: axis(5).max(0.0) }
            });
        } else {
            self.last_state = None;
        }
        self.last_state
    }
}
