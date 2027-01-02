#!/usr/bin/env pwsh
#Requires -Version 7.6
[CmdletBinding()]
param(
    [string] $Version = '',
    [string] $AssetUrl = '',
    [string] $ExpectedSha256 = '',
    [string] $ExpectedExeSha256 = '',
    [switch] $Force
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Assert-Sha256Format {
    [CmdletBinding()]
    [OutputType([string])]
    param(
        [Parameter(Mandatory)][string] $Hash,
        [Parameter(Mandatory)][string] $Label
    )

    $normalized = $Hash.Trim().ToLowerInvariant()
    if ($normalized -notmatch '^[0-9a-f]{64}$') {
        throw "$Label must be a 64-character hex SHA-256 digest"
    }
    $normalized
}

function Assert-FileSha256 {
    [CmdletBinding()]
    [OutputType([void])]
    param(
        [Parameter(Mandatory)][string] $LiteralPath,
        [Parameter(Mandatory)][string] $ExpectedHash,
        [Parameter(Mandatory)][string] $Label
    )

    $actual = (Get-FileHash -LiteralPath $LiteralPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $ExpectedHash) {
        throw "$Label SHA-256 mismatch: expected $ExpectedHash, got $actual"
    }
}

function Resolve-PicotoolAssetUrl {
    [CmdletBinding()]
    [OutputType([string])]
    param([Parameter(Mandatory)][string] $RequestedVersion)

    $tag = $RequestedVersion.Trim()
    if (-not $tag.StartsWith('v')) { $tag = "v$tag" }
    $api = "https://api.github.com/repos/raspberrypi/pico-sdk-tools/releases/tags/$tag"

    $headers = @{ 'User-Agent' = 'Handoff-fetch-picotool' }
    if ($env:GITHUB_TOKEN) { $headers['Authorization'] = "Bearer $env:GITHUB_TOKEN" }

    Write-Host "querying $api" -ForegroundColor Cyan
    $release = Invoke-RestMethod -Uri $api -Headers $headers -UseBasicParsing

    $assets = @($release.assets)
    $asset = $assets | Where-Object { $_.name -match '^picotool-.*-x64-win\.zip$' } | Select-Object -First 1
    if ($null -eq $asset) {
        $names = @(foreach ($item in $assets) { $item.name }) -join ', '
        throw "no x64-win picotool asset in release $($release.tag_name); available assets: $names"
    }

    Write-Host "release : $($release.tag_name)" -ForegroundColor Gray
    Write-Host "asset   : $($asset.name) ($([math]::Round($asset.size / 1MB, 2)) MB)" -ForegroundColor Gray
    $asset.browser_download_url
}

function Expand-SafeZip {
    [CmdletBinding()]
    [OutputType([void])]
    param(
        [Parameter(Mandatory)][string] $ZipPath,
        [Parameter(Mandatory)][string] $DestinationDir
    )

    $null = [IO.Directory]::CreateDirectory($DestinationDir)
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $destFull = [IO.Path]::GetFullPath($DestinationDir).TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $archive = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        foreach ($entry in $archive.Entries) {
            $rel = $entry.FullName -replace '/', '\'
            if ([string]::IsNullOrWhiteSpace($rel) -or $rel.EndsWith('\')) {
                continue
            }
            $target = [IO.Path]::GetFullPath((Join-Path $DestinationDir $rel))
            if (-not $target.StartsWith($destFull, [System.StringComparison]::OrdinalIgnoreCase)) {
                throw "refusing zip entry outside destination: $($entry.FullName)"
            }
            $parent = Split-Path -Parent $target
            if ($parent) {
                $null = [IO.Directory]::CreateDirectory($parent)
            }
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $target, $true)
        }
    } finally {
        $archive.Dispose()
    }
}

$pinnedVersion = 'v2.3.1-0'
$pinnedAssetName = 'picotool-2.3.1-x64-win.zip'
$pinnedZipSha256 = '68730be0813f8f35be2cca147cf7f1572662d5dcf0f5ba468e02a6dd9e85db2b'
$pinnedExeSha256 = '7c1bf5b49b3b1c3b8094ca300c9aac45d15d205adbc54fcc6d6d209f6f69e60d'

$noCustomVersion = [string]::IsNullOrWhiteSpace($Version) -or $Version -eq $pinnedVersion
$usePinned = $noCustomVersion -and [string]::IsNullOrWhiteSpace($AssetUrl)

if ($usePinned) {
    $resolvedVersion = $pinnedVersion
    $url = "https://github.com/raspberrypi/pico-sdk-tools/releases/download/$pinnedVersion/$pinnedAssetName"
    $expectedZip = if ($ExpectedSha256) {
        Assert-Sha256Format -Hash $ExpectedSha256 -Label 'ExpectedSha256'
    } else {
        $pinnedZipSha256
    }
    $expectedExe = if ($ExpectedExeSha256) {
        Assert-Sha256Format -Hash $ExpectedExeSha256 -Label 'ExpectedExeSha256'
    } else {
        $pinnedExeSha256
    }
} else {
    if ([string]::IsNullOrWhiteSpace($ExpectedSha256)) {
        throw 'Custom -Version or -AssetUrl requires -ExpectedSha256 to verify download integrity'
    }
    $expectedZip = Assert-Sha256Format -Hash $ExpectedSha256 -Label 'ExpectedSha256'
    $expectedExe = if ($ExpectedExeSha256) {
        Assert-Sha256Format -Hash $ExpectedExeSha256 -Label 'ExpectedExeSha256'
    } else {
        ''
    }
    $resolvedVersion = $Version
    if ($AssetUrl) {
        $url = $AssetUrl
        Write-Host 'using explicit asset url' -ForegroundColor Cyan
    } else {
        $url = Resolve-PicotoolAssetUrl -RequestedVersion $resolvedVersion
    }
}

$parsedUri = [Uri]$url
if ($parsedUri.Scheme -ne 'https') {
    throw "refusing non-HTTPS picotool URL: $url"
}

$repoRoot = Split-Path -Parent $PSScriptRoot
$binariesDir = Join-Path $repoRoot 'assets\picotool'
$outExe = Join-Path $binariesDir 'picotool.exe'

if ((Test-Path -LiteralPath $outExe) -and (-not $Force)) {
    if ($expectedExe) {
        Assert-FileSha256 -LiteralPath $outExe -ExpectedHash $expectedExe -Label 'existing picotool.exe'
        Write-Host "picotool already verified at $outExe (pass -Force to re-fetch)" -ForegroundColor Yellow
        exit 0
    }
    Write-Host "re-fetching picotool: no -ExpectedExeSha256 to verify $outExe" -ForegroundColor Yellow
}

$null = [IO.Directory]::CreateDirectory($binariesDir)

$tls = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
[Net.ServicePointManager]::SecurityProtocol = $tls

$workDir = Join-Path ([IO.Path]::GetTempPath()) ('handoff-picotool-' + [guid]::NewGuid().ToString('N'))
$null = [IO.Directory]::CreateDirectory($workDir)
try {
    $tmpZip = Join-Path $workDir 'picotool-download.zip'
    Write-Host "fetching $url ($resolvedVersion)" -ForegroundColor Cyan
    Invoke-WebRequest -Uri $url -OutFile $tmpZip -UseBasicParsing
    Assert-FileSha256 -LiteralPath $tmpZip -ExpectedHash $expectedZip -Label 'picotool zip'

    $extractDir = Join-Path $workDir 'extract'
    Expand-SafeZip -ZipPath $tmpZip -DestinationDir $extractDir

    $found = Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter 'picotool.exe' |
        Select-Object -First 1
    if ($null -eq $found) {
        throw "picotool.exe not found in extracted archive at $extractDir"
    }
    if ($expectedExe) {
        Assert-FileSha256 -LiteralPath $found.FullName -ExpectedHash $expectedExe -Label 'extracted picotool.exe'
    }
    Copy-Item -LiteralPath $found.FullName -Destination $outExe -Force
} finally {
    if (Test-Path -LiteralPath $workDir) {
        Remove-Item -LiteralPath $workDir -Recurse -Force
    }
}

$size = (Get-Item -LiteralPath $outExe).Length
Write-Host "[OK] picotool.exe verified at $outExe ($([math]::Round($size / 1MB, 2)) MB)" -ForegroundColor Green
exit 0
