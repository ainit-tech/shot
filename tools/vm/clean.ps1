# Leaves the test machine as it was before the checks of ainitShot: ainitShot and ainit Models are
# uninstalled, and their data are gone. On the desktop of the machine, as its account has installed
# them:
#
#   pwsh <taskbar>\tools\vm\vm.ps1 desktop -Machine taskbar-test-2 -Command "$(Get-Content -Raw tools\vm\clean.ps1)"
#
# The files of the checks in C:\shot stay for the next ones.
Get-Process ainitShot, models, tests -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 500
$records = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall'
foreach ($app in 'ainitShot', 'ainit-models') {
    $record = Get-ItemProperty "$records\${app}_is1" -ErrorAction SilentlyContinue
    if (-not $record) { continue }
    $arguments = '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' + $(if ($app -eq 'ainit-models') { ' /DATA=remove' })
    Start-Process ($record.UninstallString -replace '"', '') $arguments -Wait
    # The uninstaller goes on from a copy of itself.
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($clock.Elapsed.TotalSeconds -lt 120 -and (Get-Process _iu14D2N, _unins* -ErrorAction SilentlyContinue)) { Start-Sleep -Milliseconds 300 }
}
$data = "$env:LOCALAPPDATA\ainitShot", "$env:APPDATA\ainitShot", "$env:LOCALAPPDATA\ainit\models", "$env:LOCALAPPDATA\Programs\ainitShot", "$env:LOCALAPPDATA\Programs\ainit Models"
Remove-Item -Recurse -Force $data -ErrorAction SilentlyContinue
Remove-Item -Recurse -Force 'HKCU:\Software\ainit\models' -ErrorAction SilentlyContinue
$left = @($data | Where-Object { Test-Path $_ }) + @('ainitShot_is1', 'ainit-models_is1' | Where-Object { Test-Path "$records\$_" })
"left: $(if ($left) { $left -join ', ' } else { 'nothing' }); starting with Windows: $([bool](Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -ErrorAction SilentlyContinue).ainitShot)"
