@echo off
rem crabwave inside Windows Sandbox (Windows 10/11 Pro, Enterprise or Education).
rem
rem Opens a fresh, disposable Windows with this folder mapped READ-ONLY, and runs crabwave
rem there. Closing the sandbox window deletes everything that happened inside it.
rem
rem   crabwave-sandbox.cmd                       (or double-click) start the sandbox
rem   crabwave-sandbox.cmd --write-wsb FILE      only write the sandbox config (for tests)
setlocal EnableExtensions DisableDelayedExpansion

rem This folder, without the trailing backslash (kept for a drive root like D:\).
rem Read before delayed expansion is on, so a "!" in the path survives.
set "BUNDLE=%~dp0"
if not "%BUNDLE:~-2%"==":\" set "BUNDLE=%BUNDLE:~0,-1%"

if /i "%~1"=="--write-wsb" goto :write_only

set "SANDBOX_EXE=%SystemRoot%\System32\WindowsSandbox.exe"
if not exist "%SANDBOX_EXE%" set "SANDBOX_EXE=%SystemRoot%\Sysnative\WindowsSandbox.exe"
if not exist "%SANDBOX_EXE%" goto :no_sandbox

if not exist "%BUNDLE%\sandbox-start.cmd" goto :incomplete
if not exist "%BUNDLE%\crabwave.exe" goto :incomplete

set "WSB=%TEMP%\crabwave.wsb"
call :write_wsb || goto :failed
echo Starting Windows Sandbox. crabwave opens inside it in a few seconds.
echo Close the sandbox window to wipe everything.
start "" "%SANDBOX_EXE%" "%WSB%" || goto :failed
exit /b 0

:write_only
if "%~2"=="" (
    echo usage: crabwave-sandbox.cmd --write-wsb ^<file^>
    exit /b 2
)
set "WSB=%~f2"
call :write_wsb
exit /b

rem Writes the sandbox config to %WSB%. Element names and values:
rem https://learn.microsoft.com/windows/security/application-security/application-isolation/windows-sandbox/windows-sandbox-configure-using-wsb-file
rem - The bundle is mapped read-only; sandbox-start.cmd copies it to C:\crabwave to run.
rem - Networking: crabwave needs it (peers, relays, downloads).
rem - ClipboardRedirection Enable: tickets are ~100 characters, so pasting a friend's ticket
rem   in, and copying your own out, is the only practical way. The sandbox can read what
rem   you copy on the host while its window is in use; don't copy secrets meanwhile.
rem - Everything else that reaches the host is off: no GPU (audio only; software rendering),
rem   printers, microphone, camera; ProtectedClient runs the session in an AppContainer.
:write_wsb
setlocal EnableDelayedExpansion
rem Windows paths can't hold angle brackets or quotes: only the ampersand needs XML escaping.
set "HOSTXML=!BUNDLE:&=&amp;!"
> "!WSB!" (
    echo ^<Configuration^>
    echo   ^<vGPU^>Disable^</vGPU^>
    echo   ^<Networking^>Enable^</Networking^>
    echo   ^<MappedFolders^>
    echo     ^<MappedFolder^>
    echo       ^<HostFolder^>!HOSTXML!^</HostFolder^>
    echo       ^<SandboxFolder^>C:\Users\WDAGUtilityAccount\Desktop\crabwave-bundle^</SandboxFolder^>
    echo       ^<ReadOnly^>true^</ReadOnly^>
    echo     ^</MappedFolder^>
    echo   ^</MappedFolders^>
    echo   ^<LogonCommand^>
    echo     ^<Command^>cmd.exe /c start "crabwave" cmd.exe /k C:\Users\WDAGUtilityAccount\Desktop\crabwave-bundle\sandbox-start.cmd^</Command^>
    echo   ^</LogonCommand^>
    echo   ^<ClipboardRedirection^>Enable^</ClipboardRedirection^>
    echo   ^<PrinterRedirection^>Disable^</PrinterRedirection^>
    echo   ^<AudioInput^>Disable^</AudioInput^>
    echo   ^<VideoInput^>Disable^</VideoInput^>
    echo   ^<ProtectedClient^>Enable^</ProtectedClient^>
    echo ^</Configuration^>
) || (
    echo Couldn't write "!WSB!".
    exit /b 1
)
exit /b 0

:no_sandbox
echo Windows Sandbox isn't available on this PC.
echo.
echo It comes with Windows 10/11 Pro, Enterprise and Education (not Home). To turn it on:
echo   Start, type "Turn Windows features on or off", tick "Windows Sandbox", OK, restart.
echo   Virtualization must be enabled in the BIOS/UEFI.
echo.
echo On Windows Home, use crabwave.cmd instead: it runs crabwave with the bundled tools
echo without installing anything, but not sandboxed.
goto :pause_fail

:incomplete
echo This folder is missing sandbox-start.cmd or crabwave.exe. Unpack the whole zip and
echo run crabwave-sandbox.cmd from there.
goto :pause_fail

:failed
echo Couldn't start Windows Sandbox.
goto :pause_fail

:pause_fail
echo.
pause
exit /b 1
