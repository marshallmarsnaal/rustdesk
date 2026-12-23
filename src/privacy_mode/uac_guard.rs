//! ShadowDesk: keep UAC prompts behind the privacy cover.
//!
//! While a remote desktop session is controlled from outside, the local screen
//! is covered by the privacy window. A UAC prompt normally renders on the
//! secure desktop, which is a different desktop: it would pop *above* the cover
//! and its buttons cannot receive simulated clicks.
//!
//! To keep the local screen consistent we move UAC prompts back onto the normal
//! desktop for the lifetime of the session (`PromptOnSecureDesktop=0`), where
//! the cover (topmost, re-asserted every second) stays on top and the operator
//! can click remotely.
//!
//! Only that one value is touched; UAC itself stays enabled, so an unelevated
//! program still has to confirm. The original value is remembered and restored
//! on exit, so an enterprise policy already set to 0 is not flipped to 1.
//!
//! Wired into the ShadowDesk overlay cover path (cover_window.rs cover_on /
//! cover_off) as well as the legacy privacy-mode path. A sidecar file under
//! C:\ProgramData\ShadowDesk remembers the pre-session value across a
//! `--server` crash / hard kill, so the next session restores the real
//! original instead of treating the temporary 0 as the original.

use std::{
    fs,
    os::windows::process::CommandExt,
    process::Command,
    sync::atomic::{AtomicI32, Ordering},
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
const VALUE: &str = "PromptOnSecureDesktop";
const UNKNOWN: i32 = -1;
const STATE_DIR: &str = r"C:\ProgramData\ShadowDesk";
const STATE_FILE: &str = r"C:\ProgramData\ShadowDesk\uac_guard_original.txt";

static ORIGINAL: AtomicI32 = AtomicI32::new(UNKNOWN);

fn reg_exe() -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    format!(r"{}\System32\reg.exe", root)
}

fn run(args: &[&str]) -> Option<String> {
    let out = Command::new(reg_exe())
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        hbb_common::log::warn!(
            "ShadowDesk uac: reg {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn read() -> i32 {
    // Value absent or unreadable: Windows default is 1 (secure desktop on).
    let Some(text) = run(&["query", &format!("HKLM\\{}", KEY), "/v", VALUE]) else {
        return 1;
    };
    for line in text.lines() {
        if !line.contains("REG_DWORD") {
            continue;
        }
        if let Some(pos) = line.find("0x") {
            if let Ok(v) = i32::from_str_radix(line[pos + 2..].trim(), 16) {
                return v;
            }
        }
    }
    1
}

fn write(value: i32) {
    let data = value.to_string();
    if run(&[
        "add",
        &format!("HKLM\\{}", KEY),
        "/v",
        VALUE,
        "/t",
        "REG_DWORD",
        "/d",
        &data,
        "/f",
    ])
    .is_none()
    {
        hbb_common::log::warn!("ShadowDesk uac: cannot write {}={}", VALUE, value);
    }
}

fn load_saved() -> Option<i32> {
    fs::read_to_string(STATE_FILE)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
}

fn save(v: i32) {
    let _ = fs::create_dir_all(STATE_DIR);
    let _ = fs::write(STATE_FILE, v.to_string());
}

fn clear_saved() {
    let _ = fs::remove_file(STATE_FILE);
}

/// UAC prompts onto the normal desktop, under the privacy cover.
pub fn on() {
    if ORIGINAL.load(Ordering::SeqCst) == UNKNOWN {
        // A leftover sidecar means a previous session died without restoring:
        // reuse its saved original instead of saving the temporary 0.
        let v = match load_saved() {
            Some(v) => {
                hbb_common::log::info!(
                    "ShadowDesk uac: recovered original PromptOnSecureDesktop={} from {}",
                    v,
                    STATE_FILE
                );
                v
            }
            None => {
                let v = read();
                save(v);
                hbb_common::log::info!("ShadowDesk uac: original PromptOnSecureDesktop={}", v);
                v
            }
        };
        let _ = ORIGINAL.compare_exchange(UNKNOWN, v, Ordering::SeqCst, Ordering::SeqCst);
    }
    write(0);
    hbb_common::log::info!("ShadowDesk uac: PromptOnSecureDesktop=0 while remote control");
}

/// Restore the previous value; a machine whose original was already 0 stays 0.
pub fn off() {
    let prev = ORIGINAL.swap(UNKNOWN, Ordering::SeqCst);
    let value = if prev != UNKNOWN { Some(prev) } else { load_saved() };
    if let Some(v) = value {
        write(v);
        clear_saved();
        hbb_common::log::info!("ShadowDesk uac: PromptOnSecureDesktop restored to {}", v);
    }
}