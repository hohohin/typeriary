#requires -Version 5.1
[CmdletBinding(DefaultParameterSetName = 'Release')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Local')]
    [switch]$FromLocal,
    [Parameter(ParameterSetName = 'Release')]
    [ValidateNotNullOrEmpty()]
    [string]$Version = 'latest',
    [Parameter(Mandatory, ParameterSetName = 'Remove')]
    [switch]$Uninstall,
    [ValidateNotNullOrEmpty()]
    [string]$InstallDir = "$env:LOCALAPPDATA\Typeriary\bin"
)

$ErrorActionPreference = 'Stop'
$InstallDir = [IO.Path]::GetFullPath($PSCmdlet.GetUnresolvedProviderPathFromPSPath($InstallDir))
if ($InstallDir.Contains(';')) { throw 'InstallDir cannot contain the PATH separator (;).' }
$binaries = 'typeriary.exe', 'typeriary-gui.exe'
$archiveName = 'typeriary-windows-x86_64.zip'

function Get-UpdatedPath([string]$Value, [string]$Directory, [bool]$Remove) {
    $entries = [Collections.Generic.List[string]]::new()
    $found = $false
    if ($Value) {
        foreach ($part in $Value.Split(';')) {
            $expanded = [Environment]::ExpandEnvironmentVariables($part.Trim().Trim('"'))
            if ($expanded.Replace('/', '\').TrimEnd('\') -ieq $Directory.TrimEnd('\')) {
                if ($Remove -or $found) { continue }
                $found = $true
            }
            $entries.Add($part)
        }
    }
    if (!$Remove -and !$found) { $entries.Add($Directory) }
    return $entries -join ';'
}

function Update-UserPath([string]$Directory, [bool]$Remove) {
    # Preserve expandable entries such as %LOCALAPPDATA% and the registry value type.
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    if (!$key -and !$Remove) { $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment') }
    if ($key) {
        try {
            $value = $key.GetValue('Path', $null, 'DoNotExpandEnvironmentNames')
            $updated = Get-UpdatedPath $value $Directory $Remove
            if ($updated -cne [string]$value) {
                $kind = if ($null -eq $value) { 'ExpandString' } else { $key.GetValueKind('Path') }
                $key.SetValue('Path', $updated, $kind)
            }
        } finally { $key.Dispose() }
    }
    $env:Path = Get-UpdatedPath $env:Path $Directory $Remove
}

function Get-ReleaseBinaries([string]$Destination) {
    $repo = 'https://github.com/hohohin/typeriary/releases'
    $tag = if ($Version -eq 'latest') {
        (Invoke-RestMethod 'https://api.github.com/repos/hohohin/typeriary/releases/latest').tag_name
    } else { $Version }
    if (!$tag -or !$tag.StartsWith('v', [StringComparison]::Ordinal)) { throw 'Expected a v-prefixed release tag.' }
    $base = "$repo/download/$([Uri]::EscapeDataString($tag))"
    $archive = Join-Path $Destination $archiveName
    $manifest = Join-Path $Destination 'SHA256SUMS.txt'
    Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS.txt" -OutFile $manifest
    $pattern = '^([0-9a-fA-F]{64})\s+\*?' + [regex]::Escape($archiveName) + '$'
    $sums = @(Select-String -LiteralPath $manifest -Pattern $pattern -CaseSensitive)
    if ($sums.Count -ne 1) { throw "Expected one SHA-256 checksum for $archiveName." }
    Invoke-WebRequest -UseBasicParsing -Uri "$base/$archiveName" -OutFile $archive
    $actual = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash
    if ($actual -ine $sums[0].Matches[0].Groups[1].Value) { throw 'Release SHA-256 mismatch.' }

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($archive)
    try {
        foreach ($name in $binaries) {
            $entry = $zip.GetEntry($name)
            if (!$entry -or !$entry.Length) { throw "Release archive is missing $name." }
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $Destination $name))
        }
    } finally { $zip.Dispose() }
}

function Get-LocalBinaries([string]$Destination) {
    $root = Split-Path -Parent $PSScriptRoot
    Push-Location -LiteralPath $root
    try {
        cargo build --release --bin typeriary --bin typeriary-gui --locked --target-dir target
        if ($LASTEXITCODE -ne 0) { throw 'Cargo release build failed.' }
        foreach ($name in $binaries) {
            [IO.File]::Copy((Join-Path $root "target\release\$name"), (Join-Path $Destination $name))
        }
    } finally { Pop-Location }
}

function Set-Installation([string]$Source, [bool]$Remove) {
    if (!$Remove) { $null = [IO.Directory]::CreateDirectory($InstallDir) }
    $incoming = @{}
    $saved = @{}
    $installed = @()
    try {
        if (!$Remove) {
            foreach ($name in $binaries) {
                $target = Join-Path $InstallDir $name
                $incoming[$target] = "$target.$([guid]::NewGuid()).tmp"
                [IO.File]::Copy((Join-Path $Source $name), $incoming[$target])
            }
        }
        foreach ($name in $binaries) {
            $target = Join-Path $InstallDir $name
            if ([IO.File]::Exists($target)) {
                $backup = "$target.$([guid]::NewGuid()).bak"
                [IO.File]::Move($target, $backup)
                $saved[$target] = $backup
            }
            if (!$Remove) {
                [IO.File]::Move($incoming[$target], $target)
                $installed += $target
            }
        }
        Update-UserPath $InstallDir $Remove
    } catch {
        foreach ($target in $installed) { [IO.File]::Delete($target) }
        foreach ($target in $saved.Keys) { [IO.File]::Move($saved[$target], $target) }
        throw
    } finally {
        foreach ($file in $incoming.Values) { [IO.File]::Delete($file) }
    }
    foreach ($backup in $saved.Values) { [IO.File]::Delete($backup) }
}

$staging = Join-Path ([IO.Path]::GetTempPath()) ("typeriary-" + [guid]::NewGuid())
$mutex = [Threading.Mutex]::new($false, 'Local\Typeriary.PackageInstall')
try {
    if (!$Uninstall) {
        $null = [IO.Directory]::CreateDirectory($staging)
        if ($FromLocal) { Get-LocalBinaries $staging } else { Get-ReleaseBinaries $staging }
    }
    try { $null = $mutex.WaitOne() } catch [Threading.AbandonedMutexException] { }
    try { Set-Installation $staging $Uninstall.IsPresent } finally { $mutex.ReleaseMutex() }
    if ($Uninstall) { Write-Host "Removed Typeriary from $InstallDir." }
    else { Write-Host "Installed Typeriary in $InstallDir." }
} finally {
    $mutex.Dispose()
    if ([IO.Directory]::Exists($staging)) {
        foreach ($name in ($binaries + @($archiveName, 'SHA256SUMS.txt'))) {
            [IO.File]::Delete((Join-Path $staging $name))
        }
        [IO.Directory]::Delete($staging)
    }
}
