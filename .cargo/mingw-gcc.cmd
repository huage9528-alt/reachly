@echo off
rem Rust x86_64-pc-windows-gnu linker wrapper: probe for a local MinGW-w64
rem install, prepend its bin directory to PATH, then delegate to its GCC.
rem rustc infers the linker flavour from the executable file name, so this file
rem must be named like a gcc: a name containing "link" is treated as the MSVC
rem link.exe and receives MSVC-only flags such as --high-entropy-va.
rem NOTE: keep this file ASCII-only. cmd.exe parses it with the OEM code page,
rem and non-ASCII bytes in rem lines can corrupt parsing.
setlocal
for %%D in (
  "C:\msys64\mingw64\bin"
  "%USERPROFILE%\winlibs\mingw64\bin"
  "C:\Program Files\WinLibs\mingw64\bin"
  "D:\software\miniconda3\envs\led-demand-forecast\Library\bin"
) do (
  if exist "%%~D\x86_64-w64-mingw32-gcc.exe" (
    set "MINGW=%%~D"
    goto :found
  )
)
echo [mingw-gcc] x86_64-w64-mingw32-gcc.exe not found. Install MinGW-w64 (including 1>&2
echo [mingw-gcc] binutils' dlltool), or add its bin directory to the candidate list 1>&2
echo [mingw-gcc] in this script. 1>&2
exit /b 1
:found
set "PATH=%MINGW%;%PATH%"
"%MINGW%\x86_64-w64-mingw32-gcc.exe" %*
exit /b %ERRORLEVEL%
