@echo off
setlocal
cd /d "%~dp0"
if not defined VCToolsInstallDir (
  for /f "usebackq tokens=*" %%i in (`"%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath`) do call "%%i\VC\Auxiliary\Build\vcvars64.bat"
)
if not defined VCToolsInstallDir (echo Visual Studio C++ x64 tools not found. & exit /b 1)
if not defined PRISM_SDK if exist "%SOMNIAGRAPH_MANAGED_DATA_DIR%\tools\windows-sdk-10.0.26100.9457\c\um\x64\kernel32.lib" set "PRISM_SDK=%SOMNIAGRAPH_MANAGED_DATA_DIR%\tools\windows-sdk-10.0.26100.9457\c"
if defined PRISM_SDK (
  set "GPUI_FXC_PATH=%PRISM_SDK%\bin\10.0.26100.0\x64\fxc.exe"
  set "LIB=%PRISM_SDK%\um\x64;%PRISM_SDK%\ucrt\x64;%VCToolsInstallDir%lib\x64;%LIB%"
  set "INCLUDE=%PRISM_SDK%\Include\10.0.26100.0\ucrt;%PRISM_SDK%\Include\10.0.26100.0\shared;%PRISM_SDK%\Include\10.0.26100.0\um;%PRISM_SDK%\Include\10.0.26100.0\winrt;%VCToolsInstallDir%include;%INCLUDE%"
  set "PATH=%VCToolsInstallDir%bin\Hostx64\x64;%PRISM_SDK%\bin\10.0.26100.0\x64;%PATH%"
)
if "%~1"=="" (cargo build --locked) else (cargo %*)
exit /b %errorlevel%
