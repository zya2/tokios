TokiOS v0.3.0 - Windows QEMU starter
====================================

1. Install QEMU if needed:
     winget install -e --id SoftwareFreedomConservancy.QEMU
2. Double-click run-qemu-windows.bat.
3. The QEMU window shows the boot menu (3 seconds), then the
   TokiOS desktop: a window system with desktop icons, taskbar
   and Start menu. Apps: master clock (analog clock, LOCK status,
   web GUI URL + PIN), sync status, history graph, GPS/satellites,
   NTP clients, settings, log, about, fullscreen clock,
   installer. Double-click icons or use the Start menu;
   keys 1-9 and 0 open apps, Tab switches windows,
   F4 closes, F9 minimizes, F11 maximizes. Window layout is
   remembered across restarts.
4. Open the printed web GUI URL (https://127.0.0.1:8443/ or the
   auto-selected free port) and log in with the 6-digit PIN on
   the TokiOS screen. The certificate is self-signed, so the
   browser shows a warning: check the SHA-256 fingerprint in
   TokiOS Settings/About matches, then continue. The HTTP port
   redirects to HTTPS.

Ports
-----
- Web GUI HTTPS: host TCP 8443..8462 (auto-selected) -> guest 8443.
- Web GUI HTTP: host TCP 8080..8099 (auto-selected) -> guest 8080
  (redirects to HTTPS).
- NTP: host UDP 10123..10142 (auto-selected) -> guest 123.
  Host UDP 123 is avoided on purpose: binding it needs admin
  rights and usually conflicts with the Windows Time service.
  To test NTP from Windows, use a tool that allows a custom
  port, or check the "NTP self-check" row in the web GUI
  (TokiOS queries its own chronyd every 10 seconds).

What you will see in QEMU
-------------------------
There is no GPS in QEMU, so TokiOS synchronises to the upstream
NTP servers (ntp.nict.jp, pool.ntp.org by default) and serves
Stratum 2. That is honest: Stratum 1 is claimed only when a real
GPS+PPS refclock is locked on real hardware. Until sync completes
the GUI shows UNLOCK and NTP answers at Stratum 10.

Settings, the chrony driftfile, offset history, window layout and
the TLS certificate persist in tokios-v0.3.0.img across restarts
and across A/B updates. Copy the .img to back up; replace it with
a fresh copy to reset.

Updates: tokios-v0.3.0-update.zip is the A/B update package. From
v0.3.0 onward, upload it on the Web GUI update page; it is written
to the inactive slot, and the previous slot stays available for
rollback. v0.2.2 has no A/B slots, so the first v0.3.0 comes from
this starter (or the installer app on real hardware).

Stop cleanly from the Start menu Shutdown (or S key), or the web
GUI settings page. Closing the QEMU window also works but is a
power cut.

Real hardware: write tokios-v0.3.0.img to a USB stick, disable
Secure Boot, boot from it, then use the Installer app to install
to the internal disk (the target disk is erased; settings can be
migrated). See HARDWARE.md in the project for GPS wiring (PPS pin
required, FTDI DCD, antenna placement).
