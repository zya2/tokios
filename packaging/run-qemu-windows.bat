@echo off
setlocal
cd /d "%~dp0"
title TokiOS v0.3.0 (QEMU)

echo ==================================================
echo  TokiOS v0.3.0 - NTP-specialized OS
echo ==================================================
echo.

rem --- Find qemu-system-x86_64.exe (PATH first, then the default install) ---
set "QEMU="
where qemu-system-x86_64.exe >nul 2>nul
if not errorlevel 1 set "QEMU=qemu-system-x86_64.exe"
if not defined QEMU if exist "C:\Program Files\qemu\qemu-system-x86_64.exe" set "QEMU=C:\Program Files\qemu\qemu-system-x86_64.exe"

if not defined QEMU (
    echo ERROR: qemu-system-x86_64.exe was not found.
    echo.
    echo Install QEMU with winget:
    echo     winget install -e --id SoftwareFreedomConservancy.QEMU
    echo.
    echo Then run this file again.
    echo.
    pause
    exit /b 1
)

rem --- The disk image is the whole OS disk (boot + data) ---
set "IMG=tokios-v0.3.0.img"
if not exist "%IMG%" (
    echo ERROR: %IMG% is missing. Keep this .bat next to the .img file.
    pause
    exit /b 1
)

rem --- UEFI firmware: bundled OVMF first, then QEMU's own edk2 files ---
for %%F in ("%QEMU%") do set "QEMU_DIR=%%~dpF"
set "CODE="
set "VARS_SRC="
if exist "OVMF_CODE.fd" set "CODE=OVMF_CODE.fd"
if exist "OVMF_VARS_TEMPLATE.fd" set "VARS_SRC=OVMF_VARS_TEMPLATE.fd"
if not defined CODE if exist "%QEMU_DIR%share\edk2-x86_64-code.fd" set "CODE=%QEMU_DIR%share\edk2-x86_64-code.fd"
if not defined VARS_SRC if exist "%QEMU_DIR%share\edk2-x86_64-vars.fd" set "VARS_SRC=%QEMU_DIR%share\edk2-x86_64-vars.fd"
if not defined CODE (
    echo ERROR: UEFI firmware ^(OVMF_CODE.fd^) was not found.
    echo Keep OVMF_CODE.fd and OVMF_VARS_TEMPLATE.fd next to this .bat.
    pause
    exit /b 1
)
rem Writable copy of the UEFI variables, created once.
if not exist "OVMF_VARS.fd" (
    if defined VARS_SRC copy "%VARS_SRC%" OVMF_VARS.fd >nul
)
if not exist "OVMF_VARS.fd" (
    echo ERROR: could not create OVMF_VARS.fd in this folder.
    echo Try moving the folder to Desktop or Documents.
    pause
    exit /b 1
)

rem --- Pick free TCP ports for the web GUI HTTPS (8443..8462) and ---
rem --- HTTP redirect (8080..8099), plus a free UDP port for NTP ---
rem --- (10123..10142). Host UDP 123 is avoided: it needs admin ---
rem --- rights and usually conflicts with Windows Time. ---
rem IMPORTANT: keep the probe free of escaped quotes; cmd cannot parse
rem them inside this for /f line and the window closes instantly.
set "HTTPS_PORT="
set "WEB_PORT="
set "NTP_PORT="
for /f "tokens=1,2,3" %%P in ('powershell -NoProfile -NonInteractive -Command "$t=0; foreach ($i in 8443..8462) { try { $l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Any, $i); $l.Start(); $l.Stop(); $t = $i; break } catch { } }; $h=0; foreach ($i in 8080..8099) { try { $l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Any, $i); $l.Start(); $l.Stop(); $h = $i; break } catch { } }; $u=0; foreach ($i in 10123..10142) { try { $c = [System.Net.Sockets.UdpClient]::new($i); $c.Close(); $u = $i; break } catch { } }; Write-Output ($t.ToString() + [char]32 + $h.ToString() + [char]32 + $u.ToString())" 2^>nul') do (
    set "HTTPS_PORT=%%P"
    set "WEB_PORT=%%Q"
    set "NTP_PORT=%%R"
)
if not defined HTTPS_PORT set "HTTPS_PORT=8443"
if not defined WEB_PORT set "WEB_PORT=8080"
if not defined NTP_PORT set "NTP_PORT=10123"
echo %HTTPS_PORT%| findstr /r "^[0-9][0-9]*$" >nul || set "HTTPS_PORT=8443"
echo %WEB_PORT%| findstr /r "^[0-9][0-9]*$" >nul || set "WEB_PORT=8080"
echo %NTP_PORT%| findstr /r "^[0-9][0-9]*$" >nul || set "NTP_PORT=10123"
if %HTTPS_PORT% LSS 8443 set "HTTPS_PORT=8443"
if %HTTPS_PORT% GTR 8462 set "HTTPS_PORT=8443"
if %WEB_PORT% LSS 8080 set "WEB_PORT=8080"
if %WEB_PORT% GTR 8099 set "WEB_PORT=8080"
if %NTP_PORT% LSS 10123 set "NTP_PORT=10123"
if %NTP_PORT% GTR 10142 set "NTP_PORT=10123"

echo Starting TokiOS in QEMU (UEFI boot from %IMG%)...
echo.
echo   A QEMU window shows the boot menu, then the TokiOS desktop
echo   (window system: master clock, sync status, history graph,
echo   GPS/satellites, clients, settings, log, about, fullscreen
echo   clock, installer). Double-click desktop icons or use the
echo   Start menu; keys 1-9 and 0 open apps, Tab switches windows.
echo   The Web GUI PIN is in the master-clock window.
echo   Use Start menu Shutdown, or press S, to stop cleanly.
echo.
echo       Web GUI:  https://127.0.0.1:%HTTPS_PORT%/
echo                 (self-signed certificate: the browser warning
echo                  is expected; check the fingerprint shown in
echo                  TokiOS settings, then continue)
echo       HTTP:     http://127.0.0.1:%WEB_PORT%/  (redirects to HTTPS)
echo       NTP:      udp://127.0.0.1:%NTP_PORT%/  (forwarded to guest 123)
echo.
echo   The web GUI PIN (6 digits) is shown on the TokiOS screen
echo   in the QEMU window. Open the web GUI, type the PIN, and
echo   you can see sync status, offset history, NTP clients and
echo   settings (upstream servers, GPS, PPS calibration).
echo.
echo   Note: in QEMU there is no GPS, so TokiOS syncs to the
echo   upstream NTP servers (ntp.nict.jp etc.) and serves
echo   Stratum 2. Stratum 1 needs a real GPS+PPS on real hardware.
echo.
if not "%HTTPS_PORT%"=="8443" echo   Note: port 8443 was busy, so HTTPS port %HTTPS_PORT% is used.
if not "%HTTPS_PORT%"=="8443" echo.
echo   Close the QEMU window (or press Ctrl+C here) to stop.
echo   Data persists in %IMG%: settings, drift and history
echo   survive restarts. Copy the .img to back it up; replace
echo   it with a fresh copy to reset everything.
echo.

rem Machine pc (i440fx): q35 panicked at boot on some Windows QEMU
rem builds in the SabaOS v0.1.0 era. The boot menu also has a
rem "fallback (noapic)" entry for odd firmware/hardware.
rem Inside the OS: NTP 123 (UDP), web GUI HTTPS 8443 + HTTP 8080.
"%QEMU%" ^
    -machine pc ^
    -m 512 ^
    -smp 2 ^
    -drive if=pflash,format=raw,readonly=on,file="%CODE%" ^
    -drive if=pflash,format=raw,file=OVMF_VARS.fd ^
    -drive file="%IMG%",format=raw,if=virtio ^
    -netdev user,id=net0,hostfwd=tcp::%HTTPS_PORT%-:8443,hostfwd=tcp::%WEB_PORT%-:8080,hostfwd=udp::%NTP_PORT%-:123 ^
    -device virtio-net-pci,netdev=net0 ^
    -device virtio-rng-pci ^
    -vga std ^
    -device qemu-xhci,id=xhci ^
    -device usb-tablet,bus=xhci.0 ^
    -device usb-kbd,bus=xhci.0 ^
    -serial stdio

set "RC=%ERRORLEVEL%"
echo.
if not "%RC%"=="0" (
    echo QEMU exited with error code %RC%.
    echo If another program grabbed a port just now, run this
    echo file again and it will pick different free ports.
) else (
    echo TokiOS stopped. Data is saved in %IMG%.
)
pause
endlocal
