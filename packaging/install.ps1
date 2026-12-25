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
    [Parameter(ParameterSetName = 'Release')]
    [Parameter(ParameterSetName = 'Local')]
    [switch]$NoShortcut,
    [ValidateNotNullOrEmpty()]
    [string]$InstallDir = "$env:LOCALAPPDATA\Typeriary\bin"
)

$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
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

function Send-EnvironmentChange {
    if (-not ('Typeriary.NativeMethods' -as [type])) {
        Add-Type -Namespace Typeriary -Name NativeMethods -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true, CharSet = System.Runtime.InteropServices.CharSet.Unicode)]
public static extern System.IntPtr SendMessageTimeout(
    System.IntPtr hWnd,
    uint Msg,
    System.UIntPtr wParam,
    string lParam,
    uint fuFlags,
    uint uTimeout,
    out System.UIntPtr lpdwResult);
'@
    }
    $result = [UIntPtr]::Zero
    $null = [Typeriary.NativeMethods]::SendMessageTimeout(
        [IntPtr]0xffff,
        0x001A,
        [UIntPtr]::Zero,
        'Environment',
        2,
        5000,
        [ref]$result
    )
}

function Update-UserPath([string]$Directory, [bool]$Remove) {
    # Preserve expandable entries such as %LOCALAPPDATA% and the registry value type.
    $changed = $false
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    if (!$key -and !$Remove) { $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment') }
    if ($key) {
        try {
            $value = $key.GetValue('Path', $null, 'DoNotExpandEnvironmentNames')
            $updated = Get-UpdatedPath $value $Directory $Remove
            if ($updated -cne [string]$value) {
                $kind = if ($null -eq $value) { 'ExpandString' } else { $key.GetValueKind('Path') }
                $key.SetValue('Path', $updated, $kind)
                $changed = $true
            }
        } finally { $key.Dispose() }
    }
    $env:Path = Get-UpdatedPath $env:Path $Directory $Remove
    if ($changed) {
        try {
            Send-EnvironmentChange
        } catch {
            Write-Warning "Failed to broadcast environment change: $($_.Exception.Message)"
        }
    }
    return $changed
}

function Get-StartMenuShortcutPath([string]$ProgramsDir = [Environment]::GetFolderPath('Programs')) {
    if ([string]::IsNullOrWhiteSpace($ProgramsDir)) { return $null }
    return Join-Path $ProgramsDir 'Typeriary.lnk'
}

function Set-StartMenuShortcut(
    [string]$Directory,
    [string]$ShortcutPath = (Get-StartMenuShortcutPath)
) {
    if ([string]::IsNullOrWhiteSpace($ShortcutPath)) {
        Write-Warning 'Start Menu Programs folder is unavailable; skipped creating Start Menu shortcut.'
        return $false
    }
    $targetExe = Join-Path $Directory 'typeriary-gui.exe'
    $shell = $null
    $shortcut = $null
    try {
        $parent = Split-Path -Parent $ShortcutPath
        if ($parent) { $null = [IO.Directory]::CreateDirectory($parent) }
        $shell = New-Object -ComObject WScript.Shell
        $shortcut = $shell.CreateShortcut($ShortcutPath)
        $shortcut.TargetPath = $targetExe
        $shortcut.WorkingDirectory = $Directory
        $shortcut.IconLocation = "$targetExe,0"
        $shortcut.Description = 'Typeriary 本地工作记忆与实时翻译控制台'
        $shortcut.Save()
        return $true
    } catch {
        Write-Warning "Failed to create Start Menu shortcut at ${ShortcutPath}: $($_.Exception.Message)"
        return $false
    } finally {
        if ($null -ne $shortcut -and [Runtime.InteropServices.Marshal]::IsComObject($shortcut)) {
            $null = [Runtime.InteropServices.Marshal]::FinalReleaseComObject($shortcut)
        }
        if ($null -ne $shell -and [Runtime.InteropServices.Marshal]::IsComObject($shell)) {
            $null = [Runtime.InteropServices.Marshal]::FinalReleaseComObject($shell)
        }
    }
}

function Remove-StartMenuShortcut(
    [string]$Directory,
    [string]$ShortcutPath = (Get-StartMenuShortcutPath)
) {
    if ([string]::IsNullOrWhiteSpace($ShortcutPath) -or ![IO.File]::Exists($ShortcutPath)) {
        return $false
    }
    $expectedTarget = (Join-Path $Directory 'typeriary-gui.exe').Replace('/', '\').TrimEnd('\')
    $shouldDelete = $false
    $shell = $null
    $shortcut = $null
    try {
        $shell = New-Object -ComObject WScript.Shell
        $shortcut = $shell.CreateShortcut($ShortcutPath)
        $rawTarget = [string]$shortcut.TargetPath
        if ([string]::IsNullOrWhiteSpace($rawTarget)) {
            $shouldDelete = $true
        } else {
            $expandedTarget = [Environment]::ExpandEnvironmentVariables($rawTarget.Trim().Trim('"')).Replace('/', '\').TrimEnd('\')
            if ($expandedTarget -ieq $expectedTarget -or ![IO.File]::Exists($expandedTarget)) {
                $shouldDelete = $true
            }
        }
    } catch {
        $shouldDelete = $true
    } finally {
        if ($null -ne $shortcut -and [Runtime.InteropServices.Marshal]::IsComObject($shortcut)) {
            $null = [Runtime.InteropServices.Marshal]::FinalReleaseComObject($shortcut)
        }
        if ($null -ne $shell -and [Runtime.InteropServices.Marshal]::IsComObject($shell)) {
            $null = [Runtime.InteropServices.Marshal]::FinalReleaseComObject($shell)
        }
    }
    if (!$shouldDelete) { return $false }
    try {
        [IO.File]::Delete($ShortcutPath)
        return $true
    } catch {
        Write-Warning "Failed to remove Start Menu shortcut at ${ShortcutPath}: $($_.Exception.Message)"
        return $false
    }
}

function Remove-AutostartEntry([string]$Directory) {
    $subKey = 'Software\Microsoft\Windows\CurrentVersion\Run'
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($subKey, $true)
    if (!$key) { return $false }
    try {
        $raw = $key.GetValue('Typeriary', $null)
        if ($null -eq $raw) { return $false }
        $trimmed = ([string]$raw).TrimStart()
        $exePath = if ($trimmed.StartsWith('"')) {
            $end = $trimmed.IndexOf('"', 1)
            if ($end -gt 1) { $trimmed.Substring(1, $end - 1) } else { '' }
        } else {
            ($trimmed -split '\s+', 2)[0]
        }
        if ([string]::IsNullOrWhiteSpace($exePath)) { return $false }
        $expanded = [Environment]::ExpandEnvironmentVariables($exePath).Replace('/', '\')
        $parent = try { [IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($expanded)) } catch { $null }
        if ($parent -and ($parent.TrimEnd('\') -ieq $Directory.TrimEnd('\'))) {
            $key.DeleteValue('Typeriary', $false)
            return $true
        }
        return $false
    } catch {
        Write-Warning "Failed to remove autostart registry entry: $($_.Exception.Message)"
        return $false
    } finally {
        $key.Dispose()
    }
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

function Stop-InstalledProcesses([string]$Directory) {
    $dirNorm = $Directory.Replace('/', '\').TrimEnd('\')
    foreach ($procName in @('typeriary-gui', 'typeriary')) {
        $procs = @(Get-Process -Name $procName -ErrorAction SilentlyContinue)
        foreach ($p in $procs) {
            $exe = $null
            try { $exe = $p.MainModule.FileName } catch { }
            if (!$exe) { continue }
            $parent = [IO.Path]::GetDirectoryName($exe).Replace('/', '\').TrimEnd('\')
            if ($parent -ine $dirNorm) { continue }
            try {
                if ($p.MainWindowHandle -ne [IntPtr]::Zero) {
                    $null = $p.CloseMainWindow()
                    $null = $p.WaitForExit(3000)
                }
                if (!$p.HasExited) {
                    Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
                    $null = $p.WaitForExit(3000)
                }
            } catch {
                Write-Warning "Failed to stop running process $($p.Name) ($($p.Id)): $($_.Exception.Message)"
            }
        }
    }
}

function Invoke-RimeUninstallIfPresent([string]$Directory) {
    $cli = Join-Path $Directory 'typeriary.exe'
    if (![IO.File]::Exists($cli)) { return }
    try {
        $proc = Start-Process -FilePath $cli -ArgumentList 'rime', 'uninstall' -NoNewWindow -PassThru
        if (!$proc.WaitForExit(20000)) {
            try { $proc.Kill() } catch { }
        }
    } catch {
        Write-Warning "Skipped Rime plugin cleanup: $($_.Exception.Message)"
    }
}

function Stop-ManagedLlamaServer([string]$DataDir = (Join-Path $env:USERPROFILE '.typeriary')) {
    if ([string]::IsNullOrWhiteSpace($DataDir)) { return $false }
    $statePath = Join-Path $DataDir 'llm\runtime-state.json'
    if (![IO.File]::Exists($statePath)) { return $false }

    $state = $null
    try {
        $raw = [IO.File]::ReadAllText($statePath, [Text.Encoding]::UTF8)
        $state = $raw | ConvertFrom-Json
    } catch {
        Write-Warning "Skipped managed llama-server stop: failed to parse runtime-state.json ($($_.Exception.Message))"
        return $false
    }
    if ($null -eq $state) { return $false }

    $procId = 0
    try { $procId = [int]$state.pid } catch { return $false }
    if ($procId -le 0) { return $false }

    $recordedExeRaw = [string]$state.exe_path
    if ([string]::IsNullOrWhiteSpace($recordedExeRaw)) { return $false }
    $recordedExe = $null
    try { $recordedExe = [IO.Path]::GetFullPath($recordedExeRaw).Replace('/', '\') } catch { return $false }

    # Collect allowed managed <llm_root>\runtime\ roots (default + configured builtin.llm_root if present).
    $runtimeRoots = [Collections.Generic.List[string]]::new()
    try {
        $defaultRoot = [IO.Path]::GetFullPath((Join-Path $DataDir 'llm\runtime')).Replace('/', '\').TrimEnd('\') + '\'
        $runtimeRoots.Add($defaultRoot)
    } catch { }
    $configPath = Join-Path $DataDir 'config.json'
    if ([IO.File]::Exists($configPath)) {
        try {
            $cfg = [IO.File]::ReadAllText($configPath, [Text.Encoding]::UTF8) | ConvertFrom-Json
            if ($null -ne $cfg -and $null -ne $cfg.builtin -and ![string]::IsNullOrWhiteSpace([string]$cfg.builtin.llm_root)) {
                $customRoot = [IO.Path]::GetFullPath((Join-Path ([string]$cfg.builtin.llm_root) 'runtime')).Replace('/', '\').TrimEnd('\') + '\'
                if (-not ($runtimeRoots | Where-Object { $_ -ieq $customRoot })) {
                    $runtimeRoots.Add($customRoot)
                }
            }
        } catch { }
    }

    $underManagedRoot = $false
    foreach ($root in $runtimeRoots) {
        if ($recordedExe.StartsWith($root, [StringComparison]::OrdinalIgnoreCase)) {
            $underManagedRoot = $true
            break
        }
    }
    if (!$underManagedRoot) { return $false }
    if ([IO.Path]::GetFileName($recordedExe) -ine 'llama-server.exe') { return $false }

    $proc = Get-Process -Id $procId -ErrorAction SilentlyContinue
    if ($null -eq $proc) { return $false }

    $actualExeRaw = $null
    try { $actualExeRaw = $proc.MainModule.FileName } catch { }
    if ([string]::IsNullOrWhiteSpace($actualExeRaw)) { return $false }
    $actualExe = $null
    try { $actualExe = [IO.Path]::GetFullPath($actualExeRaw).Replace('/', '\') } catch { return $false }
    if ($actualExe -ine $recordedExe) { return $false }

    # Verify process creation time (FILETIME 100ns ticks) if recorded in state.
    if ($null -ne $state.process_creation_time) {
        $expectedCt = [int64]0
        try { $expectedCt = [int64]$state.process_creation_time } catch { return $false }
        if ($expectedCt -gt 0) {
            $actualCt = [int64]0
            try { $actualCt = $proc.StartTime.ToFileTimeUtc() } catch { return $false }
            if ($actualCt -ne $expectedCt) { return $false }
        }
    }

    try {
        if ($proc.MainWindowHandle -ne [IntPtr]::Zero) {
            $null = $proc.CloseMainWindow()
            $null = $proc.WaitForExit(3000)
        }
        if (!$proc.HasExited) {
            Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
            $null = $proc.WaitForExit(5000)
        }
        return $true
    } catch {
        Write-Warning "Failed to stop managed llama-server ($($proc.Id)): $($_.Exception.Message)"
        return $false
    }
}

function Set-Installation([string]$Source, [bool]$Remove) {
    if ($Remove) { Invoke-RimeUninstallIfPresent $InstallDir }
    Stop-InstalledProcesses $InstallDir
    $null = Stop-ManagedLlamaServer
    if (!$Remove) { $null = [IO.Directory]::CreateDirectory($InstallDir) }
    $incoming = @{}
    $saved = @{}
    $installed = @()
    $pathChanged = $false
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
        $pathChanged = Update-UserPath $InstallDir $Remove
    } catch {
        foreach ($target in $installed) { [IO.File]::Delete($target) }
        foreach ($target in $saved.Keys) { [IO.File]::Move($saved[$target], $target) }
        throw
    } finally {
        foreach ($file in $incoming.Values) { [IO.File]::Delete($file) }
    }
    foreach ($backup in $saved.Values) {
        try {
            [IO.File]::Delete($backup)
        } catch {
            Write-Warning "Failed to remove backup binary at ${backup}: $($_.Exception.Message)"
        }
    }
    if ($Remove -and [IO.Directory]::Exists($InstallDir)) {
        foreach ($stale in [IO.Directory]::GetFiles($InstallDir, '*.bak')) {
            try { [IO.File]::Delete($stale) } catch { }
        }
        try {
            if (@([IO.Directory]::GetFileSystemEntries($InstallDir)).Count -eq 0) {
                [IO.Directory]::Delete($InstallDir)
            }
        } catch { }
    }
    return $pathChanged
}

function Write-InstallSummary(
    [string]$Directory,
    [bool]$PathChanged,
    [bool]$ShortcutSkipped,
    [bool]$ShortcutCreated,
    [string]$ShortcutPath
) {
    $pathNote = if ($PathChanged) {
        '已更新用户 PATH；其他终端请重新打开后再运行命令'
    } else {
        '用户 PATH 已包含安装目录'
    }
    Write-Host "Typeriary 已安装到: $Directory"
    if ($ShortcutSkipped) {
        Write-Host '- 开始菜单快捷方式: 已跳过（-NoShortcut）'
        Write-Host "- 启动方式: 在终端运行 typeriary-gui，或直接启动 $(Join-Path $Directory 'typeriary-gui.exe')（$pathNote）"
    } elseif ($ShortcutCreated) {
        Write-Host "- 开始菜单快捷方式: 已创建「Typeriary」（$ShortcutPath）"
        Write-Host "- 启动方式: 在开始菜单打开「Typeriary」，或在终端运行 typeriary-gui（$pathNote）"
    } else {
        Write-Host '- 开始菜单快捷方式: 未创建（请查看上方警告，不影响程序运行）'
        Write-Host "- 启动方式: 在终端运行 typeriary-gui，或直接启动 $(Join-Path $Directory 'typeriary-gui.exe')（$pathNote）"
    }
    Write-Host '- 个人数据目录: %USERPROFILE%\.typeriary'
}

function Write-UninstallSummary(
    [string]$Directory,
    [bool]$ShortcutRemoved
) {
    Write-Host "Typeriary 已从 $Directory 卸载。"
    if ($ShortcutRemoved) {
        Write-Host '- 已移除: 程序文件（typeriary.exe、typeriary-gui.exe）、用户 PATH 项与开始菜单快捷方式'
    } else {
        Write-Host '- 已移除: 程序文件（typeriary.exe、typeriary-gui.exe）与用户 PATH 项（未发现指向该安装目录的开始菜单快捷方式）'
    }
    Write-Host '- 已保留: 个人数据目录 %USERPROFILE%\.typeriary（如需彻底清理，可手动删除该目录）'
}

$staging = Join-Path ([IO.Path]::GetTempPath()) ("typeriary-" + [guid]::NewGuid())
$mutex = [Threading.Mutex]::new($false, 'Local\Typeriary.PackageInstall')
$shortcutPath = Get-StartMenuShortcutPath
$pathChanged = $false
$shortcutCreated = $false
$shortcutRemoved = $false
try {
    if (!$Uninstall) {
        $null = [IO.Directory]::CreateDirectory($staging)
        if ($FromLocal) { Get-LocalBinaries $staging } else { Get-ReleaseBinaries $staging }
    }
    try { $null = $mutex.WaitOne() } catch [Threading.AbandonedMutexException] { }
    try {
        $pathChanged = Set-Installation $staging $Uninstall.IsPresent
        if ($Uninstall) {
            $shortcutRemoved = Remove-StartMenuShortcut $InstallDir $shortcutPath
            $null = Remove-AutostartEntry $InstallDir
        } elseif (!$NoShortcut) {
            $shortcutCreated = Set-StartMenuShortcut $InstallDir $shortcutPath
        }
    } finally { $mutex.ReleaseMutex() }
    if ($Uninstall) {
        Write-UninstallSummary $InstallDir $shortcutRemoved
    } else {
        Write-InstallSummary $InstallDir $pathChanged $NoShortcut.IsPresent $shortcutCreated $shortcutPath
    }
} finally {
    $mutex.Dispose()
    if ([IO.Directory]::Exists($staging)) {
        foreach ($name in ($binaries + @($archiveName, 'SHA256SUMS.txt'))) {
            [IO.File]::Delete((Join-Path $staging $name))
        }
        [IO.Directory]::Delete($staging)
    }
}
