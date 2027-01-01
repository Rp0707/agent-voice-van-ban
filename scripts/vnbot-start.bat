@echo off
title Agent Voice Van Ban (tinyasr-meeting) — Windows
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0vnbot-start.ps1" %*
pause
