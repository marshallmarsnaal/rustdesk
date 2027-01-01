//! ShadowDesk cover window.
//!
//! An in-process, topmost full-screen window that shows the animated
//! "正在更新 Windows N%" mask on the physical monitor while staying invisible to
//! screen capture:
//!
//! * it is owned by this process, so `SetWindowDisplayAffinity(hwnd, 0x11)`
//!   (`WDA_EXCLUDEFROMCAPTURE`) is allowed. The call only succeeds for the
//!   window's owning process, which is why the cover must live in-process and
//!   not in an injected helper. Its result is checked and logged, never dropped.
//! * the window is painted into an off-screen bitmap and blitted in one go
//!   (double buffered), so the animated ring / percentage do not flicker.
//! * RustDesk's own capture (DXGI / GDI desktop capture) therefore records the
//!   real desktop underneath: the remote operator sees the desktop, the local
//!   screen shows the mask.
//! * while the cover is up the local keyboard and mouse are hooked
//!   (`win_input`), remote input (enigo) passes through, and a local Ctrl+P
//!   lifts the cover. The cover does not touch RustDesk's privacy-mode state,
//!   so nothing masks the video stream sent to the peer.

use hbb_common::{bail, log, ResultType};
#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetUserDefaultUILanguage() -> u16;
}


#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::{
    mem::size_of,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering},
        mpsc, Mutex,
    },
    time::{Duration, Instant},
};
use winapi::{
    shared::{
        minwindef::{DWORD, LPARAM, LRESULT, UINT, WPARAM},
        ntdef::NULL,
        windef::{HDC, HGDIOBJ, HBITMAP, HBRUSH, HFONT, HWND, RECT, SIZE},
    },
    um::{
        errhandlingapi::GetLastError,
        libloaderapi::GetModuleHandleW,
        wingdi::{
            BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreateSolidBrush,
            DeleteDC, DeleteObject, Ellipse, GetStockObject, GetTextExtentPoint32W, SelectObject,
            SetBkMode, SetTextColor, TextOutW, BLACK_BRUSH, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
            DEFAULT_CHARSET, DEFAULT_PITCH, FF_DONTCARE, FW_NORMAL, OUT_DEFAULT_PRECIS, SRCCOPY,
            TRANSPARENT,
        },
        winuser::{
            BeginPaint, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
            EndPaint, FillRect, GetClientRect, GetMessageW, GetSystemMetrics, GetWindow,
            CopyIcon, CreateCursor, DestroyCursor, InvalidateRect, IsWindowVisible, KillTimer, LoadCursorW,
            PostMessageW, SetSystemCursor, SystemParametersInfoW,
            PostQuitMessage, RegisterClassExW, SetLayeredWindowAttributes, SetTimer,
            SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage, UpdateWindow,
            CS_HREDRAW, CS_VREDRAW, GW_HWNDPREV, HTTRANSPARENT, HWND_NOTOPMOST, HWND_TOPMOST,
            IDC_ARROW, LWA_ALPHA, SPI_SETCURSORS,
            MA_NOACTIVATE, MSG, PAINTSTRUCT, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
            SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, WM_APP, WM_DESTROY,
            WM_DISPLAYCHANGE, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT,
            WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
};

/// `WDA_EXCLUDEFROMCAPTURE` (Windows 10 2004 / build 19041 and later).
const WDA_EXCLUDEFROMCAPTURE: DWORD = 0x0000_0011;

const WM_COVER_SHOW: UINT = WM_APP + 0x51;
const WM_COVER_HIDE: UINT = WM_APP + 0x52;

const COVER_TIMER_ID: usize = 0x5344;
const COVER_TIMER_MS: UINT = 50;
const COVER_Z_TIMER_ID: usize = 0x5346;
const COVER_Z_TIMER_MS: UINT = 15;

const NOTIF_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Notifications\Settings";
const NOTIF_VAL: &str = "NOC_GLOBAL_SETTING_TOASTS_ENABLED";
const PUSH_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\PushNotifications";
const PUSH_VAL: &str = "ToastEnabled";

const OWNER_NONE: i32 = 0;

static COVER_ACTIVE: AtomicBool = AtomicBool::new(false);
static COVER_OWNER: AtomicI32 = AtomicI32::new(OWNER_NONE);
static COVER_HWND: AtomicIsize = AtomicIsize::new(0);
static COVER_INIT_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy)]
struct RegBackup {
    key: &'static str,
    name: &'static str,
    existed: bool,
    value: u32,
}

static NOTIF_BACKUP: Mutex<Option<(RegBackup, RegBackup)>> = Mutex::new(None);

fn run_reg(args: &[&str]) -> Option<std::process::Output> {
    let mut cmd = std::process::Command::new("reg.exe");
    cmd.args(args);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.output().ok()
}

fn query_reg_dword(key: &str, name: &str) -> (bool, u32) {
    if let Some(out) = run_reg(&["query", key, "/v", name]) {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            for tok in s.split_whitespace() {
                if let Some(hex) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
                    if let Ok(v) = u32::from_str_radix(hex, 16) {
                        return (true, v);
                    }
                }
            }
            return (true, 0);
        }
    }
    (false, 0)
}

fn set_reg_dword(key: &str, name: &str, value: u32) {
    let v = value.to_string();
    let _ = run_reg(&["add", key, "/v", name, "/t", "REG_DWORD", "/d", &v, "/f"]);
}

fn delete_reg_value(key: &str, name: &str) {
    let _ = run_reg(&["delete", key, "/v", name, "/f"]);
}

// Temporarily turn off Windows toast notifications while the cover is up so a
// notification cannot paint over the mask. The previous values (or absence) of
// both Windows 10 and Windows 11 switches are saved and restored afterwards.
fn suppress_notifications() {
    if let Ok(mut guard) = NOTIF_BACKUP.lock() {
        if guard.is_none() {
            let (n_existed, n_value) = query_reg_dword(NOTIF_KEY, NOTIF_VAL);
            let (p_existed, p_value) = query_reg_dword(PUSH_KEY, PUSH_VAL);
            set_reg_dword(NOTIF_KEY, NOTIF_VAL, 0);
            set_reg_dword(PUSH_KEY, PUSH_VAL, 0);
            *guard = Some((
                RegBackup {
                    key: NOTIF_KEY,
                    name: NOTIF_VAL,
                    existed: n_existed,
                    value: n_value,
                },
                RegBackup {
                    key: PUSH_KEY,
                    name: PUSH_VAL,
                    existed: p_existed,
                    value: p_value,
                },
            ));
            log::info!("ShadowDesk cover: notifications suppressed while cover is active");
        }
    }
}

fn restore_notifications() {
    if let Ok(mut guard) = NOTIF_BACKUP.lock() {
        if let Some((a, b)) = guard.take() {
            for item in [a, b] {
                if item.existed {
                    set_reg_dword(item.key, item.name, item.value);
                } else {
                    delete_reg_value(item.key, item.name);
                }
            }
            log::info!("ShadowDesk cover: notifications restored");
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn wide_no_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[inline]
fn rgb(r: u8, g: u8, b: u8) -> DWORD {
    (r as DWORD) | ((g as DWORD) << 8) | ((b as DWORD) << 16)
}

// ---------------------------------------------------------------------------
// Public API (called from privacy_mode.rs / server/connection.rs / win_input.rs)
// ---------------------------------------------------------------------------

/// Show the cover. `owner_conn_id` is the connection that owns it; when several
/// remote sessions overlap, the cover stays up until the owner disconnects.
pub fn cover_on(owner_conn_id: i32) -> ResultType<()> {
    if COVER_ACTIVE.load(Ordering::SeqCst) {
        COVER_OWNER.store(owner_conn_id, Ordering::SeqCst);
        log::info!(
            "ShadowDesk cover: already on, owner -> {}",
            owner_conn_id
        );
        return Ok(());
    }

    let hwnd = match ensure_window() {
        Ok(h) => h,
        Err(e) => bail!("{}", e),
    };

    // Lock local keyboard/mouse while the cover is up. Remote input carries
    // enigo's extra value and passes the hook; a local Ctrl+P lifts the cover.
    if let Err(e) = super::win_input::hook() {
        log::warn!("ShadowDesk cover: local input hook failed: {}", e);
    }

    // Move UAC prompts off the secure desktop onto the normal desktop for the
    // lifetime of the cover, so the topmost cover stays above them and the
    // local input hook keeps filtering local keys/mouse there too. Restored
    // in cover_off().
    super::uac_guard::on();
    suppress_notifications();

    COVER_OWNER.store(owner_conn_id, Ordering::SeqCst);
    COVER_ACTIVE.store(true, Ordering::SeqCst);
    unsafe {
        PostMessageW(hwnd as HWND, WM_COVER_SHOW, 0, 0);
    }
    log::info!(
        "ShadowDesk cover: on, owner={} (local masked, peer keeps the real desktop)",
        owner_conn_id
    );
    Ok(())
}

pub fn cover_off() {
    let was_active = COVER_ACTIVE.swap(false, Ordering::SeqCst);
    COVER_OWNER.store(OWNER_NONE, Ordering::SeqCst);
    let hwnd = COVER_HWND.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            PostMessageW(hwnd as HWND, WM_COVER_HIDE, 0, 0);
        }
    }
    if let Err(e) = super::win_input::unhook() {
        log::warn!("ShadowDesk cover: unhook failed: {}", e);
    }
    super::uac_guard::off();
    restore_notifications();
    if was_active {
        log::info!("ShadowDesk cover: off");
    }
}

pub fn cover_off_if_owner(conn_id: i32) {
    if COVER_ACTIVE.load(Ordering::SeqCst) && COVER_OWNER.load(Ordering::SeqCst) == conn_id {
        log::info!(
            "ShadowDesk cover: owner conn {} closed, tearing down",
            conn_id
        );
        cover_off();
    }
}

pub fn is_cover_active() -> bool {
    COVER_ACTIVE.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// Window thread
// ---------------------------------------------------------------------------

fn ensure_window() -> Result<isize, String> {
    let existing = COVER_HWND.load(Ordering::SeqCst);
    if existing != 0 {
        return Ok(existing);
    }
    let _guard = COVER_INIT_LOCK.lock().map_err(|_| "cover init lock poisoned".to_owned())?;
    let existing = COVER_HWND.load(Ordering::SeqCst);
    if existing != 0 {
        return Ok(existing);
    }
    let (tx, rx) = mpsc::channel::<Result<isize, String>>();
    std::thread::Builder::new()
        .name("sd-cover".to_owned())
        .spawn(move || run_cover_thread(tx))
        .map_err(|e| format!("spawn cover thread failed: {}", e))?;
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(hwnd)) => Ok(hwnd),
        Ok(Err(e)) => Err(e),
        Err(e) => Err(format!("cover window thread did not answer: {}", e)),
    }
}

fn run_cover_thread(tx: mpsc::Sender<Result<isize, String>>) {
    unsafe {
        let hinst = GetModuleHandleW(null());
        let class_name = wide("ShadowDeskCoverWindow");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as UINT,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(cover_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: NULL as _,
            hCursor: LoadCursorW(NULL as _, IDC_ARROW),
            hbrBackground: GetStockObject(BLACK_BRUSH as i32) as HBRUSH,
            lpszMenuName: NULL as _,
            lpszClassName: class_name.as_ptr(),
            hIconSm: NULL as _,
        };
        if RegisterClassExW(&wc) == 0 {
            let err = GetLastError();
            let _ = tx.send(Err(format!("RegisterClassExW failed, err={}", err)));
            return;
        }
        let title = wide("ShadowDeskCover");
        // WS_EX_LAYERED | WS_EX_TRANSPARENT make the window click-through across
        // processes: mouse input injected by the remote operator (rdev/enigo,
        // which our win_input hook passes) skips this window and lands on the
        // real window underneath (desktop, apps, UAC prompt). Local physical
        // input never gets that far because the win_input hook swallows it.
        // WM_NCHITTEST -> HTTRANSPARENT alone is not enough: it only forwards
        // to windows of the same thread.
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            16,
            16,
            NULL as _,
            NULL as _,
            hinst,
            NULL as _,
        );
        if hwnd.is_null() {
            let err = GetLastError();
            let _ = tx.send(Err(format!("CreateWindowExW failed, err={}", err)));
            return;
        }
        // A layered window is invisible until its alpha is set.
        SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);

        // Must be called by the owning process, and the result must be checked:
        // a silent failure here leaves the cover inside the capture stream and
        // the peer sees the mask instead of the desktop.
        if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) == 0 {
            let err = GetLastError();
            log::error!(
                "ShadowDesk cover: SetWindowDisplayAffinity(0x11) failed, err={}; refusing to show",
                err
            );
            DestroyWindow(hwnd);
            let _ = tx.send(Err(format!(
                "SetWindowDisplayAffinity(0x11) failed, err={}",
                err
            )));
            return;
        }
        log::info!(
            "ShadowDesk cover: window ready hwnd=0x{:X}, WDA(0x11) ok",
            hwnd as usize
        );
        COVER_HWND.store(hwnd as isize, Ordering::SeqCst);
        let _ = tx.send(Ok(hwnd as isize));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, NULL as _, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn cover_wnd_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint(hwnd);
            0
        }
        WM_TIMER => {
            if wparam == COVER_Z_TIMER_ID {
                reassert_topmost(hwnd, false);
            } else {
                on_timer(hwnd);
            }
            0
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_NCHITTEST => HTTRANSPARENT,
        WM_DISPLAYCHANGE => {
            apply_cover_bounds(hwnd);
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_COVER_SHOW => {
            show_window(hwnd);
            0
        }
        WM_COVER_HIDE => {
            hide_window(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn has_visible_window_above(hwnd: HWND) -> bool {
    let mut w = GetWindow(hwnd, GW_HWNDPREV);
    while !w.is_null() {
        if IsWindowVisible(w) != 0 {
            return true;
        }
        w = GetWindow(w, GW_HWNDPREV);
    }
    false
}

unsafe fn reassert_topmost(hwnd: HWND, force: bool) {
    if IsWindowVisible(hwnd) == 0 {
        return;
    }
    if !force && !has_visible_window_above(hwnd) {
        return;
    }
    // SetWindowPos(HWND_TOPMOST) on an already-topmost window does not move it
    // above a newer topmost window (notifications, OneDrive, taskbar flyouts).
    // Drop out of the topmost band and immediately re-enter it, which puts the
    // cover at the very top of the topmost band above any visible window.
    SetWindowPos(
        hwnd,
        HWND_NOTOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
    );
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
    );
}

unsafe fn apply_cover_bounds(hwnd: HWND) {
    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let mut vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let mut vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    if vw <= 0 || vh <= 0 {
        vw = GetSystemMetrics(SM_CXSCREEN);
        vh = GetSystemMetrics(SM_CYSCREEN);
    }
    SetWindowPos(hwnd, HWND_TOPMOST, vx, vy, vw, vh, SWP_NOACTIVATE);
}

const OCR_IDS: [u32; 14] = [
    32512, 32513, 32514, 32515, 32516, 32642, 32643, 32644, 32645, 32646, 32648, 32649,
    32650, 32651,
];

static SYSTEM_CURSORS_HIDDEN: AtomicBool = AtomicBool::new(false);
static SAVED_ARROW_CURSOR: AtomicIsize = AtomicIsize::new(0);

// The OS draws the cursor above every window (even the UIAccess band-2 cover),
// so replace the system cursor shapes with fully transparent ones while the
// cover is up. Restored on hide and by the UIA supervisor on abnormal exit.
unsafe fn hide_system_cursors() {
    if SYSTEM_CURSORS_HIDDEN.load(Ordering::SeqCst) {
        return;
    }
    let hinst = GetModuleHandleW(null());
    let _ = SystemParametersInfoW(SPI_SETCURSORS, 0, null_mut(), 0); if SAVED_ARROW_CURSOR.load(Ordering::SeqCst) == 0 { let cur = LoadCursorW(null_mut(), IDC_ARROW); if !cur.is_null() { let copy = CopyIcon(cur); if !copy.is_null() { SAVED_ARROW_CURSOR.store(copy as isize, Ordering::SeqCst); } } }
    let and_plane = [0xFFu8; 128];
    let xor_plane = [0u8; 128];
    let mut hidden = 0u32;
    for id in OCR_IDS.iter() {
        let h = CreateCursor(
            hinst as _,
            0,
            0,
            32,
            32,
            and_plane.as_ptr() as *const _,
            xor_plane.as_ptr() as *const _,
        );
        if !h.is_null() {
            if SetSystemCursor(h, *id) != 0 {
                hidden += 1;
            } else {
                DestroyCursor(h);
            }
        }
    }
    if hidden > 0 {
        SYSTEM_CURSORS_HIDDEN.store(true, Ordering::SeqCst);
        log::info!("ShadowDesk cover: hiding {} system cursors", hidden);
    } else {
        log::warn!("ShadowDesk cover: failed to hide system cursors");
    }
}

pub fn saved_arrow_cursor() -> isize { SAVED_ARROW_CURSOR.load(Ordering::SeqCst) }
unsafe fn restore_system_cursors() {
    if !SYSTEM_CURSORS_HIDDEN.swap(false, Ordering::SeqCst) {
        return;
    }
    SystemParametersInfoW(SPI_SETCURSORS, 0, null_mut(), 0);
    log::info!("ShadowDesk cover: system cursors restored");
}

unsafe fn show_window(hwnd: HWND) {
    apply_cover_bounds(hwnd);
    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    hide_system_cursors();
    reassert_topmost(hwnd, true);
    SetTimer(hwnd, COVER_TIMER_ID, COVER_TIMER_MS, None);
    SetTimer(hwnd, COVER_Z_TIMER_ID, COVER_Z_TIMER_MS, None);
    InvalidateRect(hwnd, null(), 0);
    UpdateWindow(hwnd);
    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    log::info!(
        "ShadowDesk cover: shown rect=({}, {}, {}x{})",
        vx,
        vy,
        vw,
        vh
    );
}

unsafe fn hide_window(hwnd: HWND) {
    restore_system_cursors();
    KillTimer(hwnd, COVER_TIMER_ID);
    KillTimer(hwnd, COVER_Z_TIMER_ID);
    ShowWindow(hwnd, SW_HIDE);
    log::info!("ShadowDesk cover: hidden");
}

// ---------------------------------------------------------------------------
// Animation state
// ---------------------------------------------------------------------------

struct Anim {
    angle: f64,
    pct: i32,
    step: u32,
    ticks: u64,
    last_pct: Option<Instant>,
    hold_until: Option<Instant>,
}

impl Anim {
    const fn new() -> Self {
        Self {
            angle: 0.0,
            pct: 0,
            step: 0,
            ticks: 0,
            last_pct: None,
            hold_until: None,
        }
    }
}

static ANIM: Mutex<Anim> = Mutex::new(Anim::new());

unsafe fn on_timer(hwnd: HWND) {
    if let Ok(mut a) = ANIM.lock() {
        a.angle = (a.angle + 360.0 / 1.4 * (COVER_TIMER_MS as f64 / 1000.0)) % 360.0;
        let now = Instant::now();
        let due = match a.last_pct {
            None => true,
            Some(t) => now.duration_since(t) >= Duration::from_millis(3500),
        };
        if due {
            a.last_pct = Some(now);
            match a.hold_until {
                Some(h) if now >= h => {
                    a.hold_until = None;
                    a.pct = 0;
                }
                Some(_) => {}
                None => {
                    if a.pct >= 100 {
                        a.hold_until = Some(now + Duration::from_secs(15));
                    } else {
                        // Pause on two out of nine steps: looks like a real update.
                        let m = a.step % 9;
                        if m != 4 && m != 7 {
                            a.pct = (a.pct + 1).min(100);
                        }
                        a.step = a.step.wrapping_add(1);
                    }
                }
            }
        }
        a.ticks = a.ticks.wrapping_add(1);
    }
    reassert_topmost(hwnd, false);
    InvalidateRect(hwnd, null(), 0);
}

// ---------------------------------------------------------------------------
// Painting (double buffered GDI)
// ---------------------------------------------------------------------------

struct MemBuf {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    w: i32,
    h: i32,
}

// Only used on the window thread; the raw GDI handles never cross threads while live.
unsafe impl Send for MemBuf {}

static MEM_BUF: Mutex<Option<MemBuf>> = Mutex::new(None);

unsafe fn paint(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut rc);
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    if w > 0 && h > 0 {
        if let Ok(mut guard) = MEM_BUF.lock() {
            let need_new = match guard.as_ref() {
                Some(m) => m.w != w || m.h != h,
                None => true,
            };
            if need_new {
                if let Some(old) = guard.take() {
                    SelectObject(old.dc, old.old);
                    DeleteObject(old.bmp as HGDIOBJ);
                    DeleteDC(old.dc);
                }
                let mdc = CreateCompatibleDC(hdc);
                let bmp = CreateCompatibleBitmap(hdc, w, h);
                let old = SelectObject(mdc, bmp as HGDIOBJ);
                *guard = Some(MemBuf {
                    dc: mdc,
                    bmp,
                    old,
                    w,
                    h,
                });
            }
            if let Some(m) = guard.as_ref() {
                render(m.dc, w, h);
                BitBlt(hdc, 0, 0, w, h, m.dc, 0, 0, SRCCOPY);
            }
        }
    }
    EndPaint(hwnd, &ps);
}

unsafe fn text_size(hdc: HDC, text: &[u16]) -> (i32, i32) {
    let mut sz: SIZE = std::mem::zeroed();
    GetTextExtentPoint32W(hdc, text.as_ptr(), text.len() as i32, &mut sz);
    (sz.cx, sz.cy)
}

unsafe fn make_font(px: f32, face: &str) -> HFONT {
    let f = wide(face);
    CreateFontW(
        -(px.round() as i32),
        0,
        0,
        0,
        FW_NORMAL,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        (DEFAULT_PITCH | FF_DONTCARE) as DWORD,
        f.as_ptr(),
    )
}

#[derive(Clone, Copy)]
enum CoverLang {
    ZhCn,
    ZhTw,
    Ja,
    En,
}

fn cover_lang() -> CoverLang {
    let langid = unsafe { GetUserDefaultUILanguage() };
    let primary = langid & 0x03ff;
    let sub = (langid >> 10) & 0x003f;
    match primary {
        0x04 => {
            if sub == 0x01 || sub == 0x03 {
                CoverLang::ZhTw
            } else {
                CoverLang::ZhCn
            }
        }
        0x11 => CoverLang::Ja,
        0x09 => CoverLang::En,
        _ => CoverLang::En,
    }
}

fn cover_strings(lang: CoverLang) -> (&'static str, &'static str, &'static str, &'static str) {
    match lang {
        CoverLang::ZhCn => (
            "正在更新 Windows",
            "请不要关闭计算机。",
            "你的计算机可能会重启几次。",
            "Microsoft YaHei UI",
        ),
        CoverLang::ZhTw => (
            "正在更新 Windows",
            "請勿關閉電腦。",
            "您的電腦可能會重新啟動數次。",
            "Microsoft JhengHei UI",
        ),
        CoverLang::Ja => (
            "Windows を更新しています",
            "コンピューターの電源を切らないでください",
            "コンピューターが再起動する場合があります",
            "Yu Gothic UI",
        ),
        CoverLang::En => (
            "Updating Windows",
            "Don't turn off your computer",
            "Your computer may restart a few times",
            "Segoe UI",
        ),
    }
}

unsafe fn render(hdc: HDC, w: i32, h: i32) {
    let (angle, pct) = match ANIM.lock() {
        Ok(a) => (a.angle, a.pct),
        Err(_) => (0.0, 0),
    };

    // Client rect == virtual screen; the layout is anchored on the primary monitor.
    let sx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let sy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let pw = GetSystemMetrics(SM_CXSCREEN).max(1);
    let ph = GetSystemMetrics(SM_CYSCREEN).max(1);
    let ox = (-sx) as f32;
    let oy = (-sy) as f32;
    let cx = ox + pw as f32 / 2.0;
    let vh = ph as f32 / 100.0;

    // Background
    let full = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    FillRect(hdc, &full, GetStockObject(BLACK_BRUSH as i32) as HBRUSH);
    SetBkMode(hdc, TRANSPARENT as i32);

    // Four-square logo: top 15vh, size clamp(80px, 17vh, 190px)
    let logo = (vh * 17.0).clamp(80.0, 190.0);
    let lx = cx - logo / 2.0;
    let ly = oy + vh * 15.0;
    let u = logo / 88.0;
    let logo_brush = CreateSolidBrush(rgb(0, 120, 212));
    let cells = [(0.0f32, 0.0f32), (47.0, 0.0), (0.0, 47.0), (47.0, 47.0)];
    for (dx, dy) in cells.iter() {
        let r = RECT {
            left: (lx + dx * u).round() as i32,
            top: (ly + dy * u).round() as i32,
            right: (lx + (dx + 41.0) * u).round() as i32,
            bottom: (ly + (dy + 41.0) * u).round() as i32,
        };
        FillRect(hdc, &r, logo_brush);
    }
    DeleteObject(logo_brush as HGDIOBJ);

    // Middle block, vertically centred on 66vh
    let sp = (vh * 5.4).clamp(34.0, 60.0);
    let sp_margin = (vh * 3.0).clamp(18.0, 34.0);
    let line_px = (vh * 2.3).clamp(15.0, 26.0);
    let line_h = line_px * 1.5;
    let total = sp + sp_margin + line_h + line_px * 0.2 + line_h;
    let top = oy + vh * 66.0 - total / 2.0;

    // Dot ring: 12 dots, shrinking radius / fading opacity, rotating 1.4 s per turn
    let rcx = cx;
    let rcy = top + sp / 2.0;
    let s = sp / 48.0;
    let rad = angle.to_radians();
    for i in 0..12 {
        let a = (i as f64) * 2.0 * std::f64::consts::PI / 12.0 - std::f64::consts::FRAC_PI_2 + rad;
        let px = rcx + (18.0 * a.cos()) as f32 * s;
        let py = rcy + (18.0 * a.sin()) as f32 * s;
        let rr = ((3.4 - i as f32 * 0.16) * s).max(0.5);
        let opacity = (1.0 - i as f32 * 0.13).max(0.05);
        let v = (255.0 * opacity).round() as u8;
        let br = CreateSolidBrush(rgb(v, v, v));
        Ellipse(
            hdc,
            (px - rr).round() as i32,
            (py - rr).round() as i32,
            (px + rr).round() as i32,
            (py + rr).round() as i32,
        );
        DeleteObject(br as HGDIOBJ);
    }

    // Line 1: localized title + "N%"
    let (title_s, line2_s, note_s, ui_font) = cover_strings(cover_lang());
    let f_line = make_font(line_px, ui_font);
    let old_font = SelectObject(hdc, f_line as HGDIOBJ);
    SetTextColor(hdc, rgb(255, 255, 255));
    let title = wide_no_nul(title_s);
    let pct_s = format!("{}%", pct);
    let pct_w = wide_no_nul(&pct_s);
    let (tw, th) = text_size(hdc, &title);
    let (pw2, _) = text_size(hdc, &pct_w);
    let gap = line_px * 0.55;
    let w1 = tw as f32 + gap + pw2 as f32;
    let y1_center = top + sp + sp_margin + line_h / 2.0;
    let x1 = cx - w1 / 2.0;
    let y1 = (y1_center - th as f32 / 2.0).round() as i32;
    TextOutW(hdc, x1.round() as i32, y1, title.as_ptr(), title.len() as i32);
    TextOutW(
        hdc,
        (x1 + tw as f32 + gap).round() as i32,
        y1,
        pct_w.as_ptr(),
        pct_w.len() as i32,
    );

    // Line 2: localized warning
    let line2 = wide_no_nul(line2_s);
    let (w2, h2) = text_size(hdc, &line2);
    let y2_center = y1_center + line_h / 2.0 + line_px * 0.2 + line_h / 2.0;
    TextOutW(
        hdc,
        (cx - w2 as f32 / 2.0).round() as i32,
        (y2_center - h2 as f32 / 2.0).round() as i32,
        line2.as_ptr(),
        line2.len() as i32,
    );
    SelectObject(hdc, old_font);
    DeleteObject(f_line as HGDIOBJ);

    // Bottom note: "你的计算机可能会重启几次。"
    let note_px = (vh * 1.7).clamp(12.0, 19.0);
    let f_note = make_font(note_px, ui_font);
    let old_font = SelectObject(hdc, f_note as HGDIOBJ);
    SetTextColor(hdc, rgb(154, 154, 154));
    let note = wide_no_nul(note_s);
    let (nw, nh) = text_size(hdc, &note);
    let ny = oy + ph as f32 - vh * 9.0;
    TextOutW(
        hdc,
        (cx - nw as f32 / 2.0).round() as i32,
        (ny - nh as f32 / 2.0).round() as i32,
        note.as_ptr(),
        note.len() as i32,
    );
    SelectObject(hdc, old_font);
    DeleteObject(f_note as HGDIOBJ);

    // Brand corner: "SHADOWDESK"
    let f_brand = make_font(15.0, "Consolas");
    let old_font = SelectObject(hdc, f_brand as HGDIOBJ);
    SetTextColor(hdc, rgb(46, 46, 46));
    let brand = wide_no_nul("SHADOWDESK");
    let (bw, bh) = text_size(hdc, &brand);
    let bx = ox + pw as f32 - 16.0 - bw as f32;
    let by = oy + ph as f32 - 12.0 - bh as f32;
    TextOutW(
        hdc,
        bx.round() as i32,
        by.round() as i32,
        brand.as_ptr(),
        brand.len() as i32,
    );
    SelectObject(hdc, old_font);
    DeleteObject(f_brand as HGDIOBJ);
}
