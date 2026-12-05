@echo off
rem Reachly uninstaller launcher.
rem Double-click this file to uninstall Reachly for the current user.
rem Leave the install directory before deleting it while this script runs.
rem Everything after the powershell call stays on one line: uninstall.ps1 removes
rem the install folder, and cmd.exe must not read another line from this file.
rem "exit" (not "exit /b") ends a directly launched cmd cleanly after the folder
rem is gone. When run from an existing shell, uninstall.ps1 keeps this launcher
rem and a helper deletes the folder after cmd exits, so "exit /b" is used.
rem This file is intentionally ASCII-only.
setlocal
cd /d "%TEMP%"
set "KEEP="
echo "%CMDCMDLINE%" | find /i " /c " >nul
if errorlevel 1 set "KEEP=-KeepLauncher"
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0uninstall.ps1" %* %KEEP% & if defined KEEP (exit /b) else (if "%~1"=="" pause) & exit
