#!/usr/bin/env python3
import pathlib

root = pathlib.Path(__file__).resolve().parent

main_p = root / "src" / "main.rs"
s = main_p.read_text(encoding="utf-8")
if "SD_HEADLESS_PATCH" not in s:
    old = "fn main() -> std::process::ExitCode {\n"
    if old not in s:
        raise SystemExit("main.rs anchor not found")
    ins = '''    #[cfg(windows)]
    if std::env::var("SD_CORE_PORT").is_ok() {
        match std::env::args().nth(1).as_deref() {
            Some("--server") => return sd_headless_main(), // SD_HEADLESS_PATCH
            Some("--cm") => loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            },
            _ => {}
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
