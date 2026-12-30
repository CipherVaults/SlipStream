param(
    [ValidateSet('Unlock', 'Record', 'Remove', 'Purge')]
    [string]$Action,
    [switch]$Library
)

$ErrorActionPreference = 'Stop'
$ownedExecutables = @(
    'SlipStream.exe', 'slipstream-desktop.exe', 'bin\slipstream-native-host.exe',
    'bin\yt-dlp.exe', 'bin\ffmpeg.exe', 'bin\ffprobe.exe'
)
$ownedProgramFiles = $ownedExecutables + @(
    'geoip.csv.gz', 'THIRD_PARTY_NOTICES.md',
    'bin\yt-dlp-LICENSE.txt', 'bin\ffmpeg-LICENSE.txt', 'bin\ffmpeg-README.txt'
)
$extensionFiles = @(
    'manifest.json', 'popup.html', 'early.js', 'background.js', 'content.js',
    'tldts-LICENSE.txt', 'tldts-core-LICENSE.txt',
    'icons\icon16.png', 'icons\icon32.png', 'icons\icon48.png', 'icons\icon128.png'
)
$browsers = [ordered]@{
    chrome = 'Google\Chrome'
    edge = 'Microsoft\Edge'
    brave = 'BraveSoftware\Brave-Browser'
    firefox = 'Mozilla'
}
$nativeHost = 'com.ciphervaults.slipstream'
$programManifest = 'install-manifest.json'
$pathComparison = [StringComparison]::OrdinalIgnoreCase

function Get-NormalPath([string]$Path) {
    if ($Path -notmatch '^[A-Za-z]:[\\/]' -and $Path -notmatch '^\\\\[^.?\\][^\\]*\\[^\\]+') {
        throw 'Expected an absolute Windows path.'
    }
    [IO.Path]::GetFullPath($Path)
}

function Test-SamePath([string]$Left, [string]$Right) {
    try { [string]::Equals((Get-NormalPath $Left), (Get-NormalPath $Right), $pathComparison) }
    catch { $false }
}

function Test-OwnedProcessPath([string]$Root, [string]$Image) {
    foreach ($relative in $ownedExecutables) {
        if (Test-SamePath $Image (Join-Path $Root $relative)) { return $true }
    }
    return $false
}

function Get-LiteralItem([string]$Path) {
    try { Get-Item -LiteralPath $Path -Force }
    catch [System.Management.Automation.ItemNotFoundException] { $null }
}

function Get-SafeItem([string]$Path) {
    $item = Get-LiteralItem $Path
    if ($null -eq $item) { return }
    $ancestor = $item
    while ($null -ne $ancestor) {
        if ($ancestor.Attributes -band [IO.FileAttributes]::ReparsePoint) { return }
        if ($ancestor -is [IO.FileInfo]) { $ancestor = $ancestor.Directory }
        else { $ancestor = $ancestor.Parent }
    }
    $item
}

function Remove-OwnedFile([string]$Path) {
    $item = Get-SafeItem $Path
    if ($item -is [IO.FileInfo]) { Remove-Item -LiteralPath $item.FullName -Force }
}

function Remove-EmptyDirectory([string]$Path) {
    $item = Get-SafeItem $Path
    if ($item -is [IO.DirectoryInfo] -and -not ($item.EnumerateFileSystemInfos() | Select-Object -First 1)) {
        [IO.Directory]::Delete($item.FullName)
    }
}

function Assert-ProgramDirectories([string]$Root) {
    $directories = @('', 'bin', 'extensions')
    foreach ($browser in @('chrome', 'firefox')) {
        $directories += @("extensions\$browser", "extensions\$browser\assets", "extensions\$browser\icons")
    }
    foreach ($relative in $directories) {
        $path = if ($relative) { Join-Path $Root $relative } else { $Root }
        # Inspect existing ancestors even when the final directory is absent.
        $ancestor = [IO.DirectoryInfo]::new($path)
        while ($null -ne $ancestor) {
            $item = Get-LiteralItem $ancestor.FullName
            if ($item -and ($item -isnot [IO.DirectoryInfo] -or
                ($item.Attributes -band [IO.FileAttributes]::ReparsePoint))) {
                throw 'An installer directory is blocked or is a reparse point.'
            }
            $ancestor = $ancestor.Parent
        }
    }
}

function Get-RunningProcessImages {
    # Query full Unicode image paths across process architectures via native signed CIM/WMI
    # without compiling dynamic C# assemblies at runtime, which triggers AV false positives.
    try {
        $cimProcesses = @(Get-CimInstance -ClassName Win32_Process -Property Handle, ProcessId, ExecutablePath, CreationDate -ErrorAction Stop)
        $results = @(foreach ($proc in $cimProcesses) {
            if ($proc.ExecutablePath) {
                [pscustomobject]@{
                    ProcessId      = [int]$proc.ProcessId
                    ExecutablePath = [string]$proc.ExecutablePath
                    CreationDate   = $proc.CreationDate
                    Source         = 'CIM'
                }
            }
        })
        if ($results.Count -gt 0) { return $results }
    } catch { }

    try {
        $searcher = [Management.ManagementObjectSearcher]::new('SELECT Handle, ProcessId, ExecutablePath, CreationDate FROM Win32_Process')
        try {
            $collection = $searcher.Get()
            try {
                $results = @()
                foreach ($proc in $collection) {
                    try {
                        $path = [string]$proc['ExecutablePath']
                        if ($path) {
                            $created = $null
                            $rawCreated = [string]$proc['CreationDate']
                            if ($rawCreated) {
                                try { $created = [Management.ManagementDateTimeConverter]::ToDateTime($rawCreated) }
                                catch { $created = $null }
                            }
                            $results += [pscustomobject]@{
                                ProcessId      = [int]$proc['ProcessId']
                                ExecutablePath = $path
                                CreationDate   = $created
                                Source         = 'WMI'
                            }
                        }
                    } finally { $proc.Dispose() }
                }
                if ($results.Count -gt 0) { return $results }
            } finally { $collection.Dispose() }
        } finally { $searcher.Dispose() }
    } catch { }

    # Final fallback if WMI/CIM is unavailable: inspect same-architecture processes via .NET.
    $fallback = @()
    foreach ($process in [Diagnostics.Process]::GetProcesses()) {
        try {
            $path = $null
            $created = $null
            try { $path = $process.MainModule.FileName } catch { $path = $null }
            if ($path) {
                try { $created = $process.StartTime } catch { $created = $null }
                $fallback += [pscustomobject]@{
                    ProcessId      = $process.Id
                    ExecutablePath = $path
                    CreationDate   = $created
                    Source         = 'Process'
                }
            }
        } finally { $process.Dispose() }
    }
    $fallback
}

function Test-RunningImage([string]$Image) {
    foreach ($proc in (Get-RunningProcessImages)) {
        if ($proc.ExecutablePath -and (Test-SamePath $proc.ExecutablePath $Image)) {
            return $true
        }
    }
    $false
}

function Stop-OwnedProcess([string]$Root, $ProcessEntry) {
    $targetPid = [int]$ProcessEntry.ProcessId
    if ($targetPid -le 0 -or $targetPid -eq $PID) { return }

    if ($ProcessEntry.Source -eq 'CIM') {
        try {
            $current = Get-CimInstance -ClassName Win32_Process -Filter "ProcessId = $targetPid" -ErrorAction Stop | Select-Object -First 1
            if ($null -eq $current -or -not $current.ExecutablePath) { return }
            if (-not (Test-OwnedProcessPath $Root $current.ExecutablePath)) { return }
            if ($null -ne $ProcessEntry.CreationDate -and $current.CreationDate -ne $ProcessEntry.CreationDate) {
                return
            }
            $null = Invoke-CimMethod -InputObject $current -MethodName Terminate -ErrorAction Stop
            return
        } catch {
            # The lock check handles exit races and termination failures.
            return
        }
    }

    if ($ProcessEntry.Source -eq 'WMI') {
        try {
            $searcher = [Management.ManagementObjectSearcher]::new("SELECT Handle, ProcessId, ExecutablePath, CreationDate FROM Win32_Process WHERE ProcessId = $targetPid")
            try {
                $collection = $searcher.Get()
                try {
                    foreach ($current in $collection) {
                        try {
                            $path = [string]$current['ExecutablePath']
                            if (-not $path -or -not (Test-OwnedProcessPath $Root $path)) { continue }
                            if ($null -ne $ProcessEntry.CreationDate) {
                                $rawCreated = [string]$current['CreationDate']
                                if (-not $rawCreated) { continue }
                                $currentCreated = [Management.ManagementDateTimeConverter]::ToDateTime($rawCreated)
                                if ($currentCreated -ne $ProcessEntry.CreationDate) { continue }
                            }
                            $null = $current.InvokeMethod('Terminate', $null)
                        } finally { $current.Dispose() }
                    }
                } finally { $collection.Dispose() }
            } finally { $searcher.Dispose() }
            return
        } catch {
            # The lock check handles exit races and termination failures.
            return
        }
    }

    try {
        $process = [Diagnostics.Process]::GetProcessById($targetPid)
        try {
            $path = $process.MainModule.FileName
            if (-not $path -or -not (Test-OwnedProcessPath $Root $path)) { return }
            if ($null -ne $ProcessEntry.CreationDate -and $process.StartTime -ne $ProcessEntry.CreationDate) { return }
            $process.Kill()
        } finally { $process.Dispose() }
    } catch {
        # The lock check handles exit races and termination failures.
    }
}

function Wait-OwnedExecutables([string]$Root) {
    Assert-ProgramDirectories $Root
    foreach ($relative in $ownedExecutables) {
        $target = Join-Path $Root $relative
        $item = Get-LiteralItem $target
        if ($item -and (Get-SafeItem $target) -isnot [IO.FileInfo]) {
            throw 'An installer executable path is blocked or is a reparse point.'
        }
    }

    # The helper command bounds its own request and exit wait. Bound older or hung copies too.
    $desktop = Join-Path $Root 'SlipStream.exe'
    if (Test-RunningImage $desktop) {
        $client = Start-Process -FilePath $desktop -ArgumentList '--shutdown' -PassThru
        try {
            if (-not $client.WaitForExit(32000)) {
                $client.Kill()
                if (-not $client.WaitForExit(2000)) { throw 'The shutdown client did not exit.' }
            }
        } finally { $client.Dispose() }
    }

    foreach ($proc in (Get-RunningProcessImages)) {
        if ($proc.ExecutablePath -and (Test-OwnedProcessPath $Root $proc.ExecutablePath)) {
            Stop-OwnedProcess $Root $proc
        }
    }

    $until = [Diagnostics.Stopwatch]::StartNew()
    do {
        $locked = foreach ($relative in $ownedExecutables) {
            $path = Join-Path $Root $relative
            if ((Get-SafeItem $path) -is [IO.FileInfo]) {
                try { [IO.File]::Open($path, 'Open', 'ReadWrite', 'None').Dispose() }
                catch [IO.IOException] { $relative }
                catch [UnauthorizedAccessException] { $relative }
            }
        }
        if (-not $locked) { return }
        Start-Sleep -Milliseconds 200
    } while ($until.Elapsed.TotalSeconds -lt 5)
    throw "Close SlipStream before continuing. Locked files: $($locked -join ', ')"
}

function Get-ProgramFiles([string]$Root, [switch]$ReadRecordedAssets) {
    $ownedProgramFiles
    foreach ($browser in @('chrome', 'firefox')) {
        foreach ($file in $extensionFiles) { "extensions\$browser\$file" }
        $popup = Get-SafeItem (Join-Path $Root "extensions\$browser\popup.html")
        if ($popup -is [IO.FileInfo] -and $popup.Length -le 1MB) {
            $html = [IO.File]::ReadAllText($popup.FullName)
            foreach ($match in [regex]::Matches($html, '\b(?:src|href)="(?:\./)?assets/(popup-[A-Za-z0-9_-]+\.(?:css|js))"')) {
                "extensions\$browser\assets\$($match.Groups[1].Value)"
            }
        }
    }

    if ($ReadRecordedAssets) {
        $manifest = Get-SafeItem (Join-Path $Root $programManifest)
        if ($manifest -is [IO.FileInfo] -and $manifest.Length -le 64KB) {
            try { $previous = [IO.File]::ReadAllText($manifest.FullName) | ConvertFrom-Json }
            catch { return }
            foreach ($file in $previous.programFiles) {
                if ($file -is [string] -and $file -match '^extensions\\(?:chrome|firefox)\\assets\\popup-[A-Za-z0-9_-]+\.(?:css|js)$') {
                    $file
                }
            }
        }
    }
}

function Write-InstallManifest([string]$Root) {
    $path = Join-Path $Root $programManifest
    $item = Get-LiteralItem $path
    if ($item -and (Get-SafeItem $path) -isnot [IO.FileInfo]) { throw 'The installer manifest path is blocked.' }
    $programFiles = @(Get-ProgramFiles $Root -ReadRecordedAssets |
        Where-Object { (Get-SafeItem (Join-Path $Root $_)) -is [IO.FileInfo] } |
        Sort-Object -Unique)
    $json = @{ schema = 1; programFiles = @($programFiles + 'Uninstall.exe') } | ConvertTo-Json
    [IO.File]::WriteAllText($path, $json, [Text.UTF8Encoding]::new($false))
}

function Remove-ProgramFiles([string]$Root) {
    foreach ($file in @(Get-ProgramFiles $Root -ReadRecordedAssets | Sort-Object -Unique)) {
        Remove-OwnedFile (Join-Path $Root $file)
    }
    foreach ($browser in @('chrome', 'firefox')) {
        foreach ($folder in @("extensions\$browser\assets", "extensions\$browser\icons", "extensions\$browser")) {
            Remove-EmptyDirectory (Join-Path $Root $folder)
        }
    }
    Remove-EmptyDirectory (Join-Path $Root 'extensions')
    Remove-EmptyDirectory (Join-Path $Root 'bin')
}

function Remove-UserRegistrations([string]$Root, [string[]]$DataRoots, [string]$RegistryBase = 'Software') {
    foreach ($view in @([Microsoft.Win32.RegistryView]::Registry64, [Microsoft.Win32.RegistryView]::Registry32)) {
        $hive = [Microsoft.Win32.RegistryKey]::OpenBaseKey('CurrentUser', $view)
        try {
            foreach ($browser in $browsers.Keys) {
                $parentPath = "$RegistryBase\$($browsers[$browser])\NativeMessagingHosts"
                $parent = $hive.OpenSubKey($parentPath, $true)
                if ($null -eq $parent) { continue }
                try {
                    $registration = $parent.OpenSubKey($nativeHost, $true)
                    if ($null -eq $registration) { continue }
                    try {
                        $registered = $registration.GetValue('', '', 'DoNotExpandEnvironmentNames')
                        foreach ($data in $DataRoots) {
                            $expected = Join-Path $data "native-host\$browser\$nativeHost.json"
                            if (Test-SamePath $registered $expected) {
                                $registration.DeleteValue('', $false)
                                break
                            }
                        }
                        $empty = $registration.ValueCount -eq 0 -and $registration.SubKeyCount -eq 0
                    } finally { $registration.Dispose() }
                    if ($empty -and $registered) { $parent.DeleteSubKey($nativeHost, $false) }
                } finally { $parent.Dispose() }
            }

            $run = $hive.OpenSubKey("$RegistryBase\Microsoft\Windows\CurrentVersion\Run", $true)
            if ($null -ne $run) {
                try {
                    $command = $run.GetValue('SlipStream', '', 'DoNotExpandEnvironmentNames')
                    if ($command -match '^"([^"]+)"(?: --minimized)?$') {
                        $image = $Matches[1]
                        foreach ($exe in @('SlipStream.exe', 'slipstream-desktop.exe')) {
                            if (Test-SamePath $image (Join-Path $Root $exe)) {
                                $run.DeleteValue('SlipStream', $false)
                                break
                            }
                        }
                    }
                } finally { $run.Dispose() }
            }
        } finally { $hive.Dispose() }
    }
}

function Remove-AppData([string]$Root) {
    if ((Get-SafeItem $Root) -isnot [IO.DirectoryInfo]) { return }
    $files = @(
        'settings.json', 'settings.json.bak', 'slipstream.sqlite', 'slipstream.sqlite-wal',
        'slipstream.sqlite-shm', 'slipstream.sqlite-journal', 'stats.sqlite', 'stats.sqlite-wal',
        'stats.sqlite-shm', 'stats.sqlite-journal', 'session.token', 'control.token',
        'local-picker.token', 'vault.dat', 'vault.dat.bak', 'dht.json',
        'rss_seen.json', 'rss_seen.json.bak', 'transfer_meta.json', 'transfer_meta.json.bak',
        'dismissed-http.json', 'dismissed-http.json.bak'
    )
    foreach ($file in $files) { Remove-OwnedFile (Join-Path $Root $file) }

    foreach ($item in Get-ChildItem -LiteralPath $Root -File -Force) {
        if ($item.Name -match '^(?:settings\.json|vault\.dat|rss_seen\.json|transfer_meta\.json|dismissed-http\.json|stats\.sqlite(?:-(?:wal|shm|journal))?)\.corrupt\.[^.].*$') {
            Remove-OwnedFile $item.FullName
        }
    }

    foreach ($browser in $browsers.Keys) {
        $directory = Join-Path $Root "native-host\$browser"
        Remove-OwnedFile (Join-Path $directory "$nativeHost.json")
        Remove-EmptyDirectory $directory
    }
    Remove-EmptyDirectory (Join-Path $Root 'native-host')

    # These directories are reserved for app-generated data. Match the managed layouts
    # inside them and preserve unknown files, nested directories and all reparse entries.
    foreach ($cache in @('dht-state', 'torrent-state', 'yt-dlp-cache', 'grabber-cookies', 'updates', 'bin\versions')) {
        Remove-OwnedCache (Join-Path $Root $cache) $cache
    }
    Remove-EmptyDirectory (Join-Path $Root 'bin')
    Remove-EmptyDirectory $Root
}

function Remove-OwnedCache([string]$Path, [string]$Kind) {
    if ((Get-SafeItem $Path) -isnot [IO.DirectoryInfo]) { return }
    foreach ($item in Get-ChildItem -LiteralPath $Path -Force) {
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
        $name = $item.Name
        if ($item -is [IO.FileInfo]) {
            $pattern = switch ($Kind) {
                'dht-state' { '^dht(?:-state)?\.json(?:\.tmp(?:\.\d+)?)?$' }
                'torrent-state' { '^(?:session\.json(?:\.tmp)?|banned_ips\.json(?:\.tmp[A-Za-z0-9._-]*)?|[a-f0-9]{40}(?:\.torrent|\.bitv)|\.tmp[A-Za-z0-9]{6})$' }
                'torrent-state entry' { '^(?:(?:active|ownership|usage)\.json(?:\.tmp[A-Za-z0-9._-]*)?|manifest\.torrent(?:\.tmp[A-Za-z0-9._-]*)?|[A-Za-z0-9._-]+\.tmp|\.tmp[A-Za-z0-9]{6})$' }
                'yt-dlp-cache section' { '^[A-Za-z0-9._%+-]+\.json$' }
                'grabber-cookies' { '^cookies-[a-f0-9]{32}\.txt$' }
                'updates transaction' { '^(?:SlipStream-update\.exe|SlipStream_[0-9.]+_x64-setup\.exe|installer\.exe)(?:\.sig)?$' }
                'helper' { '^(?:versions\.json|manifest-[a-f0-9-]{36}\.tmp)$' }
                'helper version' { '^(?:(?:yt-dlp|ffmpeg|ffprobe|gallery-dl|node|deno|bun)\.exe|archive\.download)$' }
                default { '^$' }
            }
            if ($name -match $pattern) { Remove-OwnedFile $item.FullName }
        } elseif ($item -is [IO.DirectoryInfo]) {
            $child = switch ($Kind) {
                'torrent-state' { if ($name -match '^[a-f0-9]{40}$') { 'torrent-state entry' } }
                'yt-dlp-cache' {
                    if ($name -match '^(?:youtube-[a-z0-9_-]+|yt-dlp|youtubei|sponsorspace)$') { 'yt-dlp-cache section' }
                }
                'updates' { if ($name -match '^update-(?:[a-f0-9-]{36}|\d+)$') { 'updates transaction' } }
                'bin\versions' {
                    if ($name -match '^(?:yt-dlp|ffmpeg|gallery-dl|node|deno|bun)$') { 'helper' }
                }
                'helper' { if ($name -match '^.+-[a-f0-9-]{36}$') { 'helper version' } }
            }
            if ($child) { Remove-OwnedCache $item.FullName $child }
        }
    }
    Remove-EmptyDirectory $Path
}

function Get-DataRoots([string]$Root, [string]$LocalAppData = $env:LOCALAPPDATA) {
    $normalizedRoot = Get-NormalPath $Root
    $data = Get-NormalPath (Join-Path $LocalAppData 'SlipStream')
    $unique = @($normalizedRoot, $data | Sort-Object -Unique)
    return ,([string[]]$unique)
}

function Invoke-MaintenanceAction(
    [string]$Action,
    [string]$Root,
    [string]$LocalAppData = $env:LOCALAPPDATA,
    [string]$RegistryBase = 'Software'
) {
    $normalizedRoot = Get-NormalPath $Root
    switch ($Action) {
        Unlock { Wait-OwnedExecutables $normalizedRoot }
        Record { Write-InstallManifest $normalizedRoot }
        Remove {
            $dataRoots = Get-DataRoots $normalizedRoot $LocalAppData
            Remove-ProgramFiles $normalizedRoot
            Remove-UserRegistrations $normalizedRoot $dataRoots $RegistryBase
        }
        Purge {
            $dataRoots = Get-DataRoots $normalizedRoot $LocalAppData
            Remove-UserRegistrations $normalizedRoot $dataRoots $RegistryBase
            Remove-OwnedFile (Join-Path $normalizedRoot $programManifest)
            foreach ($directory in $dataRoots) { Remove-AppData $directory }
        }
        default { throw 'Missing maintenance action.' }
    }
}

if (-not $Library) {
    try {
        Invoke-MaintenanceAction -Action $Action -Root $env:SLIPSTREAM_INSTDIR
    } catch {
        [Console]::Error.WriteLine($_.Exception.Message)
        if ($_.InvocationInfo -and $_.InvocationInfo.PositionMessage) {
            [Console]::Error.WriteLine($_.InvocationInfo.PositionMessage)
        }
        exit 1
    }
}
