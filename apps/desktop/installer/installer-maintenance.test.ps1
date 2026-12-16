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

    $ownedFiles = @(
        'SlipStream.exe', 'bin\ffprobe.exe', 'extensions\chrome\popup.html',
        'extensions\chrome\assets\popup-AbC123.js', 'extensions\chrome\assets\popup-dEf456.css'
    )
    foreach ($file in $ownedFiles) { New-FixtureFile $root $file }
    New-FixtureFile $root 'extensions\chrome\popup.html' '<script src="./assets/popup-AbC123.js"></script><link href="./assets/popup-dEf456.css">'
    $privateFiles = @(
        'settings.json', 'settings.json.bak', 'settings.json.corrupt.123.fixture',
        'slipstream.sqlite', 'slipstream.sqlite-wal', 'slipstream.sqlite-shm', 'vault.dat',
        'session.token', 'control.token', 'local-picker.token', 'dht-state\dht.json',
        'yt-dlp-cache\youtube-nsig\fixture.json', 'bin\versions\deno\versions.json',
        'bin\versions\deno\v1-00000000-0000-4000-8000-000000000000\deno.exe',
        "native-host\chrome\$nativeHost.json", "native-host\edge\$nativeHost.json"
    )
    foreach ($file in $privateFiles) { New-FixtureFile $root $file }
    $unownedFiles = @(
        'downloads\SlipStream.exe', 'downloads\settings.json', 'unrelated.exe',
        'extensions\chrome\assets\popup-unrelated.js', 'native-host\edge\unrelated.json',
        'bin\versions\deno\unrelated.txt', 'slipstream.sqlite.personal.txt'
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
} finally {
    $currentUser.DeleteSubKeyTree($registry, $false)
    if ([IO.Directory]::Exists($scope) -and
        [IO.Path]::GetFullPath($scope).StartsWith($temp.TrimEnd('\') + '\slipstream-installer-tests-', [StringComparison]::OrdinalIgnoreCase)) {
        Remove-Item -LiteralPath $scope -Recurse -Force
    }
}
