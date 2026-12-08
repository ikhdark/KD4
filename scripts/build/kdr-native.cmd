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
rem v7 reserves exit 256 outside the native application's u8 exit codes.
set "KDR_BOOT=%KDR_STATE%\bootstrap-v7.exe"
set "KDR_REFRESHES=0"
if exist "%KDR_BOOT%" goto run_published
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
rem The directory claim isolates rustc's generated objects as well as its exe.
set "KDR_PENDING_DIR=%KDR_STATE%\bootstrap-%RANDOM%-%RANDOM%-%RANDOM%"
mkdir "%KDR_PENDING_DIR%" >nul 2>&1
if errorlevel 1 exit /b 1
set "KDR_PENDING=%KDR_PENDING_DIR%\bootstrap.exe"
set "KDR_CASE_TRACKER_SOURCE=%KDR_ROOT%\scripts\runtime\cases\tracker.rs"
set "KDR_BENCHMARK_POLICY_SOURCE=%KDR_ROOT%\scripts\runtime\benchmark_policy.rs"
set "KDR_POLICY_CFG="
if exist "%KDR_BENCHMARK_POLICY_SOURCE%" set "KDR_POLICY_CFG=--cfg kdr_benchmark_policy"
set "KDR_RUNTIME_VERIFICATION_SOURCE=%KDR_ROOT%\scripts\runtime\verification"
set "KDR_VERIFICATION_CFG="
if exist "%KDR_RUNTIME_VERIFICATION_SOURCE%\mod.rs" set "KDR_VERIFICATION_CFG=--cfg kdr_runtime_verification"
set "KDR_FRONTEND_IPC_SOURCE=%KDR_ROOT%\scripts\frontend\windows_ipc_qualification.rs"
if not exist "%KDR_FRONTEND_IPC_SOURCE%" set "KDR_FRONTEND_IPC_SOURCE=%KDR_ROOT%\frontend\scripts\windows_ipc_qualification.rs"
set "KDR_FRONTEND_IPC_CFG="
if exist "%KDR_FRONTEND_IPC_SOURCE%" set "KDR_FRONTEND_IPC_CFG=--cfg kdr_frontend_ipc"
set "KDR_REQUEST_CENSUS_SOURCE=%KDR_ROOT%\scripts\runtime\request_census.rs"
set "KDR_REQUEST_CENSUS_CFG="
if exist "%KDR_REQUEST_CENSUS_SOURCE%" set "KDR_REQUEST_CENSUS_CFG=--cfg kdr_request_census"
set "KDR_LINK_DIAGNOSTICS_SOURCE=%KDR_ROOT%\scripts\build\link_diagnostics.rs"
set "KDR_LINK_DIAGNOSTICS_CFG="
if exist "%KDR_LINK_DIAGNOSTICS_SOURCE%" set "KDR_LINK_DIAGNOSTICS_CFG=--cfg kdr_link_diagnostics"
set "KDR_PROMPT_SOURCE=%KDR_ROOT%\scripts\runtime\prompt_source.rs"
set "KDR_PROMPT_SOURCE_CFG="
if exist "%KDR_PROMPT_SOURCE%" set "KDR_PROMPT_SOURCE_CFG=--cfg kdr_prompt_source"
"%KDR_RUSTC%" %KDR_PROMPT_SOURCE_CFG% %KDR_LINK_DIAGNOSTICS_CFG% %KDR_REQUEST_CENSUS_CFG% %KDR_POLICY_CFG% %KDR_VERIFICATION_CFG% %KDR_FRONTEND_IPC_CFG% --edition=2024 -C debuginfo=0 -C link-arg=/DEBUG:NONE --crate-name kdr_bootstrap "%~dp0kdr-native\bootstrap.rs" -o "%KDR_PENDING%"
if errorlevel 1 goto compile_failed
move /y "%KDR_PENDING%" "%KDR_BOOT%" >nul 2>&1
if not exist "%KDR_PENDING%" goto published_success
rem An older launcher may still be mapped by another caller. Use our owned
rem successor without touching the running image or running the build twice.
"%KDR_PENDING%" "%KDR_ROOT%" %*
set "KDR_RESULT=%ERRORLEVEL%"
del "%KDR_PENDING%"
rmdir /s /q "%KDR_PENDING_DIR%" 2>nul
goto dispatch_done

:published_success
rmdir /s /q "%KDR_PENDING_DIR%" 2>nul
goto run_published

:compile_failed
if exist "%KDR_PENDING%" del "%KDR_PENDING%"
rmdir /s /q "%KDR_PENDING_DIR%" 2>nul
exit /b 1

:run_published
"%KDR_BOOT%" "%KDR_ROOT%" %*
set "KDR_RESULT=%ERRORLEVEL%"

:dispatch_done
if not "%KDR_RESULT%"=="256" exit /b %KDR_RESULT%
set /a "KDR_REFRESHES+=1" >nul
if %KDR_REFRESHES% lss 4 goto compile
>&2 echo KDR bootstrap sources kept changing; the requested command did not run.
exit /b 1
