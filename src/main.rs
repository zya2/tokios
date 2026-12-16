//! TokiOS (時OS): an NTP-specialized custom OS.
//!
//! Accuracy-first Stratum 1 time server appliance. This single Rust
//! binary is PID 1 (mounts, kernel modules, DHCP) and supervises the
//! borrowed parts: the Linux kernel (drivers), chrony (time
//! discipline + NTP serving on UDP 123) and gpsd (GPS receiver).
//! The local GUI is a broadcast master-clock face on /dev/fb0; the
//! web GUI (LAN only, PIN login) manages settings and shows history.
//! No shell, no systemd, no database.
//!
//! Why not a hand-written kernel? A from-scratch kernel's clock
//! would drift exactly like any undisciplined oscillator: what
//! makes a time server accurate is not who wrote the kernel but the
//! discipline loop (PPS edge timestamping in the kernel, chrony's
//! frequency steering, hardware timestamping). Linux + chrony is
//! the proven path to microsecond-class serving; our own code is
//! everything around it. See DESIGN.md.

mod chrony;
mod installer;
mod font;
mod gui;
mod history;
mod jpfont;
mod nmea;
mod settings;
mod state;
mod sys;
mod tls;
mod update;
mod web;
mod zip;

use std::path::PathBuf;
use std::time::Duration;

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn main() {
    let pid = std::process::id();
    let is_init = pid == 1;
    println!();
    println!("==================================================");
    println!(" TokiOS (時OS) v{} - NTP-specialized OS", state::VERSION);
    println!(" accuracy-first Stratum 1 time server appliance");
    println!(" custom Rust init + chrony + gpsd, master-clock GUI");
    println!("==================================================");

    let data_dir = PathBuf::from(env_or("TOKIOS_DATA", "/data"));

    if is_init {
        sys::setup_filesystems();
        sys::spawn_reaper();
        sys::load_core_modules();
        sys::autoload_modalias();
        let persistence = sys::setup_persistence();
        *state::shared().persistence_data.lock().unwrap() = persistence.data;
        println!(
            "[init] persistence: data={}",
            if persistence.data { "disk" } else { "RAM" }
        );
        sys::autoload_modalias();
    } else {
        println!("[init] not PID 1 (pid {pid}): developer mode");
        let _ = std::fs::create_dir_all(&data_dir);
    }

    // A/B health accounting before anything else can fail: a
    // pending slot that never reaches the web GUI rolls back.
    if is_init {
        update::boot_check();
    }

    let loaded = settings::load(&data_dir);
    history::init(&data_dir);

    if is_init {
        sys::set_hostname(&loaded.hostname);
        bring_up_network();
    }

    // chrony + gpsd supervision (stats cache, history, hotplug).
    chrony::spawn(chrony::Runtime {
        data_dir: data_dir.clone(),
        chronyd: PathBuf::from(env_or("TOKIOS_CHRONYD", "/usr/sbin/chronyd")),
        chronyc: PathBuf::from(env_or("TOKIOS_CHRONYC", "/usr/bin/chronyc")),
        gpsd: PathBuf::from(env_or("TOKIOS_GPSD", "/usr/sbin/gpsd")),
    });
    chrony::spawn_mock_gps();
    chrony::spawn_mock_upstream();

    tls::init(data_dir.clone());
    let web_port = std::env::var("TOKIOS_WEB_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(loaded.web_port);
    let https_port = std::env::var("TOKIOS_HTTPS_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(loaded.https_port);
    web::spawn(data_dir.clone(), web_port, https_port);
    if is_init {
        update::spawn_mark_good();
    }

    if is_init {
        spawn_gui();
    }

    state::log_line(format!(
        "[init] TokiOS v{} ready: NTP udp/123, web GUI https port {https_port} (http {web_port} redirects), slot {}",
        state::VERSION,
        update::booted_slot()
    ));

    // PID 1 must never exit.
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn bring_up_network() {
    sys::loopback_up();
    let Some(iface) = sys::find_interface() else {
        eprintln!("[net] no network interface found");
        return;
    };
    println!("[net] interface {iface}");
    *state::shared().iface.lock().unwrap() = Some(iface.clone());
    if let Ok(mac) = sys::iface_mac(&iface) {
        println!(
            "[net] MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        );
    }

    let mut lease = None;
    for attempt in 1..=5 {
        match sys::dhcp_acquire(&iface, Duration::from_secs(3)) {
            Ok(l) => {
                lease = Some(l);
                break;
            }
            Err(e) => {
                eprintln!("[net] DHCP attempt {attempt} failed: {e}");
                std::thread::sleep(Duration::from_millis(500 * attempt));
            }
        }
    }
    let lease = match lease {
        Some(l) => {
            println!(
                "[net] DHCP lease {} mask {} gateway {} dns {} ({} s)",
                sys::fmt_ip(l.addr),
                sys::fmt_ip(l.mask),
                l.gateway.map(sys::fmt_ip).unwrap_or_else(|| "-".into()),
                l.dns.iter().map(|d| sys::fmt_ip(*d)).collect::<Vec<_>>().join(","),
                l.lease_secs
            );
            l
        }
        None => {
            eprintln!("[net] DHCP failed; falling back to QEMU user-net static 10.0.2.15");
            sys::Lease {
                addr: [10, 0, 2, 15],
                mask: [255, 255, 255, 0],
                gateway: Some([10, 0, 2, 2]),
                dns: vec![[10, 0, 2, 3]],
                lease_secs: 0,
            }
        }
    };
    *state::shared().ip.lock().unwrap() = Some(sys::fmt_ip(lease.addr));
    match sys::apply_lease(&iface, &lease) {
        Ok(()) => println!("[net] {} is up: {}", iface, sys::fmt_ip(lease.addr)),
        Err(e) => eprintln!("[net] applying address failed: {e}"),
    }

    if lease.lease_secs > 60 {
        std::thread::spawn(move || {
            let mut current = lease;
            loop {
                std::thread::sleep(Duration::from_secs(
                    (current.lease_secs / 2).max(30) as u64,
                ));
                if let Ok(new) = sys::dhcp_acquire(&iface, Duration::from_secs(5)) {
                    println!("[net] DHCP renewed: {}", sys::fmt_ip(new.addr));
                    let _ = sys::apply_lease(&iface, &new);
                    *state::shared().ip.lock().unwrap() = Some(sys::fmt_ip(new.addr));
                    current = new;
                }
            }
        });
    }
}

fn spawn_gui() {
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    if cmdline.split_whitespace().any(|a| a == "tokios.nogui") {
        println!("[gui] disabled by kernel cmdline (tokios.nogui)");
        return;
    }
    std::thread::spawn(|| {
        if let Err(e) = gui::run() {
            eprintln!("[gui] master clock unavailable ({e}); text console only, NTP unaffected");
        }
    });
}
