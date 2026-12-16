//! Real-hardware installer (v0.3.0): install TokiOS onto an
//! internal disk from the GUI wizard.
//!
//! GPT is written by hand (protective MBR + primary/backup GPT,
//! CRC32 from zip.rs); FAT32/ext4 formatting uses the Alpine
//! dosfstools + e2fsprogs bundled by build.py. Layout: ESP
//! 256 MiB (A/B slots) + data (ext4, rest of disk). Kernel,
//! initramfs, bootloader and entries are copied from the boot
//! ESP; /data (settings, history, driftfile, TLS certificate)
//! is copied when the user chooses migration, or seeded fresh.
//! The target is re-mounted read-only and verified before
//! success is reported.
//!
//! Safety: the boot disk is never offered and is re-checked
//! right before the GPT write; disks under 1 GiB or with any
//! mounted partition are refused; the GUI requires selecting
//! the disk, ticking the erase acknowledgement, pressing
//! install, then confirming again in a dialog. Installed loader
//! entries carry tokios.disk=<gpt-guid> so persistence picks
//! the right TOKIDATA even while the USB boot disk is attached.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const MIN_DISK_BYTES: u64 = 1024 * 1024 * 1024;
const ESP_BYTES: u64 = 256 * 1024 * 1024;
const ALIGN: u64 = 1024 * 1024;

#[derive(Clone, Debug)]
pub struct DiskInfo {
    pub name: String,
    pub model: String,
    pub size_bytes: u64,
    pub removable: bool,
    pub is_boot: bool,
    pub blocked: Option<String>,
}

impl DiskInfo {
    pub fn eligible(&self) -> bool {
        self.blocked.is_none()
    }
    pub fn size_label(&self) -> String {
        fmt_size(self.size_bytes)
    }
}

pub fn fmt_size(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB)
    } else {
        format!("{:.0} MiB", bytes as f64 / MIB)
    }
}

fn mounted_sources() -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(text) = std::fs::read_to_string("/proc/mounts") {
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            if let (Some(src), Some(mnt)) = (fields.next(), fields.next()) {
                if let Some(name) = src.strip_prefix("/dev/") {
                    out.push((name.to_string(), mnt.to_string()));
                }
            }
        }
    }
    out
}

/// The disk TokiOS booted from (holds /data), if persistence is
/// active; falls back to the ESP label.
pub fn boot_disk() -> Option<String> {
    for (src, mnt) in mounted_sources() {
        if mnt == "/data" {
            return Some(crate::sys::parent_disk(&src));
        }
    }
    if let Some(guid) = crate::sys::cmdline_token("tokios.disk") {
        for (name, _path, label) in crate::sys::scan_partitions_pub() {
            if label == crate::sys::ESP_LABEL {
                let disk = crate::sys::parent_disk(&name);
                if crate::sys::disk_guid(&disk).as_deref() == Some(guid.as_str()) {
                    return Some(disk);
                }
            }
        }
    }
    for (name, _path, label) in crate::sys::scan_partitions_pub() {
        if label == crate::sys::ESP_LABEL {
            return Some(crate::sys::parent_disk(&name));
        }
    }
    None
}

pub fn list_disks() -> Vec<DiskInfo> {
    let boot = boot_disk();
    let mounts = mounted_sources();
    let mut disks = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/block") else {
        return disks;
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    names.sort();
    for name in names {
        if name.starts_with("loop")
            || name.starts_with("ram")
            || name.starts_with("dm-")
            || name.starts_with("zram")
            || name.starts_with("sr")
        {
            continue;
        }
        let sys = Path::new("/sys/class/block").join(&name);
        if sys.join("partition").exists() {
            continue;
        }
        let sectors: u64 = std::fs::read_to_string(sys.join("size"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let size_bytes = sectors * 512;
        if size_bytes == 0 {
            continue;
        }
        let model = std::fs::read_to_string(sys.join("device/model"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "(不明)".to_string());
        let removable = std::fs::read_to_string(sys.join("removable"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        let is_boot = boot.as_deref() == Some(name.as_str());
        let mounted_here = mounts
            .iter()
            .any(|(src, _)| crate::sys::parent_disk(src) == name);
        let blocked = if is_boot {
            Some("起動ディスクのため選択できません".to_string())
        } else if size_bytes < MIN_DISK_BYTES {
            Some(format!("容量不足（最低 {} 必要）", fmt_size(MIN_DISK_BYTES)))
        } else if mounted_here {
            Some("マウント中のパーティションがあります".to_string())
        } else if !Path::new("/dev").join(&name).exists() {
            Some("デバイスが見つかりません".to_string())
        } else {
            None
        };
        disks.push(DiskInfo {
            name,
            model: if model.is_empty() { "(不明)".into() } else { model },
            size_bytes,
            removable,
            is_boot,
            blocked,
        });
    }
    disks
}

// ------------------------------------------------------------ status -------

#[derive(Clone, Debug)]
pub struct InstallStatus {
    pub phase: String, // idle | running | done | failed
    pub stage: String,
    pub percent: u32,
    pub message: String,
    pub log: Vec<String>,
    pub target: String,
}

impl Default for InstallStatus {
    fn default() -> Self {
        InstallStatus {
            phase: "idle".into(),
            stage: String::new(),
            percent: 0,
            message: String::new(),
            log: Vec::new(),
            target: String::new(),
        }
    }
}

static STATUS: OnceLock<Mutex<InstallStatus>> = OnceLock::new();

fn status_cell() -> &'static Mutex<InstallStatus> {
    STATUS.get_or_init(|| Mutex::new(InstallStatus::default()))
}

pub fn status() -> InstallStatus {
    status_cell().lock().unwrap().clone()
}

fn set_stage(stage: &str, percent: u32) {
    println!("[installer] {percent}% {stage}");
    let mut st = status_cell().lock().unwrap();
    st.stage = stage.to_string();
    st.percent = percent;
    st.log.push(stage.to_string());
    if st.log.len() > 40 {
        st.log.remove(0);
    }
}

fn log_line(line: String) {
    println!("[installer] {line}");
    let mut st = status_cell().lock().unwrap();
    st.log.push(line);
    if st.log.len() > 40 {
        st.log.remove(0);
    }
}

/// Start installing onto `disk_name` in a background thread.
/// Refuses boot disks, small disks and mounted targets.
pub fn start(disk_name: &str, migrate: bool) -> Result<(), String> {
    {
        let st = status_cell().lock().unwrap();
        if st.phase == "running" {
            return Err("インストールが既に実行中です".into());
        }
    }
    let disk = list_disks()
        .into_iter()
        .find(|d| d.name == disk_name)
        .ok_or_else(|| format!("ディスク {disk_name} が見つかりません"))?;
    if let Some(reason) = &disk.blocked {
        return Err(format!("/dev/{} にはインストールできません: {reason}", disk.name));
    }
    {
        let mut st = status_cell().lock().unwrap();
        *st = InstallStatus {
            phase: "running".into(),
            stage: "開始しています...".into(),
            percent: 0,
            message: String::new(),
            log: Vec::new(),
            target: disk.name.clone(),
        };
    }
    let target = disk.name.clone();
    std::thread::spawn(move || match install(&target, migrate) {
        Ok(()) => {
            let mut st = status_cell().lock().unwrap();
            st.phase = "done".into();
            st.percent = 100;
            st.stage = "インストール完了".into();
            st.message = "インストールが完了しました。再起動して、ブートメニューで内蔵ディスクを選んでください（USBは抜いても構いません）。Secure Bootはオフのままにしてください。".into();
            println!("[installer] done: /dev/{target}");
        }
        Err(e) => {
            let mut st = status_cell().lock().unwrap();
            st.phase = "failed".into();
            st.stage = "インストール失敗".into();
            st.message = format!(
                "{e}\n起動ディスクには何も書き込んでいません。TokiOSはこのまま使い続けられます。"
            );
            eprintln!("[installer] failed: {e}");
        }
    });
    Ok(())
}

// ------------------------------------------------------------ install ------

struct Layout {
    esp: (u64, u64),
    data: (u64, u64),
}

fn plan_layout(disk_bytes: u64) -> Layout {
    let usable_end = disk_bytes - ALIGN;
    let esp_start = ALIGN;
    let esp_end = esp_start + ESP_BYTES;
    Layout {
        esp: (esp_start, ESP_BYTES),
        data: (esp_end, usable_end - esp_end),
    }
}

pub fn layout_summary(disk_bytes: u64) -> String {
    let l = plan_layout(disk_bytes);
    format!(
        "ESP {} (A/Bスロット) / data {} (ext4)",
        fmt_size(l.esp.1),
        fmt_size(l.data.1)
    )
}

fn part_dev(disk: &str, index: u32) -> String {
    if disk.chars().last().map(|c| c.is_ascii_digit()).unwrap_or(false) {
        format!("/dev/{disk}p{index}")
    } else {
        format!("/dev/{disk}{index}")
    }
}

fn install(target: &str, migrate: bool) -> Result<(), String> {
    let disk = list_disks()
        .into_iter()
        .find(|d| d.name == target)
        .ok_or_else(|| format!("ディスク {target} が見つかりません"))?;
    if let Some(reason) = &disk.blocked {
        return Err(format!("/dev/{target} にはインストールできません: {reason}"));
    }
    if boot_disk().as_deref() == Some(target) {
        return Err("起動ディスクにはインストールできません".into());
    }
    let dev_path = format!("/dev/{target}");
    let layout = plan_layout(disk.size_bytes);
    log_line(format!(
        "target {dev_path} ({}, {}) layout: {}",
        disk.model,
        disk.size_label(),
        layout_summary(disk.size_bytes)
    ));

    set_stage("起動ESPを確認しています", 3);
    let esp_src = find_boot_esp()?;
    let esp_mnt = PathBuf::from("/mnt/tokios-esp-src");
    let _ = std::fs::create_dir_all(&esp_mnt);
    mount_ok(&esp_src, &esp_mnt, "vfat", true)
        .map_err(|e| format!("起動ESPをマウントできません: {e}"))?;
    let result = install_inner(target, &dev_path, &layout, migrate, &esp_mnt);
    let _ = crate::sys::umount_fs(&esp_mnt.to_string_lossy());
    result
}

fn find_boot_esp() -> Result<String, String> {
    let boot = boot_disk();
    let mut fallback = None;
    for (name, path, label) in crate::sys::scan_partitions_pub() {
        if label == crate::sys::ESP_LABEL {
            if let Some(b) = &boot {
                if crate::sys::parent_disk(&name) == *b {
                    return Ok(path);
                }
            }
            fallback = fallback.or(Some(path));
        }
    }
    fallback.ok_or_else(|| {
        "起動ESP（TOKIESP）が見つかりません。USB/イメージから起動した状態で実行してください".into()
    })
}

fn esp_has_payload(esp: &Path) -> bool {
    let pair = |dir: &Path| dir.join("vmlinuz").exists() && dir.join("initramfs.cpio.gz").exists();
    pair(&esp.join("slots/a")) || pair(&esp.join("slots/b"))
}

fn install_inner(
    target: &str,
    dev_path: &str,
    layout: &Layout,
    migrate: bool,
    esp_mnt: &Path,
) -> Result<(), String> {
    if !esp_mnt.join("EFI/BOOT/BOOTX64.EFI").exists() {
        return Err("起動ESPに EFI/BOOT/BOOTX64.EFI がありません".into());
    }
    if !esp_has_payload(esp_mnt) {
        return Err("起動ESPにカーネル/initramfs（slots/a・slots/b）がありません".into());
    }

    set_stage("パーティションテーブル (GPT) を書き込んでいます", 8);
    let disk_guid = write_gpt(dev_path, layout)?;
    crate::sys::reread_partition_table(dev_path);
    let esp_dev = part_dev(target, 1);
    let data_dev = part_dev(target, 2);
    for dev in [&esp_dev, &data_dev] {
        wait_for_device(dev)?;
    }

    set_stage("ESPをフォーマットしています (FAT32)", 18);
    run_tool(
        &["/sbin/mkfs.fat", "/usr/sbin/mkfs.fat", "/sbin/mkfs.vfat"],
        &["-F", "32", "-n", crate::sys::ESP_LABEL, &esp_dev],
    )?;
    set_stage("dataパーティションをフォーマットしています (ext4)", 35);
    run_tool(
        &["/sbin/mkfs.ext4", "/usr/sbin/mkfs.ext4"],
        &["-q", "-F", "-L", crate::sys::DATA_LABEL, &data_dev],
    )?;

    let esp_dst = PathBuf::from("/mnt/tokios-install-esp");
    let data_dst = PathBuf::from("/mnt/tokios-install-data");
    for d in [&esp_dst, &data_dst] {
        let _ = std::fs::create_dir_all(d);
    }
    let mount_all = (|| -> Result<(), String> {
        mount_ok(&esp_dev, &esp_dst, "vfat", false)
            .map_err(|e| format!("ESPをマウントできません: {e}"))?;
        mount_ok(&data_dev, &data_dst, "ext4", false)
            .map_err(|e| format!("dataをマウントできません: {e}"))?;
        Ok(())
    })();
    if let Err(e) = mount_all {
        let _ = crate::sys::umount_fs(&esp_dst.to_string_lossy());
        let _ = crate::sys::umount_fs(&data_dst.to_string_lossy());
        return Err(e);
    }

    let copy_result = (|| -> Result<(), String> {
        set_stage("ブートローダーとA/Bスロットをコピーしています", 55);
        copy_esp(esp_mnt, &esp_dst, &disk_guid)?;
        if migrate {
            set_stage("設定・履歴・証明書 (data) をコピーしています", 80);
            // Flush history + settings before copying /data.
            crate::history::flush();
            copy_tree(Path::new("/data"), &data_dst)?;
        } else {
            set_stage("初期データを配置しています", 80);
            let _ = std::fs::write(
                data_dst.join("README-data.txt"),
                "TokiOS data partition (settings.conf, chrony driftfile, history.csv, tls certificate).\n",
            );
        }
        set_stage("書き込みを確定しています (sync)", 92);
        crate::sys::sync_disks();
        Ok(())
    })();
    let _ = crate::sys::umount_fs(&data_dst.to_string_lossy());
    let _ = crate::sys::umount_fs(&esp_dst.to_string_lossy());
    copy_result?;

    set_stage("インストール結果を検証しています", 97);
    verify_install(&esp_dev, &data_dev, migrate)?;
    crate::sys::sync_disks();
    set_stage("完了", 100);
    Ok(())
}

fn mount_ok(dev: &str, mnt: &Path, fstype: &str, readonly: bool) -> Result<(), String> {
    let flags = crate::sys::MS_NOSUID
        | crate::sys::MS_NODEV
        | crate::sys::MS_NOEXEC
        | if readonly { crate::sys::MS_RDONLY } else { crate::sys::MS_SYNCHRONOUS };
    let data = if fstype == "vfat" {
        Some("iocharset=utf8,umask=022")
    } else {
        None
    };
    if crate::sys::mount_fs(dev, &mnt.to_string_lossy(), fstype, flags, data) {
        Ok(())
    } else {
        Err(format!("mount {dev} ({fstype}) に失敗しました"))
    }
}

fn wait_for_device(dev: &str) -> Result<(), String> {
    for _ in 0..50 {
        if Path::new(dev).exists() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Err(format!("パーティション {dev} が現れませんでした"))
}

fn run_tool(candidates: &[&str], args: &[&str]) -> Result<(), String> {
    let program = candidates
        .iter()
        .find(|p| Path::new(p).exists())
        .ok_or_else(|| format!("フォーマットツールが見つかりません: {}", candidates.join(", ")))?;
    log_line(format!("run {program} {}", args.join(" ")));
    // PID 1 reaper may collect this child before wait() sees it;
    // recover the exit code from the reaper's record.
    let log_path = format!("/tmp/tokios-mkfs-{}.log", std::process::id());
    let log_file = std::fs::File::create(&log_path)
        .map_err(|e| format!("{program} のログを作れません: {e}"))?;
    let log_file2 = log_file
        .try_clone()
        .map_err(|e| format!("{program} のログを作れません: {e}"))?;
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdout(log_file)
        .stderr(log_file2)
        .spawn()
        .map_err(|e| format!("{program} を実行できません: {e}"))?;
    let pid = child.id() as i32;
    let exit_code: i32 = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(_) => {
                let mut found = None;
                for _ in 0..50 {
                    if let Some(raw) = crate::sys::reaped_status(pid) {
                        found = Some(raw);
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                match found {
                    Some(raw) if raw & 0x7f == 0 => break (raw >> 8) & 0xff,
                    Some(raw) => break -(raw & 0x7f),
                    None => return Err(format!("{program} の終了状態を確認できませんでした")),
                }
            }
        }
    };
    let output = std::fs::read_to_string(&log_path).unwrap_or_default();
    let _ = std::fs::remove_file(&log_path);
    for line in output.lines() {
        if !line.trim().is_empty() {
            log_line(line.trim().to_string());
        }
    }
    if exit_code != 0 {
        return Err(format!(
            "{} が失敗しました (exit {}): {}",
            program,
            exit_code,
            output.trim().chars().take(300).collect::<String>()
        ));
    }
    Ok(())
}

fn copy_esp(src: &Path, dst: &Path, disk_guid: &str) -> Result<(), String> {
    copy_tree(&src.join("EFI"), &dst.join("EFI"))?;
    for dir in ["slots", "tokios"] {
        if src.join(dir).is_dir() {
            copy_tree(&src.join(dir), &dst.join(dir))?;
        }
    }
    for file in ["README.txt"] {
        let from = src.join(file);
        if from.exists() {
            copy_file(&from, &dst.join(file))?;
        }
    }
    // Loader entries: same as boot image, tokios.disk= rewritten
    // to the target disk GUID.
    let entries_dst = dst.join("loader/entries");
    std::fs::create_dir_all(&entries_dst).map_err(|e| format!("loaderフォルダ作成失敗: {e}"))?;
    let entries_src = src.join("loader/entries");
    let mut wrote = 0;
    if let Ok(read) = std::fs::read_dir(&entries_src) {
        for entry in read.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".conf") {
                continue;
            }
            let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
            let mut out = String::new();
            for line in text.lines() {
                if line.starts_with("options") {
                    let mut tokens: Vec<String> = line
                        .split_whitespace()
                        .filter(|tok| !tok.starts_with("tokios.disk="))
                        .map(|tok| tok.to_string())
                        .collect();
                    tokens.push(format!("tokios.disk={disk_guid}"));
                    out.push_str(&tokens.join(" "));
                    out.push('\n');
                } else {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            std::fs::write(entries_dst.join(&name), out)
                .map_err(|e| format!("ブートエントリ書き込み失敗: {e}"))?;
            wrote += 1;
        }
    }
    if wrote == 0 {
        return Err("起動ESPにブートエントリがありません".into());
    }
    let loader_conf = src.join("loader/loader.conf");
    if loader_conf.exists() {
        copy_file(&loader_conf, &dst.join("loader/loader.conf"))?;
    } else {
        let _ = std::fs::write(
            dst.join("loader/loader.conf"),
            "timeout 3\ndefault tokios-a.conf\nconsole-mode keep\n",
        );
    }
    Ok(())
}

fn copy_file(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("フォルダ作成失敗: {e}"))?;
    }
    let mut from =
        std::fs::File::open(src).map_err(|e| format!("{} を開けません: {e}", src.display()))?;
    let mut to =
        std::fs::File::create(dst).map_err(|e| format!("{} を作成できません: {e}", dst.display()))?;
    std::io::copy(&mut from, &mut to).map_err(|e| format!("{} のコピー失敗: {e}", src.display()))?;
    to.sync_all().ok();
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("フォルダ作成失敗: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata(src) {
            crate::sys::chown_path(&dst.to_string_lossy(), meta.uid(), meta.gid());
        }
    }
    let entries =
        std::fs::read_dir(src).map_err(|e| format!("{} を読めません: {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("コピー失敗: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".tmp-") || name == "lost+found" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let meta = std::fs::symlink_metadata(&from)
            .map_err(|e| format!("{} の情報取得失敗: {e}", from.display()))?;
        if meta.is_dir() {
            copy_tree(&from, &to)?;
        } else if meta.is_file() {
            copy_file(&from, &to)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                let mode = meta.permissions().mode() & 0o777;
                let _ = std::fs::set_permissions(&to, std::fs::Permissions::from_mode(mode));
                crate::sys::chown_path(&to.to_string_lossy(), meta.uid(), meta.gid());
            }
        }
    }
    Ok(())
}

fn verify_install(esp_dev: &str, data_dev: &str, migrate: bool) -> Result<(), String> {
    for (dev, want) in [
        (esp_dev, crate::sys::ESP_LABEL),
        (data_dev, crate::sys::DATA_LABEL),
    ] {
        let name = dev.trim_start_matches("/dev/");
        let label = crate::sys::partition_label_of(name);
        if label != want {
            return Err(format!("検証失敗: {dev} のラベルが {label:?}（期待 {want}）"));
        }
    }
    let mnt = PathBuf::from("/mnt/tokios-verify");
    let _ = std::fs::create_dir_all(&mnt);
    mount_ok(esp_dev, &mnt, "vfat", true)
        .map_err(|e| format!("検証用マウント失敗 ({esp_dev}): {e}"))?;
    let ok = mnt.join("EFI/BOOT/BOOTX64.EFI").exists() && esp_has_payload(&mnt);
    let _ = crate::sys::umount_fs(&mnt.to_string_lossy());
    if !ok {
        return Err(format!("検証失敗: {esp_dev} にブートファイルがありません"));
    }
    if migrate && Path::new("/data/settings.conf").exists() {
        mount_ok(data_dev, &mnt, "ext4", true)
            .map_err(|e| format!("検証用マウント失敗 ({data_dev}): {e}"))?;
        let ok = mnt.join("settings.conf").exists();
        let _ = crate::sys::umount_fs(&mnt.to_string_lossy());
        if !ok {
            return Err("検証失敗: 移行したsettings.confがありません".into());
        }
    }
    log_line("verify ok: labels + boot files".into());
    Ok(())
}

// ---------------------------------------------------------------- GPT ------

const GUID_ESP: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
const GUID_LINUX_FS: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";

fn guid_bytes(text: &str) -> [u8; 16] {
    let hex: String = text.chars().filter(|c| *c != '-').collect();
    let raw: Vec<u8> = (0..16)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0))
        .collect();
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&[raw[3], raw[2], raw[1], raw[0]]);
    out[4..6].copy_from_slice(&[raw[5], raw[4]]);
    out[6..8].copy_from_slice(&[raw[7], raw[6]]);
    out[8..16].copy_from_slice(&raw[8..16]);
    out
}

fn random_guid() -> ([u8; 16], String) {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut bytes);
    } else {
        let t = crate::state::unix_now() as u64 ^ (std::process::id() as u64) << 32;
        bytes[..8].copy_from_slice(&t.to_le_bytes());
        bytes[8..].copy_from_slice(&(t ^ 0x9e3779b97f4a7c15).to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let text = format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[3], bytes[2], bytes[1], bytes[0],
        bytes[5], bytes[4],
        bytes[7], bytes[6],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    );
    (bytes, text)
}

fn write_gpt(dev_path: &str, layout: &Layout) -> Result<String, String> {
    const SECTOR: u64 = 512;
    let mut dev = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dev_path)
        .map_err(|e| format!("{dev_path} を開けません: {e}"))?;
    let disk_bytes = dev
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("ディスクサイズ取得失敗: {e}"))?;
    if disk_bytes < MIN_DISK_BYTES {
        return Err(format!(
            "ディスクが小さすぎます（{}、最低 {}）",
            fmt_size(disk_bytes),
            fmt_size(MIN_DISK_BYTES)
        ));
    }
    let total_sectors = disk_bytes / SECTOR;
    let (disk_guid_bytes, disk_guid_text) = random_guid();

    let parts: [(&str, (u64, u64), &str); 2] = [
        (GUID_ESP, layout.esp, "ESP"),
        (GUID_LINUX_FS, layout.data, "data"),
    ];
    let mut entries = vec![0u8; 128 * 128];
    for (i, (type_guid, (start, size), name)) in parts.iter().enumerate() {
        let off = i * 128;
        entries[off..off + 16].copy_from_slice(&guid_bytes(type_guid));
        let (unique, _) = random_guid();
        entries[off + 16..off + 32].copy_from_slice(&unique);
        entries[off + 32..off + 40].copy_from_slice(&(start / SECTOR).to_le_bytes());
        entries[off + 40..off + 48]
            .copy_from_slice(&((start + size) / SECTOR - 1).to_le_bytes());
        for (j, ch) in name.encode_utf16().enumerate() {
            entries[off + 56 + j * 2..off + 58 + j * 2].copy_from_slice(&ch.to_le_bytes());
        }
    }
    let entries_crc = crate::zip::crc32(&entries);

    let header = |current_lba: u64, backup_lba: u64, entries_lba: u64| -> Vec<u8> {
        let mut h = vec![0u8; SECTOR as usize];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x00010000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&current_lba.to_le_bytes());
        h[32..40].copy_from_slice(&backup_lba.to_le_bytes());
        h[40..48].copy_from_slice(&34u64.to_le_bytes());
        h[48..56].copy_from_slice(&(total_sectors - 34).to_le_bytes());
        h[56..72].copy_from_slice(&disk_guid_bytes);
        h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crate::zip::crc32(&h[..92]);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    };

    let mut mbr = vec![0u8; SECTOR as usize];
    mbr[446 + 4] = 0xEE;
    mbr[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    let mbr_size = (total_sectors - 1).min(0xFFFF_FFFF) as u32;
    mbr[446 + 12..446 + 16].copy_from_slice(&mbr_size.to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;

    let write_at = |dev: &mut std::fs::File, offset: u64, data: &[u8]| -> Result<(), String> {
        dev.seek(SeekFrom::Start(offset))
            .and_then(|_| dev.write_all(data))
            .map_err(|e| format!("GPT書き込み失敗: {e}"))
    };
    write_at(&mut dev, 0, &mbr)?;
    write_at(&mut dev, SECTOR, &header(1, total_sectors - 1, 2))?;
    write_at(&mut dev, 2 * SECTOR, &entries)?;
    write_at(&mut dev, (total_sectors - 33) * SECTOR, &entries)?;
    write_at(
        &mut dev,
        (total_sectors - 1) * SECTOR,
        &header(total_sectors - 1, 1, total_sectors - 33),
    )?;
    dev.sync_all().map_err(|e| format!("GPT同期失敗: {e}"))?;
    log_line(format!("GPT written, disk guid {disk_guid_text}"));
    Ok(disk_guid_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_fits_min_disk() {
        let l = plan_layout(MIN_DISK_BYTES);
        assert_eq!(l.esp.1, ESP_BYTES);
        assert!(l.data.1 > 512 * 1024 * 1024);
        assert!(l.data.0 + l.data.1 <= MIN_DISK_BYTES);
    }

    #[test]
    fn part_dev_naming() {
        assert_eq!(part_dev("sda", 1), "/dev/sda1");
        assert_eq!(part_dev("nvme0n1", 2), "/dev/nvme0n1p2");
        assert_eq!(part_dev("vdb", 2), "/dev/vdb2");
    }
}
