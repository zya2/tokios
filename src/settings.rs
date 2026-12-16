//! Persistent settings (/data/settings.conf, key=value).
//!
//! The web GUI edits these; chrony.conf is regenerated from them on
//! every change. Validation lives here so a bad value can never
//! produce a chrony config that fails to start.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub hostname: String,
    /// Upstream NTP servers, "host" or "host:port" entries.
    pub upstream: Vec<String>,
    /// Networks allowed to query this NTP server (CIDR).
    pub allow_lan: Vec<String>,
    /// auto | none | mock | /dev/ttyUSB0 etc.
    pub gps_device: String,
    /// PPS calibration offset in microseconds (may be negative).
    pub pps_offset_us: f64,
    /// Antenna cable delay in nanoseconds (~5 ns per metre of coax).
    pub antenna_delay_ns: f64,
    pub web_port: u16,
    /// HTTPS port for the web GUI (v0.3.0). The HTTP web_port
    /// redirects here when web_https is on.
    pub https_port: u16,
    pub web_enabled: bool,
    pub web_https: bool,
    pub hwtimestamp: bool,
    /// Display timezone offset from UTC in minutes (JST = 540).
    pub tz_offset_min: i32,
    /// Test-only mock NTP upstream on 127.0.0.1:10124 (stratum 1
    /// simulator). Default off; clearly labelled wherever shown.
    pub mock_upstream: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            hostname: "tokios".into(),
            upstream: vec!["ntp.nict.jp".into(), "pool.ntp.org".into()],
            allow_lan: vec![
                "192.168.0.0/16".into(),
                "10.0.0.0/8".into(),
                "172.16.0.0/12".into(),
                "127.0.0.1/32".into(),
            ],
            gps_device: "auto".into(),
            pps_offset_us: 0.0,
            antenna_delay_ns: 0.0,
            web_port: 8080,
            https_port: 8443,
            web_enabled: true,
            web_https: true,
            hwtimestamp: true,
            tz_offset_min: 540,
            mock_upstream: false,
        }
    }
}

static CURRENT: Mutex<Option<(Settings, PathBuf)>> = Mutex::new(None);

pub fn load(data_dir: &Path) -> Settings {
    let path = data_dir.join("settings.conf");
    let mut s = Settings::default();
    if let Ok(text) = std::fs::read_to_string(&path) {
        s = parse(&text);
        println!("[settings] loaded {}", path.display());
    } else {
        println!("[settings] no settings.conf; using defaults");
        let _ = save_to(&path, &s);
    }
    *CURRENT.lock().unwrap() = Some((s.clone(), path));
    s
}

/// Directory holding settings.conf (the persistent /data). The GUI
/// stores its window layout next to it.
pub fn data_dir() -> PathBuf {
    CURRENT
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|(_, p)| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("/data"))
}

pub fn get() -> Settings {
    CURRENT
        .lock()
        .unwrap()
        .as_ref()
        .map(|(s, _)| s.clone())
        .unwrap_or_default()
}

pub fn update(s: Settings) -> Result<(), String> {
    validate(&s)?;
    let mut guard = CURRENT.lock().unwrap();
    let path = guard
        .as_ref()
        .map(|(_, p)| p.clone())
        .unwrap_or_else(|| PathBuf::from("/data/settings.conf"));
    save_to(&path, &s).map_err(|e| format!("settings.conf 書き込み失敗: {e}"))?;
    *guard = Some((s, path));
    Ok(())
}

fn save_to(path: &Path, s: &Settings) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("conf.tmp");
    std::fs::write(&tmp, render(s))?;
    std::fs::rename(&tmp, path)?;
    crate::sys::sync_disks();
    Ok(())
}

pub fn render(s: &Settings) -> String {
    format!(
        "# TokiOS settings (edited by the web GUI; key=value)\n\
         hostname={}\n\
         upstream={}\n\
         allow_lan={}\n\
         gps_device={}\n\
         pps_offset_us={}\n\
         antenna_delay_ns={}\n\
         web_port={}\n\
         https_port={}\n\
         web_enabled={}\n\
         web_https={}\n\
         hwtimestamp={}\n\
         tz_offset_min={}\n\
         mock_upstream={}\n",
        s.hostname,
        s.upstream.join(","),
        s.allow_lan.join(","),
        s.gps_device,
        s.pps_offset_us,
        s.antenna_delay_ns,
        s.web_port,
        s.https_port,
        if s.web_enabled { 1 } else { 0 },
        if s.web_https { 1 } else { 0 },
        if s.hwtimestamp { 1 } else { 0 },
        s.tz_offset_min,
        if s.mock_upstream { 1 } else { 0 },
    )
}

pub fn parse(text: &str) -> Settings {
    let mut s = Settings::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "hostname" => s.hostname = value.to_string(),
            "upstream" => {
                s.upstream = value
                    .split(',')
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .collect()
            }
            "allow_lan" => {
                s.allow_lan = value
                    .split(',')
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .collect()
            }
            "gps_device" => s.gps_device = value.to_string(),
            "pps_offset_us" => s.pps_offset_us = value.parse().unwrap_or(0.0),
            "antenna_delay_ns" => s.antenna_delay_ns = value.parse().unwrap_or(0.0),
            "web_port" => s.web_port = value.parse().unwrap_or(8080),
            "https_port" => s.https_port = value.parse().unwrap_or(8443),
            "web_enabled" => s.web_enabled = value != "0",
            "web_https" => s.web_https = value != "0",
            "hwtimestamp" => s.hwtimestamp = value != "0",
            "tz_offset_min" => s.tz_offset_min = value.parse().unwrap_or(540),
            "mock_upstream" => s.mock_upstream = value != "0",
            _ => {}
        }
    }
    if validate(&s).is_err() {
        eprintln!("[settings] stored settings invalid; falling back to defaults");
        return Settings::default();
    }
    s
}

fn valid_hostname(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 63
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        && !h.starts_with(['-', '.'])
        && !h.ends_with(['-', '.'])
}

/// One upstream entry: hostname/IPv4 with optional :port.
pub fn valid_upstream(entry: &str) -> bool {
    let (host, port) = match entry.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => {
            (h, p.parse::<u32>().ok())
        }
        _ => (entry, None),
    };
    if let Some(p) = port {
        if !(1..=65535).contains(&p) {
            return false;
        }
    }
    valid_hostname(host)
}

pub fn valid_cidr(entry: &str) -> bool {
    let Some((addr, prefix)) = entry.split_once('/') else {
        return false;
    };
    let Ok(prefix) = prefix.parse::<u32>() else {
        return false;
    };
    if prefix > 32 {
        return false;
    }
    let parts: Vec<&str> = addr.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|p| p.parse::<u32>().map(|v| v <= 255).unwrap_or(false))
}

pub fn validate(s: &Settings) -> Result<(), String> {
    if !valid_hostname(&s.hostname) {
        return Err("ホスト名が不正です".into());
    }
    if s.upstream.is_empty() || s.upstream.len() > 8 {
        return Err("上流NTPサーバーは1〜8件で指定してください".into());
    }
    for u in &s.upstream {
        if !valid_upstream(u) {
            return Err(format!("上流NTPサーバー '{u}' が不正です"));
        }
    }
    if s.allow_lan.is_empty() || s.allow_lan.len() > 16 {
        return Err("許可LANは1〜16件で指定してください".into());
    }
    for a in &s.allow_lan {
        if !valid_cidr(a) {
            return Err(format!("許可LAN '{a}' はCIDR形式（例 192.168.0.0/16）で指定してください"));
        }
    }
    let gps_ok = s.gps_device == "auto"
        || s.gps_device == "none"
        || s.gps_device == "mock"
        || (s.gps_device.starts_with("/dev/tty")
            && s.gps_device[8..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric()));
    if !gps_ok {
        return Err("GPSデバイスは auto / none / mock / /dev/ttyUSB0 形式で指定してください".into());
    }
    if !s.pps_offset_us.is_finite() || s.pps_offset_us.abs() > 1_000_000.0 {
        return Err("PPSオフセットは ±1000000 µs 以内です".into());
    }
    if !s.antenna_delay_ns.is_finite() || !(0.0..=1_000_000.0).contains(&s.antenna_delay_ns) {
        return Err("アンテナ遅延は 0〜1000000 ns です".into());
    }
    if s.web_port < 1024 || s.https_port < 1024 {
        return Err("Web GUIポートは1024以上です".into());
    }
    if s.web_port == s.https_port {
        return Err("HTTPポートとHTTPSポートは別にしてください".into());
    }
    if !(-720..=840).contains(&s.tz_offset_min) {
        return Err("タイムゾーンオフセットが範囲外です".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let s = Settings::default();
        assert_eq!(parse(&render(&s)), s);
    }

    #[test]
    fn upstream_validation() {
        assert!(valid_upstream("ntp.nict.jp"));
        assert!(valid_upstream("10.0.2.2:10123"));
        assert!(!valid_upstream("bad host!"));
        assert!(!valid_upstream("host:99999"));
        assert!(!valid_upstream(""));
    }

    #[test]
    fn cidr_validation() {
        assert!(valid_cidr("192.168.0.0/16"));
        assert!(valid_cidr("127.0.0.1/32"));
        assert!(!valid_cidr("192.168.0.0"));
        assert!(!valid_cidr("999.0.0.0/8"));
        assert!(!valid_cidr("10.0.0.0/33"));
    }

    #[test]
    fn invalid_stored_settings_fall_back() {
        let s = parse("upstream=bad host!\n");
        assert_eq!(s, Settings::default());
    }
}
