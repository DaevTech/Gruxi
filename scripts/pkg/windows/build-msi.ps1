param(
    [switch]$SkipBuild,
    [string]$ExecutablePath = 'target\release\gruxi.exe'
)

$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path
$outputDir = Join-Path $repoRoot 'target\wix'
$wixVersion = '6.0.2'

function Invoke-Checked {
    param([string]$Command, [string[]]$Arguments)
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Command failed with exit code $LASTEXITCODE."
    }
}

if (-not (Get-Command wix -ErrorAction SilentlyContinue)) {
    throw "WiX $wixVersion is required. See README.md for installation instructions."
}
$wixVersionOutput = @(& wix --version)
$wixExitCode = $LASTEXITCODE
$installedWixVersion = $wixVersionOutput | Select-Object -First 1
if ($wixExitCode -ne 0 -or -not $installedWixVersion -or -not $installedWixVersion.StartsWith("$wixVersion+")) {
    throw "WiX $wixVersion is required; found '$installedWixVersion'."
}

Push-Location $repoRoot
try {
    if (-not $SkipBuild) {
        Invoke-Checked 'npm' @('--prefix', 'www-admin-src', 'run', 'build')
        Invoke-Checked 'cargo' @('build', '--release', '--locked')
    }

    $metadataJson = & cargo metadata --format-version 1 --no-deps --locked
    if ($LASTEXITCODE -ne 0) {
        throw "cargo metadata failed with exit code $LASTEXITCODE."
    }
    $metadata = $metadataJson | ConvertFrom-Json
    $package = $metadata.packages | Where-Object { $_.name -eq 'gruxi' } | Select-Object -First 1
    if (-not $package -or $package.version -notmatch '^\d+\.\d+\.\d+$') {
        throw 'Cargo package version must be a three-part numeric MSI version.'
    }
    $versionParts = $package.version.Split('.') | ForEach-Object { [int]$_ }
    if ($versionParts[0] -gt 255 -or $versionParts[1] -gt 255 -or $versionParts[2] -gt 65535) {
        throw 'Cargo package version exceeds Windows Installer version limits.'
    }
    foreach ($path in @($ExecutablePath, 'www-admin\index.html', 'www-default\index.html')) {
        if (-not (Test-Path -LiteralPath (Join-Path $repoRoot $path) -PathType Leaf)) {
            throw "Required package file is missing: $path"
        }
    }
    $executable = (Resolve-Path -LiteralPath (Join-Path $repoRoot $ExecutablePath)).Path

    New-Item -ItemType Directory -Force -Path $outputDir | Out-Null
    $licenseRtf = Join-Path $outputDir 'license.rtf'
    $license = [System.IO.File]::ReadAllText((Join-Path $repoRoot 'LICENSE'), [System.Text.Encoding]::UTF8)
    $rtf = New-Object System.Text.StringBuilder
    [void]$rtf.Append('{\rtf1\ansi\deff0 ')
    foreach ($character in $license.ToCharArray()) {
        $code = [int]$character
        if ($character -eq '\' -or $character -eq '{' -or $character -eq '}') {
            [void]$rtf.Append('\').Append($character)
        } elseif ($character -eq "`n") {
            [void]$rtf.Append('\par ')
        } elseif ($character -ne "`r" -and $code -gt 127) {
            if ($code -gt 32767) { $code -= 65536 }
            [void]$rtf.Append("\u${code}?")
        } elseif ($character -ne "`r") {
            [void]$rtf.Append($character)
        }
    }
    [void]$rtf.Append('}')
    [System.IO.File]::WriteAllText($licenseRtf, $rtf.ToString(), [System.Text.Encoding]::ASCII)

    Push-Location $outputDir
    try {
        $output = Join-Path $outputDir "gruxi-$($package.version)-windows-x64.msi"
        Invoke-Checked 'wix' @(
            'build', '-arch', 'x64',
            '-ext', "WixToolset.UI.wixext/$wixVersion",
            '-ext', "WixToolset.Firewall.wixext/$wixVersion",
            '-d', "RepoRoot=$repoRoot",
            '-d', "GruxiExePath=$executable",
            '-d', "Version=$($package.version)",
            '-d', "LicenseRtf=$licenseRtf",
            '-out', $output,
            (Join-Path $PSScriptRoot 'gruxi.wxs')
        )
        Write-Host "Built $output"
    } finally {
        Pop-Location
    }
} finally {
    Pop-Location
}
