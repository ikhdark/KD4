@echo off
setlocal EnableExtensions DisableDelayedExpansion
set "ERRORLEVEL="
if /i not "%OS%"=="Windows_NT" (
    >&2 echo KDR requires Windows.
    exit /b 2
)
if /i "%~1"=="--test" (
    >&2 echo KDR does not run tests.
    exit /b 2
)
set "RUSTUP_AUTO_INSTALL=0"
if not defined KDR_BUILD_CHECKOUT exit /b 2
set "KDR_ROOT=%KDR_BUILD_CHECKOUT%"
set "KDR_BUILD_CHECKOUT="
set "KD4_TOOLCHAIN=%~dp0..\..\codex-rs\rust-toolchain.toml"
set "KDR_STATE=%KDR_ROOT%\.local\builds\kdr-native"
set "KDR_BOOT=%KDR_STATE%\bootstrap-v6.exe"
if exist "%KDR_BOOT%" goto run
:compile
if not exist "%KD4_TOOLCHAIN%" (
    >&2 echo KDR needs the sibling KD4 checkout's Rust toolchain file.
    exit /b 1
)
set "KDR_CHANNEL="
for /f "tokens=2 delims== " %%V in ('findstr /B "channel" "%KD4_TOOLCHAIN%"') do set "KDR_CHANNEL=%%~V"
if not defined KDR_CHANNEL (
    >&2 echo KDR could not read KD4's Rust toolchain channel.
    exit /b 1
)
where /q rustup.exe
if errorlevel 1 (
    >&2 echo KDR needs an installed rustup.exe on PATH.
    exit /b 1
)
set "KDR_RUSTC="
for /f "delims=" %%P in ('rustup.exe which --toolchain "%KDR_CHANNEL%" rustc') do set "KDR_RUSTC=%%P"
if not defined KDR_RUSTC (
    >&2 echo Install KD4's pinned Rust toolchain before building KDR.
    exit /b 1
)
if not exist "%KDR_STATE%\" mkdir "%KDR_STATE%" >nul 2>&1
set "KDR_PENDING=%KDR_STATE%\bootstrap-%RANDOM%-%RANDOM%-%RANDOM%.exe"
if exist "%KDR_PENDING%" exit /b 1
set "KDR_CASE_TRACKER_SOURCE=%KDR_ROOT%\scripts\runtime\cases\tracker.rs"
"%KDR_RUSTC%" --edition=2024 -C debuginfo=0 --crate-name kdr_bootstrap "%~dp0kdr-native\bootstrap.rs" -o "%KDR_PENDING%"
if errorlevel 1 goto compile_failed
move /y "%KDR_PENDING%" "%KDR_BOOT%" >nul 2>&1
if not exist "%KDR_PENDING%" goto run_published
rem An older launcher may still be mapped by another caller. Use our owned
rem successor without touching the running image or running the build twice.
"%KDR_PENDING%" "%KDR_ROOT%" %*
set "KDR_RESULT=%ERRORLEVEL%"
del "%KDR_PENDING%"
exit /b %KDR_RESULT%

:compile_failed
if exist "%KDR_PENDING%" del "%KDR_PENDING%"
exit /b 1

:run
"%KDR_BOOT%" "%KDR_ROOT%" --bootstrap-current
if "%ERRORLEVEL%"=="253" goto compile
if errorlevel 1 exit /b %ERRORLEVEL%
goto run_published

:run_published
"%KDR_BOOT%" "%KDR_ROOT%" %*
exit /b %ERRORLEVEL%
