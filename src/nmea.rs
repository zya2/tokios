//! NMEA 0183 sentence parsing (GGA / RMC / GSA / GSV).
//!
//! Used by the mock-GPS generator (its sentences go through exactly
//! this parser, so the GUI path is tested end to end) and available
//! for direct serial GPS reading. Real GPS data normally arrives via
//! gpsd's JSON socket; see src/gps.rs.

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Fix {
    /// UTC time of day "hh:mm:ss" from RMC/GGA, if seen.
    pub utc_time: Option<String>,
    /// Date "yyyy-mm-dd" from RMC, if seen.
    pub utc_date: Option<String>,
    pub valid: bool,
    pub fix_quality: u32,
    pub sats_used: u32,
    pub sats_visible: u32,
    pub hdop: Option<f64>,
    pub lat_deg: Option<f64>,
    pub lon_deg: Option<f64>,
    pub altitude_m: Option<f64>,
}

/// Verify the *HH checksum of an NMEA sentence.
pub fn checksum_ok(sentence: &str) -> bool {
    let s = sentence.trim();
    let Some(star) = s.rfind('*') else {
        return false;
    };
    if !s.starts_with('$') || star + 3 > s.len() {
        return false;
    }
    let Ok(expected) = u8::from_str_radix(&s[star + 1..star + 3], 16) else {
        return false;
    };
    let actual = s[1..star].bytes().fold(0u8, |acc, b| acc ^ b);
    actual == expected
}

pub fn with_checksum(body: &str) -> String {
    let cs = body.bytes().fold(0u8, |acc, b| acc ^ b);
    format!("${body}*{cs:02X}")
}

fn parse_latlon(value: &str, hemi: &str) -> Option<f64> {
    // ddmm.mmmm (lat) / dddmm.mmmm (lon)
    let v: f64 = value.parse().ok()?;
    let deg = (v / 100.0).floor();
    let minutes = v - deg * 100.0;
    let mut out = deg + minutes / 60.0;
    if hemi == "S" || hemi == "W" {
        out = -out;
    }
    Some(out)
}

fn fmt_time(raw: &str) -> Option<String> {
    if raw.len() < 6 {
        return None;
    }
    Some(format!("{}:{}:{}", &raw[0..2], &raw[2..4], &raw[4..6]))
}

impl Fix {
    /// Feed one sentence; returns true if it was recognised.
    pub fn feed(&mut self, sentence: &str) -> bool {
        let s = sentence.trim();
        if !checksum_ok(s) {
            return false;
        }
        let star = s.rfind('*').unwrap();
        let fields: Vec<&str> = s[1..star].split(',').collect();
        if fields.is_empty() || fields[0].len() < 5 {
            return false;
        }
        let kind = &fields[0][2..5]; // talker-agnostic: GP/ GN/ GL...
        match kind {
            "GGA" if fields.len() >= 10 => {
                self.utc_time = fmt_time(fields[1]);
                self.lat_deg = parse_latlon(fields[2], fields[3]);
                self.lon_deg = parse_latlon(fields[4], fields[5]);
                self.fix_quality = fields[6].parse().unwrap_or(0);
                self.sats_used = fields[7].parse().unwrap_or(0);
                self.hdop = fields[8].parse().ok();
                self.altitude_m = fields[9].parse().ok();
                self.valid = self.fix_quality > 0;
                true
            }
            "RMC" if fields.len() >= 10 => {
                self.utc_time = fmt_time(fields[1]);
                self.valid = fields[2] == "A";
                self.lat_deg = parse_latlon(fields[3], fields[4]);
                self.lon_deg = parse_latlon(fields[5], fields[6]);
                let d = fields[9];
                if d.len() == 6 {
                    self.utc_date = Some(format!(
                        "20{}-{}-{}",
                        &d[4..6],
                        &d[2..4],
                        &d[0..2]
                    ));
                }
                true
            }
            "GSA" if fields.len() >= 18 => {
                let used = fields[3..15]
                    .iter()
                    .filter(|f| !f.is_empty())
                    .count() as u32;
                if used > 0 {
                    self.sats_used = used;
                }
                self.hdop = fields[16].parse().ok().or(self.hdop);
                true
            }
            "GSV" if fields.len() >= 4 => {
                self.sats_visible = fields[3].parse().unwrap_or(self.sats_visible);
                true
            }
            _ => false,
        }
    }
}

/// Generate one second of mock NMEA sentences for a fixed position
/// (Ichinoseki, Iwate) at the given Unix time. Clearly a simulation:
/// callers must label it MOCK and never feed it to chrony.
pub fn mock_sentences(unix_secs: i64) -> Vec<String> {
    let secs_of_day = unix_secs.rem_euclid(86400);
    let (hh, mm, ss) = (
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60,
    );
    let (y, mo, d) = civil_from_days(unix_secs.div_euclid(86400));
    let time = format!("{hh:02}{mm:02}{ss:02}.00");
    let date = format!("{d:02}{mo:02}{:02}", y % 100);
    vec![
        with_checksum(&format!(
            "GPGGA,{time},3855.5000,N,14107.5000,E,1,09,0.8,120.0,M,40.0,M,,"
        )),
        with_checksum(&format!(
            "GPRMC,{time},A,3855.5000,N,14107.5000,E,0.0,0.0,{date},,,A"
        )),
        with_checksum("GPGSA,A,3,05,07,13,15,18,20,21,24,29,,,,1.2,0.8,0.9"),
        with_checksum("GPGSV,3,1,12,05,60,120,42,07,45,200,40,13,70,300,44,15,30,090,38"),
    ]
}

/// Days since 1970-01-01 -> (year, month, day). Howard Hinnant's algorithm.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_verification() {
        // Classic NMEA example sentence.
        let s = "$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*47";
        assert!(checksum_ok(s));
        assert!(!checksum_ok("$GPGGA,123519,4807.038,N*00"));
        assert!(!checksum_ok("not nmea"));
    }

    #[test]
    fn gga_parse() {
        let mut fix = Fix::default();
        assert!(fix.feed("$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*47"));
        assert!(fix.valid);
        assert_eq!(fix.sats_used, 8);
        assert_eq!(fix.utc_time.as_deref(), Some("12:35:19"));
        assert!((fix.lat_deg.unwrap() - 48.1173).abs() < 0.001);
        assert!((fix.lon_deg.unwrap() - 11.5167).abs() < 0.001);
    }

    #[test]
    fn mock_roundtrip() {
        // 2026-12-16 01:40:00 UTC
        let sentences = mock_sentences(1_766_000_400);
        let mut fix = Fix::default();
        for s in &sentences {
            assert!(checksum_ok(s), "{s}");
            assert!(fix.feed(s), "{s}");
        }
        assert!(fix.valid);
        assert_eq!(fix.sats_used, 9);
        assert_eq!(fix.sats_visible, 12);
        assert!(fix.lat_deg.unwrap() > 38.0 && fix.lat_deg.unwrap() < 39.0);
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_000), (2024, 10, 4));
    }
}
