# Checks that ainitShot takes ainit Models away with itself when it is the last of ainit's programs, and
# leaves it otherwise (models/docs/transition.md, 7.2: П9), on the test machine's desktop after
# tools\vm\check-update.ps1 has installed both:
#
#   pwsh <taskbar>\tools\vm\vm.ps1 desktop -Machine taskbar-test-2 -Command "$(Get-Content -Raw <taskbar>\tools\vm\input.ps1); & { $(Get-Content -Raw tools\vm\check-uninstall.ps1) } -Case silent"
#
#   silent   without a word: ainit Models goes too, and the models with it
#   asked    a person uninstalls it: its questions are pictured and answered, "Yes" for the models and
#            "Yes" for the settings; with -Keep "No" for the models, which then stay
#   another  another program of the list stays: ainit Models and the models stay for it
param([ValidateSet('silent', 'asked', 'another')] [string] $Case = 'silent', [switch] $Keep)
$ErrorActionPreference = 'Continue'
Add-Type @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class Asked {
    public delegate bool Each(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(Each each, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr p, Each each, IntPtr l);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] static extern IntPtr GetDlgItem(IntPtr h, int id);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    // The question on the screen, its text, or nothing.
    public static IntPtr Window;
    public static string Question() {
        Window = IntPtr.Zero;
        string text = null;
        EnumWindows((h, l) => {
            var name = new StringBuilder(64); GetClassName(h, name, 64);
            if (name.ToString() != "#32770" || !IsWindowVisible(h)) return true;
            var said = new StringBuilder();
            EnumChildWindows(h, (c, m) => {
                var t = new StringBuilder(1024); GetWindowText(c, t, 1024);
                if (t.Length > 20) said.Append(t);
                return true;
            }, IntPtr.Zero);
            if (said.Length == 0) return true;
            Window = h; text = said.ToString();
            return false;
        }, IntPtr.Zero);
        return text;
    }
    // Presses "Yes", 6, or "No", 7.
    public static void Answer(bool yes) { PostMessage(GetDlgItem(Window, yes ? 6 : 7), 0x00F5, IntPtr.Zero, IntPtr.Zero); }
}
'@
$failed = @{ count = 0 }
function Say([string] $What, [bool] $Right) {
    if (-not $Right) { $failed.count++ }
    "$(if ($Right) { 'ok  ' } else { 'FAIL' }) $What"
}
$program = "$env:LOCALAPPDATA\Programs\ainitShot"
$records = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall'
$list = 'HKCU:\Software\ainit\models\Programs'
$models = "$env:LOCALAPPDATA\ainit\models"
Say 'ainitShot and ainit Models are installed' ((Test-Path "$records\ainitShot_is1") -and (Test-Path "$records\ainit-models_is1"))
if ($Case -eq 'another') {
    # Another program of ainit's, as its installer writes it: its record in Windows and in the list.
    New-Item -Force "$records\ainitOther_is1" | Out-Null
    Set-ItemProperty "$records\ainitOther_is1" DisplayName 'Another program of ainit'
    New-Item -Force "$list\ainitOther" | Out-Null
    Set-ItemProperty "$list\ainitOther" Uninstall 'ainitOther_is1'
    Set-ItemProperty "$list\ainitOther" Name 'Another program'
}
$uninstaller = (Get-ChildItem "$program\unins*.exe" | Select-Object -First 1).FullName
$clock = [Diagnostics.Stopwatch]::StartNew()
if ($Case -eq 'asked') {
    Start-Process $uninstaller '/SILENT'
    $n = 0
    while ($clock.Elapsed.TotalSeconds -lt 120 -and (Test-Path "$records\ainitShot_is1") -or (Get-Process _iu14D2N, _unins* -ErrorAction SilentlyContinue)) {
        $question = [Asked]::Question()
        if ($question) {
            $n++
            Start-Sleep -Milliseconds 500
            Save-Screen "uninstall-$n"
            $yes = -not ($Keep -and $question -match 'модел')
            "asked: $($question -replace '\s+', ' ') -> $(if ($yes) { 'yes' } else { 'no' })"
            [Asked]::Answer($yes)
            Start-Sleep -Seconds 1
        }
        Start-Sleep -Milliseconds 300
    }
} else {
    $done = Start-Process $uninstaller '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' -PassThru -Wait
    "the uninstaller ended with $($done.ExitCode)"
}
# The uninstallers go on from copies of themselves.
while ($clock.Elapsed.TotalSeconds -lt 180 -and (Get-Process _iu14D2N, _unins* -ErrorAction SilentlyContinue)) { Start-Sleep -Milliseconds 300 }
Start-Sleep -Seconds 2
"after $([int]$clock.Elapsed.TotalSeconds) s:"
Say 'ainitShot is gone' (-not (Test-Path "$records\ainitShot_is1") -and -not (Test-Path "$program\ainitShot.exe"))
Say 'ainitShot is out of the list' (-not (Test-Path "$list\ainitShot"))
$store = (Get-ChildItem -Recurse -File $models -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum
if ($Case -eq 'another') {
    Say 'ainit Models stays' (Test-Path "$records\ainit-models_is1")
    Say "the other program is in the list" (Test-Path "$list\ainitOther")
    "the models: $([int]($store / 1MB)) MB"
    Remove-Item -Recurse -Force "$records\ainitOther_is1", "$list\ainitOther"
} else {
    Say 'ainit Models is gone' (-not (Test-Path "$records\ainit-models_is1") -and -not (Test-Path "$env:LOCALAPPDATA\Programs\ainit Models\models.exe"))
    if ($Keep) { Say "the models stay: $([int]($store / 1MB)) MB" ($store -gt 0) } else { Say "the models are gone: $([int]($store / 1MB)) MB left" ($store -lt 1MB) }
    Say 'nothing runs' (-not (Get-Process ainitShot, models -ErrorAction SilentlyContinue))
}
"its settings: $(Test-Path "$env:APPDATA\ainitShot"), its data: $(Test-Path "$env:LOCALAPPDATA\ainitShot")"
"$($failed.count) failed"
