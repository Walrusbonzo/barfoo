# Builds barfoo.exe with MSVC and puts the DLLs it needs beside it, so target\release can be
# copied elsewhere. Run windows\setup-deps.ps1 once first. -DaemonOnly leaves the window (and
# GTK) out. Other arguments go to cargo; "test" as the first one runs the tests instead:
# windows\build.ps1 test dst::

param([switch]$DaemonOnly, [Parameter(ValueFromRemainingArguments = $true)][string[]]$Rest)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (-not $env:VCPKG_ROOT) { throw 'Set VCPKG_ROOT to the vcpkg folder.' }
$deps = "$env:VCPKG_ROOT\barfoo\x64-windows-release"
$needed = if ($DaemonOnly) { 'avcodec.lib' } else { 'gtk-4.lib' }
if (-not (Test-Path "$deps\lib\$needed")) { throw 'Run windows\setup-deps.ps1 first.' }

$env:FFMPEG_DIR = $deps
# bindgen needs libclang; the one Visual Studio installs will do.
if (-not $env:LIBCLANG_PATH) {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    $dll = & $vswhere -latest -products * -find 'VC\Tools\Llvm\x64\bin\libclang.dll' | Select-Object -First 1
    if (-not $dll) { throw 'libclang.dll not found: install the Clang component of Visual Studio, or set LIBCLANG_PATH.' }
    $env:LIBCLANG_PATH = Split-Path -Parent $dll
}
# A shell opened before Rust was installed doesn't have cargo on its PATH yet.
$env:PATH = "$deps\bin;$env:PATH;$env:USERPROFILE\.cargo\bin"

# An 8 MB main-thread stack, as on Linux (Windows gives 1 MB): FFmpeg's binding generator needs
# it once GTK's headers are installed beside FFmpeg's.
#
# The compiler puts source paths in the program (for panic messages): none of them may name
# the user. Passed in the form that allows spaces in a path. The last match is the one used.
$flags = @("$env:RUSTFLAGS" -split ' ' | Where-Object { $_ }) + @(
    '-C', 'link-arg=/STACK:8388608',
    "--remap-path-prefix=$env:USERPROFILE=~",
    "--remap-path-prefix=$repo=barfoo"
)
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f

$features = @()
if ($DaemonOnly) {
    $features = @('--no-default-features')
} else {
    $env:PKG_CONFIG = "$deps\tools\pkgconf\pkgconf.exe"
    $env:PKG_CONFIG_PATH = "$deps\lib\pkgconfig"
}
$Rest = @($Rest | Where-Object { $_ })
$test = $Rest.Count -gt 0 -and $Rest[0] -eq 'test'
$Rest = @($Rest | Select-Object -Skip ([int]$test))
if ($test) {
    $cargo = @('test', '--release') + $features + $Rest
} else {
    # The walrus as the program's icon: made into a resource, which goes to the linker.
    $rc = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\rc.exe" | Sort-Object FullName | Select-Object -Last 1
    if (-not $rc) { throw 'rc.exe not found: install the Windows SDK.' }
    New-Item -ItemType Directory -Force "$repo\target" | Out-Null
    $res = "$repo\target\barfoo.res"
    & $rc.FullName /nologo /fo $res "$PSScriptRoot\barfoo.rc"
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $cargo = @('rustc', '--release', '--bin', 'barfoo') + $features + $Rest + @('--', '-C', "link-arg=$res")
}
Push-Location $repo
try { cargo @cargo } finally { Pop-Location }
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
if (-not $test) {
    $out = "$repo\target\release"
    Copy-Item "$deps\bin\*.dll" $out
    Copy-Item "$deps\tools\ffmpeg\ffmpeg.exe" $out
    if (-not $DaemonOnly) {
        # GLib starts this for the message bus that keeps barfoo to one running copy.
        Copy-Item "$deps\tools\glib\gdbus.exe" $out
        # GTK's settings schemas: without them its dialogs abort the program.
        $schemas = "$out\share\glib-2.0\schemas"
        New-Item -ItemType Directory -Force $schemas | Out-Null
        Copy-Item "$deps\share\glib-2.0\schemas\*" $schemas
        & "$deps\tools\glib\glib-compile-schemas.exe" $schemas
        # Button icons a Linux desktop has and GTK doesn't come with.
        $icons = "$out\share\icons\hicolor\scalable\actions"
        New-Item -ItemType Directory -Force $icons | Out-Null
        Copy-Item "$repo\windows\icons\*.svg" $icons
        # The window's own icon, looked up by the application's id.
        New-Item -ItemType Directory -Force "$out\share\icons\hicolor\scalable\apps" | Out-Null
        Copy-Item "$repo\assets\barfoo.svg" "$out\share\icons\hicolor\scalable\apps\org.barfoo.Player.svg"
    }
    Write-Output "Built $out\barfoo.exe"
}
