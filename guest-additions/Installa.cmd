@echo off
rem CardBox Guest Additions for the Windows of a PC, from 7 to 11, 32 and
rem 64 bits: signed virtio drivers, the agent for clipboard and dropped files
rem and, on Windows 10 and 11, the screen and the shared folders.
rem "Installa.cmd /q" does not wait for a key at the end.
setlocal
cd /d "%~dp0"
net session >nul 2>&1
if errorlevel 1 (
    echo Servono i permessi di amministratore: conferma la richiesta di Windows.
    if "%~1"=="" powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
    if not "%~1"=="" powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -ArgumentList '%~1' -Verb RunAs"
    exit /b
)
set QUIET=%~1
set FAILED=0
set TO=%ProgramFiles%\CardBox

rem Which Windows this is.
set ARCH=
if /i "%PROCESSOR_ARCHITECTURE%"=="AMD64" set ARCH=x64
if /i "%PROCESSOR_ARCHITECTURE%"=="x86" set ARCH=x86
if defined PROCESSOR_ARCHITEW6432 set ARCH=x64
set BUILD=0
for /f "tokens=3" %%b in ('reg query "HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion" /v CurrentBuildNumber') do set BUILD=%%b
set DRV=
if %BUILD% GEQ 7600 set DRV=w7
if %BUILD% GEQ 9200 set DRV=w8
if %BUILD% GEQ 9600 set DRV=w8.1
if %BUILD% GEQ 10240 set DRV=w10
if %BUILD% GEQ 22000 set DRV=w11
if "%ARCH%"=="x64" set DRV=%DRV%-amd64
if "%ARCH%"=="x86" set DRV=%DRV%-x86
if not exist "windows\%DRV%\vioserial\vioser.inf" (
    echo Questo CD non ha i driver per questo Windows: build %BUILD%, %PROCESSOR_ARCHITECTURE%.
    goto failed
)
rem The packages by what they are, not by their version.
set AGENT=
set AGENTS=windows
rem The newer agent needs a part of Windows that comes with Windows 10.
if "%ARCH%"=="x64" if %BUILD% LSS 10240 set AGENTS=windows\before-10
for %%m in ("%AGENTS%\spice-vdagent-%ARCH%-*.msi") do set AGENT=%%~fm
set WINFSP=
for %%m in ("windows\winfsp-*.msi") do set WINFSP=%%~fm
if not defined AGENT (
    echo Manca l'agente: il CD e' incompleto.
    goto failed
)
echo CardBox Guest Additions: Windows build %BUILD%, %ARCH%
if not exist "%TO%" mkdir "%TO%"

echo [1/5] Driver VirtIO...
if %BUILD% GEQ 10240 (
    pnputil /add-driver "windows\%DRV%\*.inf" /subdirs /install
    call :check pnputil
) else (
    rem Older Windows ask about each signer that is not trusted yet.
    for %%c in ("windows\redhat-virtio-*.cer") do (
        certutil -addstore -f TrustedPublisher "%%~fc" >nul
        call :check certutil
    )
    for /r "windows\%DRV%" %%i in (*.inf) do (
        pnputil -i -a "%%i"
        call :check "pnputil %%~nxi"
    )
)
call :disk

if not exist "windows\%DRV%\viogpudo" goto agent
echo [2/5] Schermo...
if exist "%TO%\vgpusrv.exe" "%TO%\vgpusrv.exe" -u >nul 2>&1
taskkill /f /im viogpuap.exe >nul 2>&1
copy /y "windows\%DRV%\viogpudo\vgpusrv.exe" "%TO%" >nul
call :check vgpusrv
copy /y "windows\%DRV%\viogpudo\viogpuap.exe" "%TO%" >nul
call :check viogpuap
"%TO%\vgpusrv.exe" -i
call :check "vgpusrv -i"

:agent
echo [3/5] Appunti e file trascinati...
msiexec /i "%AGENT%" /qn /norestart
call :check spice-vdagent

echo [4/5] Orologio...
rem The compiler of the .NET Framework, which comes with Windows: 3.5 with
rem Windows 7, 4 with the later ones.
set CSC=
for %%v in (v2.0.50727 v3.5 v4.0.30319) do if exist "%SystemRoot%\Microsoft.NET\Framework\%%v\csc.exe" set CSC=%SystemRoot%\Microsoft.NET\Framework\%%v\csc.exe
if not defined CSC (
    echo   Senza .NET Framework: dopo una sospensione l'ora va regolata a mano.
    goto folders
)
net stop CardBoxClock >nul 2>&1
"%CSC%" /nologo /target:winexe /optimize /out:"%TO%\CardBoxClock.exe" windows\CardBoxClock.cs
call :check csc
sc create CardBoxClock binPath= "\"%TO%\CardBoxClock.exe\"" start= auto DisplayName= "CardBox - Orologio" >nul
if errorlevel 1 if not errorlevel 1073 call :check "sc create"
net start CardBoxClock >nul
call :check CardBoxClock

:folders

if not exist "windows\%DRV%\viofs" goto done
echo [5/5] Cartelle condivise...
sc stop VirtioFsSvc >nul 2>&1
msiexec /i "%WINFSP%" /qn /norestart
call :check winfsp
copy /y "windows\%DRV%\viofs\virtiofs.exe" "%TO%" >nul
call :check virtiofs
rem Names of Windows programs come in any case.
reg add HKLM\SOFTWARE\VirtIO-FS /v CaseInsensitive /t REG_DWORD /d 1 /f >nul
sc create VirtioFsSvc binPath= "\"%TO%\virtiofs.exe\"" start= auto depend= WinFsp.Launcher DisplayName= "CardBox - Cartelle condivise" >nul
if errorlevel 1 if not errorlevel 1073 call :check "sc create"
sc start VirtioFsSvc >nul

:done
echo.
if %FAILED%==0 (
    echo Fatto. Riavvia Windows per finire. / Done. Restart Windows to finish.
) else (
    echo Qualcosa non e' riuscito: guarda i messaggi qui sopra.
)
if /i not "%QUIET%"=="/q" pause
exit /b %FAILED%

:failed
if /i not "%QUIET%"=="/q" pause
exit /b 1

rem Prepares the VirtIO disk driver for the start of Windows, so that the
rem controller of an installed system can be changed to VirtIO.
:disk
if not exist "%SystemRoot%\System32\drivers\viostor.sys" copy /y "windows\%DRV%\viostor\viostor.sys" "%SystemRoot%\System32\drivers" >nul
call :check viostor
set KEY=HKLM\SYSTEM\CurrentControlSet\Services\viostor
reg add %KEY% /v Type /t REG_DWORD /d 1 /f >nul
reg add %KEY% /v Start /t REG_DWORD /d 0 /f >nul
reg add %KEY% /v ErrorControl /t REG_DWORD /d 1 /f >nul
reg add %KEY% /v ImagePath /t REG_EXPAND_SZ /d System32\drivers\viostor.sys /f >nul
reg add %KEY% /v Group /t REG_SZ /d "SCSI miniport" /f >nul
call :check "viostor service"
set KEY=HKLM\SYSTEM\CurrentControlSet\Control\CriticalDeviceDatabase
for %%d in ("pci#ven_1af4&dev_1001&subsys_00021af4&rev_00" "pci#ven_1af4&dev_1001" "pci#ven_1af4&dev_1042&subsys_11001af4&rev_01" "pci#ven_1af4&dev_1042") do (
    reg add "%KEY%\%%~d" /v Service /t REG_SZ /d viostor /f >nul
    reg add "%KEY%\%%~d" /v ClassGUID /t REG_SZ /d {4D36E97B-E325-11CE-BFC1-08002BE10318} /f >nul
)
exit /b 0

rem 259: nothing to do; 3010 and 1641: done, after a restart.
:check
set CODE=%errorlevel%
if %CODE%==0 exit /b 0
if %CODE%==259 exit /b 0
if %CODE%==3010 exit /b 0
if %CODE%==1641 exit /b 0
echo   %~1: errore %CODE%
set FAILED=1
exit /b 0
