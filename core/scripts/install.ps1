# ==============================================================================
# Ferrix Core - Windows installation script (PowerShell 5.1 or 7)
#
#   .\core\scripts\install.ps1                   build and install the program
#   .\core\scripts\install.ps1 -InstallService   ... and start it with Windows
#   .\core\scripts\install.ps1 -Uninstall        remove both (keeps the configuration)
# ==============================================================================

[CmdletBinding()]
param (
    [string]$InstallPath = "$env:ProgramFiles\Ferrix",
    # Where the service keeps ferrix.yaml and its log.
    [string]$DataPath = "$env:ProgramData\Ferrix",
    # Start Ferrix with Windows, in the background, as the LOCAL SERVICE account.
    [switch]$InstallService,
    [switch]$Uninstall,
    # Leave the PATH variable alone.
    [switch]$NoPath
)

$ErrorActionPreference = "Stop"
$TaskName = "Ferrix"
$RepoDir = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$Exe = Join-Path $InstallPath "ferrix.exe"

function Test-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    ([Security.Principal.WindowsPrincipal]$identity).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Stop-FerrixTask {
    if (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue) {
        Stop-ScheduledTask -TaskName $TaskName
        # The program file stays locked until the process is gone.
        for ($i = 0; $i -lt 50; $i++) {
            $running = Get-Process ferrix -ErrorAction SilentlyContinue | Where-Object Path -eq $Exe
            if (-not $running) { break }
            Start-Sleep -Milliseconds 200
        }
    }
}

if (($InstallService -or $Uninstall) -and -not (Test-Administrator)) {
    throw "-InstallService and -Uninstall need a PowerShell window opened as administrator."
}

if ($Uninstall) {
    Stop-FerrixTask
    Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false -ErrorAction SilentlyContinue
    if (Test-Path $Exe) { Remove-Item $Exe -Force }
    Write-Host "Ferrix removed. The configuration in $DataPath was kept." -ForegroundColor Green
    return
}

Write-Host "Installing Ferrix on Windows..." -ForegroundColor Cyan

# 1. Build the release binary
Write-Host "==> Compiling with Cargo..." -ForegroundColor Green
Push-Location $RepoDir
try {
    cargo build --release --locked
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed (exit code $LASTEXITCODE)." }
    $metadata = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
} finally {
    Pop-Location
}
$ReleaseBin = Join-Path $metadata.target_directory "release\ferrix.exe"
if (-not (Test-Path $ReleaseBin)) {
    throw "Build finished, but $ReleaseBin was not found."
}

# 2. Copy the program
Write-Host "==> Installing to $InstallPath..." -ForegroundColor Green
if ($InstallService) { Stop-FerrixTask }
New-Item -ItemType Directory -Path $InstallPath -Force | Out-Null
Copy-Item -Path $ReleaseBin -Destination $Exe -Force

# 3. PATH
if (-not $NoPath) {
    $scope = if (Test-Administrator) { "Machine" } else { "User" }
    $current = [Environment]::GetEnvironmentVariable("Path", $scope)
    if (($current -split ";") -notcontains $InstallPath) {
        Write-Host "==> Adding $InstallPath to the $scope PATH..." -ForegroundColor Green
        [Environment]::SetEnvironmentVariable("Path", "$current;$InstallPath", $scope)
        $env:Path += ";$InstallPath"
    }
}

# 4. Service: a scheduled task that starts at boot and restarts Ferrix if it dies
if ($InstallService) {
    $Config = Join-Path $DataPath "ferrix.yaml"
    Write-Host "==> Registering the '$TaskName' startup task..." -ForegroundColor Green
    New-Item -ItemType Directory -Path $DataPath -Force | Out-Null
    # ferrix.yaml holds the admin token: administrators, SYSTEM and LOCAL SERVICE only.
    icacls $DataPath /inheritance:r /grant:r "*S-1-5-32-544:(OI)(CI)F" "*S-1-5-18:(OI)(CI)F" "*S-1-5-19:(OI)(CI)M" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Could not protect $DataPath (icacls exit code $LASTEXITCODE)." }

    $action = New-ScheduledTaskAction -Execute $Exe -Argument "run --config `"$Config`"" -WorkingDirectory $DataPath
    $trigger = New-ScheduledTaskTrigger -AtStartup
    $account = New-ScheduledTaskPrincipal -UserId "S-1-5-19" -LogonType ServiceAccount
    $settings = New-ScheduledTaskSettingsSet -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) `
        -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew
    Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Principal $account `
        -Settings $settings -Description "Ferrix web server and reverse proxy" -Force | Out-Null
    Start-ScheduledTask -TaskName $TaskName
}

Write-Host ""
Write-Host "Ferrix installed: $Exe" -ForegroundColor Green
if ($InstallService) {
    Write-Host "   Configuration: $Config (written on the first start, with a random admin token)"
    Write-Host "   Manage it as administrator:"
    Write-Host "     ferrix status --config `"$Config`"      (also: reload)"
    Write-Host "     Stop-ScheduledTask $TaskName; Start-ScheduledTask $TaskName"
} else {
    Write-Host "   Run it with: ferrix run --config ferrix.yaml"
    Write-Host "   Start it with Windows: run this script again with -InstallService"
}
