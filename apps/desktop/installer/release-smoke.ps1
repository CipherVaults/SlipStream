[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidatePattern('\A(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)\z')]
    [string]$Version,
    [string]$AssetDirectory = 'release-assets',
    [string]$StagedExecutable = 'target/release/stage/SlipStream.exe',
    [switch]$PortableOnly,
    [switch]$TestUpgrade
)

$ErrorActionPreference = 'Stop'
$scratch = [IO.Path]::GetFullPath((Join-Path $env:TEMP ('slipstream-release-smoke-' + [guid]::NewGuid())))
$oldLocalAppData = $env:LOCALAPPDATA
$oldInstallerLog = $env:SLIPSTREAM_INSTALLER_LOG
$bundleFiles = @('SlipStream.exe', 'THIRD_PARTY_NOTICES.md',
    'bin\slipstream-native-host.exe', 'bin\yt-dlp.exe', 'bin\ffmpeg.exe', 'bin\ffprobe.exe',
    'bin\yt-dlp-LICENSE.txt', 'bin\ffmpeg-LICENSE.txt', 'bin\ffmpeg-README.txt')
foreach ($browser in @('chrome', 'firefox')) {
    foreach ($file in @('manifest.json', 'popup.html', 'early.js', 'background.js', 'content.js',
        'tldts-LICENSE.txt', 'tldts-core-LICENSE.txt', 'icons\icon16.png', 'icons\icon32.png',
        'icons\icon48.png', 'icons\icon128.png')) {
        $bundleFiles += "extensions\$browser\$file"
    }
}

function Invoke-SmokeProcess([string]$Image, [string]$Arguments, [string]$OutputPath) {
    $options = [Diagnostics.ProcessStartInfo]::new($Image, $Arguments)
    $options.WorkingDirectory = $scratch
    $options.UseShellExecute = $false
    $options.CreateNoWindow = $true
    $options.RedirectStandardOutput = [bool]$OutputPath
    $process = [Diagnostics.Process]::Start($options)
    try {
        if ($OutputPath) { $stdout = $process.StandardOutput.ReadToEndAsync() }
        if (-not $process.WaitForExit(90000)) {
            $process.Kill()
            $null = $process.WaitForExit(2000)
            throw "Timed out running $Image"
        }
        if ($process.ExitCode -ne 0) {
            $detail = ''
            if ($env:SLIPSTREAM_INSTALLER_LOG -and [IO.File]::Exists($env:SLIPSTREAM_INSTALLER_LOG)) {
                $detail = "`nInstaller maintenance log:`n" + [IO.File]::ReadAllText($env:SLIPSTREAM_INSTALLER_LOG)
            }
            throw "$Image exited with code $($process.ExitCode).$detail"
        }
        if ($OutputPath) { [IO.File]::WriteAllText($OutputPath, $stdout.GetAwaiter().GetResult()) }
    } finally { $process.Dispose() }
}

function Assert-ExtensionBundle([string]$Directory, [string]$Browser, [string]$ExpectedVersion) {
    $manifest = Get-Content -LiteralPath (Join-Path $Directory 'manifest.json') -Raw | ConvertFrom-Json
    $manifestVersion = $manifest.manifest_version
    if ($manifest.version -cne $ExpectedVersion -or $manifestVersion -ne 3 -or
        ($manifestVersion -isnot [int] -and $manifestVersion -isnot [long])) {
        throw "Expected a Manifest V3 bundle for $Browser at version $ExpectedVersion."
    }
    $optional = $manifest.optional_permissions
    if ($optional -isnot [array] -or $optional.Count -ne 1 -or $optional[0] -cne 'cookies' -or
        $manifest.permissions -contains 'cookies') {
        throw "Expected cookies as the sole optional permission for $Browser."
    }
    $popup = Get-Content -LiteralPath (Join-Path $Directory 'popup.html') -Raw
    foreach ($kind in @('js', 'css')) {
        $asset = [regex]::Match($popup, "assets/popup-[A-Za-z0-9_-]+\.$kind\b")
        if (-not $asset.Success -or -not [IO.File]::Exists((Join-Path $Directory $asset.Value))) {
            throw "Missing bundled popup $kind for $Browser."
        }
    }
}

function Assert-Bundle([string]$Root) {
    foreach ($file in $bundleFiles) {
        if (-not [IO.File]::Exists((Join-Path $Root $file))) { throw "Bundle is missing $file in $Root" }
    }
    foreach ($browser in @('chrome', 'firefox')) {
        Assert-ExtensionBundle (Join-Path $Root "extensions\$browser") $browser $Version
    }

    $image = Join-Path $Root 'SlipStream.exe'
    $output = Join-Path $scratch 'version.txt'
    Invoke-SmokeProcess $image '--version' $output
    if ((Get-Content -Raw -LiteralPath $output).Trim() -cne "SlipStream $Version") {
        throw "Unexpected version reported by $image."
    }
    # The workflow separately checks the staged executable's embedded Windows manifest.
    $expected = (Get-FileHash -LiteralPath $StagedExecutable -Algorithm SHA256).Hash
    $actual = (Get-FileHash -LiteralPath $image -Algorithm SHA256).Hash
    if ($actual -cne $expected) { throw "Packaged executable differs from the manifest-checked binary: $image" }
}

function Test-Installer([string]$Setup, [string]$Root, [switch]$Purge, [string]$PreviousSetup) {
    # NSIS requires /D= and _?= to be last and unquoted, even for paths with spaces.
    if ($PreviousSetup) {
        Invoke-SmokeProcess $PreviousSetup "/S /D=$Root"
    } else {
        Invoke-SmokeProcess $Setup "/S /D=$Root"
    }
    $privateData = Join-Path $Root 'settings.json'
    $unrelated = Join-Path $Root 'unrelated.txt'
    $personal = Join-Path $Root 'downloads\settings.json'
    [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($personal)) | Out-Null
    [IO.File]::WriteAllText($privateData, '{}')
    [IO.File]::WriteAllText($unrelated, 'unrelated fixture')
    [IO.File]::WriteAllText($personal, 'personal download fixture')
    if ($PreviousSetup) {
        Invoke-SmokeProcess $Setup '/S /UPDATE'
        if ([IO.File]::ReadAllText($privateData) -cne '{}' -or
            [IO.File]::ReadAllText($personal) -cne 'personal download fixture') {
            throw 'The installed upgrade did not preserve settings and existing downloads.'
        }
        Write-Output 'PASS silent_installer_upgrade_retains_files'
    }
    Assert-Bundle $Root
    $ownership = Join-Path $Root 'install-manifest.json'
    if (-not [IO.File]::Exists($ownership)) { throw 'Installer did not record package ownership.' }

    # Run a copy so the uninstaller can remove its installed executable and we can wait for it.
    $uninstaller = Join-Path $scratch 'uninstall-fixture.exe'
    Copy-Item -LiteralPath (Join-Path $Root 'Uninstall.exe') -Destination $uninstaller -Force
    $flags = if ($Purge) { '/S /PURGE' } else { '/S' }
    Invoke-SmokeProcess $uninstaller "$flags _?=$Root"

    foreach ($file in $bundleFiles + 'Uninstall.exe') {
        if ([IO.File]::Exists((Join-Path $Root $file))) { throw "Uninstall left $file in $Root" }
    }
    foreach ($file in @($unrelated, $personal)) {
        if (-not [IO.File]::Exists($file)) { throw "Uninstall removed the unrelated fixture $file" }
    }
    foreach ($file in @($privateData, $ownership)) {
        if ([IO.File]::Exists($file) -eq $Purge.IsPresent) { throw "Unexpected uninstall result for $file" }
    }
}

function Save-PreviousAsset([string]$Name, [string]$ExpectedHash) {
    $path = Join-Path $scratch $Name
    Invoke-WebRequest -Uri "https://github.com/CipherVaults/SlipStream/releases/download/v4.0.2/$Name" -OutFile $path
    if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant() -cne $ExpectedHash) {
        throw "Unexpected SHA-256 for the v4.0.2 upgrade fixture $Name."
    }
    return $path
}

[IO.Directory]::CreateDirectory($scratch) | Out-Null
try {
    $env:LOCALAPPDATA = Join-Path $scratch 'local app data'
    $env:SLIPSTREAM_INSTALLER_LOG = Join-Path $scratch 'installer-maintenance.log'
    [IO.Directory]::CreateDirectory($env:LOCALAPPDATA) | Out-Null
    $assets = (Resolve-Path -LiteralPath $AssetDirectory).Path
    $portable = Join-Path $scratch 'portable package'
    $portableZip = Join-Path $assets "SlipStream-$Version-windows-x64-portable.zip"
    Expand-Archive -LiteralPath $portableZip -DestinationPath $portable
    if (-not [IO.File]::Exists((Join-Path $portable 'portable.flag'))) { throw 'Portable marker is missing.' }
    Assert-Bundle $portable
    Write-Output 'PASS packaged_portable_zip'
    if ($TestUpgrade) {
        $portable = Join-Path $scratch 'portable upgrade'
        $previousPortable = Save-PreviousAsset 'SlipStream-4.0.2-windows-x64-portable.zip' '139d6e3f696e6d10440640d8582521c1a6bc6f46693dded3645243a2796145dd'
        Expand-Archive -LiteralPath $previousPortable -DestinationPath $portable
        $portableData = Join-Path $portable 'SlipStreamData'
        [IO.Directory]::CreateDirectory($portableData) | Out-Null
        $portableSettings = Join-Path $portableData 'settings.json'
        [IO.File]::WriteAllText($portableSettings, '{"theme":"dark"}')
        Expand-Archive -LiteralPath $portableZip -DestinationPath $portable -Force
        Assert-Bundle $portable
        if ([IO.File]::ReadAllText($portableSettings) -cne '{"theme":"dark"}') {
            throw 'The portable upgrade did not preserve its settings.'
        }
        Write-Output 'PASS portable_upgrade_retains_files'
    }

    if (-not $PortableOnly) {
        # The real installer also changes per-user registry keys and shortcut locations.
        if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
            throw 'Installer smoke requires a disposable GitHub-hosted Windows runner. Use -PortableOnly for local validation.'
        }
        $setup = Join-Path $assets "SlipStream_${Version}_x64-setup.exe"
        Test-Installer $setup (Join-Path $scratch "standard O'Brien [test]")
        Write-Output 'PASS silent_installer_standard_uninstall'
        Test-Installer $setup (Join-Path $scratch "purge O'Brien [test]") -Purge
        Write-Output 'PASS silent_installer_complete_removal'
        if ($TestUpgrade) {
            $previousSetup = Save-PreviousAsset 'SlipStream_4.0.2_x64-setup.exe' '2e3f1cf6d45e6e4a6e421a1f4109928a177003c70e9923053d1383d6ed2c81de'
            Test-Installer $setup (Join-Path $scratch "upgrade O'Brien [test]") -PreviousSetup $previousSetup
        }
    }
} finally {
    $env:LOCALAPPDATA = $oldLocalAppData
    if ($null -eq $oldInstallerLog) { Remove-Item Env:\SLIPSTREAM_INSTALLER_LOG -ErrorAction SilentlyContinue }
    else { $env:SLIPSTREAM_INSTALLER_LOG = $oldInstallerLog }
    $scratchRoot = [IO.Path]::GetFullPath($env:TEMP).TrimEnd('\') + '\slipstream-release-smoke-'
    if ($scratch.StartsWith($scratchRoot, [StringComparison]::OrdinalIgnoreCase) -and [IO.Directory]::Exists($scratch)) {
        Remove-Item -LiteralPath $scratch -Recurse -Force
    }
}
