# Checks the update of a person's ainitShot 0.2.11 to a trial installer, on the test machine's desktop
# after Taskbar's tools\vm\input.ps1 (models/docs/transition.md, 7.2: П1–П4).
#
#   pwsh <taskbar>\tools\vm\vm.ps1 push -Command <a file> -Machine taskbar-test-2    each of the files
#   pwsh <taskbar>\tools\vm\vm.ps1 desktop -Machine taskbar-test-2 -Command "$(Get-Content -Raw <taskbar>\tools\vm\input.ps1); & { $(Get-Content -Raw tools\vm\check-update.ps1) } -Case whole"
#
# In C:\shot lie setup-0.2.11.exe from shot.ainit.tech, setup-new.exe, the trial installer, and
# old\models, what 0.2.11 downloads, laid out as it keeps it.
#
#   whole    both models on and downloaded: everything goes over, nothing is downloaded (П1)
#   begun    the filter's download broke off: only the rest of it comes (П2)
#   offline  the same without a network: the machine's adapter is off for the while (П3)
#   online   goes on after offline, once the network is back: only the rest comes, by itself (П3)
#   off      both models off: ainit Models is installed, and nothing is wanted or downloaded (П4)
#
# It installs 0.2.11, gives it the models and the settings, runs the trial installer as an installed
# version does, and says what became of the files, the settings, the list of programs and the store,
# and whether the program it has started calls the models: a frozen screen asks for the blocks of the
# window under the mouse.
# The new program and ainit Models stay installed; tools\vm\clean.ps1 removes them.
param([ValidateSet('whole', 'begun', 'offline', 'online', 'off')] [string] $Case = 'whole', [long] $Missing = 100MB)
$ErrorActionPreference = 'Continue'
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class Program {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindow(string c, string t);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
}
'@
[void][Program]::SetProcessDPIAware()
# Freezes the screen over a window of Explorer and says how much processor time the model of blocks took for it.
function Blocks {
    $worker = { Get-CimInstance Win32_Process -Filter "Name='models.exe'" | Where-Object CommandLine -match '--worker find_blocks' | ForEach-Object { (Get-Process -Id $_.ProcessId).CPU } }
    Start-Process explorer.exe C:\Windows
    Start-Sleep -Seconds 5
    $window = [Program]::FindWindow('CabinetWClass', [NullString]::Value)
    $before = & $worker
    Move-Pointer 700 450
    [void][Program]::PostMessage([Program]::FindWindow('ainitShot.main', [NullString]::Value), 0x8001, [IntPtr]1, [IntPtr]0x0202)
    Start-Sleep -Seconds 12
    Save-Screen "update-$Case-blocks"
    Press-Keys 0x1B; Start-Sleep -Milliseconds 500
    [void][Program]::PostMessage($window, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
    [math]::Round((& $worker) - $before, 1)
}
# Runs an installer and waits for it alone, not for the programs it starts, as Start-Process -Wait would.
function Install([string] $Setup, [string] $More = '') {
    $process = Start-Process $Setup "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART $More" -PassThru
    $null = $process.Handle
    $process.WaitForExit()
    $process.ExitCode
}
$failed = @{ count = 0 }
function Say([string] $What, [bool] $Right) {
    if (-not $Right) { $failed.count++ }
    "$(if ($Right) { 'ok  ' } else { 'FAIL' }) $What"
}
$program = "$env:LOCALAPPDATA\Programs\ainitShot"
$old = "$env:LOCALAPPDATA\ainitShot\models"
$models = "$env:LOCALAPPDATA\ainit\models"
$records = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall'
$log = "$models\logs\models.log"
$weights = 'model_q4.onnx_data'
function Received { (Get-NetAdapterStatistics | Measure-Object ReceivedBytes -Sum).Sum }

if ($Case -eq 'online') {
    # The network came back by hand on the host a moment ago: nothing here is asked to go on.
    $got, $clock = (Received), [Diagnostics.Stopwatch]::StartNew()
    while ($clock.Elapsed.TotalSeconds -lt 900 -and -not ((Get-Content $log) -match 'privacy-filter\S* is ready on the ')) { Start-Sleep -Seconds 1 }
    $came = (Received) - $got
    "after $([int]$clock.Elapsed.TotalSeconds) s:"
    Say 'the filter is loaded' ([bool]((Get-Content $log) -match 'privacy-filter\S* is ready on the '))
    # Some megabytes more are Windows' own.
    Say "only the rest of it came: $([int]($came / 1MB)) MB for $([int]($Missing / 1MB)) missing" ($came -lt $Missing + 60MB)
    (Get-Content $log) -match [regex]::Escape($weights) | Select-Object -Last 4
    Save-Screen 'update-online'
    "$($failed.count) failed"
    return
}
if (Get-Process ainitShot, models -ErrorAction SilentlyContinue) { 'ainitShot or ainit Models runs already: clean the machine first'; return }

# 0.2.11 as a person has it.
$code = Install C:\shot\setup-0.2.11.exe
Say "0.2.11 is installed ($code)" ($code -eq 0)
New-Item -ItemType Directory -Force (Split-Path $old), "$env:APPDATA\ainitShot" | Out-Null
$on = if ($Case -eq 'off') { 'false' } else { 'true' }
Set-Content -Encoding utf8 "$env:APPDATA\ainitShot\settings.toml" @"
language = "ru"
privacy_filter = $on
privacy_filter_on_graphics_card = false
blocks_model = $on
blocks_on_graphics_card = true
"@
if ($Case -ne 'off') {
    Copy-Item -Recurse C:\shot\old\models $old
    if ($Case -in 'begun', 'offline') {
        # The network broke off in the middle of the filter's weights.
        $whole = "$old\privacy-filter\$weights"
        Rename-Item $whole "$weights.part"
        $file = [IO.File]::Open("$whole.part", 'Open', 'Write')
        $file.SetLength($file.Length - $Missing)
        $file.Dispose()
    }
}
# The network goes and comes back by hand of the one who runs the check, on the host: Windows lets
# only an administrator turn an adapter off in here.
if ($Case -eq 'offline') { "network: $([bool](Test-Connection 1.1.1.1 -Count 1 -Quiet))" }

$got = Received
$clock = [Diagnostics.Stopwatch]::StartNew()
# As an installed version runs the installer of the next one.
$code = Install C:\shot\setup-new.exe '/UPDATE'
Say "the new version is installed over it in $([int]$clock.Elapsed.TotalSeconds) s ($code)" ($code -eq 0)
$record = Get-ItemProperty "$records\ainit-models_is1" -ErrorAction SilentlyContinue
Say "ainit Models $($record.DisplayVersion) is installed" ([bool]$record)
$listed = Get-ItemProperty 'HKCU:\Software\ainit\models\Programs\ainitShot' -ErrorAction SilentlyContinue
Say "ainitShot is in its list: $($listed.Name), $($listed.Uninstall)" ($listed.Uninstall -eq 'ainitShot_is1')
Say 'the new ainitShot runs' ([bool](Get-Process ainitShot -ErrorAction SilentlyContinue))

$loaded = if ($Case -eq 'off') { 0 } elseif ($Case -eq 'offline') { 1 } else { 2 }
while ($clock.Elapsed.TotalSeconds -lt 420) {
    Start-Sleep -Milliseconds 500
    if ($Case -eq 'off' -and $clock.Elapsed.TotalSeconds -gt 40) { break }
    if ($loaded -and @((Get-Content $log -ErrorAction SilentlyContinue) -match ' is ready on the ').Count -ge $loaded) { break }
}
"after $([int]$clock.Elapsed.TotalSeconds) s:"
$lines = @(Get-Content $log -ErrorAction SilentlyContinue)
$store = (Get-ChildItem -Recurse -File "$models\store", "$models\engines" -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum
if ($Case -eq 'off') {
    Say "nothing in the store: $([int]($store / 1MB)) MB" ($store -lt 1MB)
    Say 'no download began' (-not ($lines -match ' downloads from '))
} else {
    Say 'the old folder is gone' (-not (Test-Path $old))
    # 0.2.11 had no licences of the engines: ainit Models gets them, some kilobytes.
    $from = @($lines -match ' downloads from ' -notmatch '/(LICENSE|ThirdPartyNotices\.txt) downloads from ')
    $right = if ($Case -eq 'whole') { $from.Count -eq 0 } elseif ($Case -eq 'offline') { -not ($from -notmatch $weights) } else { $from.Count -ge 1 -and -not ($from -notmatch $weights) }
    Say "downloaded anew: $(if ($from) { ($from -replace '.* (\S+) downloads from .*', '$1' | Select-Object -Unique) -join ', ' } else { 'nothing' })" $right
    Say "in the store: $([int]($store / 1MB)) MB" ($store -gt 900MB)
    Say "loaded: $((@($lines -match ' is ready on the ') -replace '^\S+ \S+ ', '') -join '; ')" (@($lines -match ' is ready on the ').Count -ge $loaded)
}
"received over the network meanwhile: $([math]::Round(((Received) - $got) / 1MB, 1)) MB"
if ($loaded) { $took = Blocks; Say "the model of blocks is called: $took s of the processor" ($took -gt 0.5) }
$settings = Get-Content "$env:APPDATA\ainitShot\settings.toml"
Say 'the devices left the settings file' ($Case -eq 'off' -or -not ($settings -match 'on_graphics_card'))
Save-Screen "update-$Case"
"$($failed.count) failed"
