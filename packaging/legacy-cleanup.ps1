#requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('Prepare', 'PostInstall')]
    [string]$Phase,

    [Parameter(Mandatory)]
    [string]$TargetAppDir,

    [string]$DataDir = (Join-Path $env:USERPROFILE '.typeriary'),

    [string[]]$ExtraLegacyDirs = @(),

    [switch]$SkipSystemDiscovery,

    [switch]$SkipProcessStop
)

$ErrorActionPreference = 'SilentlyContinue'

$TargetAppDir = [IO.Path]::GetFullPath($TargetAppDir).TrimEnd('\')
$TargetBinDir = [IO.Path]::GetFullPath((Join-Path $TargetAppDir 'bin')).TrimEnd('\')
$TargetGuiExe = Join-Path $TargetBinDir 'typeriary-gui.exe'
$TargetCliExe = Join-Path $TargetBinDir 'typeriary.exe'
$RunKeyPath = 'Software\Microsoft\Windows\CurrentVersion\Run'
$RunValueName = 'Typeriary'

function Normalize-DirPath([string]$Path) {
    if ([string]::IsNullOrWhiteSpace($Path)) { return $null }
    try {
        $expanded = [Environment]::ExpandEnvironmentVariables($Path.Trim().Trim('"'))
        $expanded = $expanded.Replace('/', '\')
        $full = [IO.Path]::GetFullPath($expanded)
        if ($full.Length -gt 3) {
            $full = $full.TrimEnd('\')
        }
        return $full
    } catch {
        return $null
    }
}

function Get-ProtectedRoots([string]$BaseDataDir) {
    $roots = [Collections.Generic.List[string]]::new()
    $normData = Normalize-DirPath $BaseDataDir
    if ($normData) {
        $roots.Add($normData)
        $cfgPath = Join-Path $normData 'config.json'
        if ([IO.File]::Exists($cfgPath)) {
            try {
                $cfg = [IO.File]::ReadAllText($cfgPath, [Text.Encoding]::UTF8) | ConvertFrom-Json
                if ($null -ne $cfg -and $null -ne $cfg.builtin -and ![string]::IsNullOrWhiteSpace([string]$cfg.builtin.llm_root)) {
                    $normLlm = Normalize-DirPath ([string]$cfg.builtin.llm_root)
                    if ($normLlm -and -not ($roots | Where-Object { $_ -ieq $normLlm })) {
                        $roots.Add($normLlm)
                    }
                }
            } catch { }
        }
    }
    return @($roots)
}

function Test-IsUnderOrEqual([string]$Candidate, [string]$Root) {
    if ([string]::IsNullOrWhiteSpace($Candidate) -or [string]::IsNullOrWhiteSpace($Root)) {
        return $false
    }
    if ($Candidate -ieq $Root) { return $true }
    $prefix = if ($Root.EndsWith('\')) { $Root } else { $Root + '\' }
    return $Candidate.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)
}

function Test-IsProtectedPath([string]$Dir, [string]$ProtectedBinDir, [string[]]$ProtectedRoots) {
    $norm = Normalize-DirPath $Dir
    if (!$norm) { return $true }
    # Never delete the active target installation directory.
    if ($norm -ieq $ProtectedBinDir) { return $true }
    # Never touch user data directory or configured model root.
    foreach ($root in $ProtectedRoots) {
        if (Test-IsUnderOrEqual $norm $root) { return $true }
    }
    # Never touch Rust build output directories or source trees.
    if ($norm -match '(?i)\\target\\(debug|release)(\\|$)') { return $true }
    $cursor = $norm
    for ($depth = 0; $depth -lt 4; $depth++) {
        if ([string]::IsNullOrWhiteSpace($cursor)) { break }
        if ([IO.File]::Exists((Join-Path $cursor 'Cargo.toml'))) { return $true }
        try {
            $parent = [IO.Path]::GetDirectoryName($cursor)
            if ([string]::IsNullOrWhiteSpace($parent) -or ($parent -ieq $cursor)) { break }
            $cursor = $parent
        } catch {
            break
        }
    }
    return $false
}

function Get-CommandParts([string]$CommandLine) {
    $result = @{ Exe = ''; Args = '' }
    if ([string]::IsNullOrWhiteSpace($CommandLine)) { return $result }
    $trimmed = $CommandLine.TrimStart()
    if ($trimmed.StartsWith('"')) {
        $end = $trimmed.IndexOf('"', 1)
        if ($end -gt 1) {
            $result.Exe = $trimmed.Substring(1, $end - 1)
            $result.Args = $trimmed.Substring($end + 1).Trim()
        } else {
            $result.Exe = $trimmed.Trim('"')
        }
    } else {
        $idx = $trimmed.IndexOf(' ')
        if ($idx -gt 0) {
            $result.Exe = $trimmed.Substring(0, $idx)
            $result.Args = $trimmed.Substring($idx + 1).Trim()
        } else {
            $result.Exe = $trimmed
        }
    }
    return $result
}

function Add-UniqueDir([Collections.Generic.List[string]]$List, [string]$Candidate) {
    $norm = Normalize-DirPath $Candidate
    if (!$norm) { return }
    if ($norm -ieq $TargetBinDir) { return }
    foreach ($item in $List) {
        if ($item -ieq $norm) { return }
    }
    $List.Add($norm)
}

function Broadcast-EnvironmentChange {
    try {
        if (-not ('TyperiaryCleanup.NativeMethods' -as [type])) {
            Add-Type -Namespace TyperiaryCleanup -Name NativeMethods -MemberDefinition @'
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
        $res = [UIntPtr]::Zero
        $null = [TyperiaryCleanup.NativeMethods]::SendMessageTimeout(
            [IntPtr]0xffff,
            0x001A,
            [UIntPtr]::Zero,
            'Environment',
            2,
            5000,
            [ref]$res
        )
    } catch { }
}

function Remove-StalePathEntries([string[]]$DirsToRemove) {
    if (!$DirsToRemove -or $DirsToRemove.Count -eq 0) { return }
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    if (!$key) { return }
    try {
        $value = $key.GetValue('Path', $null, 'DoNotExpandEnvironmentNames')
        if ([string]::IsNullOrEmpty($value)) { return }
        $kind = $key.GetValueKind('Path')
        $kept = [Collections.Generic.List[string]]::new()
        $changed = $false
        foreach ($part in ([string]$value).Split(';')) {
            if ([string]::IsNullOrWhiteSpace($part)) { continue }
            $normPart = Normalize-DirPath $part
            $shouldDrop = $false
            if ($normPart) {
                foreach ($drop in $DirsToRemove) {
                    if ($normPart -ieq $drop) {
                        $shouldDrop = $true
                        break
                    }
                }
            }
            if ($shouldDrop) {
                $changed = $true
            } else {
                $kept.Add($part)
            }
        }
        if ($changed) {
            $key.SetValue('Path', ($kept -join ';'), $kind)
            Broadcast-EnvironmentChange
        }
    } finally {
        $key.Dispose()
    }
}

function Stop-ManagedLlamaServer([string]$BaseDataDir, [string[]]$ProtectedRoots) {
    $normData = Normalize-DirPath $BaseDataDir
    if (!$normData) { return }
    $statePath = Join-Path $normData 'llm\runtime-state.json'
    if (![IO.File]::Exists($statePath)) { return }
    try {
        $st = [IO.File]::ReadAllText($statePath, [Text.Encoding]::UTF8) | ConvertFrom-Json
        if ($null -eq $st) { return }
        $procId = 0
        try { $procId = [int]$st.pid } catch { return }
        if ($procId -le 0) { return }
        $recordedExeRaw = [string]$st.exe_path
        if ([string]::IsNullOrWhiteSpace($recordedExeRaw)) { return }
        $recordedExe = [IO.Path]::GetFullPath($recordedExeRaw).Replace('/', '\')
        if ([IO.Path]::GetFileName($recordedExe) -ine 'llama-server.exe') { return }

        $underManaged = $false
        foreach ($root in $ProtectedRoots) {
            $rtRoot = [IO.Path]::GetFullPath((Join-Path $root 'llm\runtime')).TrimEnd('\')
            if (Test-IsUnderOrEqual $recordedExe $rtRoot) {
                $underManaged = $true
                break
            }
            $directRt = [IO.Path]::GetFullPath((Join-Path $root 'runtime')).TrimEnd('\')
            if (Test-IsUnderOrEqual $recordedExe $directRt) {
                $underManaged = $true
                break
            }
        }
        if (!$underManaged) { return }

        $proc = Get-Process -Id $procId -ErrorAction SilentlyContinue
        if ($null -eq $proc) { return }
        $actualExe = $null
        try { $actualExe = [IO.Path]::GetFullPath($proc.MainModule.FileName).Replace('/', '\') } catch { return }
        if ($actualExe -ine $recordedExe) { return }

        if ($null -ne $st.process_creation_time) {
            $expectedCt = [int64]0
            try { $expectedCt = [int64]$st.process_creation_time } catch { return }
            if ($expectedCt -gt 0) {
                $actualCt = [int64]0
                try { $actualCt = $proc.StartTime.ToFileTimeUtc() } catch { return }
                if ($actualCt -ne $expectedCt) { return }
            }
        }

        if ($proc.MainWindowHandle -ne [IntPtr]::Zero) {
            $null = $proc.CloseMainWindow()
            $null = $proc.WaitForExit(1500)
        }
        if (!$proc.HasExited) {
            Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
            $null = $proc.WaitForExit(3000)
        }
    } catch { }
}

function Get-ShortcutTarget([string]$LnkPath) {
    if ([string]::IsNullOrWhiteSpace($LnkPath) -or ![IO.File]::Exists($LnkPath)) { return $null }
    $shell = $null
    $shortcut = $null
    try {
        $shell = New-Object -ComObject WScript.Shell
        $shortcut = $shell.CreateShortcut($LnkPath)
        $target = [string]$shortcut.TargetPath
        if ([string]::IsNullOrWhiteSpace($target)) { return $null }
        return [Environment]::ExpandEnvironmentVariables($target.Trim().Trim('"')).Replace('/', '\')
    } catch {
        return $null
    } finally {
        if ($null -ne $shortcut -and [Runtime.InteropServices.Marshal]::IsComObject($shortcut)) {
            $null = [Runtime.InteropServices.Marshal]::FinalReleaseComObject($shortcut)
        }
        if ($null -ne $shell -and [Runtime.InteropServices.Marshal]::IsComObject($shell)) {
            $null = [Runtime.InteropServices.Marshal]::FinalReleaseComObject($shell)
        }
    }
}

function Remove-TempFilesInDir([string]$Dir) {
    if ([string]::IsNullOrWhiteSpace($Dir) -or ![IO.Directory]::Exists($Dir)) { return }
    foreach ($pattern in @('typeriary*.bak', 'typeriary*.tmp')) {
        foreach ($file in [IO.Directory]::GetFiles($Dir, $pattern)) {
            try { [IO.File]::Delete($file) } catch { }
        }
    }
}

function Remove-LegacyBinariesInDir([string]$Dir, [string]$ProtectedBinDir, [string[]]$ProtectedRoots) {
    $norm = Normalize-DirPath $Dir
    if (!$norm -or ![IO.Directory]::Exists($norm)) { return }
    if (Test-IsProtectedPath $norm $ProtectedBinDir $ProtectedRoots) { return }

    $exactNames = @('typeriary.exe', 'typeriary-gui.exe')
    foreach ($name in $exactNames) {
        $fp = Join-Path $norm $name
        if ([IO.File]::Exists($fp)) {
            try { [IO.File]::Delete($fp) } catch { }
        }
    }
    foreach ($pattern in @('typeriary.exe.*.bak', 'typeriary.exe.*.tmp', 'typeriary-gui.exe.*.bak', 'typeriary-gui.exe.*.tmp')) {
        foreach ($file in [IO.Directory]::GetFiles($norm, $pattern)) {
            try { [IO.File]::Delete($file) } catch { }
        }
    }

    # Remove the directory ONLY if it is now completely empty and clearly a Typeriary folder.
    try {
        $entries = @([IO.Directory]::GetFileSystemEntries($norm))
        if ($entries.Count -eq 0) {
            $leaf = [IO.Path]::GetFileName($norm)
            $parent = [IO.Path]::GetDirectoryName($norm)
            $parentLeaf = if ($parent) { [IO.Path]::GetFileName($parent) } else { '' }
            if ($leaf -ieq 'Typeriary') {
                [IO.Directory]::Delete($norm)
            } elseif (($leaf -ieq 'bin') -and ($parentLeaf -ieq 'Typeriary')) {
                [IO.Directory]::Delete($norm)
                if ($parent -and @([IO.Directory]::GetFileSystemEntries($parent)).Count -eq 0) {
                    [IO.Directory]::Delete($parent)
                }
            }
        }
    } catch { }
}

$protectedRoots = Get-ProtectedRoots $DataDir

if ($Phase -eq 'Prepare') {
    $legacyDirs = [Collections.Generic.List[string]]::new()
    $stalePathDirs = [Collections.Generic.List[string]]::new()

    foreach ($extra in $ExtraLegacyDirs) {
        Add-UniqueDir $legacyDirs $extra
    }

    if (!$SkipSystemDiscovery) {
        # 1. Discover running process locations BEFORE stopping them.
        foreach ($procName in @('typeriary-gui', 'typeriary')) {
            foreach ($p in @(Get-Process -Name $procName -ErrorAction SilentlyContinue)) {
                try {
                    $exe = $p.MainModule.FileName
                    if ($exe) {
                        Add-UniqueDir $legacyDirs ([IO.Path]::GetDirectoryName($exe))
                    }
                } catch { }
            }
        }

        # 2. Discover HKCU Run autostart location.
        $runKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($RunKeyPath, $false)
        if ($runKey) {
            try {
                $rawRun = $runKey.GetValue($RunValueName, $null)
                if ($null -ne $rawRun) {
                    $parts = Get-CommandParts ([string]$rawRun)
                    if ($parts.Exe) {
                        $baseName = [IO.Path]::GetFileName($parts.Exe)
                        if (($baseName -ieq 'typeriary-gui.exe') -or ($baseName -ieq 'typeriary.exe')) {
                            $expandedExe = [Environment]::ExpandEnvironmentVariables($parts.Exe)
                            Add-UniqueDir $legacyDirs ([IO.Path]::GetDirectoryName($expandedExe))
                        }
                    }
                }
            } finally {
                $runKey.Dispose()
            }
        }

        # 3. Discover HKCU Path entries holding old typeriary binaries.
        $envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $false)
        if ($envKey) {
            try {
                $rawPath = $envKey.GetValue('Path', $null, 'DoNotExpandEnvironmentNames')
                if (![string]::IsNullOrEmpty($rawPath)) {
                    foreach ($part in ([string]$rawPath).Split(';')) {
                        $normPart = Normalize-DirPath $part
                        if (!$normPart -or ($normPart -ieq $TargetBinDir)) { continue }
                        $hasOldCli = [IO.File]::Exists((Join-Path $normPart 'typeriary.exe'))
                        $hasOldGui = [IO.File]::Exists((Join-Path $normPart 'typeriary-gui.exe'))
                        if ($hasOldCli -or $hasOldGui) {
                            Add-UniqueDir $legacyDirs $normPart
                            Add-UniqueDir $stalePathDirs $normPart
                        }
                    }
                }
            } finally {
                $envKey.Dispose()
            }
        }

        # 4. Discover Start Menu and Desktop shortcut targets.
        $shortcutPaths = @(
            (Join-Path ([Environment]::GetFolderPath('Programs')) 'Typeriary.lnk'),
            (Join-Path ([Environment]::GetFolderPath('Desktop')) 'Typeriary.lnk')
        )
        foreach ($lnk in $shortcutPaths) {
            $target = Get-ShortcutTarget $lnk
            if ($target) {
                $baseName = [IO.Path]::GetFileName($target)
                if (($baseName -ieq 'typeriary-gui.exe') -or ($baseName -ieq 'typeriary.exe')) {
                    Add-UniqueDir $legacyDirs ([IO.Path]::GetDirectoryName($target))
                }
            }
        }

        # 5. Historical default installation location.
        if (![string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
            $histDefault = Join-Path $env:LOCALAPPDATA 'Typeriary\bin'
            Add-UniqueDir $legacyDirs $histDefault
        }
    }

    if (!$SkipProcessStop) {
        # Gracefully close GUI first, then force-terminate remaining processes.
        foreach ($p in @(Get-Process -Name 'typeriary-gui' -ErrorAction SilentlyContinue)) {
            try {
                if ($p.MainWindowHandle -ne [IntPtr]::Zero) {
                    $null = $p.CloseMainWindow()
                    $null = $p.WaitForExit(1500)
                }
            } catch { }
        }
        foreach ($procName in @('typeriary-gui', 'typeriary')) {
            foreach ($p in @(Get-Process -Name $procName -ErrorAction SilentlyContinue)) {
                try {
                    if (!$p.HasExited) {
                        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
                        $null = $p.WaitForExit(3000)
                    }
                } catch { }
            }
        }
        Stop-ManagedLlamaServer $DataDir $protectedRoots
    }

    # Clean stale temp/backup artifacts in target bin dir.
    Remove-TempFilesInDir $TargetBinDir

    # Surgically remove old portable binaries from discovered legacy dirs.
    foreach ($dir in $legacyDirs) {
        Remove-LegacyBinariesInDir $dir $TargetBinDir $protectedRoots
    }

    # Remove stale PATH entries pointing to old directories.
    if (!$SkipSystemDiscovery -and $stalePathDirs.Count -gt 0) {
        $removablePathDirs = @($stalePathDirs | Where-Object { -not (Test-IsProtectedPath $_ $TargetBinDir $protectedRoots) })
        Remove-StalePathEntries $removablePathDirs
    }
    exit 0
}

if ($Phase -eq 'PostInstall') {
    if (!$SkipSystemDiscovery) {
        # 1. Rewrite HKCU Run autostart if it points to an old typeriary-gui.exe.
        $runKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($RunKeyPath, $true)
        if ($runKey) {
            try {
                $rawRun = $runKey.GetValue($RunValueName, $null)
                if ($null -ne $rawRun) {
                    $parts = Get-CommandParts ([string]$rawRun)
                    if ($parts.Exe -and ([IO.Path]::GetFileName($parts.Exe) -ieq 'typeriary-gui.exe')) {
                        $normExe = Normalize-DirPath $parts.Exe
                        $normTargetGui = Normalize-DirPath $TargetGuiExe
                        if ($normExe -and ($normExe -ine $normTargetGui) -and [IO.File]::Exists($TargetGuiExe)) {
                            $newValue = if ([string]::IsNullOrWhiteSpace($parts.Args)) {
                                "`"$TargetGuiExe`""
                            } else {
                                "`"$TargetGuiExe`" $($parts.Args)"
                            }
                            $runKey.SetValue($RunValueName, $newValue, [Microsoft.Win32.RegistryValueKind]::String)
                        }
                    }
                }
            } finally {
                $runKey.Dispose()
            }
        }

        # 2. Update existing Desktop shortcut if it points to an old typeriary-gui.exe.
        $desktopLnk = Join-Path ([Environment]::GetFolderPath('Desktop')) 'Typeriary.lnk'
        if ([IO.File]::Exists($desktopLnk) -and [IO.File]::Exists($TargetGuiExe)) {
            $shell = $null
            $shortcut = $null
            try {
                $shell = New-Object -ComObject WScript.Shell
                $shortcut = $shell.CreateShortcut($desktopLnk)
                $rawTarget = [string]$shortcut.TargetPath
                if ($rawTarget -and ([IO.Path]::GetFileName($rawTarget) -ieq 'typeriary-gui.exe')) {
                    $normOld = Normalize-DirPath $rawTarget
                    $normNew = Normalize-DirPath $TargetGuiExe
                    if ($normOld -and ($normOld -ine $normNew)) {
                        $shortcut.TargetPath = $TargetGuiExe
                        $shortcut.WorkingDirectory = $TargetBinDir
                        $shortcut.IconLocation = "$TargetGuiExe,0"
                        $shortcut.Save()
                    }
                }
            } catch { } finally {
                if ($null -ne $shortcut -and [Runtime.InteropServices.Marshal]::IsComObject($shortcut)) {
                    $null = [Runtime.InteropServices.Marshal]::FinalReleaseComObject($shortcut)
                }
                if ($null -ne $shell -and [Runtime.InteropServices.Marshal]::IsComObject($shell)) {
                    $null = [Runtime.InteropServices.Marshal]::FinalReleaseComObject($shell)
                }
            }
        }
    }

    Remove-TempFilesInDir $TargetBinDir
    exit 0
}
