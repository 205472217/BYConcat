@echo off
setlocal
cd /d "%~dp0"
title Concat UI - build + package

echo ============================================================
echo  Concat UI : build and package
echo  Output: package\concat  (portable, x64 Windows)
echo ============================================================
echo.

set "ROOT=%~dp0"
set "ROOT=%ROOT:~0,-1%"
set "FF=C:\FFmpeg"
set "ORT=%ROOT%\third\onnxruntime"
set "CMAKE_DIR=C:\CMake\bin"
set "NINJA_DIR=C:\Ninja"
set "VSROOT=C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools"
set "MSVCV=14.51.36231"
if not exist "%VSROOT%\VC\Tools\MSVC\%MSVCV%\bin\Hostx64\x64\cl.exe" (
  for /f "delims=" %%v in ('dir /b /ad "%VSROOT%\VC\Tools\MSVC" 2^>nul') do set "MSVCV=%%v"
)
set "MSVC=%VSROOT%\VC\Tools\MSVC\%MSVCV%"
set "CRT=%VSROOT%\VC\Redist\MSVC\%MSVCV%\x64\Microsoft.VC145.CRT"
set "SDK=C:\Program Files (x86)\Windows Kits\10"
set "SDKV=10.0.26100.0"
set "CARGO=%USERPROFILE%\.cargo\bin"
set "OUT=%ROOT%\package\concat"

echo [0/3] Checking toolchain and dependencies...
for %%p in ("%FF%\bin\avcodec-62.dll" "%ORT%\lib\onnxruntime.dll" "%CMAKE_DIR%\cmake.exe" "%NINJA_DIR%\ninja.exe" "%MSVC%\bin\Hostx64\x64\cl.exe" "C:\llvm\bin\libclang.dll" "%CARGO%\cargo.exe" "%CRT%\MSVCP140.dll" "%SDK%\bin\%SDKV%\x64\rc.exe" "%ROOT%\assets\icons\concat.ico" "%ROOT%\assets\icons\concat_logo_256.png") do (
  if not exist %%p ( echo [ERROR] missing: %%p & goto :fail )
)
echo       OK
echo       FFmpeg : %FF%
echo       ORT    : %ORT%
echo       CMake  : %CMAKE_DIR%
echo       Ninja  : %NINJA_DIR%

rem ---- Build environment (fixed paths only) ----
set "FFMPEG_DIR=%FF%"
set "LIBCLANG_PATH=C:\llvm\bin"
set "ORT_DIR=%ORT%"
set "ORT_LIB_LOCATION=%ORT%\lib"
set "ORT_PREFER_DYNAMIC_LINK=1"
set "GGML_NATIVE=OFF"
rem Build whisper/ggml as shared DLLs, with one CPU backend module per
rem x86_64 generation loaded at run time (the official bundle's build).
rem Smaller exe and lighter final link; the DLLs are copied below.
set "GGML_BACKEND_DL=ON"
set "GGML_CPU_ALL_VARIANTS=ON"
set "CMAKE_GENERATOR=Ninja"
set "CXXFLAGS=-EHsc"
set "RC_PATH=%SDK%\bin\%SDKV%\x64\rc.exe"
set "LIB=%MSVC%\lib\x64;%SDK%\Lib\%SDKV%\um\x64;%SDK%\Lib\%SDKV%\ucrt\x64;%ORT%\lib"
set "INCLUDE=%MSVC%\include;%SDK%\Include\%SDKV%\um;%SDK%\Include\%SDKV%\shared;%SDK%\Include\%SDKV%\winrt;%SDK%\Include\%SDKV%\ucrt;%FF%\include"
set "PATH=%MSVC%\bin\Hostx64\x64;C:\llvm\bin;%CMAKE_DIR%;%NINJA_DIR%;%SDK%\bin\%SDKV%\x64;%FF%\bin;%ORT%\lib;%CARGO%;%PATH%"

rem Stage 2: use LLVM lld-link when it is installed; fall back to link.exe.
rem This only selects the linker; function and generated code are unchanged.
where lld-link >nul 2>nul
if not errorlevel 1 (
  set "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=lld-link"
  echo       Linker : lld-link
) else (
  echo       Linker : MSVC link.exe, lld-link not found
)
rem Keep at most two cargo jobs: earlier crates stay parallel for speed,
rem while the final window crate is capped to one LLVM codegen unit in Cargo.toml.
set "CARGO_BUILD_JOBS=2"

rem Two jobs for the earlier crates; the window crate itself is built with
rem one codegen unit so the final codegen peak stays inside 10 GB.
echo [1/3] cargo build --profile quick -p concat --jobs 2
pushd "%ROOT%\src"
call cargo build --profile quick -p concat --jobs 2
if errorlevel 1 ( popd & echo [ERROR] cargo build failed & goto :fail )
popd
set "EXE=%ROOT%\src\target\quick\concat.exe"
if not exist "%EXE%" ( echo [ERROR] %EXE% not found & goto :fail )

echo [2/3] Staging package\concat
if exist "%OUT%" rmdir /s /q "%OUT%"
mkdir "%OUT%" 2>nul
if not exist "%OUT%" ( echo [ERROR] cannot create %OUT% & goto :fail )
copy /Y "%EXE%" "%OUT%\" >nul || goto :fail
rem whisper/ggml shared runtime: whisper.dll, ggml*.dll and ggml-cpu-*.dll.
copy /Y "%ROOT%\src\target\quick\whisper*.dll" "%OUT%\" >nul 2>nul
copy /Y "%ROOT%\src\target\quick\ggml*.dll" "%OUT%\" >nul 2>nul
dir /b "%OUT%\whisper*.dll" >nul 2>nul || ( echo [ERROR] whisper DLLs missing from %ROOT%\src\target\quick & goto :fail )
dir /b "%OUT%\ggml*.dll" >nul 2>nul || ( echo [ERROR] ggml DLLs missing from %ROOT%\src\target\quick & goto :fail )
dir /b "%OUT%\ggml-cpu*.dll" >nul 2>nul || ( echo [ERROR] ggml CPU backend modules missing & goto :fail )
copy /Y "%FF%\bin\*.dll" "%OUT%\" >nul || goto :fail
copy /Y "%ORT%\lib\*.dll" "%OUT%\" >nul || goto :fail
rem The whole VC++ CRT folder: small, and covers imported DLLs of every DLL above.
copy /Y "%CRT%\*.dll" "%OUT%\" >nul || goto :fail
copy /Y "%ROOT%\assets\icons\concat.ico" "%OUT%\" >nul || goto :fail
copy /Y "%ROOT%\LICENSE" "%OUT%\" >nul || goto :fail
copy /Y "%ROOT%\THIRD_PARTY_NOTICES.md" "%OUT%\" >nul || goto :fail

echo [3/3] Verifying with a clean PATH (simulates another machine)
setlocal
set "PATH=C:\Windows\System32;C:\Windows"
pushd "%OUT%"
call concat.exe --version
if errorlevel 1 ( popd & echo [ERROR] packaged exe did not start & goto :fail )
popd
endlocal

echo.
echo ============================================================
echo  DONE: %OUT%
echo  Copy this folder to another x64 Windows machine and run
echo  concat.exe directly. No install, no PATH setup needed.
echo ============================================================
echo.
dir /b "%OUT%"
echo.
if /i not "%CONCAT_NO_PAUSE%"=="1" pause
exit /b 0

:fail
echo.
echo ============================================================
echo  BUILD FAILED. Finish the install checklist first, then retry.
echo ============================================================
if /i not "%CONCAT_NO_PAUSE%"=="1" pause
exit /b 1
