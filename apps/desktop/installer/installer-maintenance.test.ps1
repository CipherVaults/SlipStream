$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'installer-maintenance.ps1') -Library

function Assert($Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}

function New-FixtureFile([string]$Root, [string]$Name, [string]$Content = 'synthetic fixture') {
    $path = Join-Path $Root $Name
    [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($path)) | Out-Null
    [IO.File]::WriteAllText($path, $Content)
}

function New-HeldProcess([string]$Template, [string]$Image) {
    Copy-Item -LiteralPath $Template -Destination $Image
    $info = [Diagnostics.ProcessStartInfo]::new($Image, '-n 60 127.0.0.1')
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $process = [Diagnostics.Process]::Start($info)
    $null = $process.StandardOutput.ReadToEndAsync()
    $null = $process.StandardError.ReadToEndAsync()
    $process
}

$temp = [IO.Path]::GetFullPath($env:TEMP)
$scope = Join-Path $temp ('slipstream-installer-tests-' + [guid]::NewGuid())
$example = "O'Brien [test] " + [string][char]0x65e5 + [char]0x672c + [char]0x8a9e
$root = Join-Path $scope $example
$registry = 'Software\CipherVaults\SlipStreamInstallerTests\' + [guid]::NewGuid()
$currentUser = [Microsoft.Win32.Registry]::CurrentUser

try {
    [IO.Directory]::CreateDirectory((Join-Path $root 'bin')) | Out-Null
    foreach ($relative in $ownedExecutables) {
        $image = Join-Path $root $relative
        Assert (Test-OwnedProcessPath $root $image.ToUpperInvariant()) "Exact owned image failed: $relative"
        Assert (Test-OwnedProcessPath $root (Join-Path $root ".\$relative")) "Path normalization failed: $relative"
    }
    Assert (-not (Test-OwnedProcessPath $root (Join-Path $root 'unrelated.exe'))) 'Unrelated sibling matched.'
    Assert (-not (Test-OwnedProcessPath $root (Join-Path ($root + ' extra') 'SlipStream.exe'))) 'Sibling directory matched.'
    Assert (-not (Test-OwnedProcessPath $root (Join-Path $root 'old\SlipStream.exe'))) 'Nested image matched.'
    Assert (-not (Test-OwnedProcessPath $root (Join-Path $root 'bin\ff*.exe'))) 'Wildcard image matched.'
    Write-Output 'PASS literal_owned_executable_paths'

    $unrelated = $null
    $owned = $null
    $holdTemplate = Join-Path $env:SystemRoot 'System32\ping.exe'
    Assert ([IO.File]::Exists($holdTemplate)) "Missing system fixture binary: $holdTemplate"
    try {
        $unrelated = New-HeldProcess $holdTemplate (Join-Path $root 'unrelated.exe')
        $owned = New-HeldProcess $holdTemplate (Join-Path $root 'bin\ffprobe.exe')
        Start-Sleep -Milliseconds 300
        Assert (-not $unrelated.HasExited) 'Unrelated fixture exited before maintenance.'
        Assert (-not $owned.HasExited) 'Owned fixture exited before maintenance.'
        Wait-OwnedExecutables $root
        Assert ($owned.WaitForExit(2000)) 'Owned helper process was still running.'
        Assert (-not $unrelated.HasExited) 'An unrelated process was stopped.'
        Write-Output 'PASS unrelated_process_survives_owned_process_shutdown'
    } finally {
        foreach ($process in @($owned, $unrelated)) {
            if ($process) {
                if (-not $process.HasExited) { $process.Kill(); $null = $process.WaitForExit(2000) }
                $process.Dispose()
            }
        }
    }

    $lockedPath = Join-Path $root 'bin\yt-dlp.exe'
    New-FixtureFile $root 'bin\yt-dlp.exe'
    $lock = [IO.File]::Open($lockedPath, 'Open', 'ReadWrite', 'None')
    try {
        $reason = ''
        try { Wait-OwnedExecutables $root } catch { $reason = $_.Exception.Message }
        Assert ($reason.Contains('bin\yt-dlp.exe')) 'An owned helper lock did not block maintenance.'
        Write-Output 'PASS locked_owned_helper_blocks_maintenance'
    } finally { $lock.Dispose() }

    $sampleInfoHash = '0123456789abcdef0123456789abcdef01234567'
    $sampleUpdateUuid = '00000000-0000-4000-8000-000000000000'
    $ownedFiles = @(
        'SlipStream.exe', 'bin\ffprobe.exe', 'extensions\chrome\popup.html',
        'extensions\chrome\assets\popup-AbC123.js', 'extensions\chrome\assets\popup-dEf456.css'
    )
    foreach ($file in $ownedFiles) { New-FixtureFile $root $file }
    New-FixtureFile $root 'extensions\chrome\popup.html' '<script src="./assets/popup-AbC123.js"></script><link href="./assets/popup-dEf456.css">'
    $privateFiles = @(
        'settings.json', 'settings.json.bak', 'settings.json.corrupt.123.fixture',
        'slipstream.sqlite', 'slipstream.sqlite-wal', 'slipstream.sqlite-shm',
        'stats.sqlite', 'stats.sqlite-wal', 'stats.sqlite-shm', 'stats.sqlite-journal',
        'stats.sqlite.corrupt.123.fixture', 'vault.dat',
        'session.token', 'control.token', 'local-picker.token',
        'dht-state\dht.json', 'dht-state\dht.json.tmp.123',
        'torrent-state\banned_ips.json', 'torrent-state\banned_ips.json.tmp',
        'torrent-state\banned_ips.json.tmp.99',
        "torrent-state\$sampleInfoHash\active.json",
        "torrent-state\$sampleInfoHash\active.json.tmp",
        "torrent-state\$sampleInfoHash\ownership.json",
        "torrent-state\$sampleInfoHash\ownership.json.tmp",
        "torrent-state\$sampleInfoHash\usage.json",
        "torrent-state\$sampleInfoHash\usage.json.tmp",
        "torrent-state\$sampleInfoHash\manifest.torrent",
        "torrent-state\$sampleInfoHash\manifest.torrent.tmp",
        "torrent-state\$sampleInfoHash\.tmpAb12Cd",
        'updates\update-1\SlipStream-update.exe',
        "updates\update-$sampleUpdateUuid\SlipStream-update.exe",
        'yt-dlp-cache\youtube-nsig\fixture.json', 'bin\versions\deno\versions.json',
        'bin\versions\deno\v1-00000000-0000-4000-8000-000000000000\deno.exe',
        "native-host\chrome\$nativeHost.json", "native-host\edge\$nativeHost.json"
    )
    foreach ($file in $privateFiles) { New-FixtureFile $root $file }
    $unownedFiles = @(
        'downloads\SlipStream.exe', 'downloads\settings.json', 'unrelated.exe',
        'extensions\chrome\assets\popup-unrelated.js', 'native-host\edge\unrelated.json',
        'bin\versions\deno\unrelated.txt', 'slipstream.sqlite.personal.txt',
        'stats.sqlite.personal.txt', 'dht-state\unrelated.txt',
        'torrent-state\unrelated.txt', "torrent-state\$sampleInfoHash\unrelated.txt",
        'torrent-state\not-an-infohash\active.json',
        'updates\update-1\unrelated.txt', 'updates\personal\SlipStream-update.exe'
    )
    foreach ($file in $unownedFiles) { New-FixtureFile $root $file }
    Write-InstallManifest $root
    $manifestPath = Join-Path $root $programManifest
    $manifest = Get-Content -Raw -LiteralPath $manifestPath | ConvertFrom-Json
    Assert ($manifest.programFiles -contains 'extensions\chrome\assets\popup-AbC123.js') 'Missing asset in ownership inventory.'

    Remove-ProgramFiles $root
    foreach ($file in $ownedFiles) { Assert (-not [IO.File]::Exists((Join-Path $root $file))) "Program file remained: $file" }
    foreach ($file in $privateFiles + $unownedFiles + $programManifest) {
        Assert ([IO.File]::Exists((Join-Path $root $file))) "Standard uninstall removed $file."
    }
    Write-Output 'PASS standard_uninstall_removes_only_program_files'

    foreach ($browser in $browsers.Keys) {
        $key = $currentUser.CreateSubKey("$registry\$($browsers[$browser])\NativeMessagingHosts\$nativeHost")
        $manifestTarget = if ($browser -eq 'brave') { 'elsewhere\other.json' } else { "native-host\$browser\$nativeHost.json" }
        try { $key.SetValue('', (Join-Path $root $manifestTarget)) }
        finally { $key.Dispose() }
    }
    $runPath = "$registry\Microsoft\Windows\CurrentVersion\Run"
    $key = $currentUser.CreateSubKey($runPath)
    try {
        $key.SetValue('SlipStream', ('"{0}" --minimized' -f (Join-Path $root 'SlipStream.exe')))
        $key.SetValue('Unrelated', 'synthetic startup fixture')
    } finally { $key.Dispose() }

    Remove-UserRegistrations $root @($root) $registry
    foreach ($browser in $browsers.Keys) {
        $key = $currentUser.OpenSubKey("$registry\$($browsers[$browser])\NativeMessagingHosts\$nativeHost")
        try {
            Assert (($null -ne $key) -eq ($browser -eq 'brave')) "Wrong browser registration cleanup: $browser"
        } finally { if ($key) { $key.Dispose() } }
    }
    $key = $currentUser.OpenSubKey($runPath)
    try {
        Assert ($null -eq $key.GetValue('SlipStream')) 'Owned startup registration remained.'
        Assert ($key.GetValue('Unrelated') -eq 'synthetic startup fixture') 'Unrelated startup registration was changed.'
    } finally { $key.Dispose() }
    Write-Output 'PASS purge_removes_only_owned_registry_values'

    Remove-AppData $root
    Remove-OwnedFile $manifestPath
    foreach ($file in $privateFiles + $programManifest) {
        Assert (-not [IO.File]::Exists((Join-Path $root $file))) "Owned app data remained: $file"
    }
    foreach ($file in $unownedFiles) {
        Assert ([IO.File]::Exists((Join-Path $root $file))) "Purge removed $file."
    }
    Write-Output 'PASS purge_preserves_personal_and_unrelated_files'

    # End-to-end standard Remove vs Purge actions with separate install root and %LOCALAPPDATA%\SlipStream
    $actionScope = Join-Path $scope 'actions'
    $installRoot = Join-Path $actionScope 'program'
    $fakeLocalAppData = Join-Path $actionScope 'local-appdata'
    $localDataRoot = Join-Path $fakeLocalAppData 'SlipStream'
    $actionRegistry = "$registry\Actions"

    foreach ($file in $ownedFiles) { New-FixtureFile $installRoot $file }
    New-FixtureFile $installRoot 'extensions\chrome\popup.html' '<script src="./assets/popup-AbC123.js"></script><link href="./assets/popup-dEf456.css">'
    Write-InstallManifest $installRoot

    $cleanPurgeFiles = @(
        'settings.json', 'slipstream.sqlite', 'slipstream.sqlite-wal',
        'stats.sqlite', 'stats.sqlite-wal', 'stats.sqlite-shm', 'stats.sqlite-journal',
        'dht-state\dht.json', 'dht-state\dht.json.tmp.123',
        'torrent-state\banned_ips.json', 'torrent-state\banned_ips.json.tmp.42',
        "torrent-state\$sampleInfoHash\active.json",
        "torrent-state\$sampleInfoHash\ownership.json",
        "torrent-state\$sampleInfoHash\usage.json",
        "torrent-state\$sampleInfoHash\manifest.torrent",
        "torrent-state\$sampleInfoHash\active.json.tmp",
        'updates\update-1\SlipStream-update.exe',
        "updates\update-$sampleUpdateUuid\SlipStream-update.exe",
        'grabber-cookies\cookies-0123456789abcdef0123456789abcdef.txt',
        "native-host\chrome\$nativeHost.json",
        "native-host\edge\$nativeHost.json",
        "native-host\firefox\$nativeHost.json"
    )
    foreach ($file in $cleanPurgeFiles) { New-FixtureFile $localDataRoot $file }

    foreach ($browser in $browsers.Keys) {
        $key = $currentUser.CreateSubKey("$actionRegistry\$($browsers[$browser])\NativeMessagingHosts\$nativeHost")
        $manifestTarget = if ($browser -eq 'brave') {
            Join-Path $actionScope 'other-install\native-host\brave\other.json'
        } else {
            Join-Path $localDataRoot "native-host\$browser\$nativeHost.json"
        }
        try { $key.SetValue('', $manifestTarget) }
        finally { $key.Dispose() }
    }
    $actionRunPath = "$actionRegistry\Microsoft\Windows\CurrentVersion\Run"
    $key = $currentUser.CreateSubKey($actionRunPath)
    try {
        $key.SetValue('SlipStream', ('"{0}" --minimized' -f (Join-Path $installRoot 'SlipStream.exe')))
        $key.SetValue('Unrelated', 'synthetic startup fixture')
    } finally { $key.Dispose() }

    Invoke-MaintenanceAction -Action 'Remove' -Root $installRoot -LocalAppData $fakeLocalAppData -RegistryBase $actionRegistry

    foreach ($file in $ownedFiles) {
        Assert (-not [IO.File]::Exists((Join-Path $installRoot $file))) "Standard Remove left program file: $file"
    }
    Assert ([IO.File]::Exists((Join-Path $installRoot $programManifest))) 'Standard Remove deleted install manifest.'
    foreach ($file in $cleanPurgeFiles) {
        Assert ([IO.File]::Exists((Join-Path $localDataRoot $file))) "Standard Remove deleted user data file: $file"
    }
    foreach ($browser in $browsers.Keys) {
        $key = $currentUser.OpenSubKey("$actionRegistry\$($browsers[$browser])\NativeMessagingHosts\$nativeHost")
        try {
            Assert (($null -ne $key) -eq ($browser -eq 'brave')) "Standard Remove mishandled browser registration: $browser"
        } finally { if ($key) { $key.Dispose() } }
    }
    $key = $currentUser.OpenSubKey($actionRunPath)
    try {
        Assert ($null -eq $key.GetValue('SlipStream')) 'Standard Remove left Run\SlipStream registration.'
        Assert ($key.GetValue('Unrelated') -eq 'synthetic startup fixture') 'Standard Remove modified unrelated Run entry.'
    } finally { $key.Dispose() }
    Write-Output 'PASS standard_remove_cleans_user_registrations_without_deleting_appdata'

    Invoke-MaintenanceAction -Action 'Purge' -Root $installRoot -LocalAppData $fakeLocalAppData -RegistryBase $actionRegistry
    Assert (-not [IO.Directory]::Exists($localDataRoot)) 'Purge left orphaned %LOCALAPPDATA%\SlipStream directory.'
    Assert (-not [IO.Directory]::Exists($installRoot)) 'Purge left empty install directory after removing manifest.'
    Write-Output 'PASS purge_removes_all_owned_appdata_and_empty_directories'

    # Default install layout ($INSTDIR == %LOCALAPPDATA%\SlipStream) removes the directory cleanly on Purge
    $defaultLocalAppData = Join-Path $scope 'default-local-appdata'
    $defaultRoot = Join-Path $defaultLocalAppData 'SlipStream'
    foreach ($file in $ownedFiles) { New-FixtureFile $defaultRoot $file }
    New-FixtureFile $defaultRoot 'extensions\chrome\popup.html' '<script src="./assets/popup-AbC123.js"></script><link href="./assets/popup-dEf456.css">'
    Write-InstallManifest $defaultRoot
    foreach ($file in $cleanPurgeFiles) { New-FixtureFile $defaultRoot $file }
    Invoke-MaintenanceAction -Action 'Remove' -Root $defaultRoot -LocalAppData $defaultLocalAppData -RegistryBase $actionRegistry
    Assert ([IO.Directory]::Exists($defaultRoot)) 'Standard Remove deleted default install data root.'
    Invoke-MaintenanceAction -Action 'Purge' -Root $defaultRoot -LocalAppData $defaultLocalAppData -RegistryBase $actionRegistry
    Assert (-not [IO.Directory]::Exists($defaultRoot)) 'Purge left orphaned default %LOCALAPPDATA%\SlipStream directory.'
    Write-Output 'PASS default_layout_purge_removes_localappdata_slipstream'

    # Direct CLI invocation path (matching NSIS Maintenance macro: Record -> Remove -> Purge)
    $cliScope = Join-Path $scope 'cli-entry'
    $cliRoot = Join-Path $cliScope 'program'
    $cliLocalAppData = Join-Path $cliScope 'local-appdata'
    $cliDataRoot = Join-Path $cliLocalAppData 'SlipStream'
    foreach ($file in $ownedFiles) { New-FixtureFile $cliRoot $file }
    New-FixtureFile $cliRoot 'extensions\chrome\popup.html' '<script src="./assets/popup-AbC123.js"></script><link href="./assets/popup-dEf456.css">'
    foreach ($file in $cleanPurgeFiles) { New-FixtureFile $cliDataRoot $file }

    $maintenanceScript = Join-Path $PSScriptRoot 'installer-maintenance.ps1'
    $psExe = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    foreach ($cliAction in @('Record', 'Remove', 'Purge')) {
        $psi = [Diagnostics.ProcessStartInfo]::new(
            $psExe,
            ('-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "{0}" -Action {1}' -f $maintenanceScript, $cliAction)
        )
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $psi.RedirectStandardError = $true
        $psi.EnvironmentVariables['SLIPSTREAM_INSTDIR'] = $cliRoot
        $psi.EnvironmentVariables['LOCALAPPDATA'] = $cliLocalAppData
        $proc = [Diagnostics.Process]::Start($psi)
        try {
            $stderr = $proc.StandardError.ReadToEnd()
            Assert ($proc.WaitForExit(30000)) "CLI action $cliAction timed out."
            Assert ($proc.ExitCode -eq 0) "CLI action $cliAction failed (exit=$($proc.ExitCode)): $stderr"
        } finally { $proc.Dispose() }

        if ($cliAction -eq 'Record') {
            Assert ([IO.File]::Exists((Join-Path $cliRoot $programManifest))) 'CLI Record did not create manifest.'
        } elseif ($cliAction -eq 'Remove') {
            Assert (-not [IO.File]::Exists((Join-Path $cliRoot 'SlipStream.exe'))) 'CLI Remove left SlipStream.exe.'
            Assert ([IO.File]::Exists((Join-Path $cliDataRoot 'stats.sqlite'))) 'CLI Remove deleted stats.sqlite.'
        } elseif ($cliAction -eq 'Purge') {
            Assert (-not [IO.Directory]::Exists($cliDataRoot)) 'CLI Purge left orphaned %LOCALAPPDATA%\SlipStream.'
            Assert (-not [IO.Directory]::Exists($cliRoot)) 'CLI Purge left orphaned install directory.'
        }
    }
    Write-Output 'PASS cli_entrypoint_record_remove_purge'

    # Guard critical installer invariants (no dynamic C# compilation AV trigger, NSIS HKCU\Software\SlipStream cleanup)
    $maintenanceSource = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'installer-maintenance.ps1')
    $forbiddenCmdlet = 'Add' + '-Type'
    Assert ($maintenanceSource -notmatch ("\b$forbiddenCmdlet\b")) 'installer-maintenance.ps1 must never compile C# at runtime.'
    $nsisSource = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'slipstream.nsi')
    Assert ($nsisSource -match 'DeleteRegValue HKCU "Software\\SlipStream" "PrevMagnetCommand"\r?\n\s*DeleteRegValue HKCU "Software\\SlipStream" "MagnetAddedUrlProtocol"\r?\n\s*DeleteRegKey /ifempty HKCU "Software\\SlipStream"') 'slipstream.nsi must delete empty HKCU\Software\SlipStream key on uninstall.'
    Write-Output 'PASS installer_invariants_verified'
} finally {
    $currentUser.DeleteSubKeyTree($registry, $false)
    if ([IO.Directory]::Exists($scope) -and
        [IO.Path]::GetFullPath($scope).StartsWith($temp.TrimEnd('\') + '\slipstream-installer-tests-', [StringComparison]::OrdinalIgnoreCase)) {
        Remove-Item -LiteralPath $scope -Recurse -Force
    }
}
