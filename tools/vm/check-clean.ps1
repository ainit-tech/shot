# Checks the first installation of ainitShot by its trial installer on a machine that had neither it nor ainit
# Models, on the test machine's desktop after Taskbar's tools\vm\input.ps1 (models/docs/transition.md, 7.2: П7).
#
#   pwsh <taskbar>\tools\vm\vm.ps1 desktop -Command "$(Get-Content -Raw <taskbar>\tools\vm\input.ps1); & { $(Get-Content -Raw tools\vm\check-clean.ps1) }"
#
# In C:\shot lies setup-new.exe, the trial installer. ainit Models comes with it without a word, ainitShot starts,
# and what its settings want by default is downloaded from the network: about a gigabyte.
# Both stay installed; tools\vm\clean.ps1 removes them.
param([int] $Minutes = 8)
$ErrorActionPreference = 'Continue'
$failed = @{ count = 0 }
function Say([string] $What, [bool] $Right) {
    if (-not $Right) { $failed.count++ }
    "$(if ($Right) { 'ok  ' } else { 'FAIL' }) $What"
}
$program = "$env:LOCALAPPDATA\Programs\ainitShot"
$models = "$env:LOCALAPPDATA\ainit\models"
$log = "$models\logs\models.log"
$records = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall'
if ((Test-Path "$records\ainitShot_is1") -or (Test-Path "$records\ainit-models_is1")) { 'ainitShot or ainit Models is installed already: clean the machine first'; return }

$clock = [Diagnostics.Stopwatch]::StartNew()
$got = (Get-NetAdapterStatistics | Measure-Object ReceivedBytes -Sum).Sum
# It is waited for alone, not with the programs it starts.
$process = Start-Process C:\shot\setup-new.exe '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' -PassThru
$null = $process.Handle
$process.WaitForExit()
Say "ainitShot is installed in $([int]$clock.Elapsed.TotalSeconds) s ($($process.ExitCode))" ($process.ExitCode -eq 0)
$record = Get-ItemProperty "$records\ainit-models_is1" -ErrorAction SilentlyContinue
Say "ainit Models $($record.DisplayVersion) is installed" ([bool]$record)
$listed = Get-ItemProperty 'HKCU:\Software\ainit\models\Programs\ainitShot' -ErrorAction SilentlyContinue
Say "ainitShot is in its list: $($listed.Name), $($listed.Uninstall)" ($listed.Uninstall -eq 'ainitShot_is1')
# An installation without a word starts nothing: a person starts the program.
Say 'nothing of it runs yet' (-not (Get-Process ainitShot -ErrorAction SilentlyContinue))
Start-Process "$program\ainitShot.exe"
$clock.Restart()
$said = 0
while ($clock.Elapsed.TotalMinutes -lt $Minutes) {
    Start-Sleep -Seconds 1
    $ready = @((Get-Content $log -ErrorAction SilentlyContinue) -match ' is ready on the ')
    if ($ready.Count -ge 2) { break }
    if ($clock.Elapsed.TotalSeconds -ge $said + 30) {
        $said = [int]$clock.Elapsed.TotalSeconds
        "  $said s: $([int](((Get-ChildItem -Recurse -File $models -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum) / 1MB)) MB"
        if ($said -eq 30) { Save-Screen 'clean-coming' }
    }
}
"after $([int]$clock.Elapsed.TotalSeconds) s:"
$lines = @(Get-Content $log -ErrorAction SilentlyContinue)
Say 'ainitShot runs' ([bool](Get-Process ainitShot -ErrorAction SilentlyContinue))
Say "downloaded: $((@($lines -match ' downloads from ') -replace '.* (\S+) downloads from .*', '$1' | Select-Object -Unique) -join ', ')" ([bool]($lines -match ' downloads from '))
Say "loaded: $((@($lines -match ' is ready on the ') -replace '^\S+ \S+ ', '') -join '; ')" (@($lines -match ' is ready on the ').Count -ge 2)
Say 'ainitShot keeps no models of its own' (-not (Test-Path "$env:LOCALAPPDATA\ainitShot\models"))
"received over the network meanwhile: $([int](((Get-NetAdapterStatistics | Measure-Object ReceivedBytes -Sum).Sum - $got) / 1MB)) MB"
Save-Screen 'clean'
"$($failed.count) failed"
