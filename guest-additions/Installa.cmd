@echo off
setlocal
title CardBox Guest Additions
rem Drivers (signed by Microsoft) and the clipboard agent, for Windows 10 and 11.

net session >nul 2>&1
if errorlevel 1 (
    echo Conferma la richiesta di Windows... / Confirm the request of Windows...
    powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
    exit /b
)

set ARCH=x86
if /i "%PROCESSOR_ARCHITECTURE%"=="AMD64" set ARCH=amd64
if /i "%PROCESSOR_ARCHITEW6432%"=="AMD64" set ARCH=amd64
set MSI=x86
if %ARCH%==amd64 set MSI=x64

set BUILD=0
for /f "tokens=3" %%b in ('reg query "HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion" /v CurrentBuildNumber') do set BUILD=%%b
if %BUILD% LSS 10240 (
    echo Serve Windows 10 o successivo. / Windows 10 or later is needed.
    pause
    exit /b 1
)
set SYSTEM=w10
if %BUILD% GEQ 22000 set SYSTEM=w11
set RESULT=0

echo [1/2] Driver / Drivers  (%SYSTEM%-%ARCH%)
pnputil /add-driver "%~dp0windows\%SYSTEM%-%ARCH%\*.inf" /subdirs /install
rem 259: nothing to do; 3010: restart needed.
if not %errorlevel%==0 if not %errorlevel%==259 if not %errorlevel%==3010 set RESULT=1

echo [2/2] Appunti condivisi / Shared clipboard
msiexec /i "%~dp0windows\spice-vdagent-%MSI%-0.10.0.msi" /qn /norestart
if not %errorlevel%==0 if not %errorlevel%==3010 set RESULT=1

echo.
if %RESULT%==0 (
    echo Fatto. / Done.
) else (
    echo Qualcosa non e' riuscito: vedi i messaggi sopra. / Something failed: see above.
)
if /i not "%~1"=="/q" pause
exit /b %RESULT%
