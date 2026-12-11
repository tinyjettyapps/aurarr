# Registers the worker as a scheduled task that starts at boot and restarts on failure.
# Run in an elevated PowerShell:
#   powershell -ExecutionPolicy Bypass -File install-worker.ps1
# Remove: Unregister-ScheduledTask -TaskName aurarr-worker -Confirm:$false
param(
    [string]$Exe = "C:\aurarr\aurarr.exe",
    [string]$Config = "C:\aurarr\worker.json",
    [string]$Log = "C:\aurarr\worker.log"
)
$ErrorActionPreference = "Stop"
foreach ($p in $Exe, $Config) {
    if (-not (Test-Path $p)) { throw "not found: $p" }
}
& $Exe check -c $Config
if ($LASTEXITCODE -ne 0) { throw "config check failed" }

$action = New-ScheduledTaskAction -Execute "cmd.exe" -Argument "/c `"`"$Exe`" run -c `"$Config`" >> `"$Log`" 2>&1`""
$trigger = New-ScheduledTaskTrigger -AtStartup
$principal = New-ScheduledTaskPrincipal -UserId "SYSTEM" -LogonType ServiceAccount -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) `
    -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable
Register-ScheduledTask -TaskName "aurarr-worker" -Action $action -Trigger $trigger -Principal $principal `
    -Settings $settings -Force | Out-Null
Start-ScheduledTask -TaskName "aurarr-worker"
Write-Host "worker started; log: $Log"
