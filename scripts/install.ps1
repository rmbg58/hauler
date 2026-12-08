# hauler installer for Windows.
#
#   irm https://raw.githubusercontent.com/rmbg58/hauler/main/scripts/install.ps1 | iex
#
# Downloads the prebuilt binary from the latest release, verifies its SHA-256,
# puts it in %LOCALAPPDATA%\hauler\bin, adds that to the user PATH, then asks
# whether to run `hauler install` so every AI agent on the machine can call it.
#
# Environment overrides:
#   $env:HAULER_VARIANT=full  full build: adds the GUI (`hauler gui`) and magnet links
#   $env:HAULER_VERSION       pin a release, e.g. v0.2.0 (default: latest)
#   $env:HAULER_BIN_DIR       install directory
#   $env:HAULER_NO_INSTALL=1  download only, never register agents (no prompt)
#   $env:HAULER_INSTALL=1     register agents without prompting (for automation)

$ErrorActionPreference = 'Stop'

$Repo    = 'rmbg58/hauler'
$Version = if ($env:HAULER_VERSION) { $env:HAULER_VERSION } else { 'latest' }
$BinDir  = if ($env:HAULER_BIN_DIR) { $env:HAULER_BIN_DIR } else { Join-Path $env:LOCALAPPDATA 'hauler\bin' }
$Variant = if ($env:HAULER_VARIANT) { $env:HAULER_VARIANT } else { 'agent' }
switch ($Variant) {
    'agent'   { $Suffix = '' }
    'default' { $Suffix = '' }
    'full'    { $Suffix = '-full' }
    default   { throw "HAULER_VARIANT must be 'agent' or 'full', got '$Variant'" }
}
$Asset   = "hauler-windows-x86_64$Suffix.exe"

if ($Version -eq 'latest') {
    $Base = "https://github.com/$Repo/releases/latest/download"
} else {
    $Base = "https://github.com/$Repo/releases/download/$Version"
}

Write-Host "hauler installer`n"
Write-Host "  platform  windows/$($env:PROCESSOR_ARCHITECTURE)"
Write-Host "  asset     $Asset ($Version)"
Write-Host "  variant   $Variant"

$Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("hauler-" + [System.Guid]::NewGuid())
New-Item -ItemType Directory -Path $Tmp -Force | Out-Null
$Exe = Join-Path $Tmp $Asset

try {
    # TLS 1.2 on older Windows PowerShell 5.1, which still defaults to 1.0.
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -Uri "$Base/$Asset" -OutFile $Exe -UseBasicParsing

    # Proof, not trust: a truncated download would install a broken binary.
    try {
        $SumFile = Join-Path $Tmp "$Asset.sha256"
        Invoke-WebRequest -Uri "$Base/$Asset.sha256" -OutFile $SumFile -UseBasicParsing
        $Expected = (Get-Content $SumFile -Raw).Split(' ')[0].Trim().ToLower()
        $Actual   = (Get-FileHash $Exe -Algorithm SHA256).Hash.ToLower()
        if ($Expected -ne $Actual) {
            throw "checksum mismatch`n  expected $Expected`n  got      $Actual"
        }
        Write-Host '  checksum  ok'
    } catch {
        if ($_.Exception.Message -like 'checksum mismatch*') { throw }
        Write-Host '  checksum  unavailable (skipped)'
    }

    New-Item -ItemType Directory -Path $BinDir -Force | Out-Null
    $Dest = Join-Path $BinDir 'hauler.exe'
    Copy-Item $Exe $Dest -Force
    Write-Host "  installed $Dest"

    $UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ($UserPath -notlike "*$BinDir*") {
        [Environment]::SetEnvironmentVariable('Path', "$UserPath;$BinDir", 'User')
        $env:Path = "$env:Path;$BinDir"
        Write-Host "  added $BinDir to the user PATH (new terminals only)"
    }

    # Agent registration: ask by default, unless told not to. In a non-
    # interactive session (CI) keep the historical behaviour and register.
    $Register = 1
    if ($env:HAULER_NO_INSTALL -eq '1') {
        $Register = 0
    } elseif ($env:HAULER_INSTALL -eq '1') {
        $Register = 1
    } elseif ([Environment]::UserInteractive) {
        Write-Host ''
        Write-Host 'Register hauler with the AI agents on this machine?'
        Write-Host '  Writes an MCP entry and a SKILL.md only for agents already installed.'
        Write-Host '  Other settings are left untouched; a .bak is kept before each write.'
        $Answer = Read-Host 'Register now? [Y/n]'
        if ($Answer -match '^[nN]($|o$)') { $Register = 0 }
    }

    if ($Register -eq 0) {
        Write-Host "`nSkipped agent registration. Run `"hauler install`" whenever you want it."
        return
    }

    Write-Host ''
    if ($env:HAULER_DOWNLOAD_DIR) {
        & $Dest install --download-dir $env:HAULER_DOWNLOAD_DIR --no-copy
    } else {
        & $Dest install --no-copy
    }

    Write-Host "`nDone. Try it:"
    Write-Host "  hauler submit `"https://example.com/big.iso`" --output `"$env:USERPROFILE\Downloads\big.iso`" --start"
}
finally {
    Remove-Item $Tmp -Recurse -Force -ErrorAction SilentlyContinue
}
