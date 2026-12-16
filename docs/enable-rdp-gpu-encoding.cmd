@echo off
chcp 65001 >nul
setlocal

rem ============================================================
rem  RDP GPU encoding enabler - double-click to run.
rem  Put this .cmd and the .ps1 in the SAME folder (e.g. Desktop).
rem  It will request administrator rights, then enable:
rem    1. Hardware graphics adapter for all RDP sessions
rem    2. H.264/AVC hardware encoding
rem    3. AVC444 preferred
rem ============================================================

net session >nul 2>&1
if not "%errorlevel%"=="0" (
  echo Requesting administrator privileges...
  powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
  exit /b
)

cd /d "%~dp0"
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0enable-rdp-gpu-encoding.ps1"

echo.
echo ============================================================
echo  Done. Please LOG OFF and LOG ON again (or reboot) on this PC,
echo  then reconnect from the client.
echo ============================================================
pause
