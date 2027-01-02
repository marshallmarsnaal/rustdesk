#!/usr/bin/env python3
import pathlib

root = pathlib.Path(__file__).resolve().parent

main_p = root / "src" / "main.rs"
s = main_p.read_text(encoding="utf-8")
if "SD_HEADLESS_PATCH" not in s:
    old = "fn main() -> std::process::ExitCode {\n"
    if old not in s:
        raise SystemExit("main.rs anchor not found")
    ins = '''    #[cfg(all(windows, not(feature = "flutter")))]
    {
        let sd_args: Vec<String> = std::env::args().collect();
        if sd_args.get(1).map(|s| s.as_str()) == Some("--uia-spawn") {
            return sd_uia::spawn_helper(&sd_args); // SD_UIA_PATCH
        }
        if std::env::var("SD_CORE_PORT").is_ok() {
            match sd_args.get(1).map(|s| s.as_str()) {
                Some("--server") => {
                    let sd_vo = std::env::var("SD_CORE_VIEW_ONLY")
                        .or_else(|_| std::env::var("SD_VIEW_ONLY"))
                        .map(|v| {
                            matches!(
                                v.trim().to_ascii_lowercase().as_str(),
                                "1" | "true" | "yes" | "on"
                            )
                        })
                        .unwrap_or(false)
                        || sd_args.iter().any(|a| a == "--view-only" || a == "--observe");
                    if !sd_vo {
                        if let Some(code) = sd_uia::bootstrap_if_needed() {
                            return code; // SD_UIA_PATCH
                        }
                    }
                    return sd_headless_main(); // SD_HEADLESS_PATCH
                }
                Some("--cm") => loop {
                    std::thread::sleep(std::time::Duration::from_secs(3600));
                },
                _ => {}
            }
        }
    }
'''
    s = s.replace(old, old + ins, 1)
    s += r'''

#[cfg(all(windows, not(feature = "flutter")))]
fn sd_headless_main() -> std::process::ExitCode {
    *hbb_common::config::APP_NAME.write().unwrap() = "ShadowDeskRemoteMain".to_owned();
    if !common::global_init() {
        eprintln!("ShadowDesk remote-main: global_init failed");
        return std::process::ExitCode::from(1);
    }
    hbb_common::init_log(false, "remote-main-core");
    let sd_view_only = {
        let v = std::env::var("SD_CORE_VIEW_ONLY")
            .or_else(|_| std::env::var("SD_VIEW_ONLY"))
            .unwrap_or_default();
        let flag =
            matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
                || std::env::args().any(|a| a == "--view-only" || a == "--observe");
        crate::privacy_mode::sd_set_view_only(flag);
        flag
    };
    hbb_common::log::info!("ShadowDesk remote-main: view_only={}", sd_view_only);
    let port: i32 = std::env::var("SD_CORE_PORT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(21118);
    let host = std::env::var("SD_CORE_HOST").unwrap_or_else(|_| "127.0.0.1".to_owned());
    hbb_common::config::Config::set_option("direct-server".to_owned(), "Y".to_owned());
    hbb_common::config::Config::set_option("direct-access-port".to_owned(), port.to_string());
    hbb_common::config::Config::set_option("listen-addr".to_owned(), host.clone());
    hbb_common::config::Config::set_option("stop-service".to_owned(), "N".to_owned());
    hbb_common::config::Config::set_option("approve-mode".to_owned(), "password".to_owned());
    hbb_common::config::Config::set_option("verification-method".to_owned(), "use-permanent-password".to_owned());
    for k in [
        "enable-audio",
        "enable-camera",
        "enable-file-transfer",
        "enable-terminal",
        "enable-tunnel",
        "enable-port-forward",
        "enable-remote-restart",
        "enable-voice-call",
        "enable-view-camera",
        "enable-rdp",
        "enable-recording",
    ] {
        hbb_common::config::Config::set_option(k.to_owned(), "N".to_owned());
    }
    if let Ok(pw) = std::env::var("SD_CORE_PASSWORD") {
        if pw.is_empty() {
            hbb_common::log::warn!("ShadowDesk remote-main: SD_CORE_PASSWORD is empty");
        } else {
            let ok = hbb_common::config::Config::set_permanent_password(&pw);
            hbb_common::log::info!("ShadowDesk remote-main: password_set={} direct_server={} port={}", ok, hbb_common::config::Config::get_option("direct-server"), port);
        }
    }
    std::thread::spawn(|| {
        start_server(true, false);
    });
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}

#[cfg(all(windows, not(feature = "flutter")))]
mod sd_uia {
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::ptr;
    use std::time::{Duration, Instant};

    type Handle = *mut c_void;
    type Bool = i32;
    type Dword = u32;

    const TOKEN_QUERY: Dword = 0x0008;
    const TOKEN_DUPLICATE: Dword = 0x0002;
    const TOKEN_ADJUST_PRIVILEGES: Dword = 0x0020;
    const TOKEN_UIA_ACCESS_CLASS: i32 = 26;
    const PROCESS_QUERY_LIMITED_INFORMATION: Dword = 0x1000;
    const PROCESS_SYNCHRONIZE: Dword = 0x00100000;
    const MAXIMUM_ALLOWED: Dword = 0x02000000;
    const CREATE_UNICODE_ENVIRONMENT: Dword = 0x00000400;
    const CREATE_NO_WINDOW: Dword = 0x08000000;
    const STARTF_USESHOWWINDOW: Dword = 0x00000001;
    const SW_HIDE: u16 = 0;
    const SE_PRIVILEGE_ENABLED: Dword = 0x00000002;
    const SECURITY_IMPERSONATION: i32 = 2;
    const TOKEN_PRIMARY: i32 = 1;
    const INFINITE: Dword = 0xFFFFFFFF;

    #[repr(C)]
    struct Luid {
        low: Dword,
        high: i32,
    }
    #[repr(C)]
    struct LuidAndAttributes {
        luid: Luid,
        attributes: Dword,
    }
    #[repr(C)]
    struct TokenPrivileges {
        count: Dword,
        privileges: [LuidAndAttributes; 1],
    }
    #[repr(C)]
    struct StartupInfoW {
        cb: Dword,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: Dword,
        dw_y: Dword,
        dw_x_size: Dword,
        dw_y_size: Dword,
        dw_x_count_chars: Dword,
        dw_y_count_chars: Dword,
        dw_fill_attribute: Dword,
        dw_flags: Dword,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: Handle,
        h_std_output: Handle,
        h_std_error: Handle,
    }
    #[repr(C)]
    struct ProcessInformation {
        h_process: Handle,
        h_thread: Handle,
        dw_process_id: Dword,
        dw_thread_id: Dword,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: Handle, access: Dword, token: *mut Handle) -> Bool;
        fn GetTokenInformation(
            token: Handle,
            class: i32,
            info: *mut c_void,
            len: Dword,
            ret_len: *mut Dword,
        ) -> Bool;
        fn SetTokenInformation(
            token: Handle,
            class: i32,
            info: *mut c_void,
            len: Dword,
        ) -> Bool;
        fn DuplicateTokenEx(
            token: Handle,
            access: Dword,
            attrs: *mut c_void,
            imp_level: i32,
            token_type: i32,
            new_token: *mut Handle,
        ) -> Bool;
        fn CreateProcessAsUserW(
            token: Handle,
            app: *const u16,
            cmd: *mut u16,
            proc_attrs: *mut c_void,
            thread_attrs: *mut c_void,
            inherit: Bool,
            flags: Dword,
            env: *mut c_void,
            cwd: *const u16,
            si: *mut StartupInfoW,
            pi: *mut ProcessInformation,
        ) -> Bool;
        fn LookupPrivilegeValueW(system: *const u16, name: *const u16, luid: *mut Luid) -> Bool;
        fn AdjustTokenPrivileges(
            token: Handle,
            disable_all: Bool,
            new_state: *mut TokenPrivileges,
            len: Dword,
            prev: *mut c_void,
            ret_len: *mut Dword,
        ) -> Bool;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn GetCurrentProcessId() -> Dword;
        fn CloseHandle(h: Handle) -> Bool;
        fn OpenProcess(access: Dword, inherit: Bool, pid: Dword) -> Handle;
        fn WaitForSingleObject(h: Handle, ms: Dword) -> Dword;
        fn GetExitCodeProcess(h: Handle, code: *mut Dword) -> Bool;
    }
    #[link(name = "user32")]
    extern "system" {
        fn SystemParametersInfoW(ui_action: Dword, ui_param: Dword, pv_param: *mut c_void, win_ini: Dword) -> Bool;
    }

    fn restore_system_cursors_now() {
        unsafe {
            SystemParametersInfoW(0x0057, 0, ptr::null_mut(), 0);
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    unsafe fn token_is_uia() -> bool {
        let mut h: Handle = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h) == 0 {
            return false;
        }
        let mut value: Dword = 0;
        let mut len: Dword = 0;
        let ok = GetTokenInformation(
            h,
            TOKEN_UIA_ACCESS_CLASS,
            &mut value as *mut _ as *mut c_void,
            4,
            &mut len,
        );
        CloseHandle(h);
        ok != 0 && value != 0
    }

    unsafe fn enable_privilege(name: &str) {
        let mut h: Handle = ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut h,
        ) == 0
        {
            return;
        }
        let wname = to_wide(name);
        let mut luid = Luid { low: 0, high: 0 };
        if LookupPrivilegeValueW(ptr::null(), wname.as_ptr(), &mut luid) != 0 {
            let mut tp = TokenPrivileges {
                count: 1,
                privileges: [LuidAndAttributes {
                    luid,
                    attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            AdjustTokenPrivileges(h, 0, &mut tp, 0, ptr::null_mut(), ptr::null_mut());
        }
        CloseHandle(h);
    }

    fn quote_arg(arg: &str) -> String {
        if !arg.is_empty() && !arg.contains(' ') && !arg.contains('\t') && !arg.contains('"') {
            return arg.to_string();
        }
        let mut out = String::from("\"");
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            if ch == '\\' {
                backslashes += 1;
            } else if ch == '"' {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            } else {
                out.push_str(&"\\".repeat(backslashes));
                out.push(ch);
                backslashes = 0;
            }
        }
        out.push_str(&"\\".repeat(backslashes * 2));
        out.push('"');
        out
    }

    fn build_cmdline(exe: &str, args: &[String]) -> String {
        let mut parts = Vec::new();
        parts.push(format!("\"{}\"", exe));
        for a in args {
            parts.push(quote_arg(a));
        }
        parts.join(" ")
    }

    fn build_env_block(supervisor_pid: Option<Dword>) -> Vec<u16> {
        let mut vars: Vec<(String, String)> = std::env::vars_os()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        if let Some(pid) = supervisor_pid {
            vars.push(("SD_UIA_SUPERVISOR_PID".to_string(), pid.to_string()));
        }
        vars.sort_by(|a, b| a.0.to_uppercase().cmp(&b.0.to_uppercase()));
        let mut block: Vec<u16> = Vec::new();
        for (k, v) in vars {
            if k.is_empty() {
                continue;
            }
            for u in format!("{}={}", k, v).encode_utf16() {
                block.push(u);
            }
            block.push(0);
        }
        block.push(0);
        block
    }

    fn env_block_bytes(block: &[u16]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(block.len() * 2);
        for u in block {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        bytes
    }

    fn read_env_block(path: &str) -> Result<Vec<u16>, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("read env {}: {}", path, e))?;
        if bytes.len() % 2 != 0 {
            return Err("env file odd length".to_string());
        }
        let mut block: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        if block.last() != Some(&0) {
            block.push(0);
        }
        if block.len() < 2 || block[block.len() - 2] != 0 {
            block.push(0);
        }
        Ok(block)
    }

    unsafe fn spawn_helper_inner(argv: &[String]) -> Result<Dword, String> {
        let target_pid: Dword = argv
            .get(2)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| "bad target pid".to_string())?;
        let args_path = argv.get(3).cloned().unwrap_or_default();
        let dir = PathBuf::from(&args_path)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        let env_path = dir.join("env.bin").to_string_lossy().into_owned();
        enable_privilege("SeDebugPrivilege");
        enable_privilege("SeTcbPrivilege");
        enable_privilege("SeAssignPrimaryTokenPrivilege");
        enable_privilege("SeIncreaseQuotaPrivilege");

        let text = std::fs::read_to_string(&args_path)
            .map_err(|e| format!("read args {}: {}", args_path, e))?;
        let mut lines = text.lines();
        let cwd = lines.next().unwrap_or("").to_string();
        let exe = lines.next().unwrap_or("").to_string();
        let exe = if exe.is_empty() {
            std::env::current_exe()
                .map_err(|e| format!("current_exe: {}", e))?
                .to_string_lossy()
                .into_owned()
        } else {
            exe
        };
        let child_args: Vec<String> = lines.map(|s| s.to_string()).collect();
        let env_block = read_env_block(&env_path)?;

        let hp = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, target_pid);
        if hp.is_null() {
            return Err(format!(
                "OpenProcess({}) err={}",
                target_pid,
                std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
            ));
        }
        let mut ht: Handle = ptr::null_mut();
        if OpenProcessToken(hp, TOKEN_QUERY | TOKEN_DUPLICATE, &mut ht) == 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            CloseHandle(hp);
            return Err(format!("OpenProcessToken err={}", e));
        }
        let mut h_new: Handle = ptr::null_mut();
        if DuplicateTokenEx(
            ht,
            MAXIMUM_ALLOWED,
            ptr::null_mut(),
            SECURITY_IMPERSONATION,
            TOKEN_PRIMARY,
            &mut h_new,
        ) == 0
        {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            CloseHandle(ht);
            CloseHandle(hp);
            return Err(format!("DuplicateTokenEx err={}", e));
        }
        let mut one: Dword = 1;
        if SetTokenInformation(
            h_new,
            TOKEN_UIA_ACCESS_CLASS,
            &mut one as *mut Dword as *mut c_void,
            4,
        ) == 0
        {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            CloseHandle(h_new);
            CloseHandle(ht);
            CloseHandle(hp);
            return Err(format!("SetTokenInformation(TokenUIAccess) err={}", e));
        }

        let mut cmdline = to_wide(&build_cmdline(&exe, &child_args));
        let cwd_wide = to_wide(&cwd);
        let desktop = to_wide("winsta0\\default");
        let mut si: StartupInfoW = std::mem::zeroed();
        si.cb = std::mem::size_of::<StartupInfoW>() as Dword;
        si.lp_desktop = desktop.as_ptr() as *mut u16;
        si.dw_flags = STARTF_USESHOWWINDOW;
        si.w_show_window = SW_HIDE;
        let mut pi: ProcessInformation = std::mem::zeroed();
        let cwd_ptr = if cwd.is_empty() {
            ptr::null()
        } else {
            cwd_wide.as_ptr()
        };
        let env_ptr = env_block.as_ptr() as *mut c_void;
        let ok = CreateProcessAsUserW(
            h_new,
            ptr::null(),
            cmdline.as_mut_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            0,
            CREATE_UNICODE_ENVIRONMENT,
            env_ptr,
            cwd_ptr,
            &mut si,
            &mut pi,
        );
        let err = if ok == 0 {
            Some(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
        } else {
            None
        };
        let child_pid = pi.dw_process_id;
        if ok != 0 {
            if !pi.h_thread.is_null() {
                CloseHandle(pi.h_thread);
            }
            if !pi.h_process.is_null() {
                CloseHandle(pi.h_process);
            }
        }
        CloseHandle(h_new);
        CloseHandle(ht);
        CloseHandle(hp);
        match err {
            Some(e) => Err(format!("CreateProcessAsUserW err={}", e)),
            None => Ok(child_pid),
        }
    }

    pub fn spawn_helper(argv: &[String]) -> std::process::ExitCode {
        let args_path = argv.get(3).cloned().unwrap_or_default();
        let res_path = PathBuf::from(&args_path)
            .parent()
            .map(|p| p.join("result.txt").to_string_lossy().into_owned())
            .unwrap_or_default();
        match unsafe { spawn_helper_inner(argv) } {
            Ok(pid) => {
                if !res_path.is_empty() {
                    let _ = std::fs::write(&res_path, format!("OK {}\n", pid));
                }
                std::process::ExitCode::SUCCESS
            }
            Err(e) => {
                if !res_path.is_empty() {
                    let _ = std::fs::write(&res_path, format!("ERR {}\n", e));
                }
                eprintln!("[sd-uia] helper failed: {}", e);
                std::process::ExitCode::from(1)
            }
        }
    }

    unsafe fn try_spawn_direct() -> Result<Dword, String> {
        enable_privilege("SeTcbPrivilege");
        enable_privilege("SeAssignPrimaryTokenPrivilege");
        enable_privilege("SeIncreaseQuotaPrivilege");
        enable_privilege("SeDebugPrivilege");
        let mut ht: Handle = ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut ht,
        ) == 0
        {
            return Err(format!(
                "OpenProcessToken self err={}",
                std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
            ));
        }
        let mut h_new: Handle = ptr::null_mut();
        if DuplicateTokenEx(
            ht,
            MAXIMUM_ALLOWED,
            ptr::null_mut(),
            SECURITY_IMPERSONATION,
            TOKEN_PRIMARY,
            &mut h_new,
        ) == 0
        {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            CloseHandle(ht);
            return Err(format!("DuplicateTokenEx self err={}", e));
        }
        let mut one: Dword = 1;
        if SetTokenInformation(
            h_new,
            TOKEN_UIA_ACCESS_CLASS,
            &mut one as *mut Dword as *mut c_void,
            4,
        ) == 0
        {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            CloseHandle(h_new);
            CloseHandle(ht);
            return Err(format!("SetTokenInformation self err={}", e));
        }
        let exe = std::env::current_exe()
            .map_err(|e| format!("current_exe: {}", e))?
            .to_string_lossy()
            .into_owned();
        let child_args: Vec<String> = std::env::args().skip(1).collect();
        let mut cmdline = to_wide(&build_cmdline(&exe, &child_args));
        let cwd = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .to_string_lossy()
            .into_owned();
        let cwd_wide = to_wide(&cwd);
        let desktop = to_wide("winsta0\\default");
        let env_block = build_env_block(Some(GetCurrentProcessId()));
        let mut si: StartupInfoW = std::mem::zeroed();
        si.cb = std::mem::size_of::<StartupInfoW>() as Dword;
        si.lp_desktop = desktop.as_ptr() as *mut u16;
        si.dw_flags = STARTF_USESHOWWINDOW;
        si.w_show_window = SW_HIDE;
        let mut pi: ProcessInformation = std::mem::zeroed();
        let ok = CreateProcessAsUserW(
            h_new,
            ptr::null(),
            cmdline.as_mut_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            0,
            CREATE_UNICODE_ENVIRONMENT,
            env_block.as_ptr() as *mut c_void,
            cwd_wide.as_ptr(),
            &mut si,
            &mut pi,
        );
        let err = if ok == 0 {
            Some(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
        } else {
            None
        };
        let child_pid = pi.dw_process_id;
        if ok != 0 {
            if !pi.h_thread.is_null() {
                CloseHandle(pi.h_thread);
            }
            if !pi.h_process.is_null() {
                CloseHandle(pi.h_process);
            }
        }
        CloseHandle(h_new);
        CloseHandle(ht);
        match err {
            Some(e) => Err(format!("CreateProcessAsUserW self err={}", e)),
            None => Ok(child_pid),
        }
    }

    fn run_schtasks(args: &[&str]) -> Result<std::process::Output, String> {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("schtasks.exe")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("schtasks {:?}: {}", args, e))
    }

    fn try_spawn_via_task() -> Result<Dword, String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("current_exe: {}", e))?
            .to_string_lossy()
            .into_owned();
        let pid = unsafe { GetCurrentProcessId() };
        let temp_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("Temp");
        let dir = temp_root.join(format!("sdu{:x}", pid));
        std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {:?}: {}", dir, e))?;
        let args_path = dir.join("args.txt");
        let env_path = dir.join("env.bin");
        let res_path = dir.join("result.txt");
        let mut args_text = String::new();
        let cwd = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .to_string_lossy()
            .into_owned();
        args_text.push_str(&cwd);
        args_text.push('\n');
        args_text.push_str(&exe);
        args_text.push('\n');
        for a in std::env::args().skip(1) {
            args_text.push_str(&a);
            args_text.push('\n');
        }
        std::fs::write(&args_path, args_text)
            .map_err(|e| format!("write args: {}", e))?;
        let env_block = build_env_block(Some(pid));
        std::fs::write(&env_path, env_block_bytes(&env_block))
            .map_err(|e| format!("write env: {}", e))?;
        let task_name = format!("SDUiaSpawn{:x}", pid);
        let task_cmd = format!(
            "\"{}\" --uia-spawn {} \"{}\"",
            exe,
            pid,
            args_path.display()
        );
        let result = (|| -> Result<Dword, String> {
            let out = run_schtasks(&[
                "/Create",
                "/F",
                "/TN",
                &task_name,
                "/SC",
                "ONCE",
                "/ST",
                "00:00",
                "/RU",
                "SYSTEM",
                "/RL",
                "HIGHEST",
                "/TR",
                &task_cmd,
            ])?;
            if !out.status.success() {
                return Err(format!(
                    "schtasks create failed: {} {}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            let out = run_schtasks(&["/Run", "/TN", &task_name])?;
            if !out.status.success() {
                return Err(format!(
                    "schtasks run failed: {} {}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(text) = std::fs::read_to_string(&res_path) {
                    let t = text.trim();
                    if let Some(pid_s) = t.strip_prefix("OK ") {
                        let p: Dword = pid_s
                            .trim()
                            .parse()
                            .map_err(|_| format!("bad child pid: {}", t))?;
                        return Ok(p);
                    }
                    if let Some(e) = t.strip_prefix("ERR ") {
                        return Err(format!("helper error: {}", e.trim()));
                    }
                }
                if Instant::now() >= deadline {
                    return Err("timeout waiting for UIA child".to_string());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })();
        let _ = run_schtasks(&["/Delete", "/TN", &task_name, "/F"]);
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    fn watch_parent_if_requested() {
        let pid_s = match std::env::var("SD_UIA_SUPERVISOR_PID") {
            Ok(v) => v,
            Err(_) => return,
        };
        let ppid: Dword = match pid_s.trim().parse() {
            Ok(p) => p,
            Err(_) => return,
        };
        std::thread::spawn(move || unsafe {
            let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, ppid);
            if h.is_null() {
                restore_system_cursors_now();
                std::process::exit(0);
            }
            WaitForSingleObject(h, INFINITE);
            CloseHandle(h);
            restore_system_cursors_now();
            std::process::exit(0);
        });
    }

    pub fn bootstrap_if_needed() -> Option<std::process::ExitCode> {
        if unsafe { token_is_uia() } {
            watch_parent_if_requested();
            return None;
        }
        let child_pid = match unsafe { try_spawn_direct() } {
            Ok(pid) => pid,
            Err(e1) => {
                eprintln!("[sd-uia] direct spawn unavailable: {}", e1);
                match try_spawn_via_task() {
                    Ok(pid) => pid,
                    Err(e2) => {
                        eprintln!("[sd-uia] SYSTEM task spawn failed: {}", e2);
                        return None;
                    }
                }
            }
        };
        eprintln!(
            "[sd-uia] launched UIAccess child pid={} (band ZBID_UIACCESS), parent supervising",
            child_pid
        );
        unsafe {
            let h = OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                child_pid,
            );
            if h.is_null() {
                eprintln!("[sd-uia] OpenProcess(child) failed");
                return Some(std::process::ExitCode::from(1));
            }
            let mut code: Dword = 0;
            WaitForSingleObject(h, INFINITE);
            GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            restore_system_cursors_now();
            eprintln!("[sd-uia] child exited code={}", code);
            Some(std::process::ExitCode::from((code & 0xff) as u8))
        }
    }
}

'''
    main_p.write_text(s, encoding="utf-8")
    print("patched src/main.rs")
else:
    print("src/main.rs already patched")

rm = root / "src" / "rendezvous_mediator.rs"
r = rm.read_text(encoding="utf-8")
anchor = "    pub async fn start_all() {\n        crate::test_nat_type();"
if "SD_DIRECT_ONLY_PATCH" not in r:
    if anchor not in r:
        raise SystemExit("rendezvous_mediator.rs anchor not found")
    repl = '''    pub async fn start_all() {
        // SD_DIRECT_ONLY_PATCH: remote-main listens direct TCP only.
        if std::env::var("SD_CORE_PORT").is_ok() {
            #[derive(Clone, Default)]
            struct SdNoopCmUi;
            impl crate::ui_cm_interface::InvokeUiCM for SdNoopCmUi {
                fn add_connection(&self, _client: &crate::ui_cm_interface::Client) {}
                fn remove_connection(&self, _id: i32, _close: bool) {}
                fn new_message(&self, _id: i32, _text: String) {}
                fn change_theme(&self, _dark: String) {}
                fn change_language(&self) {}
                fn show_elevation(&self, _show: bool) {}
                fn update_voice_call_state(&self, _client: &crate::ui_cm_interface::Client) {}
                fn file_transfer_log(&self, _action: &str, _log: &str) {}
            }
            std::thread::spawn(|| {
                let cm = crate::ui_cm_interface::ConnectionManager {
                    ui_handler: SdNoopCmUi,
                };
                crate::ui_cm_interface::start_ipc(cm);
            });
            std::thread::sleep(std::time::Duration::from_millis(800));
            hbb_common::log::info!("ShadowDesk remote-main: in-process headless CM started");
            let server = new_server();
            direct_server(server).await;
            return;
        }
        crate::test_nat_type();'''
    r = r.replace(anchor, repl, 1)
    rm.write_text(r, encoding="utf-8")
    print("patched src/rendezvous_mediator.rs")
else:
    print("rendezvous_mediator.rs already patched")
