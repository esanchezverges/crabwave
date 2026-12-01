@echo off
rem Runs INSIDE Windows Sandbox, started by crabwave-sandbox.cmd at sign-in.
rem The bundle is mapped read-only, so it's copied to C:\crabwave first: yt-dlp updates
rem itself in place. Everything here disappears when the sandbox is closed.
rem No setlocal: the PATH set here must stay for the console that cmd /k leaves open.

set "SRC=%~dp0"
set "APP=C:\crabwave"
title crabwave (Windows Sandbox)

echo Copying crabwave to %APP% ...
rem robocopy exit codes below 8 mean success.
robocopy "%SRC%." "%APP%" /E /NFL /NDL /NJH /NJS /NP >nul
if errorlevel 8 (
    echo Couldn't copy the bundle to %APP%.
    pause
    exit /b 1
)
cd /d "%APP%"

set "CRABWAVE_MPV=%APP%\mpv\mpv.exe"
set "CRABWAVE_YTDLP=%APP%\yt-dlp.exe"
set "PATH=%APP%;%APP%\mpv;%PATH%;%APP%\mpv\vulkan"

echo Updating yt-dlp ...
"%APP%\yt-dlp.exe" -U || echo Couldn't update yt-dlp: using the bundled version.
echo.
crabwave doctor
echo.
echo   crabwave join TICKET   join a friend's room (paste the ticket with right-click)
echo   crabwave host          open a room; its ticket is new every time the sandbox starts
echo   Close the sandbox window when you're done: everything in it is wiped.
echo.
