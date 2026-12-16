//! OS update mechanism (v0.3.0): A/B boot slots on the ESP.
//!
//!   EFI/BOOT/BOOTX64.EFI            systemd-boot
//!   loader/loader.conf              default entry = active slot
//!   loader/entries/tokios-a.conf    slot A (tokios.slot=a)
//!   loader/entries/tokios-b.conf    slot B (tokios.slot=b)
//!   loader/entries/tokios-fallback.conf / tokios-nogui.conf
//!   slots/a/{vmlinuz,initramfs.cpio.gz,version.txt}
//!   slots/b/{...}
//!   tokios/update-state.conf        current/previous/pending/tries
//!
//! Applying an update package (zip: manifest.txt + vmlinuz +
//! initramfs.cpio.gz, SHA-256 in the manifest) writes the
//! inactive slot, verifies hashes by re-reading, then points the
//! bootloader default at it with pending=<slot>, tries=0.
//! Settings, history, driftfile, PIN and the TLS certificate live
//! on /data and are untouched by updates and rollbacks.
//!
//! Boot health: init increments tries when booting a pending
//! slot; once the web GUI is listening the slot is marked good
//! (current=<slot>, pending cleared). A pending slot that starts
//! init twice without reaching health rolls back automatically.
//! Honest limit: a kernel panic before init runs cannot count
//! tries; the boot menu always keeps both slot entries plus
//! fallback/nogui for manual recovery.
//!
//! A/B update works from v0.3.0 onward. v0.2.2 images have no
//! slots; the first v0.3.0 comes from the starter/installer.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Default)]
pub struct UpdateStatus {
    pub booted_slot: String, // "a" | "b" | ""
    pub current_slot: String,
    pub previous_slot: String,
    pub pending_slot: String,
    pub version_a: String,
    pub version_b: String,
    pub last_result: String,
    pub available: bool,
}

static CACHE: Mutex<Option<UpdateStatus>> = Mutex::new(None);
static ESP_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn esp_lock() -> &'static Mutex<()> {
    ESP_LOCK.get_or_init(|| Mutex::new(()))
}

pub fn booted_slot() -> String {
    match crate::sys::cmdline_token("tokios.slot").as_deref() {
        Some("a") => "a".into(),
        Some("b") => "b".into(),
        _ => String::new(),
    }
}

fn other(slot: &str) -> &'static str {
    if slot == "a" { "b" } else { "a" }
}

/// The ESP device on the boot disk (label TOKIESP).
fn find_esp_dev() -> Option<String> {
    let boot = crate::installer::boot_disk();
    let mut fallback = None;
    for (name, path, label) in crate::sys::scan_partitions_pub() {
        if label == crate::sys::ESP_LABEL {
            if let Some(b) = &boot {
                if crate::sys::parent_disk(&name) == *b {
                    return Some(path);
                }
            }
            fallback = fallback.or(Some(path));
        }
    }
    fallback
}

const ESP_MNT: &str = "/mnt/tokios-esp";

fn with_esp<T>(read_only: bool, f: impl FnOnce(&Path) -> Result<T, String>) -> Result<T, String> {
    let _guard = esp_lock().lock().unwrap();
    let dev = find_esp_dev().ok_or("ESP（TOKIESP）が見つかりません")?;
    let mnt = PathBuf::from(ESP_MNT);
    let _ = std::fs::create_dir_all(&mnt);
    let flags = crate::sys::MS_NOSUID
        | crate::sys::MS_NODEV
        | crate::sys::MS_NOEXEC
        | if read_only { crate::sys::MS_RDONLY } else { crate::sys::MS_SYNCHRONOUS };
    if !crate::sys::mount_fs(&dev, ESP_MNT, "vfat", flags, Some("iocharset=utf8,umask=022")) {
        return Err(format!("ESP {dev} をマウントできません"));
    }
    let result = f(&mnt);
    if !read_only {
        crate::sys::sync_disks();
    }
    let _ = crate::sys::umount_fs(ESP_MNT);
    result
}

#[derive(Clone, Debug, Default)]
struct State {
    current: String,
    previous: String,
    pending: String,
    tries: u32,
    version_a: String,
    version_b: String,
    last_result: String,
}

fn read_state(esp: &Path) -> State {
    let mut st = State::default();
    if let Ok(text) = std::fs::read_to_string(esp.join("tokios/update-state.conf")) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "current" => st.current = v.trim().into(),
                    "previous" => st.previous = v.trim().into(),
                    "pending" => st.pending = v.trim().into(),
                    "tries" => st.tries = v.trim().parse().unwrap_or(0),
                    "last_result" => st.last_result = v.trim().into(),
                    _ => {}
                }
            }
        }
    }
    // version.txt files are the ground truth per slot.
    for (slot, field) in [("a", &mut st.version_a), ("b", &mut st.version_b)] {
        if let Ok(v) = std::fs::read_to_string(esp.join(format!("slots/{slot}/version.txt"))) {
            *field = v.trim().to_string();
        }
    }
    st
}

fn write_state(esp: &Path, st: &State) -> Result<(), String> {
    let dir = esp.join("tokios");
    std::fs::create_dir_all(&dir).map_err(|e| format!("tokiosフォルダ作成失敗: {e}"))?;
    let text = format!(
        "# TokiOS A/B update state\ncurrent={}\nprevious={}\npending={}\ntries={}\nversion_a={}\nversion_b={}\nlast_result={}\n",
        st.current, st.previous, st.pending, st.tries, st.version_a, st.version_b,
        st.last_result
    );
    let tmp = dir.join("update-state.conf.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("更新状態の保存失敗: {e}"))?;
    std::fs::rename(&tmp, dir.join("update-state.conf"))
        .map_err(|e| format!("更新状態の保存失敗: {e}"))
}

fn disk_token(esp: &Path) -> Option<String> {
    // Preserve an existing tokios.disk= token from current entries.
    let entries = esp.join("loader/entries");
    if let Ok(read) = std::fs::read_dir(&entries) {
        for entry in read.filter_map(|e| e.ok()) {
            if let Ok(text) = std::fs::read_to_string(entry.path()) {
                for tok in text.split_whitespace() {
                    if let Some(guid) = tok.strip_prefix("tokios.disk=") {
                        return Some(guid.to_string());
                    }
                }
            }
        }
    }
    None
}

fn entry_text(title: &str, slot: &str, extra: &str, disk: &Option<String>) -> String {
    let disk = disk
        .as_ref()
        .map(|g| format!(" tokios.disk={g}"))
        .unwrap_or_default();
    format!(
        "title {title}\nlinux /slots/{slot}/vmlinuz\ninitrd /slots/{slot}/initramfs.cpio.gz\noptions console=tty0 console=ttyS0,115200 quiet loglevel=3{extra} tokios.slot={slot}{disk}\n"
    )
}

/// Rewrite loader entries + default for the given default slot.
fn write_entries(esp: &Path, default_slot: &str, st: &State) -> Result<(), String> {
    let entries = esp.join("loader/entries");
    std::fs::create_dir_all(&entries).map_err(|e| format!("loaderフォルダ作成失敗: {e}"))?;
    let disk = disk_token(esp);
    for (slot, version) in [("a", &st.version_a), ("b", &st.version_b)] {
        if esp.join(format!("slots/{slot}/vmlinuz")).exists() {
            let title = if version.is_empty() {
                format!("TokiOS (slot {})", slot.to_ascii_uppercase())
            } else {
                format!("TokiOS v{version} (slot {})", slot.to_ascii_uppercase())
            };
            std::fs::write(
                entries.join(format!("tokios-{slot}.conf")),
                entry_text(&title, slot, "", &disk),
            )
            .map_err(|e| format!("ブートエントリ書き込み失敗: {e}"))?;
        }
    }
    let ver = if default_slot == "a" { &st.version_a } else { &st.version_b };
    let title = if ver.is_empty() {
        "TokiOS".to_string()
    } else {
        format!("TokiOS v{ver}")
    };
    std::fs::write(
        entries.join("tokios-fallback.conf"),
        entry_text(&format!("{title} fallback (noapic)"), default_slot, " noapic", &disk),
    )
    .map_err(|e| format!("ブートエントリ書き込み失敗: {e}"))?;
    std::fs::write(
        entries.join("tokios-nogui.conf"),
        entry_text(&format!("{title} nogui (text console)"), default_slot, " tokios.nogui", &disk),
    )
    .map_err(|e| format!("ブートエントリ書き込み失敗: {e}"))?;
    let loader = esp.join("loader");
    std::fs::write(
        loader.join("loader.conf"),
        format!("timeout 3\ndefault tokios-{default_slot}.conf\nconsole-mode keep\n"),
    )
    .map_err(|e| format!("loader.conf書き込み失敗: {e}"))?;
    Ok(())
}

pub fn status_cached() -> UpdateStatus {
    if let Some(s) = CACHE.lock().unwrap().clone() {
        return s;
    }
    refresh_status()
}

pub fn refresh_status() -> UpdateStatus {
    let booted = booted_slot();
    let mut status = UpdateStatus {
        booted_slot: booted.clone(),
        ..Default::default()
    };
    match with_esp(true, |esp| Ok(read_state(esp))) {
        Ok(st) => {
            status.available = true;
            status.current_slot = st.current;
            status.previous_slot = st.previous;
            status.pending_slot = st.pending;
            status.version_a = st.version_a;
            status.version_b = st.version_b;
            status.last_result = st.last_result;
        }
        Err(e) => {
            status.last_result = e;
        }
    }
    *CACHE.lock().unwrap() = Some(status.clone());
    status
}

/// Early-boot health accounting. Called once from init after
/// persistence is mounted. May reboot back to the previous slot.
pub fn boot_check() {
    let booted = booted_slot();
    if booted.is_empty() {
        return;
    }
    let result = with_esp(false, |esp| {
        let mut st = read_state(esp);
        if st.pending == booted {
            st.tries += 1;
            if st.tries >= 2 {
                let previous = if st.previous == "a" || st.previous == "b" {
                    st.previous.clone()
                } else {
                    other(&booted).to_string()
                };
                st.last_result = format!(
                    "slot {booted} failed to reach health twice; rolled back to slot {previous}"
                );
                st.pending.clear();
                st.tries = 0;
                st.current = previous.clone();
                write_entries(esp, &previous, &st)?;
                write_state(esp, &st)?;
                return Ok(Some(previous));
            }
            write_state(esp, &st)?;
            println!("[update] booting pending slot {booted} (try {})", st.tries);
        }
        Ok(None)
    });
    match result {
        Ok(Some(previous)) => {
            eprintln!(
                "[update] pending slot {booted} unhealthy; rolling back to {previous} and rebooting"
            );
            crate::sys::sync_disks();
            std::thread::sleep(std::time::Duration::from_secs(1));
            let _ = crate::sys::reboot();
        }
        Ok(None) => {}
        Err(e) => eprintln!("[update] boot check skipped: {e}"),
    }
    refresh_status();
}

/// Mark the booted slot good once the web GUI is listening
/// (health = init + network + web GUI reached).
pub fn spawn_mark_good() {
    std::thread::spawn(|| {
        for _ in 0..240 {
            if crate::web::listening() {
                mark_good();
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        eprintln!("[update] web GUI never listened; slot not marked good");
    });
}

fn mark_good() {
    let booted = booted_slot();
    if booted.is_empty() {
        return;
    }
    let result = with_esp(false, |esp| {
        let mut st = read_state(esp);
        if st.current == booted && st.pending.is_empty() {
            return Ok(false);
        }
        let old = if !st.current.is_empty() {
            st.current.clone()
        } else {
            st.previous.clone()
        };
        if (old == "a" || old == "b") && old != booted {
            st.previous = old;
        }
        st.current = booted.clone();
        st.pending.clear();
        st.tries = 0;
        st.last_result = format!("slot {booted} v{} marked good", crate::state::VERSION);
        write_state(esp, &st)?;
        Ok(true)
    });
    match result {
        Ok(true) => {
            crate::state::log_line(format!(
                "[update] slot {booted} v{} の起動成功を確認しました",
                crate::state::VERSION
            ));
            refresh_status();
        }
        Ok(false) => {}
        Err(e) => eprintln!("[update] mark good failed: {e}"),
    }
}

// ------------------------------------------------------------- package -----

pub struct Package {
    pub version: String,
    pub kernel: Vec<u8>,
    pub initramfs: Vec<u8>,
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.trim().trim_start_matches('v').split('.');
    let a: u32 = parts.next()?.parse().ok()?;
    let b: u32 = parts.next()?.parse().ok()?;
    let c: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((a, b, c))
}

/// Validate an update package zip: manifest with version +
/// SHA-256 of both payloads, hashes verified here.
pub fn parse_package(bytes: &[u8], force: bool) -> Result<Package, String> {
    let entries = crate::zip::read_zip(bytes)?;
    let find = |name: &str| {
        entries
            .iter()
            .find(|e| e.name == name || e.name.ends_with(&format!("/{name}")))
            .map(|e| e.data.clone())
    };
    let manifest = find("manifest.txt").ok_or("manifest.txt がありません")?;
    let manifest = String::from_utf8_lossy(&manifest).into_owned();
    let mut version = String::new();
    let mut kernel_sha = String::new();
    let mut initramfs_sha = String::new();
    for line in manifest.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "version" => version = v.trim().into(),
                "vmlinuz_sha256" => kernel_sha = v.trim().to_ascii_lowercase(),
                "initramfs_sha256" => initramfs_sha = v.trim().to_ascii_lowercase(),
                _ => {}
            }
        }
    }
    let pkg_ver = parse_version(&version)
        .ok_or_else(|| format!("manifestのversionが不正です: {version:?}"))?;
    let cur_ver = parse_version(crate::state::VERSION).unwrap_or((0, 0, 0));
    if pkg_ver < cur_ver && !force {
        return Err(format!(
            "v{version} は現在の v{} より古いです（ダウングレードは強制オプションが必要です）",
            crate::state::VERSION
        ));
    }
    let kernel = find("vmlinuz").ok_or("vmlinuz がありません")?;
    let initramfs = find("initramfs.cpio.gz").ok_or("initramfs.cpio.gz がありません")?;
    if kernel.len() < 1024 * 1024 || initramfs.len() < 1024 * 1024 {
        return Err("カーネル/initramfsが小さすぎます（破損の疑い）".into());
    }
    if sha256_hex(&kernel) != kernel_sha {
        return Err("vmlinuz のSHA-256がmanifestと一致しません".into());
    }
    if sha256_hex(&initramfs) != initramfs_sha {
        return Err("initramfs.cpio.gz のSHA-256がmanifestと一致しません".into());
    }
    Ok(Package {
        version,
        kernel,
        initramfs,
    })
}

fn write_slot_file(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("フォルダ作成失敗: {e}"))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data).map_err(|e| format!("{} 書き込み失敗: {e}", path.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{} 置換失敗: {e}", path.display()))
}

/// Apply a validated package to the inactive slot and make it
/// the next boot. Returns a Japanese summary; caller offers
/// reboot.
pub fn apply_package(pkg: &Package) -> Result<String, String> {
    let booted = booted_slot();
    let summary = with_esp(false, |esp| {
        let mut st = read_state(esp);
        let current = if booted == "a" || booted == "b" {
            booted.clone()
        } else if st.current == "a" || st.current == "b" {
            st.current.clone()
        } else {
            "a".to_string()
        };
        let target = other(&current).to_string();
        // Write + verify the inactive slot.
        write_slot_file(&esp.join(format!("slots/{target}/vmlinuz")), &pkg.kernel)?;
        write_slot_file(
            &esp.join(format!("slots/{target}/initramfs.cpio.gz")),
            &pkg.initramfs,
        )?;
        for (file, want) in [
            ("vmlinuz", sha256_hex(&pkg.kernel)),
            ("initramfs.cpio.gz", sha256_hex(&pkg.initramfs)),
        ] {
            let data = std::fs::read(esp.join(format!("slots/{target}/{file}")))
                .map_err(|e| format!("検証用読み戻し失敗: {e}"))?;
            if sha256_hex(&data) != want {
                return Err(format!("スロット{target}の{file}検証に失敗しました"));
            }
        }
        write_slot_file(
            &esp.join(format!("slots/{target}/version.txt")),
            format!("{}\n", pkg.version).as_bytes(),
        )?;
        if target == "a" {
            st.version_a = pkg.version.clone();
        } else {
            st.version_b = pkg.version.clone();
        }
        st.previous = current.clone();
        st.pending = target.clone();
        st.tries = 0;
        st.last_result = format!(
            "v{} written to slot {target}, pending reboot",
            pkg.version
        );
        write_entries(esp, &target, &st)?;
        write_state(esp, &st)?;
        Ok(format!(
            "v{} をスロット{}に書き込みました。再起動すると新しいスロットで起動し、Web GUIが上がれば確定します（失敗が続けば自動でスロット{}へ戻ります）。設定・履歴・証明書はそのままです。",
            pkg.version,
            target.to_ascii_uppercase(),
            current.to_ascii_uppercase()
        ))
    })?;
    crate::state::log_line(format!("[update] {summary}"));
    refresh_status();
    Ok(summary)
}

/// Roll back: cancel a pending update, or make the previous
/// slot the next boot.
pub fn rollback() -> Result<String, String> {
    let booted = booted_slot();
    let summary = with_esp(false, |esp| {
        let mut st = read_state(esp);
        if !st.pending.is_empty() && st.pending != booted {
            let pending = st.pending.clone();
            let back = if booted == "a" || booted == "b" {
                booted.clone()
            } else {
                st.current.clone()
            };
            st.pending.clear();
            st.tries = 0;
            st.current = back.clone();
            st.last_result = format!("pending slot {pending} cancelled by user");
            write_entries(esp, &back, &st)?;
            write_state(esp, &st)?;
            return Ok(format!(
                "保留中のスロット{}への更新を取り消しました。次回もスロット{}で起動します。",
                pending.to_ascii_uppercase(),
                back.to_ascii_uppercase()
            ));
        }
        let target = if st.previous == "a" || st.previous == "b" {
            st.previous.clone()
        } else if booted == "a" || booted == "b" {
            other(&booted).to_string()
        } else {
            return Err("戻り先のスロットがありません".into());
        };
        if !esp.join(format!("slots/{target}/vmlinuz")).exists() {
            return Err(format!(
                "スロット{}にはOSが入っていません",
                target.to_ascii_uppercase()
            ));
        }
        let ver = if target == "a" { &st.version_a } else { &st.version_b }.clone();
        st.previous = if booted.is_empty() { st.current.clone() } else { booted.clone() };
        st.pending = target.clone();
        st.tries = 0;
        st.last_result = format!("manual rollback to slot {target} v{ver}");
        write_entries(esp, &target, &st)?;
        write_state(esp, &st)?;
        Ok(format!(
            "スロット{}（v{}）へロールバックします。再起動してください。設定・履歴・証明書はそのままです。",
            target.to_ascii_uppercase(),
            if ver.is_empty() { "?".into() } else { ver }
        ))
    })?;
    crate::state::log_line(format!("[update] {summary}"));
    refresh_status();
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parse_and_order() {
        assert_eq!(parse_version("0.3.0"), Some((0, 3, 0)));
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert!(parse_version("0.3").is_none());
        assert!(parse_version("x.y.z").is_none());
        assert!(parse_version("0.3.0").unwrap() > parse_version("0.2.2").unwrap());
    }

    #[test]
    fn sha256_known() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
