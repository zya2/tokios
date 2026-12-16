//! Shared state snapshots. chronyd is the only time authority; the
//! GUI and web GUI only read these 1 Hz cached snapshots.

use std::sync::{Mutex, OnceLock};

pub const VERSION: &str = "0.3.0";

#[derive(Debug, Clone, Default)]
pub struct Tracking {
    pub ok: bool,
    pub ref_id: String,
    pub ref_name: String,
    pub stratum: u32,
    pub system_offset_s: f64,
    pub last_offset_s: f64,
    pub rms_offset_s: f64,
    pub freq_ppm: f64,
    pub skew_ppm: f64,
    pub root_delay_s: f64,
    pub root_dispersion_s: f64,
    pub update_interval_s: f64,
    pub leap: String,
}

impl Tracking {
    pub fn synced(&self) -> bool {
        // 7F7F0101 = 127.127.1.1, chrony's local-clock refid: serving
        // holdover time at local stratum is NOT synchronisation.
        self.ok
            && self.stratum > 0
            && self.stratum < 16
            && self.leap != "Not synchronised"
            && self.ref_id != "7F7F0101"
    }
}

#[derive(Debug, Clone, Default)]
pub struct Source {
    pub mode: String,  // ^ server, = peer, # refclock
    pub state: String, // * selected, + combined, - not combined, ? unreachable, x falseticker
    pub name: String,
    pub stratum: u32,
    pub poll: i32,
    pub reach: u32,
    pub last_rx_s: i64,
    pub offset_s: f64,
    pub error_s: f64,
}

#[derive(Debug, Clone, Default)]
pub struct Client {
    pub ip: String,
    pub requests: u64,
    pub drops: u64,
    pub last_s: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GpsMode {
    None,
    Mock,
    Real(String), // device path
}

/// One satellite for the sky plot (from gpsd SKY, or mock data
/// clearly labelled as such in the GUI).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sat {
    pub prn: u32,
    pub az_deg: f64, // azimuth 0..360 (0 = north)
    pub el_deg: f64, // elevation 0..90
    pub snr: f64,    // dB-Hz, 0 = not tracked
    pub used: bool,
}

#[derive(Debug, Clone)]
pub struct GpsState {
    pub mode: GpsMode,
    pub fix_valid: bool,
    pub sats_used: u32,
    pub sats_visible: u32,
    pub hdop: Option<f64>,
    pub lat_deg: Option<f64>,
    pub lon_deg: Option<f64>,
    pub pps_present: bool,
    pub detail: String,
    pub sats: Vec<Sat>,
}

impl Default for GpsState {
    fn default() -> Self {
        GpsState {
            mode: GpsMode::None,
            fix_valid: false,
            sats_used: 0,
            sats_visible: 0,
            hdop: None,
            lat_deg: None,
            lon_deg: None,
            pps_present: false,
            detail: "GPS未接続".into(),
            sats: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LockState {
    /// Synchronised to GPS+PPS: genuine Stratum 1.
    GpsLock,
    /// Synchronised to an upstream NTP server.
    UpstreamLock,
    /// Was synchronised, source lost; serving holdover time.
    Holdover,
    /// Never synchronised yet.
    Unlock,
}

impl LockState {
    pub fn label(&self) -> &'static str {
        match self {
            LockState::GpsLock => "GPS LOCK",
            LockState::UpstreamLock => "LOCK",
            LockState::Holdover => "HOLDOVER",
            LockState::Unlock => "UNLOCK",
        }
    }
}

pub struct Shared {
    pub tracking: Mutex<Tracking>,
    pub sources: Mutex<Vec<Source>>,
    pub clients: Mutex<Vec<Client>>,
    pub gps: Mutex<GpsState>,
    pub ip: Mutex<Option<String>>,
    pub iface: Mutex<Option<String>>,
    pub persistence_data: Mutex<bool>,
    pub chrony_running: Mutex<bool>,
    pub ever_synced: Mutex<bool>,
    pub last_sync_unix: Mutex<i64>,
    pub boot_unix: i64,
    /// NTP self-check: SNTP query to 127.0.0.1:123 from inside the
    /// OS (stratum, offset_s, delay_s, unix). Proves serving works.
    pub selfcheck: Mutex<Option<(u32, f64, f64, i64)>>,
    pub log: Mutex<Vec<String>>,
}

pub fn shared() -> &'static Shared {
    static SHARED: OnceLock<Shared> = OnceLock::new();
    SHARED.get_or_init(|| Shared {
        tracking: Mutex::new(Tracking::default()),
        sources: Mutex::new(Vec::new()),
        clients: Mutex::new(Vec::new()),
        gps: Mutex::new(GpsState::default()),
        ip: Mutex::new(None),
        iface: Mutex::new(None),
        persistence_data: Mutex::new(false),
        chrony_running: Mutex::new(false),
        ever_synced: Mutex::new(false),
        last_sync_unix: Mutex::new(0),
        boot_unix: unix_now(),
        selfcheck: Mutex::new(None),
        log: Mutex::new(Vec::new()),
    })
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn unix_now_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn log_line(msg: impl Into<String>) {
    let msg = msg.into();
    println!("{msg}");
    let mut log = shared().log.lock().unwrap();
    log.push(format!("[{}] {}", fmt_jst(unix_now(), 540), msg));
    if log.len() > 300 {
        let excess = log.len() - 300;
        log.drain(0..excess);
    }
}

/// Genuine Stratum 1 requires the PPS refclock itself to be the
/// selected source. The NMEA/SHM refclock (name "GPS") is noselect
/// in the generated chrony config (second numbering only), so a
/// selected "GPS" source must never read as GPS LOCK either.
pub fn is_gps_lock(sources: &[Source], mode: &GpsMode, stratum: u32) -> bool {
    stratum == 1
        && matches!(mode, GpsMode::Real(_))
        && sources.iter().any(|s| s.state == "*" && s.name == "PPS")
}

pub fn lock_state() -> LockState {
    let shared = shared();
    let tracking = shared.tracking.lock().unwrap().clone();
    if tracking.synced() {
        let sources = shared.sources.lock().unwrap();
        let gps = shared.gps.lock().unwrap();
        if is_gps_lock(&sources, &gps.mode, tracking.stratum) {
            return LockState::GpsLock;
        }
        return LockState::UpstreamLock;
    }
    if *shared.ever_synced.lock().unwrap() {
        LockState::Holdover
    } else {
        LockState::Unlock
    }
}

/// Format a Unix time in the display timezone: "2026-12-16 10:40:03".
pub fn fmt_jst(unix: i64, tz_offset_min: i32) -> String {
    let local = unix + tz_offset_min as i64 * 60;
    let days = local.div_euclid(86400);
    let sod = local.rem_euclid(86400);
    let (y, m, d) = crate::nmea::civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// Human offset: "+123 µs" / "-1.23 ms" / "+0.45 s".
pub fn fmt_offset(seconds: f64) -> String {
    let sign = if seconds < 0.0 { "-" } else { "+" };
    let a = seconds.abs();
    if a < 0.001 {
        format!("{sign}{:.0} µs", a * 1e6)
    } else if a < 1.0 {
        format!("{sign}{:.3} ms", a * 1e3)
    } else {
        format!("{sign}{a:.3} s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(state: &str, name: &str) -> Source {
        Source {
            state: state.into(),
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn gps_lock_requires_pps_selected() {
        let real = GpsMode::Real("/dev/ttyUSB0".into());
        assert!(is_gps_lock(&[source("*", "PPS")], &real, 1));
        // NMEA/SHM selected alone is not GPS LOCK (it is noselect in
        // the generated config; this is the display-side guard).
        assert!(!is_gps_lock(&[source("*", "GPS")], &real, 1));
        assert!(!is_gps_lock(&[source("+", "PPS")], &real, 1));
        assert!(!is_gps_lock(&[source("*", "PPS")], &real, 2));
        assert!(!is_gps_lock(&[source("*", "PPS")], &GpsMode::Mock, 1));
        assert!(!is_gps_lock(&[source("*", "PPS")], &GpsMode::None, 1));
    }
}
