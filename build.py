#!/usr/bin/env python3
"""Build TokiOS (時OS): kernel + initramfs + bootable disk image (+ zip).

Borrowed from Alpine Linux: linux-lts kernel + curated driver modules
(storage / wired NICs / USB serial for GPS / PPS), systemd-boot EFI
binary, chrony (time discipline + NTP serving), gpsd (GPS receiver),
pps-tools and tzdata. Everything else is ours: the Rust /init binary
(PID 1 + DHCP + module autoloading + master-clock GUI + web GUI).

Disk image layout (GPT, UEFI boot):
  p1 ESP   256 MiB FAT32  label TOKIESP   bootloader + A/B slots
                                          (slots/a, slots/b)
  p2 data  512 MiB ext4   label TOKIDATA  /data: settings, chrony
                                          driftfile, history, TLS cert

Usage:
  python3 build.py            # kernel + initramfs + build/tokios-*.img
  python3 build.py --zip      # also copy .img next to the project and
                              # build the Windows QEMU starter zip there
  python3 build.py --no-image # kernel + initramfs only
  python3 build.py --no-cargo # reuse the already-built Rust binary

Requires: python3, cargo with x86_64-unknown-linux-musl target,
mkfs.vfat + mtools, mkfs.ext4, network to dl-cdn.alpinelinux.org.
Downloads are cached in build/cache/.
"""

import binascii
import datetime
import gzip
import hashlib
import io
import os
import shutil
import struct
import subprocess
import sys
import tarfile
import urllib.request
import uuid
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
BUILD = ROOT / "build"
CACHE = BUILD / "cache"
ROOTFS = BUILD / "rootfs"
VERSION = "0.3.0"

ALPINE_BRANCH = "v3.25"
ALPINE_BASE = f"https://dl-cdn.alpinelinux.org/alpine/{ALPINE_BRANCH}"
ARCH = "x86_64"

# chrony + gpsd + pps-tools: the borrowed timekeeping core.
# Dependencies are resolved from the Alpine package index.
TIME_PACKAGES = [
    "chrony",
    "gpsd",
    "pps-tools",
    "tzdata",
    # Installer formats the target ESP/data partitions with these.
    "dosfstools",
    "e2fsprogs",
]

# Kernel: generic real-hardware build (not linux-virt). Modules are
# shipped decompressed; build.py resolves the dependency closure of the
# seed drivers below from modules.dep, and our init autoloads by modalias
# (modules.alias) at boot, so the same image works on arbitrary PCs.
KERNEL_PACKAGE = "linux-lts"
BOOTLOADER_PACKAGE = "systemd-boot"  # EFI binary only, no systemd userland

FIRMWARE_PACKAGES = [
    "linux-firmware-rtl_nic",  # Realtek r8169/r8125 etc.
    "linux-firmware-tigon",    # Broadcom tg3
    "linux-firmware-bnx2",     # Broadcom NetXtreme II
]

MODULE_SEEDS = [
    # core / misc
    "af_packet",        # raw packet socket for the DHCP client
    "virtio_pci", "virtio_rng", "rng_core",
    "usbhid", "hid_generic", "evdev",  # USB keyboard on real hardware
    # GUI console input: PS/2 mouse (USB HID + evdev already above).
    # Display deliberately uses the firmware framebuffer (efifb/
    # simpledrm, built into the kernel): loading a DRM driver such as
    # bochs takes over the aperture without a modeset and leaves a
    # black screen, while the firmware GOP scanout is already live.
    "psmouse", "mousedev",
    # GPS serial (FTDI/CP210x/CH340/PL2303/CDC-ACM) + PPS on DCD
    "usbserial", "ftdi_sio", "cp210x", "ch341", "pl2303", "cdc_acm",
    "pps_ldisc",
    # filesystems for the persistent partitions
    "vfat", "ext4", "nls_cp437", "nls_iso8859_1", "nls_utf8", "crc32c_cryptoapi",
    # storage: SATA/AHCI, IDE, NVMe, USB, MMC/SD, virtio
    "ahci", "ata_piix", "ata_generic", "sata_nv", "sata_sil", "sata_sil24",
    "sata_via", "sata_uli", "pata_amd", "pata_via", "pata_sis", "pata_atiixp",
    "nvme", "virtio_blk", "virtio_scsi", "sd_mod", "sr_mod",
    "xhci_pci", "ehci_pci", "uhci_hcd", "ohci_pci", "usb_storage", "uas",
    "mmc_block", "sdhci_pci",
    # wired NICs: Intel, Realtek, Broadcom, Qualcomm/Atheros, Marvell,
    # NVIDIA, VIA, SiS, virtio, USB Ethernet dongles. (Wi-Fi is not
    # supported; see README.)
    "virtio_net", "e1000", "e1000e", "igb", "igc", "ixgbe", "i40e",
    "r8169", "realtek", "tg3", "bnx2", "atlantic", "alx", "sky2",
    "forcedeth", "8139cp", "8139too", "pcnet32", "e100", "via_rhine",
    "sis900", "cdc_ether", "asix", "ax88179_178a", "r8152", "smsc95xx",
]

# Disk image layout (MiB). scripts/test-qemu.py mirrors these numbers.
ESP_MIB, DATA_MIB = 256, 512
ESP_LABEL, DATA_LABEL = "TOKIESP", "TOKIDATA"


def fetch(url: str, dest: Path) -> Path:
    if dest.exists() and dest.stat().st_size > 0:
        return dest
    dest.parent.mkdir(parents=True, exist_ok=True)
    print(f"  download {url}")
    tmp = dest.with_suffix(dest.suffix + ".part")
    with urllib.request.urlopen(url) as resp, open(tmp, "wb") as out:
        shutil.copyfileobj(resp, out)
    tmp.rename(dest)
    return dest


def parse_index(data: bytes, repo: str, packages: dict, provides: dict) -> None:
    text = data.decode("utf-8", "replace")
    for block in text.strip().split("\n\n"):
        fields = {}
        for line in block.splitlines():
            if len(line) > 2 and line[1] == ":":
                fields[line[0]] = line[2:]
        name = fields.get("P")
        if not name:
            continue
        fields["repo"] = repo
        # First index wins for a given name (main before community).
        packages.setdefault(name, fields)
        for prov in fields.get("p", "").split():
            provides.setdefault(prov.split("=")[0], fields)


def load_indexes() -> tuple[dict, dict]:
    packages: dict = {}
    provides: dict = {}
    for repo in ("main", "community"):
        url = f"{ALPINE_BASE}/{repo}/{ARCH}/APKINDEX.tar.gz"
        path = fetch(url, CACHE / f"APKINDEX-{ALPINE_BRANCH}-{repo}.tar.gz")
        with tarfile.open(path) as tar:
            member = tar.extractfile("APKINDEX")
            assert member is not None
            parse_index(member.read(), repo, packages, provides)
    return packages, provides


def resolve(wanted: list[str], packages: dict, provides: dict) -> list[dict]:
    """Resolve package names + so: dependencies to a flat package list."""
    chosen: dict[str, dict] = {}
    queue = list(wanted)
    while queue:
        name = queue.pop(0)
        name = name.lstrip("!")
        if name.startswith("/"):
            continue  # e.g. /bin/sh: deliberately no shell in TokiOS
        for op in ("=", ">", "<", "~"):
            name = name.split(op)[0]
        pkg = packages.get(name) or provides.get(name)
        if pkg is None:
            raise SystemExit(f"package not found in Alpine {ALPINE_BRANCH} index: {name}")
        if pkg["P"] in chosen:
            continue
        chosen[pkg["P"]] = pkg
        queue.extend(pkg.get("D", "").split())
    return sorted(chosen.values(), key=lambda p: p["P"])


def download_package(pkg: dict) -> Path:
    filename = f"{pkg['P']}-{pkg['V']}.apk"
    url = f"{ALPINE_BASE}/{pkg['repo']}/{ARCH}/{filename}"
    return fetch(url, CACHE / filename)


def extract_apk(apk: Path, dest: Path) -> None:
    """Extract an .apk (a tar.gz) into dest, skipping package metadata."""
    with tarfile.open(apk) as tar:
        for member in tar.getmembers():
            name = member.name
            if name.startswith("."):
                continue  # .PKGINFO, .SIGN.*, install scripts
            target = dest / name
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
                os.chmod(target, member.mode)
            elif member.issym():
                target.parent.mkdir(parents=True, exist_ok=True)
                if target.exists() or target.is_symlink():
                    target.unlink()
                os.symlink(member.linkname, target)
            elif member.islnk():
                target.parent.mkdir(parents=True, exist_ok=True)
                source = dest / member.linkname
                if target.exists():
                    target.unlink()
                if source.exists():
                    os.link(source, target)
            elif member.isfile():
                target.parent.mkdir(parents=True, exist_ok=True)
                data = tar.extractfile(member)
                assert data is not None
                with open(target, "wb") as out:
                    shutil.copyfileobj(data, out)
                os.chmod(target, member.mode)


def ensure_musl_sysroot() -> Path:
    """Alpine musl-dev headers, needed to compile ring (rustls crypto)
    for the musl target with clang. Cached under build/musl-sysroot."""
    sysroot = BUILD / "musl-sysroot"
    if (sysroot / "usr/include/stdio.h").exists():
        return sysroot
    packages, provides = load_indexes()
    pkgs = resolve(["musl-dev"], packages, provides)
    print("  fetching musl-dev headers for ring/musl build")
    if sysroot.exists():
        shutil.rmtree(sysroot)
    sysroot.mkdir(parents=True)
    for pkg in pkgs:  # musl + musl-dev (headers and crt files)
        extract_apk(download_package(pkg), sysroot)
    return sysroot


def build_rust_binary() -> Path:
    binary = ROOT / "target/x86_64-unknown-linux-musl/release/tokios"
    if "--no-cargo" in sys.argv and binary.exists():
        print("  reusing existing Rust binary (--no-cargo)")
        return binary
    cargo = shutil.which("cargo") or str(Path.home() / ".cargo/bin/cargo")
    print("  cargo build --release --target x86_64-unknown-linux-musl")
    # ring (rustls crypto for the HTTPS Web GUI) compiles C for musl:
    # clang with the Alpine musl-dev sysroot headers.
    sysroot = ensure_musl_sysroot()
    env = dict(os.environ)
    env["CC_x86_64_unknown_linux_musl"] = shutil.which("clang") or "clang"
    env["CFLAGS_x86_64_unknown_linux_musl"] = (
        f"--target=x86_64-linux-musl --sysroot={sysroot} "
        f"-isystem {sysroot}/usr/include"
    )
    env.setdefault("CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld")
    subprocess.run(
        [cargo, "build", "--release", "--target", "x86_64-unknown-linux-musl"],
        cwd=ROOT,
        check=True,
        env=env,
    )
    return binary


def write_cpio_gz(rootfs: Path, dest: Path) -> None:
    """Write a newc-format cpio archive, gzip-compressed. No external cpio."""
    entries: list[tuple[Path, str]] = []
    for dirpath, dirnames, filenames in os.walk(rootfs):
        dirnames.sort()
        for name in sorted(dirnames + filenames):
            full = Path(dirpath) / name
            rel = full.relative_to(rootfs).as_posix()
            entries.append((full, rel))
    entries.sort(key=lambda e: e[1])

    out = io.BytesIO()
    ino = 1
    for full, rel in entries:
        st = full.lstat()
        if full.is_symlink():
            data = os.readlink(full).encode()
            mode = 0o120777
        elif full.is_dir():
            data = b""
            mode = 0o040000 | (st.st_mode & 0o7777)
        else:
            data = full.read_bytes()
            mode = 0o100000 | (st.st_mode & 0o7777)
        name_bytes = rel.encode() + b"\0"
        header = (
            b"070701"
            + b"".join(
                f"{value:08x}".encode()
                for value in (
                    ino, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0,
                    len(name_bytes), 0,
                )
            )
        )
        out.write(header)
        out.write(name_bytes)
        out.write(b"\0" * ((4 - (110 + len(name_bytes)) % 4) % 4))
        out.write(data)
        out.write(b"\0" * ((4 - len(data) % 4) % 4))
        ino += 1
    # Trailer
    name_bytes = b"TRAILER!!!\0"
    header = b"070701" + b"".join(
        f"{value:08x}".encode()
        for value in (0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, len(name_bytes), 0)
    )
    out.write(header)
    out.write(name_bytes)
    out.write(b"\0" * ((4 - (110 + len(name_bytes)) % 4) % 4))

    dest.parent.mkdir(parents=True, exist_ok=True)
    with open(dest, "wb") as fh:
        with gzip.GzipFile(filename="", mode="wb", fileobj=fh, compresslevel=9, mtime=0) as gz:
            gz.write(out.getvalue())


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def norm_module(name: str) -> str:
    return name.removesuffix(".ko").replace("-", "_")


def extract_kernel(kernel_apk: Path) -> tuple[str, list[str]]:
    """Kernel image + dependency closure of MODULE_SEEDS into the rootfs.

    Modules are stored decompressed under lib/modules/<kver>/ with a
    filtered modules.dep / modules.alias, which our init parses for
    modalias-based autoloading on arbitrary hardware.
    """
    with tarfile.open(kernel_apk) as tar:
        members = {m.name: m for m in tar.getmembers() if m.isfile()}
        dep_member = next(
            name for name in members
            if name.startswith("lib/modules/") and name.endswith("/modules.dep")
        )
        kver = dep_member.split("/")[2]
        prefix = f"lib/modules/{kver}/"
        dep_text = tar.extractfile(members[dep_member]).read().decode()
        alias_text = tar.extractfile(members[prefix + "modules.alias"]).read().decode()

        deps: dict[str, list[str]] = {}
        for line in dep_text.splitlines():
            if ":" not in line:
                continue
            path, rest = line.split(":", 1)
            deps[path.strip()] = rest.split()

        by_name: dict[str, str] = {}
        for path in deps:
            by_name.setdefault(norm_module(path.rsplit("/", 1)[-1].removesuffix(".gz")), path)

        closure: set[str] = set()
        stack: list[str] = []
        missing = []
        for seed in MODULE_SEEDS:
            path = by_name.get(norm_module(seed))
            if path is None:
                missing.append(seed)
            else:
                stack.append(path)
        if missing:
            raise SystemExit(f"seed modules not in {KERNEL_PACKAGE}: {missing}")
        while stack:
            path = stack.pop()
            if path in closure:
                continue
            closure.add(path)
            stack.extend(deps.get(path, []))

        # Kernel image
        data = tar.extractfile(members["boot/vmlinuz-lts"])
        assert data is not None
        with open(BUILD / "vmlinuz", "wb") as out:
            shutil.copyfileobj(data, out)

        # Modules, decompressed, keeping their relative paths
        names = []
        total = 0
        for rel in sorted(closure):
            member = members[prefix + rel]
            data = tar.extractfile(member)
            assert data is not None
            raw = gzip.decompress(data.read())
            dest = ROOTFS / "lib/modules" / kver / rel.removesuffix(".gz")
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(raw)
            total += len(raw)
            names.append(norm_module(rel.rsplit("/", 1)[-1].removesuffix(".gz")))

        # Filtered modules.dep / modules.alias for the init autoloader
        module_dir = ROOTFS / "lib/modules" / kver
        dep_lines = [
            line.replace(".ko.gz", ".ko")
            for line in dep_text.splitlines()
            if ":" in line and line.split(":", 1)[0].strip() in closure
        ]
        (module_dir / "modules.dep").write_text("\n".join(dep_lines) + "\n")
        name_set = set(names)
        alias_lines = [
            line for line in alias_text.splitlines()
            if len(line.split()) == 3 and norm_module(line.split()[2]) in name_set
        ]
        (module_dir / "modules.alias").write_text("\n".join(alias_lines) + "\n")

    print(f"  kernel {kver}: {len(names)} modules ({total:,} bytes decompressed), "
          f"{len(alias_lines)} modalias patterns")
    return kver, sorted(names)


def extract_bootloader(pkg: dict) -> Path:
    staging = BUILD / "bootloader-pkg"
    if staging.exists():
        shutil.rmtree(staging)
    staging.mkdir(parents=True)
    extract_apk(download_package(pkg), staging)
    efi = staging / "usr/lib/systemd/boot/efi/systemd-bootx64.efi"
    if not efi.exists():
        raise SystemExit(f"systemd-boot EFI binary not found in {pkg['P']}")
    return efi


def run_tool(argv: list[str], **kwargs) -> None:
    if shutil.which(argv[0]) is None:
        raise SystemExit(
            f"required build tool not found: {argv[0]} "
            "(install dosfstools, mtools and e2fsprogs)"
        )
    subprocess.run(argv, check=True, **kwargs)


def make_fat_image(staging: Path, label: str, mib: int, dest: Path) -> None:
    with open(dest, "wb") as fh:
        fh.truncate(mib * 1024 * 1024)
    run_tool(["mkfs.vfat", "-F", "32", "-n", label, str(dest)],
             stdout=subprocess.DEVNULL)
    env = dict(os.environ, MTOOLS_SKIP_CHECK="1")
    for entry in sorted(staging.iterdir()):
        run_tool(["mcopy", "-i", str(dest), "-s", str(entry), "::/"], env=env)


def make_ext4_image(staging: Path, label: str, mib: int, dest: Path) -> None:
    with open(dest, "wb") as fh:
        fh.truncate(mib * 1024 * 1024)
    run_tool(["mkfs.ext4", "-q", "-F", "-L", label, "-d", str(staging), str(dest)],
             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


# GPT type GUIDs
GPT_ESP = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
GPT_BASIC_DATA = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"
GPT_LINUX_FS = "0FC63DAF-8483-4772-8E79-3D69D8477DE4"


def write_disk_image(partitions: list[tuple[Path, str, str]], dest: Path) -> None:
    """Assemble a GPT disk image from partition image files.

    partitions: list of (image file, GPT type GUID, partition name).
    Partitions are 1 MiB aligned in the given order.
    """
    sector = 512
    align = 2048  # sectors (1 MiB)
    layout = []
    start = align
    for path, type_guid, name in partitions:
        sectors = path.stat().st_size // sector
        layout.append((path, type_guid, name, start, start + sectors - 1))
        start += sectors
        start = (start + align - 1) // align * align
    total_sectors = start + align  # room for the backup GPT

    entries = b""
    for _path, type_guid, name, first, last in layout:
        unique = uuid.uuid5(uuid.NAMESPACE_DNS, f"tokios-{VERSION}-{name}")
        entries += (
            uuid.UUID(type_guid).bytes_le
            + unique.bytes_le
            + struct.pack("<QQQ", first, last, 0)
            + name.encode("utf-16-le").ljust(72, b"\0")
        )
    entries = entries.ljust(128 * 128, b"\0")
    entries_crc = binascii.crc32(entries) & 0xFFFFFFFF
    disk_guid = uuid.uuid5(uuid.NAMESPACE_DNS, f"tokios-{VERSION}-disk")

    def header(my_lba: int, alt_lba: int, entries_lba: int) -> bytes:
        head = struct.pack(
            "<8sIIIIQQQQ16sQIII",
            b"EFI PART", 0x00010000, 92, 0, 0,
            my_lba, alt_lba, 34, total_sectors - 34,
            disk_guid.bytes_le, entries_lba, 128, 128, entries_crc,
        )
        crc = binascii.crc32(head) & 0xFFFFFFFF
        head = head[:16] + struct.pack("<I", crc) + head[20:]
        return head.ljust(sector, b"\0")

    # Protective MBR
    mbr = bytearray(sector)
    mbr[446 + 4] = 0xEE
    struct.pack_into("<II", mbr, 446 + 8, 1, min(total_sectors - 1, 0xFFFFFFFF))
    mbr[510:512] = b"\x55\xaa"

    with open(dest, "wb") as img:
        img.truncate(total_sectors * sector)
        img.seek(0)
        img.write(mbr)
        img.seek(sector)
        img.write(header(1, total_sectors - 1, 2))
        img.seek(2 * sector)
        img.write(entries)
        for path, _guid, _name, first, _last in layout:
            img.seek(first * sector)
            with open(path, "rb") as part:
                # Skip all-zero chunks so the image stays sparse on disk
                # (logical size is unchanged; zip/gz compress it anyway).
                while True:
                    chunk = part.read(1024 * 1024)
                    if not chunk:
                        break
                    if chunk.count(0) == len(chunk):
                        img.seek(len(chunk), io.SEEK_CUR)
                    else:
                        img.write(chunk)
        img.seek((total_sectors - 33) * sector)
        img.write(entries)
        img.seek((total_sectors - 1) * sector)
        img.write(header(total_sectors - 1, 1, total_sectors - 33))


ESP_README = """TokiOS (時OS) v{version} ブートパーティション (ESP)
================================================

このパーティションにはブートローダー (systemd-boot) と A/B 2スロット
(slots/a, slots/b) のLinuxカーネル・initramfs が入っています。
更新は非アクティブ側スロットに書かれ、失敗時は自動で戻ります。
通常は触る必要はありません。

設定・chronyのdriftfile・オフセット履歴は TOKIDATA パーティション
(ext4、Windowsからは見えません) にあります。

実機で起動しない場合は、BIOS/UEFI設定で Secure Boot をオフにし、
ブートメニューからこのUSB/ディスクを選んでください。起動メニューで
"fallback (noapic)" を選ぶと、割り込みまわりの相性問題を避けられます。
"""

DATA_README = """TokiOS データパーティション (TOKIDATA, ext4)
/data にマウントされます。settings.conf (設定)、chrony/ (生成された
chrony.conf、driftfile、ダンプ)、history.csv (オフセット履歴) が
保存されます。Web GUI (本体画面のPINでログイン) から設定できます。
"""


def build_disk_image(kernel: Path, initramfs: Path, bootloader: Path) -> Path:
    staging = BUILD / "image-staging"
    if staging.exists():
        shutil.rmtree(staging)
    esp = staging / "esp"
    (esp / "EFI/BOOT").mkdir(parents=True)
    (esp / "loader/entries").mkdir(parents=True)
    (esp / "slots/a").mkdir(parents=True)
    (esp / "tokios").mkdir(parents=True)
    shutil.copy2(bootloader, esp / "EFI/BOOT/BOOTX64.EFI")
    shutil.copy2(kernel, esp / "slots/a/vmlinuz")
    shutil.copy2(initramfs, esp / "slots/a/initramfs.cpio.gz")
    (esp / "slots/a/version.txt").write_text(VERSION + "\n")
    (esp / "tokios/update-state.conf").write_text(
        "current=a\nprevious=\npending=\ntries=0\nlast=\n"
    )
    (esp / "loader/loader.conf").write_text(
        "timeout 3\ndefault tokios-a.conf\nconsole-mode keep\n"
    )
    base_options = "console=tty0 console=ttyS0,115200 quiet loglevel=3"
    (esp / "loader/entries/tokios-a.conf").write_text(
        f"title TokiOS v{VERSION} (slot A)\n"
        "linux /slots/a/vmlinuz\n"
        "initrd /slots/a/initramfs.cpio.gz\n"
        f"options {base_options} tokios.slot=a\n"
    )
    # Fallback for machines with IO-APIC/timer trouble and odd firmware.
    (esp / "loader/entries/tokios-fallback.conf").write_text(
        f"title TokiOS v{VERSION} fallback (noapic)\n"
        "linux /slots/a/vmlinuz\n"
        "initrd /slots/a/initramfs.cpio.gz\n"
        f"options {base_options} noapic tokios.slot=a\n"
    )
    # Text-console entry: no GUI (headless / odd displays).
    (esp / "loader/entries/tokios-nogui.conf").write_text(
        f"title TokiOS v{VERSION} nogui (text console)\n"
        "linux /slots/a/vmlinuz\n"
        "initrd /slots/a/initramfs.cpio.gz\n"
        f"options {base_options} tokios.nogui tokios.slot=a\n"
    )
    (esp / "README.txt").write_text(ESP_README.format(version=VERSION))

    data = staging / "data"
    data.mkdir(parents=True)
    (data / "README-data.txt").write_text(DATA_README)

    esp_img = staging / "esp.img"
    data_img = staging / "data.img"
    make_fat_image(esp, ESP_LABEL, ESP_MIB, esp_img)
    make_ext4_image(data, DATA_LABEL, DATA_MIB, data_img)

    image = BUILD / f"tokios-v{VERSION}.img"
    write_disk_image(
        [(esp_img, GPT_ESP, "ESP"),
         (data_img, GPT_LINUX_FS, "data")],
        image,
    )
    return image


def find_ovmf() -> tuple[Path, Path] | None:
    """Locate OVMF firmware to bundle in the Windows starter (so the
    starter boots the disk image under UEFI without depending on the
    exact QEMU install layout)."""
    candidates = [
        (Path("/usr/share/OVMF/OVMF_CODE_4M.fd"), Path("/usr/share/OVMF/OVMF_VARS_4M.fd")),
        (Path.home() / "workspace/.tools-root/usr/share/OVMF/OVMF_CODE_4M.fd",
         Path.home() / "workspace/.tools-root/usr/share/OVMF/OVMF_VARS_4M.fd"),
        (Path("/usr/share/OVMF/OVMF_CODE.fd"), Path("/usr/share/OVMF/OVMF_VARS.fd")),
        (Path("/usr/share/edk2/x64/OVMF_CODE.fd"), Path("/usr/share/edk2/x64/OVMF_VARS.fd")),
    ]
    env_dir = os.environ.get("TOKIOS_OVMF_DIR")
    if env_dir:
        candidates.insert(0, (Path(env_dir) / "OVMF_CODE.fd",
                              Path(env_dir) / "OVMF_VARS.fd"))
    for code, vars_template in candidates:
        if code.exists() and vars_template.exists():
            return code, vars_template
    return None


def main() -> None:
    BUILD.mkdir(parents=True, exist_ok=True)
    print(f"TokiOS v{VERSION} build (Alpine {ALPINE_BRANCH} packages)")

    print("[1/6] resolving packages")
    packages, provides = load_indexes()
    time_pkgs = resolve(TIME_PACKAGES, packages, provides)
    # Only the kernel image + modules are taken from linux-lts; its
    # package dependencies (initramfs tooling, all firmware) are not needed.
    kernel_pkg = packages[KERNEL_PACKAGE]
    bootloader_pkg = packages[BOOTLOADER_PACKAGE]
    firmware_pkgs = [packages[name] for name in FIRMWARE_PACKAGES]
    for pkg in time_pkgs:
        print(f"  {pkg['P']} {pkg['V']} ({pkg['repo']})")
    print(f"  {kernel_pkg['P']} {kernel_pkg['V']} ({kernel_pkg['repo']}) - kernel + drivers only")
    print(f"  {bootloader_pkg['P']} {bootloader_pkg['V']} - EFI binary only")
    for pkg in firmware_pkgs:
        print(f"  {pkg['P']} {pkg['V']} - NIC firmware")

    print("[2/6] downloading + extracting chrony/gpsd userland")
    if ROOTFS.exists():
        shutil.rmtree(ROOTFS)
    ROOTFS.mkdir(parents=True)
    for pkg in time_pkgs:
        extract_apk(download_package(pkg), ROOTFS)
    for pkg in firmware_pkgs:
        extract_apk(download_package(pkg), ROOTFS)
    # Init calls these exact paths; fail loudly if Alpine moves them.
    for tool in ("usr/sbin/chronyd", "usr/bin/chronyc", "usr/sbin/gpsd",
                 "sbin/mkfs.fat", "sbin/mkfs.ext4"):
        if not (ROOTFS / tool).exists():
            raise SystemExit(f"required tool missing after extract: {tool}")
    # No shell in TokiOS: drop anything a package dragged in.
    for shell in ("bin/sh", "bin/ash", "bin/busybox"):
        p = ROOTFS / shell
        if p.exists() or p.is_symlink():
            p.unlink()

    print("[3/6] kernel image + driver modules (generic PC hardware)")
    kver, module_names = extract_kernel(download_package(kernel_pkg))
    bootloader = extract_bootloader(bootloader_pkg)

    print("[4/6] assembling rootfs (our init + config)")
    binary = build_rust_binary()
    shutil.copy2(binary, ROOTFS / "init")
    os.chmod(ROOTFS / "init", 0o755)
    (ROOTFS / "etc").mkdir(exist_ok=True)
    (ROOTFS / "etc/hostname").write_text("tokios\n")
    (ROOTFS / "etc/hosts").write_text("127.0.0.1 localhost tokios\n::1 localhost\n")
    (ROOTFS / "etc/resolv.conf").write_text("")  # filled in by DHCP at boot
    # chronyd drops privileges to the chrony user (uid/gid 123).
    (ROOTFS / "etc/passwd").write_text(
        "root:x:0:0:root:/root:/bin/false\n"
        "chrony:x:123:123:chrony:/var/lib/chrony:/bin/false\n"
        "nobody:x:65534:65534:nobody:/:/bin/false\n"
    )
    (ROOTFS / "etc/group").write_text(
        "root:x:0:\nchrony:x:123:\nnogroup:x:65534:\n"
    )
    for d in ("proc", "sys", "dev", "tmp", "run", "data", "root",
              "var/lib/chrony", "run/chrony"):
        (ROOTFS / d).mkdir(parents=True, exist_ok=True)
    for dirpath, dirnames, filenames in os.walk(ROOTFS):
        os.chmod(dirpath, 0o755)
        for name in filenames:
            full = Path(dirpath) / name
            if full.is_symlink():
                continue
            mode = full.stat().st_mode & 0o777
            os.chmod(full, mode | 0o444 | (0o111 if mode & 0o100 else 0))
    os.chmod(ROOTFS / "tmp", 0o1777)
    os.chmod(ROOTFS / "data", 0o755)

    print("[5/6] packing initramfs")
    initramfs = BUILD / "initramfs.cpio.gz"
    write_cpio_gz(ROOTFS, initramfs)
    kernel = BUILD / "vmlinuz"
    print(f"  kernel:    {kernel} ({kernel.stat().st_size:,} bytes) sha256={sha256(kernel)[:16]}...")
    print(f"  initramfs: {initramfs} ({initramfs.stat().st_size:,} bytes) sha256={sha256(initramfs)[:16]}...")
    print(f"  init bin:  {binary.stat().st_size:,} bytes (static musl, x86-64 baseline)")
    print(f"  drivers:   {len(module_names)} modules for kernel {kver}")

    image = None
    if "--no-image" not in sys.argv:
        print("[6/6] building bootable disk image (GPT: ESP + data)")
        image = build_disk_image(kernel, initramfs, bootloader)
        print(f"  image:     {image} ({image.stat().st_size:,} bytes)")

    if "--zip" in sys.argv:
        if image is None:
            raise SystemExit("--zip needs the disk image; drop --no-image")
        image_copy = ROOT.parent / image.name
        if shutil.which("cp"):
            subprocess.run(["cp", "--sparse=always", str(image), str(image_copy)],
                           check=True)
        else:
            shutil.copy2(image, image_copy)
        gz_path = ROOT.parent / (image.name + ".gz")
        with open(image, "rb") as src, gzip.open(gz_path, "wb", compresslevel=9) as dst:
            shutil.copyfileobj(src, dst, length=1024 * 1024)
        # A/B update package: stored (uncompressed) zip entries only,
        # manifest with SHA-256 of both payloads. Applied via the
        # Web GUI update page to the inactive slot.
        update_path = ROOT.parent / f"tokios-v{VERSION}-update.zip"
        manifest = (
            f"version={VERSION}\n"
            f"vmlinuz_sha256={sha256(kernel)}\n"
            f"initramfs_sha256={sha256(initramfs)}\n"
        )
        with zipfile.ZipFile(update_path, "w", zipfile.ZIP_STORED) as z:
            z.writestr("manifest.txt", manifest)
            z.write(kernel, "vmlinuz")
            z.write(initramfs, "initramfs.cpio.gz")
        print(f"  update pkg:{update_path} ({update_path.stat().st_size:,} bytes)")
        zip_path = ROOT.parent / f"tokios-v{VERSION}-qemu-windows.zip"
        folder = f"tokios-v{VERSION}"
        ovmf = find_ovmf()
        with zipfile.ZipFile(zip_path, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
            z.write(image, f"{folder}/{image.name}")
            bat = (ROOT / "packaging/run-qemu-windows.bat").read_bytes()
            bat = bat.replace(b"\r\n", b"\n").replace(b"\n", b"\r\n")
            z.writestr(f"{folder}/run-qemu-windows.bat", bat)
            z.write(ROOT / "packaging/README-windows.txt", f"{folder}/README-windows.txt")
            z.write(update_path, f"{folder}/{update_path.name}")
            if ovmf is not None:
                z.write(ovmf[0], f"{folder}/OVMF_CODE.fd")
                z.write(ovmf[1], f"{folder}/OVMF_VARS_TEMPLATE.fd")
        print(f"  image copy:{image_copy} ({image_copy.stat().st_size:,} bytes)")
        print(f"  image gz:  {gz_path} ({gz_path.stat().st_size:,} bytes)")
        print(f"  zip:       {zip_path} ({zip_path.stat().st_size:,} bytes)"
              + ("" if ovmf else "  [WARNING: no OVMF found to bundle]"))


if __name__ == "__main__":
    main()
