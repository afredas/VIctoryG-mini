# Measures what DLSS 5 Neural Rendering (the OptiScaler DLSS5 mod, F1 NEURAL RENDERING) costs at one
# spot of the game, without restarting it. Started by play.ps1 -MeasureNeural in a minimised window.
#
# It waits for the game. Press F8 in the game (no menu open, character and camera still): every 36 s it
# switches DLSS 5 to the next setting through OptiScaler's live-settings file, dlssnr-set.txt beside
# OptiScaler. OptiScaler applies that file within a second and deletes it; see "LIVE SETTINGS" in the
# release's readme. The time of each switch goes to <OutDir>\neural-<date>.csv.
# The five settings run in the order A B C D E E D C B A, so a drift in the scene favours none of them:
# about 6 minutes. One beep at the start, a short one at each switch, two at the end; F8 again cancels.
# At the end the default comes back (the model on its own compute queue, every third frame).
# Then: python compare-neural-rendering.py (frame rate and card waits per setting, from the game's log).
#
# Why: with the model run every frame on the title's own queue, the layer's submitting thread waits for
# it whenever the title reads memory the card writes in the middle of a frame (the log's "title memory
# read"). On an RTX 5070 Ti with DLAA at 2560x1440 that cost 10-25 % of the rendered frame rate in
# light scenes, where the card is close to its limit, and nothing in heavy ones, where the CPU is.
param(
    [string]$OptiScalerDir = '',
    [string]$OutDir = '',
    [int]$Seconds = 36,
    [int]$Settle = 8
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path (Split-Path (Split-Path $PSScriptRoot -Parent) -Parent) -Parent
if (-not $OptiScalerDir) { $OptiScalerDir = Join-Path $repo 'optiscaler-dlss5' }
if (-not $OutDir) { $OutDir = Join-Path $repo 'neural-measurements' }
if (-not (Test-Path -LiteralPath (Join-Path $OptiScalerDir 'OptiScaler.ini'))) { throw "No OptiScaler.ini in $OptiScalerDir (setup-neural-rendering.ps1 makes it)." }
$set = Join-Path $OptiScalerDir 'dlssnr-set.txt'
$tmp = Join-Path $OptiScalerDir 'dlssnr-set.tmp'
New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
$host.UI.RawUI.WindowTitle = 'Measure DLSS 5 (F8 in the game)'
Add-Type -Namespace MeasureNeural -Name Keys -MemberDefinition '[DllImport("user32.dll")] public static extern short GetAsyncKeyState(int vKey);'
function Test-F8 { ([MeasureNeural.Keys]::GetAsyncKeyState(0x77) -band 0x8001) -ne 0 }   # F8: free in the layer and in OptiScaler
function Get-Game { Get-Process victory -ErrorAction SilentlyContinue }

# Each setting names every key that differs between them, so none inherits from the one before.
$settings = @(
    @{ name = 'off';            keys = @('Compare=2') },
    @{ name = 'every-frame';    keys = @('Compare=0', 'PreSr=1', 'PreSrReduced=0', 'CacheAsync=0', 'CacheInterval=1') },
    @{ name = 'every-2nd';      keys = @('Compare=0', 'PreSr=1', 'PreSrReduced=0', 'CacheAsync=0', 'CacheInterval=2') },
    @{ name = 'every-2nd-80pct'; keys = @('Compare=0', 'PreSr=1', 'PreSrReduced=1', 'CacheAsync=0', 'CacheInterval=2') },
    @{ name = 'async-every-3rd'; keys = @('Compare=0', 'PreSr=0', 'PreSrReduced=0', 'JbuUpsample=1', 'CacheAsync=1', 'CacheInterval=3') }
)
# setup-neural-rendering.ps1's default.
$default = @('Compare=0', 'PreSr=0', 'PreSrReduced=0', 'JbuUpsample=1', 'CacheAsync=1', 'CacheInterval=3')
$order = @($settings) + @($settings[($settings.Count - 1)..0])

# Writes the whole file at once (OptiScaler never reads half of one) and checks that it was taken
# (OptiScaler deletes it once applied).
function Set-Neural([string[]]$keys) {
    [IO.File]::WriteAllText($tmp, (($keys -join "`r`n") + "`r`n"), (New-Object System.Text.UTF8Encoding($false)))
    Move-Item -LiteralPath $tmp -Destination $set -Force
    $until = (Get-Date).AddSeconds(4)
    while ((Test-Path -LiteralPath $set) -and (Get-Date) -lt $until) { Start-Sleep -Milliseconds 100 }
    return -not (Test-Path -LiteralPath $set)
}
function Wait-Seconds([double]$s) {
    $end = (Get-Date).AddSeconds($s)
    while ((Get-Date) -lt $end) {
        if (Test-F8) { return 'cancelled' }
        if (-not (Get-Game)) { return 'closed' }
        Start-Sleep -Milliseconds 50
    }
    return 'ok'
}

Write-Host 'Waiting for the game (with F1 NEURAL RENDERING on)...'
$deadline = (Get-Date).AddMinutes(15)
while ($true) {
    while (-not (Get-Game)) {
        if ((Get-Date) -gt $deadline) { Write-Host 'The game did not start: leaving.'; exit 1 }
        Start-Sleep -Seconds 1
    }
    Write-Host 'Game running. Get into the world, stand still (no menu, camera still) and press F8.'
    [void](Test-F8)
    while ((Get-Game) -and -not (Test-F8)) { Start-Sleep -Milliseconds 50 }
    if (Get-Game) { break }
    # Closed before F8 (the warm-up start, or the known start failure): wait for the next start.
    Write-Host 'The game closed before F8; waiting for it to start again...'
    $deadline = (Get-Date).AddMinutes(5)
}

$csv = Join-Path $OutDir ('neural-' + (Get-Date -Format 'yyyyMMdd-HHmmss') + '.csv')
Set-Content -LiteralPath $csv -Encoding ascii -Value 'setting,keys,start_utc,measured_from_utc,end_utc,taken'
[console]::Beep(880, 300)
Start-Sleep -Milliseconds 400   # let go of F8 before watching for a cancel
[void](Test-F8)
$result = 'ok'
$i = 0
foreach ($s in $order) {
    $i++
    $start = [DateTime]::UtcNow
    $taken = Set-Neural $s.keys
    if (-not $taken) {
        Write-Host 'OptiScaler did not take dlssnr-set.txt (is NEURAL RENDERING on in this start?). Stopping.'
        Remove-Item -LiteralPath $set -ErrorAction SilentlyContinue
        $result = 'not-taken'; break
    }
    Write-Host ("[{0}/{1}] {2}: {3}" -f $i, $order.Count, $s.name, ($s.keys -join ' '))
    if ($i -gt 1) { [console]::Beep(660, 120) }
    $r = Wait-Seconds $Settle
    $from = [DateTime]::UtcNow
    if ($r -eq 'ok') { $r = Wait-Seconds ($Seconds - $Settle) }
    $end = [DateTime]::UtcNow
    Add-Content -LiteralPath $csv -Encoding ascii -Value ('{0},{1},{2},{3},{4},{5}' -f $s.name, ($s.keys -join ';'), $start.ToString('o'), $from.ToString('o'), $end.ToString('o'), $taken)
    if ($r -ne 'ok') { $result = $r; break }
}
if (Get-Game) { [void](Set-Neural $default) }
Write-Host "Done ($result). Marks in $csv"
Write-Host 'The default is back. To compare: python compare-neural-rendering.py'
[console]::Beep(880, 200); Start-Sleep -Milliseconds 150; [console]::Beep(880, 200)
Start-Sleep -Seconds 5
