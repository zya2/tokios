//! Offset/jitter history: in-memory ring buffer + batched append to
//! /data/history.csv so graphs survive reboot. Disk writes are
//! batched (once a minute) and never happen on the timing path.

use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

pub const CAPACITY: usize = 8640; // 24 h at one point per 10 s

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub unix: i64,
    pub offset_s: f64,
    pub rms_s: f64,
    pub freq_ppm: f64,
    pub stratum: u32,
}

struct Inner {
    points: VecDeque<Point>,
    pending: Vec<Point>,
    path: Option<PathBuf>,
}

static INNER: Mutex<Option<Inner>> = Mutex::new(None);

pub fn init(data_dir: &std::path::Path) {
    let path = data_dir.join("history.csv");
    let mut points = VecDeque::new();
    if let Ok(text) = std::fs::read_to_string(&path) {
        for line in text.lines() {
            if let Some(p) = parse_line(line) {
                points.push_back(p);
            }
        }
        while points.len() > CAPACITY {
            points.pop_front();
        }
        println!("[history] loaded {} points from {}", points.len(), path.display());
    }
    *INNER.lock().unwrap() = Some(Inner {
        points,
        pending: Vec::new(),
        path: Some(path),
    });
}

fn parse_line(line: &str) -> Option<Point> {
    let mut it = line.split(',');
    Some(Point {
        unix: it.next()?.parse().ok()?,
        offset_s: it.next()?.parse().ok()?,
        rms_s: it.next()?.parse().ok()?,
        freq_ppm: it.next()?.parse().ok()?,
        stratum: it.next()?.parse().ok()?,
    })
}

fn render_line(p: &Point) -> String {
    format!(
        "{},{:.9},{:.9},{:.4},{}\n",
        p.unix, p.offset_s, p.rms_s, p.freq_ppm, p.stratum
    )
}

pub fn push(p: Point) {
    let mut guard = INNER.lock().unwrap();
    if let Some(inner) = guard.as_mut() {
        inner.points.push_back(p);
        while inner.points.len() > CAPACITY {
            inner.points.pop_front();
        }
        inner.pending.push(p);
    }
}

/// Append pending points to disk. Called once a minute by the
/// supervisor; rewrites the file when it grows past 2x capacity.
pub fn flush() {
    let mut guard = INNER.lock().unwrap();
    let Some(inner) = guard.as_mut() else { return };
    if inner.pending.is_empty() {
        return;
    }
    let Some(path) = inner.path.clone() else { return };
    let oversized = std::fs::metadata(&path)
        .map(|m| m.len() > 2_000_000)
        .unwrap_or(false);
    if oversized {
        let mut text = String::new();
        for p in &inner.points {
            text.push_str(&render_line(p));
        }
        let tmp = path.with_extension("csv.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    } else if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        for p in &inner.pending {
            let _ = f.write_all(render_line(p).as_bytes());
        }
        let _ = f.sync_data();
    }
    inner.pending.clear();
}

pub fn snapshot() -> Vec<Point> {
    INNER
        .lock()
        .unwrap()
        .as_ref()
        .map(|i| i.points.iter().copied().collect())
        .unwrap_or_default()
}

pub fn len() -> usize {
    INNER
        .lock()
        .unwrap()
        .as_ref()
        .map(|i| i.points.len())
        .unwrap_or(0)
}

/// Pure ring buffer used by unit tests (and mirroring the logic above).
pub struct Ring<T> {
    buf: VecDeque<T>,
    capacity: usize,
}

impl<T> Ring<T> {
    pub fn new(capacity: usize) -> Self {
        Ring {
            buf: VecDeque::new(),
            capacity,
        }
    }
    pub fn push(&mut self, v: T) {
        self.buf.push_back(v);
        while self.buf.len() > self.capacity {
            self.buf.pop_front();
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.buf.iter()
    }
    pub fn len(&self) -> usize {
        self.buf.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_evicts_oldest() {
        let mut r = Ring::new(3);
        for i in 0..5 {
            r.push(i);
        }
        assert_eq!(r.len(), 3);
        assert_eq!(r.iter().copied().collect::<Vec<_>>(), vec![2, 3, 4]);
    }

    #[test]
    fn csv_roundtrip() {
        let p = Point {
            unix: 1_766_000_400,
            offset_s: -0.000_123_456,
            rms_s: 0.000_050,
            freq_ppm: 12.3456,
            stratum: 2,
        };
        let q = parse_line(render_line(&p).trim()).unwrap();
        assert_eq!(q.unix, p.unix);
        assert!((q.offset_s - p.offset_s).abs() < 1e-9);
        assert_eq!(q.stratum, 2);
    }
}
