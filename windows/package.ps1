# Packs barfoo into dist\barfoo-<version>-windows-x64.7z, with everything it needs to run on a PC
# without developer tools. Run windows\build.ps1 first. -Apk adds the Android app. Stops if a
# file holds the path of somebody's own folder.

param([string]$Apk)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$built = if ($env:CARGO_TARGET_DIR) { "$env:CARGO_TARGET_DIR\release" } else { "$repo\target\release" }
$deps = "$env:VCPKG_ROOT\barfoo\x64-windows-release"
$7z = "$env:ProgramFiles\7-Zip\7z.exe"
if (-not (Test-Path $7z)) { throw '7-Zip not found.' }
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$dumpbin = & $vswhere -latest -products * -find 'VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe' | Select-Object -Last 1
$crt = & $vswhere -latest -products * -find 'VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT\*.dll' | Where-Object { $_ -notmatch 'onecore' }
if (-not $dumpbin -or -not $crt) { throw 'dumpbin or the Visual C++ runtime not found in Visual Studio.' }
# The program itself is asked: GTK's DLLs are there after a build without the window too.
if (-not (Test-Path "$built\barfoo.exe") -or -not (& $dumpbin /nologo /dependents "$built\barfoo.exe" | Select-String -SimpleMatch 'gtk-4-1.dll')) {
    throw "No barfoo.exe with a window in ${built}: run windows\build.ps1 first, without -DaemonOnly."
}

$out = "$repo\dist\barfoo"
if (Test-Path $out) { Remove-Item -Recurse -Force $out }
New-Item -ItemType Directory -Force "$out\licenses" | Out-Null

# The programs, and only the DLLs they lead to. The Visual C++ runtime goes along too, as not
# every PC has it.
$queue = [System.Collections.Queue]@('barfoo.exe', 'gdbus.exe')
$seen = @{}
while ($queue.Count) {
    $name = $queue.Dequeue()
    if ($seen[$name]) { continue }
    $seen[$name] = $true
    $file = "$built\$name"
    if (-not (Test-Path $file)) { $file = $crt | Where-Object { (Split-Path -Leaf $_) -eq $name } | Select-Object -First 1 }
    if (-not $file) { continue }    # part of Windows
    Copy-Item $file $out
    & $dumpbin /nologo /dependents $file | Select-String '^\s+(\S+\.dll)\s*$' | ForEach-Object { $queue.Enqueue($_.Matches[0].Groups[1].Value.ToLower()) }
}
Copy-Item -Recurse "$built\share" $out
Copy-Item "$PSScriptRoot\README.txt" $out
Get-ChildItem "$deps\share\*\copyright" | ForEach-Object { Copy-Item $_ "$out\licenses\$($_.Directory.Name).txt" }
Copy-Item "$repo\COPYING.Xiph" "$out\licenses\flac.txt"
Copy-Item "$repo\COPYING.WavPack" "$out\licenses\wavpack.txt"
Copy-Item "$repo\COPYING.truehd" "$out\licenses\truehd.txt"
Copy-Item "$repo\COPYING.DTS" "$out\licenses\dts.txt"
Copy-Item "$repo\COPYING.soxr" "$out\licenses\soxr.txt"
Copy-Item "$repo\COPYING.alac" "$out\licenses\alac.txt"
Copy-Item "$repo\COPYING.DST" "$out\licenses\dst.txt"
if ($Apk) { Copy-Item $Apk "$out\barfoo-remote.apk" }

# Nothing personal goes out: look for home folders in every file, as plain and as 16-bit text,
# and inside the app, which is a zip.
$look = @($out)
if ($Apk) {
    $unpacked = "$repo\dist\apk"
    if (Test-Path $unpacked) { Remove-Item -Recurse -Force $unpacked }
    & $7z x $Apk "-o$unpacked" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "$Apk can't be unpacked." }
    $look += $unpacked
}
$personal = '(?i)([a-z]:|[\\/][a-z])?[\\/]+(Users|home)[\\/]+[\w.-]+[\\/]|[\\/]' + [regex]::Escape($env:USERNAME) + '[\\/]'
$latin1 = [Text.Encoding]::GetEncoding(28591)
$found = foreach ($f in Get-ChildItem -Recurse -File $look) {
    $text = $latin1.GetString([IO.File]::ReadAllBytes($f.FullName))
    foreach ($m in [regex]::Matches($text + "`n" + $text.Replace("`0", ''), $personal)) { "$($f.Name): $($m.Value)" }
}
if ($found) { throw "Personal paths found, nothing packed:`n$(($found | Sort-Object -Unique) -join "`n")" }

$version = [regex]::Match([IO.File]::ReadAllText("$repo\Cargo.toml"), '(?m)^version = "([^"]+)"').Groups[1].Value
if (-not $version) { throw 'No version in Cargo.toml.' }
$archive = "$repo\dist\barfoo-$version-windows-x64.7z"
if (Test-Path $archive) { Remove-Item $archive }
& $7z a -t7z -mx=9 $archive $out | Out-Null
if ($LASTEXITCODE -ne 0) { throw '7-Zip failed.' }
Write-Output ("Packed $archive ({0:N1} MB)" -f ((Get-Item $archive).Length / 1MB))
