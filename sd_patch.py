import pathlib
import sys

def must_replace(text, old, new, label):
    if old not in text:
        print(f"PATCH_ERROR: anchor not found for {label}", file=sys.stderr)
        sys.exit(1)
    return text.replace(old, new, 1)

# ---------- 1) main.rs: add headless main ----------
p = pathlib.Path("src/main.rs")
s = p.read_text(encoding="utf-8")
if "SD_HEADLESS_PATCH" not in s:
    old = "fn main() {\n"
    if old not in s:
        old = "fn main() {\r\n"
        newline = "\r\n"
    else:
        newline = "\n"
    patch = newline.join([
        "fn main() {",
        "    // SD_HEADLESS_PATCH",
        "    if std::env::var(\"SD_CORE_PORT\").is_ok() {",
        "        match std::env::args().nth(1).as_deref() {",
        "            Some(\"--server\") => return sd_headless_main(),",
        "            Some(\"--cm\") => loop { std::thread::sleep(std::time::Duration::from_secs(3600)); },",
        "            _ => {}",
        "        }",
        "    }",
    ]) + newline
    s = must_replace(s, old, patch, "main()")
    helper = r'''
#[cfg(windows)]
#[derive(Clone, Default)]
struct SdNoopCmUi;

#[cfg(windows)]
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

#[cfg(windows)]
fn sd_headless_main() -> ! {
    hbb_common::init_log(false, "remote-main-core");
    log::info!(
        "ShadowDesk remote-main: password_set={} direct_server=Y port={}",
        std::env::var("SD_CORE_PASSWORD").map(|v| !v.is_empty()).unwrap_or(false),
        std::env::var("SD_CORE_PORT").unwrap_or_default()
    );
    if std::env::var("SD_CORE_PORT").is_ok() {
        std::thread::spawn(|| {
            let cm = crate::ui_cm_interface::ConnectionManager {
                ui_handler: SdNoopCmUi,
            };
            crate::ui_cm_interface::start_ipc(cm);
        });
        std::thread::sleep(std::time::Duration::from_millis(800));
    }
    std::thread::spawn(|| {
        let _ = crate::ipc::start("");
    });
    std::thread::spawn(|| {
        let server = crate::start_server(true, false);
        let _ = server;
    });
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}
'''
    s = s + helper
    p.write_text(s, encoding="utf-8")
    print("patched main.rs")

# ---------- 2) rendezvous_mediator.rs: direct-only mode ----------
p = pathlib.Path("src/rendezvous_mediator.rs")
s = p.read_text(encoding="utf-8")
if "SD_DIRECT_ONLY_PATCH" not in s:
    old = "    pub async fn start_all() {"
    idx = s.find(old)
    if idx < 0:
        print("PATCH_ERROR: start_all not found", file=sys.stderr)
        sys.exit(1)
    brace = s.find("{", idx)
    depth = 0
    end = None
    for i in range(brace, len(s)):
        if s[i] == "{":
            depth += 1
        elif s[i] == "}":
            depth -= 1
            if depth == 0:
                end = i + 1
                break
    if end is None:
        print("PATCH_ERROR: start_all end not found", file=sys.stderr)
        sys.exit(1)
    replacement = """    pub async fn start_all() {
        // SD_DIRECT_ONLY_PATCH: headless server for ShadowDesk remote-main
        if let Ok(port_s) = std::env::var("SD_CORE_PORT") {
            let port: u32 = port_s.parse().unwrap_or(21116);
            let password = std::env::var("SD_CORE_PASSWORD").unwrap_or_default();
            let _ = std::fs::create_dir_all(hbb_common::config::Config::config_path());
            let cfg = hbb_common::config::LocalConfig::get();
            let kp = match cfg.key_pair {
                Ok(k) => k,
                Err(_) => hbb_common::config::KeyPair::new(),
            };
            let _ = hbb_common::config::Config::set_key_pair(kp);
            if !password.is_empty() {
                hbb_common::config::Config::set_permanent_password(&password);
                hbb_common::config::Config::set_option("verification-method", "use-permanent-password");
                hbb_common::config::Config::set_option("approve-mode", "password");
            }
            hbb_common::config::Config::set_option("direct-server", "Y");
            hbb_common::config::Config::set_option("direct-access-port", &port.to_string());
            log::info!("ShadowDesk remote-main: direct server mode, port={}", port);
            let server = Self::new_server();
            let _ = Self::direct_server(server, port).await;
            return;
        }
        Self::start_all_inner().await
    }

    pub async fn start_all_inner() {
"""
    s = s[:idx] + replacement + s[brace+1:end] + s[end:]
    p.write_text(s, encoding="utf-8")
    print("patched rendezvous_mediator.rs")
else:
    print("rendezvous_mediator.rs already patched")
