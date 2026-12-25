[CmdletBinding()]
param(
    [ValidatePattern('\A[0-9]+\.[0-9]+\.[0-9]+\z')]
    [string]$Version
)

$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    $manifest = Get-Content -LiteralPath 'dwm_eotf_rs/Cargo.toml' -Raw
    $pkgSection = [regex]::Match($manifest, '(?ms)^\[package\][^\S\r\n]*\r?\n(?<fields>.*?)(?=^\[|\z)')
    $cargoVersion = [regex]::Match($pkgSection.Groups['fields'].Value, '(?m)^version\s*=\s*"([^"]+)"').Groups[1].Value
    if (-not $cargoVersion) {
        throw 'Could not read version from dwm_eotf_rs/Cargo.toml.'
    }
    if (-not $Version) {
        $Version = $cargoVersion
    } elseif ($cargoVersion -cne $Version) {
        throw "dwm_eotf_rs/Cargo.toml version '$cargoVersion' differs from requested version '$Version'."
    }

    $iscc = (Get-Command ISCC.exe -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1).Source
    if (-not $iscc) {
        $iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
    }
    if (-not (Test-Path -LiteralPath $iscc -PathType Leaf)) {
        throw 'Inno Setup 6 ISCC.exe was not found.'
    }

    $exePath = $null
    & cargo build --release --locked -p dwm_eotf_rs --bin windows-hdr-gamma --message-format=json-render-diagnostics |
        ForEach-Object {
            $message = ConvertFrom-Json -InputObject $_
            if ($message.reason -eq 'compiler-artifact' -and $message.executable -and
                $message.target.name -eq 'windows-hdr-gamma') {
                $exePath = $message.executable
            }
        }
    if ($LASTEXITCODE -ne 0) {
        throw "Cargo build failed ($LASTEXITCODE)."
    }
    if (-not $exePath -or -not (Test-Path -LiteralPath $exePath -PathType Leaf)) {
        throw 'Cargo did not report windows-hdr-gamma.exe.'
    }

    $file = Get-Item -LiteralPath $exePath
    $info = $file.VersionInfo
    if ($info.FileVersion -cne $Version -or $info.ProductVersion -cne $Version) {
        throw "$exePath has FileVersion '$($info.FileVersion)' and ProductVersion '$($info.ProductVersion)'; expected '$Version'."
    }
    if ($info.ProductName -cne 'Windows HDR Gamma') {
        throw "$exePath has ProductName '$($info.ProductName)'; expected 'Windows HDR Gamma'."
    }

    $reader = New-Object IO.BinaryReader ([IO.File]::OpenRead($file.FullName))
    try {
        $reader.BaseStream.Position = 0x3c
        $reader.BaseStream.Position = $reader.ReadInt32()
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw "$exePath is not an x64 Windows executable."
        }
    } finally {
        $reader.Dispose()
    }

    $distDir = Join-Path $root 'dist'
    New-Item -ItemType Directory -Force $distDir | Out-Null

    $installerScript = Join-Path $root 'packaging/windows/windows-hdr-gamma.iss'
    & $iscc "/DAppVersion=$Version" "/DAppExe=$exePath" "/O$distDir" $installerScript
    if ($LASTEXITCODE -ne 0) {
        throw "ISCC failed ($LASTEXITCODE)."
    }

    $setupName = "windows-hdr-gamma-Setup-$Version.exe"
    $setupPath = Join-Path $distDir $setupName
    $standalonePath = Join-Path $distDir 'windows-hdr-gamma.exe'
    Copy-Item -LiteralPath $exePath -Destination $standalonePath -Force

    $assets = @($setupName, 'windows-hdr-gamma.exe')
    $sums = foreach ($asset in $assets) {
        $hash = (Get-FileHash -LiteralPath (Join-Path $distDir $asset) -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $asset"
    }
    [IO.File]::WriteAllText((Join-Path $distDir 'SHA256SUMS'), ($sums -join "`n") + "`n")

    Write-Host ''
    Write-Host "Built installer: $setupPath"
    Write-Host "Copied binary:   $standalonePath"
    Write-Host 'SHA-256:'
    $sums | ForEach-Object { Write-Host "  $_" }
} finally {
    Pop-Location
}
