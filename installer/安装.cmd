@echo off
rem Reachly installer launcher.
rem Double-click this file to install Reachly for the current user.
rem Extra switches are forwarded to install.ps1, for example: -Quiet
rem This file is intentionally ASCII-only.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0install.ps1" %*
if "%~1"=="" pause
