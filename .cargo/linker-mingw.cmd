@echo off
rem Rust x86_64-pc-windows-gnu linker wrapper.
rem This machine has no MSVC toolchain, so linking depends on this mingw-w64 GCC.
rem That GCC needs as.exe / ld.exe and its runtime DLLs on PATH, so we add its
rem own bin directory first and then delegate to it.
rem NOTE: keep this file ASCII-only. cmd.exe parses it with the OEM code page,
rem and non-ASCII bytes in rem lines can corrupt parsing.
setlocal
set "MINGW=D:\software\miniconda3\envs\led-demand-forecast\Library\bin"
set "PATH=%MINGW%;%PATH%"
"%MINGW%\x86_64-w64-mingw32-gcc.exe" %*
exit /b %ERRORLEVEL%
