//! Web GUI: LAN-only management. HTTPS (default 8443, persisted
//! self-signed certificate, fingerprint on the local GUI) is the
//! primary interface since v0.3.0; the HTTP port (default 8080)
//! redirects to it. Login is a 6-digit PIN shown on the local
//! GUI, regenerated every boot and on demand. Sessions (Secure
//! cookie over TLS) + CSRF tokens + login rate limiting follow
//! the SabaOS admin design. The status page clock is real-time:
//! /api/time supplies the server epoch and the page interpolates
//! with performance.now(), re-syncing every 5 s and showing the
//! measured round-trip so precision is never faked. The web GUI
//! only reads cached snapshots, so it cannot disturb chronyd.

use crate::settings::{self, Settings};
use crate::state::{self, GpsMode};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct WebState {
    pin: Mutex<String>,
    sessions: Mutex<HashMap<String, Session>>,
    failures: Mutex<HashMap<String, (u32, Instant)>>,
    data_dir: PathBuf,
}

struct Session {
    csrf: String,
    created: Instant,
}

static WEB: Mutex<Option<std::sync::Arc<WebState>>> = Mutex::new(None);

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    } else {
        let t = state::unix_now_f64();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((t * 1e6) as u64 >> (i % 8 * 8)) as u8 ^ (i as u8 * 37);
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn new_pin() -> String {
    let n = u32::from_str_radix(&random_hex(3), 16).unwrap_or(0) % 1_000_000;
    format!("{n:06}")
}

pub fn pin() -> String {
    WEB.lock()
        .unwrap()
        .as_ref()
        .map(|w| w.pin.lock().unwrap().clone())
        .unwrap_or_else(|| "------".into())
}

pub fn regenerate_pin() -> String {
    let p = new_pin();
    if let Some(w) = WEB.lock().unwrap().as_ref() {
        *w.pin.lock().unwrap() = p.clone();
        w.sessions.lock().unwrap().clear();
    }
    state::log_line(format!("[web] PIN regenerated: {p}"));
    p
}

static LISTENING: AtomicBool = AtomicBool::new(false);

pub fn listening() -> bool {
    LISTENING.load(Ordering::Relaxed)
}

pub fn spawn(data_dir: PathBuf, http_port: u16, https_port: u16) {
    let web = std::sync::Arc::new(WebState {
        pin: Mutex::new(new_pin()),
        sessions: Mutex::new(HashMap::new()),
        failures: Mutex::new(HashMap::new()),
        data_dir,
    });
    *WEB.lock().unwrap() = Some(web.clone());
    state::log_line(format!("[web] PIN: {}", web.pin.lock().unwrap()));
    // HTTP listener: redirects to HTTPS when enabled, otherwise
    // serves the GUI directly (operator-disabled HTTPS fallback).
    {
        let web = web.clone();
        std::thread::spawn(move || serve_loop(web, http_port, false));
    }
    // HTTPS listener.
    std::thread::spawn(move || serve_loop(web, https_port, true));
}

fn serve_loop(web: std::sync::Arc<WebState>, port: u16, tls: bool) {
    crate::sys::set_thread_nice(10);
    loop {
        let s = settings::get();
        if !s.web_enabled || (tls && !s.web_https) {
            if tls {
                LISTENING.store(false, Ordering::Relaxed);
            }
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        if tls && crate::tls::server_config().is_none() {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        match TcpListener::bind(("0.0.0.0", port)) {
            Ok(listener) => {
                // Nonblocking accept so toggling web/https in
                // settings takes effect without a dummy connection.
                let _ = listener.set_nonblocking(true);
                state::log_line(format!(
                    "[web] web GUI on {}://<ip>:{port}/ (LAN only)",
                    if tls { "https" } else { "http" }
                ));
                if tls {
                    LISTENING.store(true, Ordering::Relaxed);
                }
                loop {
                    let s = settings::get();
                    if !s.web_enabled || (tls && !s.web_https) {
                        break;
                    }
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let web = web.clone();
                            std::thread::spawn(move || {
                                crate::sys::set_thread_nice(10);
                                handle_conn(stream, &web, tls);
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(100)),
                    }
                }
                if tls {
                    LISTENING.store(false, Ordering::Relaxed);
                }
            }
            Err(e) => {
                state::log_line(format!("[web] bind {port} failed: {e}; retrying"));
                std::thread::sleep(Duration::from_secs(5));
            }
        }
    }
}

fn handle_conn(stream: TcpStream, web: &WebState, tls: bool) {
    let _ = stream.set_nonblocking(false);
    let peer = stream.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    if tls {
        let Some(config) = crate::tls::server_config() else {
            return;
        };
        match rustls::ServerConnection::new(config) {
            Ok(conn) => {
                let mut boxed: Box<dyn ReadWrite> =
                    Box::new(rustls::StreamOwned::new(conn, stream));
                handle(&mut boxed, web, true, &peer);
            }
            Err(e) => eprintln!("[web] TLS setup failed: {e}"),
        }
    } else {
        let mut boxed: Box<dyn ReadWrite> = Box::new(stream);
        handle(&mut boxed, web, false, &peer);
    }
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

// ------------------------------------------------------------- HTTP core --

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
    peer: String,
}

fn read_request(stream: &mut dyn ReadWrite, peer: String) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 65536];
    let header_end;
    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length && body.len() < 64 * 1024 * 1024 {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    Some(Request {
        method,
        path,
        headers,
        body,
        peer,
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn respond(stream: &mut dyn ReadWrite, status: &str, content_type: &str, body: &str, extra: &[(&str, &str)]) {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n",
        body.len()
    );
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn redirect(stream: &mut dyn ReadWrite, location: &str, extra: &[(&str, &str)]) {
    let mut headers = vec![("Location", location)];
    headers.extend_from_slice(extra);
    respond(stream, "303 See Other", "text/html; charset=utf-8", "", &headers);
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn body_text(req: &Request) -> String {
    String::from_utf8_lossy(&req.body).into_owned()
}

fn form_get(body: &str, key: &str) -> Option<String> {
    for pair in body.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(url_decode(v));
            }
        }
    }
    None
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 2;
                } else {
                    out.push(bytes[i]);
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn session_of(req: &Request, web: &WebState) -> Option<(String, String)> {
    let cookie = req.headers.get("cookie")?;
    for part in cookie.split(';') {
        if let Some(token) = part.trim().strip_prefix("tokios_session=") {
            let sessions = web.sessions.lock().unwrap();
            if let Some(s) = sessions.get(token) {
                if s.created.elapsed() < Duration::from_secs(12 * 3600) {
                    return Some((token.to_string(), s.csrf.clone()));
                }
            }
        }
    }
    None
}

fn handle(stream: &mut dyn ReadWrite, web: &WebState, tls: bool, peer: &str) {
    let Some(req) = read_request(stream, peer.to_string()) else {
        return;
    };
    let path = req.path.split('?').next().unwrap_or("/").to_string();

    // HTTP -> HTTPS redirect (the PIN must never travel in clear).
    if !tls && settings::get().web_https {
        let host = req
            .headers
            .get("host")
            .map(|h| h.rsplit_once(':').map(|(h, _)| h.to_string()).unwrap_or_else(|| h.clone()))
            .unwrap_or_else(|| "tokios".into());
        let location = format!(
            "https://{}:{}{}",
            host,
            settings::get().https_port,
            req.path
        );
        respond(stream, "301 Moved Permanently", "text/html; charset=utf-8",
                &page("HTTPSへ移動", &format!("<p><a href=\"{location}\">{location}</a></p>")),
                &[("Location", &location)]);
        return;
    }

    if path == "/login" {
        if req.method == "POST" {
            handle_login(stream, &req, web, tls);
        } else {
            respond(stream, "200 OK", "text/html; charset=utf-8", &login_page(""), &[]);
        }
        return;
    }

    let Some((token, csrf)) = session_of(&req, web) else {
        redirect(stream, "/login", &[]);
        return;
    };

    if req.method == "POST" && path == "/update/upload" {
        handle_update_upload(stream, &req, &csrf);
        return;
    }

    if req.method == "POST" {
        // CSRF check for every state-changing request.
        if form_get(&body_text(&req), "csrf").as_deref() != Some(csrf.as_str()) {
            respond(stream, "403 Forbidden", "text/html; charset=utf-8",
                    &page("エラー", "<p>CSRFトークンが一致しません。再読み込みしてください。</p>"), &[]);
            return;
        }
        match path.as_str() {
            "/settings" => handle_settings_post(stream, &req, &csrf),
            "/action/restart-chrony" => {
                crate::chrony::request_restart();
                state::log_line("[web] chrony restart requested");
                redirect(stream, "/?msg=chrony再起動を要求しました", &[]);
            }
            "/action/reboot" => {
                respond(stream, "200 OK", "text/html; charset=utf-8",
                        &page("再起動", "<p>再起動しています…1分ほどでWeb GUIに戻れます。</p>"), &[]);
                power_action(true);
            }
            "/action/shutdown" => {
                respond(stream, "200 OK", "text/html; charset=utf-8",
                        &page("シャットダウン", "<p>シャットダウンしています。</p>"), &[]);
                power_action(false);
            }
            "/update/rollback" => match crate::update::rollback() {
                Ok(msg) => respond(stream, "200 OK", "text/html; charset=utf-8",
                    &page("ロールバック", &format!("<div class=\"card\"><p>{}</p><form method=\"post\" action=\"/action/reboot\" onsubmit=\"return confirm('再起動して前回スロットで起動しますか？')\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><button type=\"submit\">今すぐ再起動</button></form><p><a href=\"/update\">更新ページへ戻る</a></p></div>", esc(&msg))), &[]),
                Err(e) => respond(stream, "400 Bad Request", "text/html; charset=utf-8",
                    &page("エラー", &format!("<div class=\"card\"><p class=\"warn\">{}</p></div>", esc(&e))), &[]),
            },
            "/action/regen-cert" => match crate::tls::regenerate() {
                Ok(info) => {
                    state::log_line(format!("[web] certificate regenerated sha256={}", info.fingerprint));
                    redirect(stream, "/settings?msg=証明書を再生成しました", &[]);
                }
                Err(e) => respond(stream, "500 Internal Server Error", "text/html; charset=utf-8",
                    &page("エラー", &format!("<p class=\"warn\">{}</p>", esc(&e))), &[]),
            },
            "/logout" => {
                web.sessions.lock().unwrap().remove(&token);
                redirect(stream, "/login", &[("Set-Cookie", "tokios_session=; Path=/; Max-Age=0")]);
            }
            _ => respond(stream, "404 Not Found", "text/html; charset=utf-8",
                          &page("404", "<p>見つかりません。</p>"), &[]),
        }
        return;
    }

    if path == "/api/time" {
        respond(stream, "200 OK", "application/json", &api_time_json(), &[]);
        return;
    }

    let body = match path.as_str() {
        "/" => status_page(web),
        "/update" => update_page(&csrf, ""),
        "/history" => history_page(),
        "/clients" => clients_page(),
        "/settings" => settings_page(&csrf, ""),
        "/logs" => logs_page(web),
        _ => {
            respond(stream, "404 Not Found", "text/html; charset=utf-8",
                    &page("404", "<p>見つかりません。</p>"), &[]);
            return;
        }
    };
    respond(stream, "200 OK", "text/html; charset=utf-8", &body, &[]);
}

fn power_action(reboot: bool) {
    std::thread::spawn(move || {
        crate::history::flush();
        crate::sys::sync_disks();
        std::thread::sleep(Duration::from_millis(500));
        if reboot {
            crate::sys::reboot();
        } else {
            crate::sys::poweroff();
        }
    });
}

fn handle_login(stream: &mut dyn ReadWrite, req: &Request, web: &WebState, tls: bool) {
    // Rate limit: 5 failures -> 60 s lockout per source IP.
    {
        let failures = web.failures.lock().unwrap();
        if let Some((count, since)) = failures.get(&req.peer) {
            if *count >= 5 && since.elapsed() < Duration::from_secs(60) {
                respond(stream, "429 Too Many Requests", "text/html; charset=utf-8",
                        &login_page("試行回数が多すぎます。1分待ってください。"), &[]);
                return;
            }
        }
    }
    let given = form_get(&body_text(&req), "pin").unwrap_or_default();
    if given == *web.pin.lock().unwrap() {
        web.failures.lock().unwrap().remove(&req.peer);
        let token = random_hex(24);
        let csrf = random_hex(16);
        web.sessions.lock().unwrap().insert(
            token.clone(),
            Session {
                csrf,
                created: Instant::now(),
            },
        );
        state::log_line(format!("[web] login ok from {}", req.peer));
        let cookie = format!(
            "tokios_session={token}; Path=/; HttpOnly; SameSite=Strict{}",
            if tls { "; Secure" } else { "" }
        );
        redirect(stream, "/", &[("Set-Cookie", &cookie)]);
    } else {
        let mut failures = web.failures.lock().unwrap();
        let entry = failures.entry(req.peer.clone()).or_insert((0, Instant::now()));
        if entry.1.elapsed() >= Duration::from_secs(60) {
            *entry = (0, Instant::now());
        }
        entry.0 += 1;
        state::log_line(format!("[web] login failed from {}", req.peer));
        respond(stream, "401 Unauthorized", "text/html; charset=utf-8",
                &login_page("PINが違います。本体画面のPINを確認してください。"), &[]);
    }
}

fn handle_settings_post(stream: &mut dyn ReadWrite, req: &Request, csrf: &str) {
    let cur = settings::get();
    let get = |k: &str, fallback: &str| form_get(&body_text(req), k).unwrap_or_else(|| fallback.to_string());
    let split_list = |v: String| -> Vec<String> {
        v.split(|c| c == ',' || c == '\n' || c == ' ')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let new = Settings {
        hostname: get("hostname", &cur.hostname),
        upstream: split_list(get("upstream", "")),
        allow_lan: split_list(get("allow_lan", "")),
        gps_device: get("gps_device", &cur.gps_device),
        pps_offset_us: get("pps_offset_us", "0").parse().unwrap_or(f64::NAN),
        antenna_delay_ns: get("antenna_delay_ns", "0").parse().unwrap_or(f64::NAN),
        web_port: get("web_port", "8080").parse().unwrap_or(0),
        https_port: get("https_port", "8443").parse().unwrap_or(0),
        web_enabled: form_get(&body_text(req), "web_enabled").is_some(),
        web_https: form_get(&body_text(req), "web_https").is_some(),
        hwtimestamp: form_get(&body_text(req), "hwtimestamp").is_some(),
        tz_offset_min: get("tz_offset_min", "540").parse().unwrap_or(9999),
        mock_upstream: form_get(&body_text(req), "mock_upstream").is_some(),
    };
    match settings::update(new) {
        Ok(()) => {
            state::log_line("[web] settings updated; restarting chrony");
            crate::chrony::request_restart();
            redirect(stream, "/settings?msg=保存しました（chrony再起動中）", &[]);
        }
        Err(e) => {
            respond(stream, "400 Bad Request", "text/html; charset=utf-8",
                    &settings_page(csrf, &e), &[]);
        }
    }
}

// ----------------------------------------------------------------- pages --

const CSS: &str = "
body{font-family:sans-serif;background:#f4f1ea;color:#222;margin:0}
header{background:#1d3557;color:#fff;padding:10px 16px}
header b{font-size:20px} nav a{color:#cfe3ff;margin-right:14px;text-decoration:none}
main{max-width:900px;margin:16px auto;padding:0 12px}
.card{background:#fff;border:1px solid #d8d2c4;border-radius:8px;padding:14px 18px;margin-bottom:14px}
table{border-collapse:collapse;width:100%} td,th{padding:5px 8px;border-bottom:1px solid #eee;text-align:left}
.big{font-size:34px;font-weight:bold} .lock{color:#137333}.hold{color:#b06000}.unlock{color:#b3261e}
.warn{background:#fff3cd;border:1px solid #e0c36a;padding:8px 12px;border-radius:6px}
input,select{padding:6px;margin:2px 0 10px;width:100%;box-sizing:border-box}
button{background:#1d3557;color:#fff;border:0;padding:9px 18px;border-radius:6px;cursor:pointer}
label{font-weight:bold} .muted{color:#666;font-size:13px} pre{white-space:pre-wrap;font-size:12px}
";

fn page(title: &str, inner: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=\"ja\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title} - TokiOS</title><style>{CSS}</style></head><body>\
         <header><b>TokiOS（時OS）</b> v{} NTP特化OS\
         <nav><a href=\"/\">状態</a><a href=\"/history\">履歴</a><a href=\"/clients\">クライアント</a>\
         <a href=\"/settings\">設定</a><a href=\"/update\">更新</a><a href=\"/logs\">ログ</a></nav></header>\
         <main>{inner}</main></body></html>",
        state::VERSION
    )
}

fn login_page(error: &str) -> String {
    let err = if error.is_empty() {
        String::new()
    } else {
        format!("<p class=\"warn\">{}</p>", esc(error))
    };
    page(
        "ログイン",
        &format!(
            "<div class=\"card\"><h2>Web GUIログイン</h2>{err}\
             <p>本体画面に表示されている6桁PINを入力してください。</p>\
             <form method=\"post\" action=\"/login\">\
             <label>PIN<input name=\"pin\" inputmode=\"numeric\" autocomplete=\"one-time-code\" autofocus></label>\
             <button type=\"submit\">ログイン</button></form>\
             <p class=\"muted\">LAN専用です。インターネットへ公開しないでください。自己署名証明書のためブラウザ警告が出ますが、本体画面の指紋と一致すればこの機械です。</p></div>"
        ),
    )
}

fn status_page(web: &WebState) -> String {
    let shared = state::shared();
    let t = shared.tracking.lock().unwrap().clone();
    let sources = shared.sources.lock().unwrap().clone();
    let gps = shared.gps.lock().unwrap().clone();
    let lock = state::lock_state();
    let (lock_class, lock_note) = match lock {
        state::LockState::GpsLock => ("lock", "GPS+PPSに同期中（本物のStratum 1）"),
        state::LockState::UpstreamLock => ("lock", "上流NTPに同期中"),
        state::LockState::Holdover => ("hold", "同期源を喪失、ホールドオーバー中（Stratum 10で配信）"),
        state::LockState::Unlock => ("unlock", "未同期（Stratum 10で配信、正確ではありません）"),
    };
    let s = settings::get();
    let now_full = state::fmt_jst(state::unix_now(), s.tz_offset_min);
    let now = now_full.split(' ').nth(1).unwrap_or(&now_full).to_string();
    let now_date = now_full.split(' ').next().unwrap_or("").to_string();
    let now_ms = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_millis())
        .unwrap_or(0)) as i32;
    let drift_path = web.data_dir.join("chrony/drift");
    let drift_bytes = std::fs::metadata(&drift_path).map(|m| m.len()).unwrap_or(0);
    let mut src_rows = String::new();
    for src in &sources {
        src_rows.push_str(&format!(
            "<tr><td>{}{}</td><td>{}</td><td>{}</td><td>{:o}</td><td>{}</td><td>{}</td></tr>",
            esc(&src.mode),
            esc(&src.state),
            esc(&src.name),
            src.stratum,
            src.reach,
            state::fmt_offset(src.offset_s),
            state::fmt_offset(src.error_s),
        ));
    }
    if src_rows.is_empty() {
        src_rows = "<tr><td colspan=\"6\">（chrony応答待ち）</td></tr>".into();
    }
    let gps_text = match &gps.mode {
        GpsMode::None => "GPS未接続（上流NTPのみ）".to_string(),
        GpsMode::Mock => format!(
            "モックGPS（試験用） 衛星 {}/{} fix={}",
            gps.sats_used, gps.sats_visible, gps.fix_valid
        ),
        GpsMode::Real(dev) => format!(
            "{} 衛星 {}/{} fix={} PPS={}",
            esc(dev),
            gps.sats_used,
            gps.sats_visible,
            gps.fix_valid,
            if gps.pps_present { "あり" } else { "なし" }
        ),
    };
    let mock_banner = if s.mock_upstream {
        "<p class=\"warn\">試験用モック上流NTPが有効です（127.0.0.1:10124）。同期先はシミュレータであり、実時刻の保証はありません。</p>"
    } else {
        ""
    };
    page(
        "状態",
        &(format!(
            "<div class=\"card\">{mock_banner}<div class=\"big {lock_class}\" id=\"rt-lock\">{} Stratum {}</div>\
             <p id=\"lock-note\">{lock_note}</p><p class=\"big\"><span id=\"rt-clock\">{now}</span> <span id=\"rt-ms\" style=\"font-size:22px\">.{now_ms:03}</span> JST <span class=\"muted\" style=\"font-size:16px\">{now_date}</span></p>\
             <p class=\"muted\" id=\"rt-sync\">リアルタイム時計: サーバー時刻と同期中…</p>\
             <table>\
             <tr><th>項目</th><th>値</th></tr>\
             <tr><td>参照源</td><td>{} ({})</td></tr>\
             <tr><td>システムオフセット</td><td id=\"rt-offset\">{}</td></tr>\
             <tr><td>RMSオフセット</td><td>{}</td></tr>\
             <tr><td>周波数補正</td><td>{:.3} ppm</td></tr>\
             <tr><td>Root delay / dispersion</td><td>{} / {}</td></tr>\
             <tr><td>うるう秒状態</td><td>{}</td></tr>\
             <tr><td>GPS</td><td>{gps_text}</td></tr>\
             <tr><td>IPアドレス</td><td>{}</td></tr>\
             <tr><td>永続化 (/data)</td><td>{}</td></tr>\
             <tr><td>driftfile</td><td>{drift_bytes} bytes</td></tr>\
             <tr><td>履歴ポイント数</td><td>{}</td></tr>\
             <tr><td>上流NTP</td><td>{}</td></tr>\
             <tr><td>NTP自己診断 (127.0.0.1:123)</td><td>{}</td></tr>\
             </table></div>\
             <div class=\"card\"><h3>同期源（chrony sources）</h3>\
             <table><tr><th>状態</th><th>名前</th><th>Stratum</th><th>Reach</th><th>オフセット</th><th>誤差</th></tr>{src_rows}</table>\
             <p class=\"muted\">* = 選択中、+ = 合成対象、? = 到達不能、x = 偽時刻。NTP配信はUDP 123、許可LAN: {}</p></div>",
            lock.label(),
            t.stratum,
            esc(&t.ref_name),
            esc(&t.ref_id),
            state::fmt_offset(t.system_offset_s),
            state::fmt_offset(t.rms_offset_s),
            t.freq_ppm,
            state::fmt_offset(t.root_delay_s),
            state::fmt_offset(t.root_dispersion_s),
            esc(&t.leap),
            shared.ip.lock().unwrap().clone().unwrap_or_else(|| "-".into()),
            if *shared.persistence_data.lock().unwrap() { "ディスク（TOKIDATA）" } else { "RAM（再起動で消えます）" },
            crate::history::len(),
            esc(&s.upstream.join(", ")),
            match *shared.selfcheck.lock().unwrap() {
                Some((stratum, offset, delay, _)) => format!(
                    "Stratum {stratum} / オフセット {} / 遅延 {}",
                    state::fmt_offset(offset),
                    state::fmt_offset(delay)
                ),
                None => "未実施".to_string(),
            },
            esc(&s.allow_lan.join(", ")),
        ) + REALTIME_SCRIPT),
    )
}

/// Real-time clock: server epoch from /api/time, interpolated
/// with performance.now() between 5 s re-syncs. The measured
/// round-trip is displayed so the ms digits are honest about
/// network + browser scheduling error.
const REALTIME_SCRIPT: &str = r#"<script>
(function(){
  var epochMs=null, perfAt=0, tzMin=540, rttMs=null, lastSync=0;
  var clockEl=document.getElementById('rt-clock');
  var msEl=document.getElementById('rt-ms');
  var syncEl=document.getElementById('rt-sync');
  function pad(n,l){n=String(n);while(n.length<l)n='0'+n;return n;}
  function fmtOffset(us){
    var sign=us<0?'-':'+'; var a=Math.abs(us);
    if(a<1000)return sign+a.toFixed(0)+' \u00b5s';
    if(a<1000000)return sign+(a/1000).toFixed(3)+' ms';
    return sign+(a/1000000).toFixed(3)+' s';
  }
  function draw(){
    if(epochMs!==null){
      var nowMs=epochMs+(performance.now()-perfAt);
      var local=new Date(nowMs+tzMin*60000);
      clockEl.textContent=local.getUTCFullYear()+'-'+pad(local.getUTCMonth()+1,2)+'-'+pad(local.getUTCDate(),2)+' '+
        pad(local.getUTCHours(),2)+':'+pad(local.getUTCMinutes(),2)+':'+pad(local.getUTCSeconds(),2);
      msEl.textContent='.'+pad(local.getUTCMilliseconds(),3);
      var age=((performance.now()-lastSync)/1000).toFixed(1);
      syncEl.textContent='リアルタイム時計: サーバー時刻を5秒ごとに再同期（往復 '+
        (rttMs===null?'計測中':rttMs.toFixed(1)+' ms')+'、最終同期 '+age+' 秒前。表示誤差は往復時間の半分程度＋ブラウザ描画分）';
    }
    requestAnimationFrame(draw);
  }
  function sync(){
    var t0=performance.now();
    fetch('/api/time',{cache:'no-store'}).then(function(r){return r.json();}).then(function(j){
      var t1=performance.now();
      rttMs=t1-t0;
      // Server epoch was stamped mid-flight; assume symmetric delay.
      epochMs=j.epoch_ms+rttMs/2;
      perfAt=t1; lastSync=t1; tzMin=j.tz_offset_min;
      var lock=document.getElementById('rt-lock');
      if(lock)lock.textContent=j.lock+' Stratum '+j.stratum;
      var off=document.getElementById('rt-offset');
      if(off)off.textContent=fmtOffset(j.offset_us);
    }).catch(function(){});
  }
  sync(); setInterval(sync,5000); requestAnimationFrame(draw);
})();
</script>"#;

fn api_time_json() -> String {
    let shared = state::shared();
    let t = shared.tracking.lock().unwrap().clone();
    let s = settings::get();
    let lock = state::lock_state();
    format!(
        "{{\"epoch_ms\":{:.3},\"tz_offset_min\":{},\"lock\":\"{}\",\"stratum\":{},\"offset_us\":{:.1},\"rms_us\":{:.1},\"freq_ppm\":{:.3},\"version\":\"{}\",\"slot\":\"{}\"}}",
        state::unix_now_f64() * 1000.0,
        s.tz_offset_min,
        lock.label(),
        t.stratum,
        t.system_offset_s * 1e6,
        t.rms_offset_s * 1e6,
        t.freq_ppm,
        state::VERSION,
        crate::update::booted_slot(),
    )
}

fn update_page(csrf: &str, msg: &str) -> String {
    let st = crate::update::refresh_status();
    let msg_html = if msg.is_empty() {
        String::new()
    } else {
        format!("<p class=\"warn\">{}</p>", esc(msg))
    };
    let slot_label = |slot: &str, ver: &str| {
        if ver.is_empty() {
            format!("スロット{}（空）", slot.to_ascii_uppercase())
        } else {
            format!("スロット{} v{}", slot.to_ascii_uppercase(), esc(ver))
        }
    };
    page(
        "OS更新",
        &format!(
            "<div class=\"card\"><h3>OS更新（A/Bスロット）</h3>{msg_html}\
             <table>\
             <tr><td>現在のバージョン</td><td>v{}（スロット{}で起動中）</td></tr>\
             <tr><td>スロットA</td><td>{}</td></tr>\
             <tr><td>スロットB</td><td>{}</td></tr>\
             <tr><td>確定スロット</td><td>{}</td></tr>\
             <tr><td>前回スロット</td><td>{}</td></tr>\
             <tr><td>保留中</td><td>{}</td></tr>\
             <tr><td>最終結果</td><td>{}</td></tr>\
             </table>\
             <p class=\"muted\">更新は反対側スロットへ書き込まれ、再起動後にWeb GUIが上がれば確定します。起動に失敗し続けると自動で前回スロットへ戻ります。設定・履歴・driftfile・証明書は/dataにあり、更新・ロールバックでも変わりません。A/B更新はv0.3.0以降で使えます。</p></div>\
             <div class=\"card\"><h3>更新パッケージを適用</h3>\
             <form method=\"post\" action=\"/update/upload\" enctype=\"multipart/form-data\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <label>tokios-vX.Y.Z-update.zip<input type=\"file\" name=\"package\" accept=\".zip\" required></label>\
             <label><input type=\"checkbox\" name=\"force\" value=\"1\" style=\"width:auto\"> ダウングレードを許可（強制）</label><br><br>\
             <button type=\"submit\">アップロードして適用</button></form></div>\
             <div class=\"card\"><h3>ロールバック</h3>\
             <form method=\"post\" action=\"/update/rollback\" onsubmit=\"return confirm('前回スロットへ戻しますか？再起動が必要です')\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <button type=\"submit\">前回スロットへ戻す</button></form></div>",
            state::VERSION,
            if st.booted_slot.is_empty() { "?".into() } else { st.booted_slot.to_ascii_uppercase() },
            slot_label("a", &st.version_a),
            slot_label("b", &st.version_b),
            if st.current_slot.is_empty() { "-".into() } else { st.current_slot.to_ascii_uppercase() },
            if st.previous_slot.is_empty() { "-".into() } else { st.previous_slot.to_ascii_uppercase() },
            if st.pending_slot.is_empty() { "なし".into() } else { st.pending_slot.to_ascii_uppercase() },
            esc(&st.last_result),
        ),
    )
}

/// Minimal multipart/form-data parser for the update upload:
/// returns (field name, filename, data) per part.
fn parse_multipart(body: &[u8], content_type: &str) -> Result<Vec<(String, String, Vec<u8>)>, String> {
    let boundary = content_type
        .split("boundary=")
        .nth(1)
        .map(|b| b.trim().trim_matches('"').to_string())
        .ok_or("multipartのboundaryがありません")?;
    let delim = format!("--{boundary}").into_bytes();
    let mut parts = Vec::new();
    let mut pos = 0usize;
    loop {
        // Find next delimiter.
        let Some(start) = find_bytes(&body[pos..], &delim).map(|i| pos + i + delim.len()) else {
            break;
        };
        if body[start..].starts_with(b"--") {
            break;
        }
        let head_start = if body[start..].starts_with(b"\r\n") { start + 2 } else { start };
        let Some(head_end) = find_bytes(&body[head_start..], b"\r\n\r\n").map(|i| head_start + i) else {
            return Err("multipartのヘッダが壊れています".into());
        };
        let head = String::from_utf8_lossy(&body[head_start..head_end]).into_owned();
        let data_start = head_end + 4;
        let Some(data_end) = find_bytes(&body[data_start..], &delim).map(|i| data_start + i) else {
            return Err("multipartの終端がありません".into());
        };
        // Data ends with CRLF before the delimiter.
        let data_end = if data_end >= 2 && &body[data_end - 2..data_end] == b"\r\n" {
            data_end - 2
        } else {
            data_end
        };
        let mut name = String::new();
        let mut filename = String::new();
        for token in head.split(';') {
            let token = token.trim();
            if let Some(v) = token.strip_prefix("name=") {
                name = v.trim_matches('"').to_string();
            } else if let Some(v) = token.strip_prefix("filename=") {
                filename = v.trim_matches('"').to_string();
            }
        }
        parts.push((name, filename, body[data_start..data_end].to_vec()));
        pos = data_end;
    }
    if parts.is_empty() {
        return Err("multipartのパーツがありません".into());
    }
    Ok(parts)
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    // First-byte scan first: a naive windows() memcmp over a 26 MiB
    // update package is far too slow on the nice'd web thread.
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let mut i = 0usize;
    while i + needle.len() <= hay.len() {
        match hay[i..].iter().position(|&b| b == needle[0]) {
            Some(off) => {
                i += off;
                if i + needle.len() > hay.len() {
                    return None;
                }
                if &hay[i..i + needle.len()] == needle {
                    return Some(i);
                }
                i += 1;
            }
            None => return None,
        }
    }
    None
}

fn handle_update_upload(stream: &mut dyn ReadWrite, req: &Request, csrf: &str) {
    let content_type = req.headers.get("content-type").cloned().unwrap_or_default();
    let result = (|| -> Result<String, String> {
        let parts = parse_multipart(&req.body, &content_type)?;
        let field = |name: &str| {
            parts
                .iter()
                .find(|(n, _, _)| n == name)
                .map(|(_, _, d)| String::from_utf8_lossy(d).into_owned())
        };
        if field("csrf").as_deref() != Some(csrf) {
            return Err("CSRFトークンが一致しません。再読み込みしてください。".into());
        }
        let force = field("force").is_some();
        let pkg_bytes = parts
            .iter()
            .find(|(n, _, _)| n == "package")
            .map(|(_, _, d)| d.clone())
            .ok_or("更新パッケージのファイルがありません")?;
        if pkg_bytes.is_empty() {
            return Err("更新パッケージが空です".into());
        }
        let pkg = crate::update::parse_package(&pkg_bytes, force)?;
        crate::update::apply_package(&pkg)
    })();
    match result {
        Ok(msg) => respond(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            &page(
                "更新を適用しました",
                &format!(
                    "<div class=\"card\"><p>{}</p>\
                     <form method=\"post\" action=\"/action/reboot\" onsubmit=\"return confirm('再起動して新しいスロットで起動しますか？')\">\
                     <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
                     <button type=\"submit\">今すぐ再起動</button></form>\
                     <p><a href=\"/update\">更新ページへ戻る</a></p></div>",
                    esc(&msg)
                ),
            ),
            &[],
        ),
        Err(e) => respond(
            stream,
            "400 Bad Request",
            "text/html; charset=utf-8",
            &update_page(csrf, &e),
            &[],
        ),
    }
}

fn history_page() -> String {
    let points = crate::history::snapshot();
    let svg = svg_graph(&points);
    page(
        "履歴",
        &format!(
            "<div class=\"card\"><h3>オフセット履歴（{}ポイント、10秒間隔）</h3>{svg}\
             <p class=\"muted\">縦軸は自動スケール。青=システムオフセット。履歴は/data/history.csvに保存され再起動後も残ります。</p></div>",
            points.len()
        ),
    )
}

fn svg_graph(points: &[crate::history::Point]) -> String {
    if points.len() < 2 {
        return "<p>履歴がまだありません（10秒ごとに記録されます）。</p>".into();
    }
    let (w, h) = (840.0, 260.0);
    let max_abs = points
        .iter()
        .map(|p| p.offset_s.abs())
        .fold(1e-6f64, f64::max)
        * 1.2;
    let t0 = points.first().unwrap().unix as f64;
    let t1 = points.last().unwrap().unix as f64;
    let span = (t1 - t0).max(1.0);
    let mut poly = String::new();
    for p in points {
        let x = (p.unix as f64 - t0) / span * w;
        let y = h / 2.0 - p.offset_s / max_abs * (h / 2.0 - 8.0);
        poly.push_str(&format!("{x:.1},{y:.1} "));
    }
    format!(
        "<svg viewBox=\"0 0 {w} {h}\" width=\"100%\" style=\"background:#fff;border:1px solid #ddd\">\
         <line x1=\"0\" y1=\"{}\" x2=\"{w}\" y2=\"{}\" stroke=\"#999\"/>\
         <polyline fill=\"none\" stroke=\"#1d6fb8\" stroke-width=\"1.5\" points=\"{poly}\"/>\
         <text x=\"6\" y=\"16\" font-size=\"13\">+{}</text>\
         <text x=\"6\" y=\"{}\" font-size=\"13\">-{}</text></svg>",
        h / 2.0,
        h / 2.0,
        state::fmt_offset(max_abs),
        h - 6.0,
        state::fmt_offset(max_abs),
    )
}

fn clients_page() -> String {
    let clients = state::shared().clients.lock().unwrap().clone();
    let mut rows = String::new();
    for c in &clients {
        rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}秒前</td></tr>",
            esc(&c.ip),
            c.requests,
            c.drops,
            c.last_s
        ));
    }
    if rows.is_empty() {
        rows = "<tr><td colspan=\"4\">まだクライアントがいません。LAN内のPCのNTPサーバーにこのIPを指定してください。</td></tr>".into();
    }
    page(
        "クライアント",
        &format!(
            "<div class=\"card\"><h3>NTPクライアント</h3>\
             <table><tr><th>IP</th><th>リクエスト</th><th>ドロップ</th><th>最終</th></tr>{rows}</table></div>"
        ),
    )
}

fn settings_page(csrf: &str, error: &str) -> String {
    let s = settings::get();
    let err = if error.is_empty() {
        String::new()
    } else {
        format!("<p class=\"warn\">{}</p>", esc(error))
    };
    page(
        "設定",
        &format!(
            "<div class=\"card\"><h3>設定</h3>{err}\
             <form method=\"post\" action=\"/settings\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <label>ホスト名<input name=\"hostname\" value=\"{}\"></label>\
             <label>上流NTPサーバー（カンマ区切り、host:port可）<input name=\"upstream\" value=\"{}\"></label>\
             <label>許可LAN（CIDR、カンマ区切り）<input name=\"allow_lan\" value=\"{}\"></label>\
             <label>GPSデバイス（auto / none / mock / /dev/ttyUSB0）<input name=\"gps_device\" value=\"{}\"></label>\
             <label>PPSオフセット校正 µs（負値可）<input name=\"pps_offset_us\" value=\"{}\"></label>\
             <label>アンテナケーブル遅延 ns（同軸約5ns/m）<input name=\"antenna_delay_ns\" value=\"{}\"></label>\
             <label>Web GUI HTTPポート（HTTPSへリダイレクト）<input name=\"web_port\" value=\"{}\"></label>\
             <label>Web GUI HTTPSポート<input name=\"https_port\" value=\"{}\"></label>\
             <label>表示タイムゾーン UTC+分（JST=540）<input name=\"tz_offset_min\" value=\"{}\"></label>\
             <label><input type=\"checkbox\" name=\"web_enabled\" value=\"1\" {} style=\"width:auto\"> Web GUI有効</label><br>\
             <label><input type=\"checkbox\" name=\"web_https\" value=\"1\" {} style=\"width:auto\"> HTTPS有効（HTTPはリダイレクト）</label><br>\
             <label><input type=\"checkbox\" name=\"hwtimestamp\" value=\"1\" {} style=\"width:auto\"> NICハードウェアタイムスタンプ</label><br>\
             <label><input type=\"checkbox\" name=\"mock_upstream\" value=\"1\" {} style=\"width:auto\"> 試験用モック上流NTP (127.0.0.1:10124、Stratum 1シミュレータ)</label><br><br>\
             <button type=\"submit\">保存してchrony再起動</button></form></div>\
             <div class=\"card\"><h3>HTTPS証明書（自己署名）</h3>\
             <p>SHA-256指紋:<br><code style=\"word-break:break-all\">{}</code></p>\
             <p class=\"muted\">ブラウザ警告の指紋と一致すればこの機械です。証明書は/dataに保存され、A/B更新・ロールバックでも変わりません。</p>\
             <form method=\"post\" action=\"/action/regen-cert\" onsubmit=\"return confirm('証明書を再生成しますか？指紋が変わります')\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><button>証明書を再生成</button></form></div>\
             <div class=\"card\"><h3>操作</h3>\
             <form method=\"post\" action=\"/action/restart-chrony\" style=\"display:inline\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><button>chrony再起動</button></form> \
             <form method=\"post\" action=\"/action/reboot\" style=\"display:inline\" onsubmit=\"return confirm('再起動しますか？')\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><button>OS再起動</button></form> \
             <form method=\"post\" action=\"/action/shutdown\" style=\"display:inline\" onsubmit=\"return confirm('シャットダウンしますか？')\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><button>シャットダウン</button></form> \
             <form method=\"post\" action=\"/logout\" style=\"display:inline\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><button>ログアウト</button></form></div>",
            esc(&s.hostname),
            esc(&s.upstream.join(",")),
            esc(&s.allow_lan.join(",")),
            esc(&s.gps_device),
            s.pps_offset_us,
            s.antenna_delay_ns,
            s.web_port,
            s.https_port,
            s.tz_offset_min,
            if s.web_enabled { "checked" } else { "" },
            if s.web_https { "checked" } else { "" },
            if s.hwtimestamp { "checked" } else { "" },
            if s.mock_upstream { "checked" } else { "" },
            esc(&crate::tls::fingerprint()),
        ),
    )
}

fn logs_page(web: &WebState) -> String {
    let log = state::shared().log.lock().unwrap().join("\n");
    let conf = crate::chrony::read_tail(&web.data_dir.join("chrony/chrony.conf"), 4096);
    page(
        "ログ",
        &format!(
            "<div class=\"card\"><h3>OSログ</h3><pre>{}</pre></div>\
             <div class=\"card\"><h3>生成されたchrony.conf</h3><pre>{}</pre></div>",
            esc(&log),
            esc(&conf)
        ),
    )
}
