//! ShadowDesk: keep UAC prompts behind the privacy cover.
//!
//! While a remote desktop session is controlled from outside, the local screen
//! is covered by the privacy window. A UAC prompt normally renders on the
//! secure desktop, which is a different desktop: it would pop *above* the cover
//! and its buttons cannot receive simulated clicks.
//!
//! To keep the local screen consistent we move UAC prompts back onto the normal
//! desktop for the lifetime of the session (`PromptOnSecureDesktop=0`), where
//! the cover (z-band ABOVELOCK_UX) stays on top and the operator can click.
//!
//! Only that one value is touched; UAC itself stays enabled, so an unelevated
//! program still has to confirm. The original value is remembered and restored
//! on exit, so an enterprise policy already set to 0 is not flipped to 1.

use std::{
    os::windows::process::CommandExt,
    process::Command,
    sync::atomic::{AtomicI32, Ordering},
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
const VALUE: &str = "PromptOnSecureDesktop";
const UNKNOWN: i32 = -1;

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

/// UAC prompts onto the normal desktop, under the privacy cover.
pub fn on() {
    if ORIGINAL.load(Ordering::SeqCst) == UNKNOWN {
        let v = read();
        let _ = ORIGINAL.compare_exchange(UNKNOWN, v, Ordering::SeqCst, Ordering::SeqCst);
        hbb_common::log::info!("ShadowDesk uac: original PromptOnSecureDesktop={}", v);
    }
    write(0);
    hbb_common::log::info!("ShadowDesk uac: PromptOnSecureDesktop=0 while remote control");
}

/// Restore the previous value (1 if it was never readable).
pub fn off() {
    let prev = ORIGINAL.swap(UNKNOWN, Ordering::SeqCst);
    if prev == UNKNOWN {
        // on() never ran (e.g. service close with no remote session, or a
        // repeated cover_off). Writing 1 here would flip a machine whose
        // enterprise policy is 0 to 1 — exactly what the comment above says
        // must not happen. Leave the registry untouched.
        return;
    }
    write(prev);
    hbb_common::log::info!("ShadowDesk uac: PromptOnSecureDesktop restored to {}", prev);
}
