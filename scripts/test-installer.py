#!/usr/bin/env python3
"""TokiOS installer QEMU test (virtio + SATA targets).

For each bus type: boot the starter image with a blank 2 GiB target
disk attached, change a setting via the Web GUI (migration marker),
drive the GUI installer with the keyboard (0 = installer app,
Down = select eligible disk, C = erase acknowledgement,
Enter = install, Y = confirm dialog), wait for completion, shut
down, then boot the target disk ALONE and verify the Web GUI comes
up and the migrated setting is present.

Safeguards exercised: the boot disk is listed as blocked (Down only
cycles eligible disks), install requires the acknowledgement check
plus the confirmation dialog.

Usage: python3 scripts/test-installer.py [virtio|sata|both]
"""

import http.client
import re
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import time
import urllib.parse
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
HTTPS_PORT = 18444
checks = 0
failures = []


def check(name, ok, detail=""):
    global checks
    checks += 1
    print(f"  {'PASS' if ok else 'FAIL'} {name}" + (f" ({detail})" if detail else ""))
    if not ok:
        failures.append(name)


class Web:
    def __init__(self):
        self.cookie = None

    def request(self, method, path, body=None):
        ctx = ssl._create_unverified_context()
        conn = http.client.HTTPSConnection("127.0.0.1", HTTPS_PORT,
                                           timeout=30, context=ctx)
        headers = {}
        if self.cookie:
            headers["Cookie"] = self.cookie
        if body is not None:
            headers["Content-Type"] = "application/x-www-form-urlencoded"
        conn.request(method, path, body=body, headers=headers)
        resp = conn.getresponse()
        text = resp.read().decode("utf-8", "replace")
        set_cookie = resp.getheader("Set-Cookie")
        if set_cookie and "tokios_session=" in set_cookie:
            self.cookie = set_cookie.split(";")[0]
        location = resp.getheader("Location")
        conn.close()
        return resp.status, text, location


def wait_for(fn, timeout, desc):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            last = fn()
            if last:
                return last
        except Exception:
            pass
        time.sleep(1)
    raise RuntimeError(f"timeout waiting for {desc} (last={last!r})")


def run_case(bus):
    print(f"=== installer case: {bus} ===")
    image = ROOT / "build/tokios-v0.3.1.img"
    ovmf_dirs = [Path("/usr/share/OVMF"),
                 Path.home() / "workspace/.tools-root/usr/share/OVMF"]
    ovmf_code = next((d / "OVMF_CODE_4M.fd" for d in ovmf_dirs
                      if (d / "OVMF_CODE_4M.fd").exists()), ovmf_dirs[0] / "OVMF_CODE_4M.fd")
    ovmf_vars = ovmf_code.parent / "OVMF_VARS_4M.fd"
    work = Path(tempfile.mkdtemp(prefix=f"tokios-inst-{bus}-", dir=ROOT / "build"))
    boot_disk = work / "boot.img"
    target = work / "target.img"
    subprocess.run(["cp", "--sparse=always", str(image), str(boot_disk)], check=True)
    with open(target, "wb") as fh:
        fh.truncate(2 * 1024**3)
    vars_file = work / "OVMF_VARS.fd"
    shutil.copyfile(ovmf_vars, vars_file)
    serial = work / "serial.log"
    monitor_path = work / "monitor.sock"
    print(f"work dir: {work}")

    def serial_text():
        return serial.read_text(errors="replace") if serial.exists() else ""

    def monitor_cmd(cmd):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.connect(str(monitor_path))
            s.settimeout(5)
            s.recv(4096)
            s.sendall((cmd + "\n").encode())
            time.sleep(0.5)
            try:
                return s.recv(4096).decode(errors="replace")
            except socket.timeout:
                return ""

    def sendkey(key):
        monitor_cmd(f"sendkey {key}")
        time.sleep(0.5)

    def boot(disks):
        args = [
            "qemu-system-x86_64",
            "-machine", "pc", "-m", "512", "-smp", "2",
            "-drive", f"if=pflash,format=raw,readonly=on,file={ovmf_code}",
            "-drive", f"if=pflash,format=raw,file={vars_file}",
        ]
        for path, iface in disks:
            args += ["-drive", f"file={path},format=raw,if={iface}"]
        args += [
            "-netdev", f"user,id=net0,hostfwd=tcp::{HTTPS_PORT}-:8443",
            "-device", "virtio-net-pci,netdev=net0",
            "-device", "virtio-rng-pci",
            "-vga", "std",
            "-device", "qemu-xhci,id=xhci",
            "-device", "usb-tablet,bus=xhci.0",
            "-device", "usb-kbd,bus=xhci.0",
            "-display", "none",
            "-serial", f"file:{serial}",
            "-monitor", f"unix:{monitor_path},server,nowait",
        ]
        return subprocess.Popen(args, stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL)

    def login(web):
        wait_for(lambda: web.request("GET", "/login")[0] == 200, 180, "web GUI")
        pin = re.findall(r"\[web\] PIN: (\d{6})", serial_text())[-1]
        status, _t, _l = web.request("POST", "/login", f"pin={pin}")
        return status == 303

    target_iface = "virtio" if bus == "virtio" else "ide"
    qemu = boot([(boot_disk, "virtio"), (target, target_iface)])
    try:
        web = Web()
        check(f"{bus}: boot + login", login(web))
        # Migration marker: change hostname via settings.
        status, text, _l = web.request("GET", "/settings")
        csrf = re.search(r'name="csrf" value="([0-9a-f]+)"', text).group(1)
        form = urllib.parse.urlencode({
            "csrf": csrf, "hostname": "tokios-inst-test",
            "upstream": "ntp.nict.jp,pool.ntp.org",
            "allow_lan": "192.168.0.0/16,10.0.0.0/8,172.16.0.0/12,127.0.0.1/32",
            "gps_device": "auto",
            "pps_offset_us": "0", "antenna_delay_ns": "0",
            "web_port": "8080", "https_port": "8443", "tz_offset_min": "540",
            "web_enabled": "1", "web_https": "1", "hwtimestamp": "1",
        })
        status, _t, _l = web.request("POST", "/settings", form)
        check(f"{bus}: marker setting saved", status == 303, f"status={status}")
        time.sleep(2)

        # Drive the installer GUI: 0, Down (eligible only), C, Enter, Y.
        sendkey("0")
        wait_for(lambda: "[gui] open app=installer" in serial_text(), 15, "installer open")
        check(f"{bus}: installer app opens", True)
        time.sleep(2)  # disk list snapshot
        sendkey("down")
        wait_for(lambda: "[gui] installer select /dev/" in serial_text(), 15, "disk select")
        sel = re.findall(r"\[gui\] installer select /dev/(\S+)", serial_text())[-1]
        print(f"  selected target: /dev/{sel}")
        check(f"{bus}: eligible disk selected (boot disk excluded)",
              sel in ("vdb", "sda"), f"sel={sel}")
        # Enter without acknowledgement must NOT start the install.
        sendkey("ret")
        time.sleep(1.5)
        check(f"{bus}: install blocked without erase acknowledgement",
              "[installer] done" not in serial_text()
              and "[gui] installer start" not in serial_text())
        sendkey("c")
        sendkey("ret")
        time.sleep(1.0)
        check(f"{bus}: confirmation dialog required",
              "[gui] installer start" not in serial_text())
        sendkey("y")
        wait_for(lambda: "[installer] done:" in serial_text()
                 or "[installer] failed:" in serial_text(), 300, "install finish")
        check(f"{bus}: install completed", "[installer] done:" in serial_text(),
              serial_text().splitlines()[-1] if serial_text() else "")
        # Shutdown via GUI: S + Y.
        sendkey("s")
        time.sleep(0.8)
        sendkey("y")
        try:
            qemu.wait(timeout=60)
            check(f"{bus}: shutdown after install", True)
        except subprocess.TimeoutExpired:
            check(f"{bus}: shutdown after install", False, "timeout")
            qemu.kill()
    finally:
        if qemu.poll() is None:
            qemu.kill()

    # Boot the target alone.
    serial.unlink(missing_ok=True)
    qemu = boot([(target, target_iface)])
    try:
        web = Web()
        check(f"{bus}: installed disk boots standalone + login", login(web))
        status, text, _l = web.request("GET", "/settings")
        check(f"{bus}: migrated hostname present", "tokios-inst-test" in text)
        status, text, _l = web.request("GET", "/update")
        check(f"{bus}: installed slot A current", "スロットAで起動中" in text)
        status, text, _l = web.request("GET", "/settings")
        csrf = re.search(r'name="csrf" value="([0-9a-f]+)"', text).group(1)
        status, _t, _l = web.request("POST", "/action/shutdown", f"csrf={csrf}")
        check(f"{bus}: shutdown accepted", status == 200)
        qemu.wait(timeout=60)
        check(f"{bus}: QEMU exited", True)
    finally:
        if qemu.poll() is None:
            qemu.kill()
        print("---- serial log (tail) ----")
        print("\n".join(serial_text().splitlines()[-25:]))


def main():
    which = sys.argv[1] if len(sys.argv) > 1 else "both"
    for bus in (["virtio", "sata"] if which == "both" else [which]):
        run_case(bus)
    print(f"\n{checks - len(failures)}/{checks} checks passed")
    if failures:
        print("FAILURES:", failures)
        sys.exit(1)


if __name__ == "__main__":
    main()
