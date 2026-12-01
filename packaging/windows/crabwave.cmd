@echo off
rem crabwave, portable mode: uses the mpv and yt-dlp bundled next to this script.
rem Nothing is installed. crabwave keeps its room identity and download cache in
rem %LOCALAPPDATA%\crabwave, like the plain crabwave.exe.
rem
rem   crabwave.cmd join TICKET       any crabwave command
rem   crabwave.cmd                   (or double-click) a console ready to use crabwave
setlocal EnableExtensions DisableDelayedExpansion

set "HERE=%~dp0"
set "CRABWAVE_MPV=%HERE%mpv\mpv.exe"
set "CRABWAVE_YTDLP=%HERE%yt-dlp.exe"
rem The bundled vulkan-1.dll goes last: an installed one is always preferred.
set "PATH=%HERE%;%HERE%mpv;%PATH%;%HERE%mpv\vulkan"

rem No ( ) block here: a ")" in the arguments would end it early.
if "%~1"=="" goto :console
"%HERE%crabwave.exe" %*
exit /b

:console
title crabwave
echo crabwave, portable (mpv and yt-dlp from this folder; not sandboxed)
echo.
"%HERE%crabwave.exe" doctor
echo.
echo   crabwave join ^<ticket^>    join a friend's room (right-click pastes)
echo   crabwave host             open your own room
echo   yt-dlp -U                 update yt-dlp if tracks stop downloading
echo.
rem A new shell that keeps this PATH, so `crabwave` and `yt-dlp` work as typed.
cmd /k
