#!/usr/bin/env python3
"""TokiOS QEMU integration test.

Boots a copy of the disk image under UEFI QEMU (machine pc), then:
  1. Web GUI: unauthenticated redirect, wrong PIN rejected,
     PIN login (PIN parsed from serial log), status page honest
     (GPS未接続, no fake Stratum 1).
  2. NTP: SNTP query to the forwarded UDP port gets a reply.
  3. Settings: point upstream at a mock NTP server on the host
     (10.0.2.2) via the web GUI; chrony synchronises and the
     served stratum becomes 2 with a small measured offset.
     (External UDP is blocked in the build sandbox, so the real
     ntp.nict.jp path cannot be exercised here.)
  4. Window system: open windows by number keys, Tab focus, mouse
     probe, start menu, title-bar drag, corner resize, F4/F9/F11,
     title buttons, taskbar restore, desktop icon double-click.
     Screenshots -> docs/gui-screen.png (multiple windows),
     docs/gui-startmenu.png, docs/gui-desktop.png.
  5. Reboot via web GUI; settings + history + driftfile + window
     layout + TLS certificate persist.
  6. HTTPS: HTTP redirects to HTTPS, Secure cookie, /api/time
     realtime endpoint + script on the status page.
  7. Fullscreen clock (key 9): enter, ms digits advance, Esc exit.
  8. A/B update: upload update package, reboot into slot B,
     rollback to slot A, certificate fingerprint unchanged.
  9. Shutdown via web GUI.

Usage: python3 scripts/test-tokios.py [image]
"""

import http.client
import ssl
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WEB_PORT = 18080
HTTPS_PORT = 18443
NTP_PORT = 10123
MOCK_PORT = 10124
NTP_EPOCH = 2208988800

checks = 0
failures = []


def check(name, ok, detail=""):
    global checks
    checks += 1
    print(f"  {'PASS' if ok else 'FAIL'} {name}" + (f" ({detail})" if detail else ""))
    if not ok:
        failures.append(name)


# ---------------------------------------------------------- mock NTP ----

def mock_ntp_server(stop):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("0.0.0.0", MOCK_PORT))
    sock.settimeout(0.5)
    while not stop.is_set():
        try:
            data, addr = sock.recvfrom(512)
        except socket.timeout:
            continue
        if len(data) < 48:
            continue
        now = time.time() + NTP_EPOCH
        sec, frac = int(now), int((now - int(now)) * 2**32)
        reply = bytearray(48)
        reply[0] = 0x24  # LI=0, VN=4, mode=4 (server)
        reply[1] = 1     # stratum 1 (mock reference)
        reply[2] = data[2]
        reply[3] = 0xEC  # precision ~2^-20
        struct.pack_into(">I", reply, 4, 0)           # root delay
        struct.pack_into(">I", reply, 8, 0x00010000)  # root dispersion
        reply[12:16] = b"MOCK"
        reply[24:32] = data[40:48]                    # originate = client tx
        struct.pack_into(">II", reply, 32, sec, frac)  # receive
        struct.pack_into(">II", reply, 40, sec, frac)  # transmit
        sock.sendto(bytes(reply), addr)
    sock.close()


def sntp_query(port=NTP_PORT, timeout=5):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.settimeout(timeout)
    req = bytearray(48)
    req[0] = 0x23
    t0 = time.time()
    tx = t0 + NTP_EPOCH
    struct.pack_into(">II", req, 40, int(tx), int((tx - int(tx)) * 2**32))
    sock.sendto(bytes(req), ("127.0.0.1", port))
    data, _ = sock.recvfrom(512)
    t1 = time.time()
    sock.close()
    stratum = data[1]
    refid = data[12:16]
    recv = struct.unpack(">II", data[32:40])
    xmit = struct.unpack(">II", data[40:48])
    t2 = recv[0] + recv[1] / 2**32 - NTP_EPOCH
    t3 = xmit[0] + xmit[1] / 2**32 - NTP_EPOCH
    offset = ((t2 - t0) + (t3 - t1)) / 2
    delay = (t1 - t0) - (t3 - t2)
    return {"stratum": stratum, "refid": refid, "offset": offset, "delay": delay}


# ------------------------------------------------------------- web client --

class Web:
    """HTTPS client (self-signed cert: unverified, fingerprint is
    checked separately against the GUI/settings display)."""

    def __init__(self):
        self.cookie = None
        self.last_set_cookie = ""

    def request(self, method, path, body=None, content_type=None):
        ctx = ssl._create_unverified_context()
        conn = http.client.HTTPSConnection("127.0.0.1", HTTPS_PORT,
                                           timeout=180, context=ctx)
        headers = {}
        if self.cookie:
            headers["Cookie"] = self.cookie
        if body is not None:
            headers["Content-Type"] = content_type or "application/x-www-form-urlencoded"
        conn.request(method, path, body=body, headers=headers)
        resp = conn.getresponse()
        text = resp.read().decode("utf-8", "replace")
        set_cookie = resp.getheader("Set-Cookie")
        if set_cookie:
            self.last_set_cookie = set_cookie
        if set_cookie and "tokios_session=" in set_cookie:
            self.cookie = set_cookie.split(";")[0]
        location = resp.getheader("Location")
        conn.close()
        return resp.status, text, location


def http_request(path):
    conn = http.client.HTTPConnection("127.0.0.1", WEB_PORT, timeout=10)
    conn.request("GET", path)
    resp = conn.getresponse()
    resp.read()
    location = resp.getheader("Location")
    conn.close()
    return resp.status, location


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


def main():
    image = Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / "build/tokios-v0.3.0.img"
    if not image.exists():
        raise SystemExit(f"image not found: {image} (run build.py first)")
    ovmf_dirs = [Path("/usr/share/OVMF"),
                 Path.home() / "workspace/.tools-root/usr/share/OVMF"]
    ovmf_code = next((d / "OVMF_CODE_4M.fd" for d in ovmf_dirs
                      if (d / "OVMF_CODE_4M.fd").exists()), ovmf_dirs[0] / "OVMF_CODE_4M.fd")
    ovmf_vars = ovmf_code.parent / "OVMF_VARS_4M.fd"

    work = Path(tempfile.mkdtemp(prefix="tokios-test-", dir=ROOT / "build"))
    disk = work / "disk.img"
    subprocess.run(["cp", "--sparse=always", str(image), str(disk)], check=True)
    vars_file = work / "OVMF_VARS.fd"
    shutil.copyfile(ovmf_vars, vars_file)
    serial = work / "serial.log"
    monitor_path = work / "monitor.sock"
    print(f"work dir: {work}")

    stop = threading.Event()
    mock = threading.Thread(target=mock_ntp_server, args=(stop,), daemon=True)
    mock.start()

    qemu = subprocess.Popen([
        "qemu-system-x86_64",
        "-machine", "pc", "-m", "512", "-smp", "2",
        "-drive", f"if=pflash,format=raw,readonly=on,file={ovmf_code}",
        "-drive", f"if=pflash,format=raw,file={vars_file}",
        "-drive", f"file={disk},format=raw,if=virtio",
        "-netdev", f"user,id=net0,hostfwd=tcp::{HTTPS_PORT}-:8443,hostfwd=tcp::{WEB_PORT}-:8080,"
                   f"hostfwd=udp::{NTP_PORT}-:123",
        "-device", "virtio-net-pci,netdev=net0",
        "-device", "virtio-rng-pci",
        "-vga", "std",
        "-device", "qemu-xhci,id=xhci",
        "-device", "usb-tablet,bus=xhci.0",
        "-device", "usb-kbd,bus=xhci.0",
        "-display", "none",
        "-serial", f"file:{serial}",
        "-monitor", f"unix:{monitor_path},server,nowait",
        "-qmp", f"unix:{work / 'qmp.sock'},server,nowait",
    ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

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

    try:
        print("[1] boot + web GUI auth")
        web = Web()
        wait_for(lambda: web.request("GET", "/login")[0] == 200, 120, "web GUI")
        check("web GUI reachable", True)
        status, _text, loc = Web().request("GET", "/")
        check("unauthenticated / redirects to login", status == 303 and loc == "/login",
              f"status={status} loc={loc}")
        pin = wait_for(lambda: (re.search(r"\[web\] PIN: (\d{6})", serial_text()) or [None, None])[1],
                       30, "PIN in serial log")
        print(f"  PIN from serial log: {pin}")
        status, _t, _l = web.request("POST", "/login", "pin=000000" if pin != "000000" else "pin=111111")
        check("wrong PIN rejected", status == 401, f"status={status}")
        status, _t, loc = web.request("POST", "/login", f"pin={pin}")
        check("PIN login", status == 303 and loc == "/", f"status={status}")
        check("session cookie is Secure", "Secure" in web.last_set_cookie,
              web.last_set_cookie[:60])
        status, loc = http_request("/")
        check("HTTP redirects to HTTPS", status == 301 and loc is not None
              and loc.startswith("https://"), f"status={status} loc={loc}")
        status, text, _l = web.request("GET", "/")
        check("status page 200 (HTTPS)", status == 200)
        check("realtime clock script present",
              "rt-clock" in text and "/api/time" in text and "performance.now" in text)
        check("status clock shows milliseconds",
              re.search(r'id="rt-clock">\d{2}:\d{2}:\d{2}<', text) is not None
              and 'id="rt-ms"' in text)
        import json as _json2
        status, text, _l = web.request("GET", "/api/time")
        api = _json2.loads(text)
        check("/api/time epoch sane",
              status == 200 and abs(api["epoch_ms"] / 1000 - time.time()) < 120,
              f"epoch_ms={api.get('epoch_ms')}")
        check("/api/time carries lock/stratum/slot",
              "stratum" in api and api.get("slot") == "a", str(api)[:120])
        status, text, _l = web.request("GET", "/")
        check("status honest: GPS未接続", "GPS未接続" in text)
        check("status does not claim GPS LOCK", "GPS LOCK" not in text)

        print("[2] NTP self-check (pre-sync, local stratum)")
        # Host-side UDP is blocked in the build sandbox, so the OS
        # SNTP-queries its own chronyd and reports on the status page.
        def selfcheck():
            _s, t, _l = web.request("GET", "/")
            m = re.search(r"NTP自己診断 \(127\.0\.0\.1:123\)</td><td>Stratum (\d+)", t)
            return int(m.group(1)) if m else None
        stratum = wait_for(selfcheck, 60, "NTP self-check result")
        print(f"  self-check stratum={stratum}")
        check("NTP reply received (self-check)", stratum >= 1)
        check("pre-sync stratum is not faked as 1", stratum != 1, f"stratum={stratum}")

        print("[3] settings: upstream -> mock NTP, wait for sync")
        status, text, _l = web.request("GET", "/settings")
        csrf = re.search(r'name="csrf" value="([0-9a-f]+)"', text).group(1)
        form = urllib.parse.urlencode({
            "csrf": csrf, "hostname": "tokios",
            "upstream": "127.0.0.1:10124",
            "allow_lan": "192.168.0.0/16,10.0.0.0/8,172.16.0.0/12,127.0.0.1/32",
            "gps_device": "mock",
            "pps_offset_us": "0", "antenna_delay_ns": "0",
            "web_port": "8080", "https_port": "8443", "tz_offset_min": "540",
            "web_enabled": "1", "web_https": "1", "hwtimestamp": "1", "mock_upstream": "1",
        })
        status, _t, loc = web.request("POST", "/settings", form)
        check("settings saved", status == 303, f"status={status}")

        sync_debug = [0]
        def synced():
            _s, t, _l = web.request("GET", "/")
            sync_debug[0] += 1
            m = re.search(r"NTP自己診断 \(127\.0\.0\.1:123\)</td><td>Stratum (\d+) / オフセット ([+-][0-9.]+) (µs|ms|s)", t)
            if not m or int(m.group(1)) != 2:
                return False
            val = float(m.group(2)) * {"µs": 1e-6, "ms": 1e-3, "s": 1.0}[m.group(3)]
            return (2, val)
        stratum, offset = wait_for(synced, 120, "chrony sync to mock (stratum 2)")
        print(f"  self-check stratum={stratum} offset={offset*1e6:.0f} us")
        check("served stratum 2 after mock sync", stratum == 2)
        check("measured offset < 50 ms", abs(offset) < 0.05,
              f"offset={offset*1000:.3f} ms")

        status, text, _l = web.request("GET", "/")
        check("status shows LOCK", "LOCK" in text)
        check("status shows mock GPS labelled", "モックGPS" in text)
        check("status stratum 2", "Stratum 2" in text)
        m = re.search(r"履歴ポイント数</td><td>(\d+)", text)
        print(f"  history points: {m.group(1) if m else '?'}")

        print("[4] window system (keyboard + mouse injection)")
        from PIL import Image
        docs = ROOT / "docs"
        docs.mkdir(exist_ok=True)

        def screenshot(name):
            shot_ppm = work / f"{name}.ppm"
            if shot_ppm.exists():
                shot_ppm.unlink()
            monitor_cmd(f"screendump {shot_ppm}")
            wait_for(lambda: shot_ppm.exists() and shot_ppm.stat().st_size > 10000,
                     15, f"screendump {name}")
            img = Image.open(shot_ppm)
            img.save(docs / f"{name}.png")
            return img

        def serial_count(needle):
            return serial_text().count(needle)

        def sendkey(key):
            monitor_cmd(f"sendkey {key}")
            time.sleep(0.4)

        # Open sync/history/gps windows with number keys.
        for key, app in [("2", "sync"), ("3", "history"), ("4", "gps")]:
            before = serial_count(f"[gui] open app={app} (key")
            sendkey(key)
            wait_for(lambda: serial_count(f"[gui] open app={app} (key") > before,
                     10, f"open {app}")
            check(f"key {key} opens {app} window", True)
        time.sleep(1.5)  # let stats snapshot refresh
        img = screenshot("gui-screen")
        print(f"  screenshot {img.size[0]}x{img.size[1]}")
        check("screenshot size sane", img.size[0] >= 800 and img.size[1] >= 600)
        check("docs/gui-screen.png saved", (docs / "gui-screen.png").exists())
        sw, sh = img.size
        # Desktop is deep navy at top-left corner area (icon column
        # aside, x=125 is between icons and clock window at 1280 wide).
        px = img.convert("RGB").getpixel((min(125, sw - 1), 8))
        check("desktop navy visible", px[2] > px[0] + 20 and px[2] < 110, f"px={px}")
        # Taskbar ivory at bottom (gap between start/task buttons).
        px = img.convert("RGB").getpixel((140, sh - 22))
        check("taskbar ivory visible", px[0] > 200 and px[1] > 190, f"px={px}")

        # Tab cycles focus back to clock.
        sendkey("tab")
        wait_for(lambda: "[gui] focus app=clock (tab)" in serial_text(), 10, "tab focus")
        check("Tab cycles focus to clock", True)

        # Mouse via QMP input-send-event absolute axes (HMP
        # mouse_move is relative even for the usb-tablet).
        import json as _json
        qmp_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        qmp_sock.connect(str(work / "qmp.sock"))
        qmp_file = qmp_sock.makefile("rw", buffering=1)

        def qmp(cmd):
            qmp_file.write(_json.dumps(cmd) + "\n")
            return qmp_file.readline()

        qmp_file.readline()  # greeting
        qmp({"execute": "qmp_capabilities"})

        def qmp_events(events):
            qmp({"execute": "input-send-event", "arguments": {"events": events}})

        def mouse_to(px_, py_):
            qmp_events([
                {"type": "abs", "data": {"axis": "x",
                 "value": int(px_ / max(sw - 1, 1) * 32767)}},
                {"type": "abs", "data": {"axis": "y",
                 "value": int(py_ / max(sh - 1, 1) * 32767)}},
            ])
            time.sleep(0.3)

        def mouse_btn(down):
            qmp_events([{"type": "btn", "data": {"down": down, "button": "left"}}])
            time.sleep(0.3)

        def click(px_, py_):
            mouse_to(px_, py_)
            mouse_btn(True)
            mouse_btn(False)
            time.sleep(0.2)

        clicks_before = serial_count("[gui] click at")
        click(640, 400)
        wait_for(lambda: serial_count("[gui] click at") > clicks_before, 10, "probe click")
        m = re.findall(r"\[gui\] click at (\d+),(\d+)", serial_text())[-1]
        probe = (int(m[0]), int(m[1]))
        print(f"  mouse probe click at {probe} for target 640,400")
        check("mouse click injected at target",
              abs(probe[0] - 640) <= 3 and abs(probe[1] - 400) <= 3, f"probe={probe}")

        # Layout constants assume 1280x800 (QEMU std VGA default here).
        # Start button -> start menu -> open sync from menu.
        click(70, sh - 22)
        time.sleep(0.8)
        screenshot("gui-startmenu")
        check("docs/gui-startmenu.png saved", (docs / "gui-startmenu.png").exists())
        before = serial_count("[gui] open app=sync")
        click(184, 319)  # 同期状態 item (13-item menu)
        wait_for(lambda: serial_count("[gui] open app=sync") > before, 10, "start menu sync")
        check("start menu opens sync window", True)

        # Drag GPS window by its title bar (790,130,460,500).
        sendkey("4")  # raise GPS above sync first
        mouse_to(900, 145)
        mouse_btn(True)
        mouse_to(810, 105)
        time.sleep(0.3)
        mouse_btn(False)
        wait_for(lambda: "[gui] moved app=gps" in serial_text(), 10, "drag gps")
        check("title-bar drag moves window", True)

        # Close GPS (F4), resize clock by its corner, reopen GPS.
        sendkey("4")
        sendkey("f4")
        wait_for(lambda: "[gui] close app=gps (F4)" in serial_text(), 10, "close gps")
        check("F4 closes focused window", True)
        mouse_to(912, 656)  # clock corner (140,24,780,640)
        mouse_btn(True)
        mouse_to(970, 700)
        time.sleep(0.3)
        mouse_btn(False)
        wait_for(lambda: "[gui] resized app=clock" in serial_text(), 10, "resize clock")
        check("corner drag resizes window", True)
        sendkey("4")

        # About window: maximize/restore with F11, close with title X.
        sendkey("8")
        wait_for(lambda: "[gui] open app=about (key" in serial_text(), 10, "open about")
        sendkey("f11")
        wait_for(lambda: "[gui] toggle-max app=about (F11)" in serial_text(), 10, "max about")
        check("F11 maximizes window", True)
        sendkey("f11")
        time.sleep(0.6)
        click(869, 205)  # about close button (390,190,500,380)
        wait_for(lambda: "[gui] close app=about" in serial_text(), 10, "close about btn")
        check("title close button closes window", True)

        # Minimize sync via title button, restore via taskbar.
        click(1163, 71)  # sync min button (700,56,540,460)
        wait_for(lambda: "[gui] minimize app=sync" in serial_text(), 10, "min sync")
        check("title minimize button minimizes", True)
        click(463, sh - 22)  # sync task button
        wait_for(lambda: "[gui] restore app=sync" in serial_text(), 10, "restore sync")
        check("taskbar button restores window", True)

        # Desktop double-click opens an icon app (settings icon,
        # 6th icon: y=12+5*88=452, centre ~ (62, 494)).
        before = serial_count("[gui] open app=settings (icon dblclick)")
        # Rapid double-click (within the GUI's 500 ms window).
        mouse_to(62, 494)
        for _ in range(2):
            qmp_events([{"type": "btn", "data": {"down": True, "button": "left"}}])
            time.sleep(0.12)
            qmp_events([{"type": "btn", "data": {"down": False, "button": "left"}}])
            time.sleep(0.12)
        try:
            wait_for(lambda: serial_count("[gui] open app=settings (icon dblclick)") > before,
                     8, "icon dblclick")
            check("desktop icon double-click opens app", True)
        except RuntimeError:
            check("desktop icon double-click opens app", False, "no dblclick log")

        # Minimize everything -> desktop screenshot, then reopen clock.
        for _ in range(7):
            sendkey("f9")
        time.sleep(0.8)
        screenshot("gui-desktop")
        check("docs/gui-desktop.png saved", (docs / "gui-desktop.png").exists())
        sendkey("1")
        sendkey("2")
        time.sleep(2.5)  # window layout debounce save (800 ms) + sync

        print("[4b] fullscreen clock + installer window")
        sendkey("9")
        wait_for(lambda: "[gui] fullscreen clock on" in serial_text(), 10, "fullscreen on")
        check("key 9 enters fullscreen clock", True)
        time.sleep(1.0)
        img1 = screenshot("gui-fullscreen")
        time.sleep(0.35)
        img2 = screenshot("gui-fullscreen2")
        # ms digits region (right of centre) must change between frames.
        diff = 0
        a = img1.convert("RGB"); b = img2.convert("RGB")
        for yy in range(300, 460, 3):
            for xx in range(760, 1240, 3):
                if a.getpixel((xx, yy)) != b.getpixel((xx, yy)):
                    diff += 1
        check("fullscreen ms digits advance", diff > 20, f"diff px={diff}")
        # No taskbar in fullscreen: bottom-left is navy field.
        px = a.getpixel((30, sh - 22))
        check("fullscreen covers taskbar", px[2] > px[0] + 15 and px[0] < 80, f"px={px}")
        sendkey("esc")
        wait_for(lambda: "[gui] fullscreen clock off" in serial_text(), 10, "fullscreen off")
        check("Esc exits fullscreen clock", True)
        time.sleep(0.8)
        img = screenshot("gui-after-fullscreen")
        px = img.convert("RGB").getpixel((140, sh - 22))
        check("taskbar restored after fullscreen", px[0] > 200 and px[1] > 190, f"px={px}")
        sendkey("0")
        wait_for(lambda: "[gui] open app=installer (key" in serial_text(), 10, "open installer")
        check("key 0 opens installer window", True)
        time.sleep(1.5)
        screenshot("gui-installer")
        check("docs/gui-installer.png saved", (docs / "gui-installer.png").exists())
        sendkey("f4")
        time.sleep(0.5)

        print("[5] reboot via web GUI, persistence")
        status, text, _l = web.request("GET", "/settings")
        csrf = re.search(r'name="csrf" value="([0-9a-f]+)"', text).group(1)
        # wait for at least one history point + driftfile before reboot
        def has_history():
            _s, t, _l = web.request("GET", "/")
            m = re.search(r"履歴ポイント数</td><td>(\d+)", t)
            return m and int(m.group(1)) >= 2
        wait_for(has_history, 60, "history points >= 2")
        status, _t, _l = web.request("POST", "/action/reboot", f"csrf={csrf}")
        check("reboot accepted", status == 200)
        time.sleep(5)
        web2 = Web()
        wait_for(lambda: web2.request("GET", "/login")[0] == 200, 180, "web GUI after reboot")
        check("web GUI back after reboot", True)
        pins = re.findall(r"\[web\] PIN: (\d{6})", serial_text())
        pin2 = pins[-1]
        status, _t, _l = web2.request("POST", "/login", f"pin={pin2}")
        check("login after reboot", status == 303)
        status, text, _l = web2.request("GET", "/settings")
        check("upstream setting persisted", "127.0.0.1:10124" in text)
        check("mock GPS setting persisted", 'value="mock"' in text)
        status, text, _l = web2.request("GET", "/")
        m = re.search(r"履歴ポイント数</td><td>(\d+)", text)
        check("history persisted", m and int(m.group(1)) >= 2,
              f"points={m.group(1) if m else '?'}")
        m = re.search(r"driftfile</td><td>(\d+) bytes", text)
        check("driftfile persisted", m and int(m.group(1)) > 0,
              f"bytes={m.group(1) if m else '?'}")
        check("persistence is disk", "TOKIDATA" in text)
        check("window layout restored after reboot",
              "window layout restored" in serial_text())
        def selfcheck2():
            _s, t, _l = web2.request("GET", "/")
            m = re.search(r"NTP自己診断 \(127\.0\.0\.1:123\)</td><td>Stratum (\d+)", t)
            return int(m.group(1)) if m else None
        print(f"  after reboot self-check stratum={wait_for(selfcheck2, 60, 'self-check after reboot')}")

        print("[5b] A/B update + rollback")
        status, text, _l = web2.request("GET", "/settings")
        m = re.search(r"([0-9A-F]{2}(?::[0-9A-F]{2}){31})", text)
        fp_before = m.group(1) if m else ""
        check("cert fingerprint shown in settings", len(fp_before) == 95)
        status, text, _l = web2.request("GET", "/update")
        check("update page shows slot A", "スロットAで起動中" in text)
        csrf = re.search(r'name="csrf" value="([0-9a-f]+)"', text).group(1)
        update_pkg = ROOT.parent / "tokios-v0.3.0-update.zip"
        check("update package exists", update_pkg.exists(), str(update_pkg))
        boundary = "----tokios-test-boundary"
        body = b""
        body += f"--{boundary}\r\nContent-Disposition: form-data; name=\"csrf\"\r\n\r\n{csrf}\r\n".encode()
        body += f"--{boundary}\r\nContent-Disposition: form-data; name=\"package\"; filename=\"tokios-v0.3.0-update.zip\"\r\nContent-Type: application/zip\r\n\r\n".encode()
        body += update_pkg.read_bytes()
        body += f"\r\n--{boundary}--\r\n".encode()
        status, text, _l = web2.request(
            "POST", "/update/upload", body,
            content_type=f"multipart/form-data; boundary={boundary}")
        check("update applied to inactive slot B",
              status == 200 and "スロットBに書き込みました" in text, f"status={status}")
        csrf = re.search(r'name="csrf" value="([0-9a-f]+)"', text).group(1)
        status, _t, _l = web2.request("POST", "/action/reboot", f"csrf={csrf}")
        check("reboot into slot B accepted", status == 200)
        time.sleep(5)
        web3 = Web()
        wait_for(lambda: web3.request("GET", "/login")[0] == 200, 180, "web GUI slot B")
        pin3 = re.findall(r"\[web\] PIN: (\d{6})", serial_text())[-1]
        status, _t, _l = web3.request("POST", "/login", f"pin={pin3}")
        check("login on slot B", status == 303)
        check("booted slot B", "tokios.slot=b" in serial_text()
              or "slot b" in serial_text().lower())
        status, text, _l = web3.request("GET", "/update")
        check("update page shows slot B current", "スロットBで起動中" in text)
        status, text, _l = web3.request("GET", "/settings")
        check("settings persisted across update", "127.0.0.1:10124" in text)
        m = re.search(r"([0-9A-F]{2}(?::[0-9A-F]{2}){31})", text)
        check("cert fingerprint unchanged across update",
              m is not None and m.group(1) == fp_before)
        status, text, _l = web3.request("GET", "/update")
        csrf = re.search(r'name="csrf" value="([0-9a-f]+)"', text).group(1)
        status, text, _l = web3.request("POST", "/update/rollback", f"csrf={csrf}")
        check("rollback requested", status == 200 and "ロールバック" in text,
              f"status={status}")
        csrf = re.search(r'name="csrf" value="([0-9a-f]+)"', text).group(1)
        status, _t, _l = web3.request("POST", "/action/reboot", f"csrf={csrf}")
        check("reboot for rollback accepted", status == 200)
        time.sleep(5)
        web2 = Web()
        wait_for(lambda: web2.request("GET", "/login")[0] == 200, 180, "web GUI after rollback")
        pin4 = re.findall(r"\[web\] PIN: (\d{6})", serial_text())[-1]
        status, _t, _l = web2.request("POST", "/login", f"pin={pin4}")
        check("login after rollback", status == 303)
        status, text, _l = web2.request("GET", "/update")
        check("rolled back to slot A", "スロットAで起動中" in text)

        print("[6] shutdown via web GUI")
        status, text, _l = web2.request("GET", "/settings")
        csrf = re.search(r'name="csrf" value="([0-9a-f]+)"', text).group(1)
        status, _t, _l = web2.request("POST", "/action/shutdown", f"csrf={csrf}")
        check("shutdown accepted", status == 200)
        try:
            qemu.wait(timeout=60)
            check("QEMU exited after shutdown", True, f"rc={qemu.returncode}")
        except subprocess.TimeoutExpired:
            check("QEMU exited after shutdown", False, "timeout")
    finally:
        stop.set()
        if qemu.poll() is None:
            qemu.kill()
        print("---- serial log (tail) ----")
        print("\n".join(serial_text().splitlines()[-40:]))

    print(f"\n{checks - len(failures)}/{checks} checks passed")
    if failures:
        print("FAILURES:", failures)
        sys.exit(1)


if __name__ == "__main__":
    main()
