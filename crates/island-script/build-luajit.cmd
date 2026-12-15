@echo off
setlocal
if not exist "%LUA_INC%\msvcbuild.bat" (
    echo Initialize LuaJIT with git submodule update --init -- third_party/luajit. 1>&2
    exit /b 1
)

cd /d "%LUA_INC%\.." || exit /b 1
git archive -o "%OUT_DIR%\luajit.tar" "%ISLAND_LUA_PIN%" .relver dynasm src || exit /b 1
cd /d "%OUT_DIR%\luajit" || exit /b 1
tar -xf ..\luajit.tar || exit /b 1

set "vcvars="
set "vswhere=%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe"
for /f "usebackq delims=" %%V in (`"%vswhere%" -latest -prerelease -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath`) do set "vcvars=%%V\VC\Auxiliary\Build\vcvars64.bat"
if not defined vcvars (
    echo Install the Visual Studio x64 C++ build tools and Windows SDK. 1>&2
    exit /b 1
)
call "%vcvars%" || exit /b 1
cd /d "%OUT_DIR%\luajit\src" || exit /b 1
rem msvcbuild runs its freshly linked minilua and buildvm by name.
set "PATH=%PATH%;%CD%"
call .\msvcbuild.bat || exit /b 1
for %%F in (lua51.dll lua51.lib) do if not exist "%%F" (
    >&2 echo msvcbuild.bat did not produce %%F
    exit /b 1
)
