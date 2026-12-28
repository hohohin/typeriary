#requires -Version 5.1
[CmdletBinding()]
param(
    [switch]$SkipCargoBuild
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location -LiteralPath $root
try {
    $cargoToml = Get-Content -LiteralPath (Join-Path $root 'Cargo.toml') -Raw -Encoding UTF8
    if ($cargoToml -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
        throw 'Could not parse workspace version from Cargo.toml.'
    }
    $version = $Matches[1]
    Write-Host "Building Typeriary Windows Installer v$version..."

    if (-not $SkipCargoBuild) {
        cargo build --release --bin typeriary --bin typeriary-gui --locked
        if ($LASTEXITCODE -ne 0) {
            throw 'cargo build --release failed.'
        }
    }

    $guiExe = Join-Path $root 'target\release\typeriary-gui.exe'
    $cliExe = Join-Path $root 'target\release\typeriary.exe'
    foreach ($exe in @($guiExe, $cliExe)) {
        if (-not (Test-Path -LiteralPath $exe)) {
            throw "Missing release binary: $exe"
        }
    }

    # Audit PE imported DLLs if dumpbin.exe is available.
    $dumpbin = Get-ChildItem -Path 'C:\Program Files\Microsoft Visual Studio', 'C:\Program Files (x86)\Microsoft Visual Studio' -Recurse -Filter 'dumpbin.exe' -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -match 'Hostx64\\x64\\dumpbin\.exe$' } |
        Select-Object -First 1 -ExpandProperty FullName
    if ($dumpbin) {
        foreach ($exe in @($guiExe, $cliExe)) {
            Write-Host "Checking DLL dependencies: $(Split-Path -Leaf $exe)"
            $raw = & $dumpbin /NOLOGO /DEPENDENTS $exe
            $dlls = @($raw | ForEach-Object {
                if ($_ -match '^\s*([A-Za-z0-9._-]+\.dll)\s*$') { $Matches[1] }
            } | Sort-Object -Unique)
            Write-Host ("  DLLs: " + ($dlls -join ', '))
            if ($dlls -contains 'WebView2Loader.dll') {
                throw "Unexpected dynamic dependency on WebView2Loader.dll in $exe."
            }
        }
    } else {
        Write-Warning 'dumpbin.exe not found; skipped PE DLL import audit.'
    }

    # Locate freshly generated typeriary.ico from build.rs OUT_DIR.
    $icoFile = Get-ChildItem -Path (Join-Path $root 'target\release\build') -Recurse -Filter 'typeriary.ico' -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTimeUtc -Descending |
        Select-Object -First 1 -ExpandProperty FullName
    if (-not $icoFile) {
        throw 'Could not locate generated typeriary.ico in target\release\build.'
    }
    Write-Host "Using icon: $icoFile"

    # Locate Inno Setup 6 ISCC.exe.
    $iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source)
    if (-not $iscc) {
        $candidates = @(
            (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
            'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
            'C:\Program Files\Inno Setup 6\ISCC.exe'
        )
        $iscc = $candidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
    }
    if (-not $iscc) {
        throw 'Inno Setup 6 (ISCC.exe) not found. Install via: winget install --id JRSoftware.InnoSetup -e'
    }
    Write-Host "Using ISCC: $iscc"

    # Prefer official ChineseSimplified.isl if installed; otherwise fall back to Default.isl.
    $langDir = Join-Path (Split-Path -Parent $iscc) 'Languages'
    $zhIsl = Join-Path $langDir 'ChineseSimplified.isl'
    $langArg = if (Test-Path -LiteralPath $zhIsl) { $zhIsl } else { 'compiler:Default.isl' }
    Write-Host "Using language file: $langArg"

    # Ensure packaging/typeriary.iss is encoded with UTF-8 BOM for Inno Setup Unicode safety.
    $issPath = Join-Path $root 'packaging\typeriary.iss'
    $issBytes = [IO.File]::ReadAllBytes($issPath)
    $hasBom = ($issBytes.Length -ge 3 -and $issBytes[0] -eq 0xEF -and $issBytes[1] -eq 0xBB -and $issBytes[2] -eq 0xBF)
    if (-not $hasBom) {
        $utf8Bom = New-Object Text.UTF8Encoding($true)
        $text = [Text.Encoding]::UTF8.GetString($issBytes)
        [IO.File]::WriteAllText($issPath, $text, $utf8Bom)
    }

    $distDir = Join-Path $root 'dist'
    $null = [IO.Directory]::CreateDirectory($distDir)

    & $iscc `
        "/DMyAppVersion=$version" `
        "/DMySourceRoot=$root" `
        "/DMyIconFile=$icoFile" `
        "/DMyOutputDir=$distDir" `
        "/DMyLangFile=$langArg" `
        $issPath
    if ($LASTEXITCODE -ne 0) {
        throw "ISCC failed with exit code $LASTEXITCODE."
    }

    $setupName = "Typeriary-Setup-$version-x64.exe"
    $setupPath = Join-Path $distDir $setupName
    if (-not (Test-Path -LiteralPath $setupPath)) {
        throw "Expected installer was not produced: $setupPath"
    }
    $hash = (Get-FileHash -LiteralPath $setupPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $sizeMb = [Math]::Round((Get-Item -LiteralPath $setupPath).Length / 1MB, 2)
    Set-Content -LiteralPath (Join-Path $distDir 'SHA256SUMS.txt') -Encoding ascii -Value "$hash  $setupName"

    Write-Host ''
    Write-Host "Installer built successfully:"
    Write-Host "  File:   $setupPath ($sizeMb MB)"
    Write-Host "  SHA256: $hash"
    Write-Host "  Sums:   $(Join-Path $distDir 'SHA256SUMS.txt')"
} finally {
    Pop-Location
}
