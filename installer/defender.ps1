<#
.SYNOPSIS
Make a first Mathlib project with the real-time protection of Defender on.

.DESCRIPTION
The image of the Windows runners of GitHub has the real-time protection off
and excludes C:\ and D:\. This script turns the protection on, and works on a
new NTFS volume that no exclusion covers. Then it runs `zan new --mathlib`
and builds one file that imports a module of Mathlib. `zan build` stops if
Lake would compile a module of Mathlib.

The script turns on the real-time protection and changes nothing else in
Defender. It adds no exclusion. It runs only on a runner of GitHub, which is
deleted after the job.
#>
param([Parameter(Mandatory)][string]$Zan)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'This script runs only on a runner of GitHub'
}
$Zan = (Resolve-Path $Zan).Path

# The volume.
$image = Join-Path $env:RUNNER_TEMP 'defender.vhdx'
Set-Content "$image.txt" -Encoding ascii -Value @(
    "create vdisk file=`"$image`" maximum=40960 type=expandable"
    'attach vdisk'
)
diskpart /s "$image.txt"
$disk = Get-DiskImage -ImagePath $image | Get-Disk
$disk | Initialize-Disk -PartitionStyle GPT
$volume = $disk | New-Partition -UseMaximumSize -AssignDriveLetter |
    Format-Volume -FileSystem NTFS -Force
$drive = "$($volume.DriveLetter):\"

# The protection.
function Get-Protection {
    try { (Get-MpComputerStatus).RealTimeProtectionEnabled } catch { $false }
}
"Real-time protection at the start: $(Get-Protection)." | Out-Host
foreach ($try in 1..60) {
    if (Get-Protection) { break }
    Set-MpPreference -DisableRealtimeMonitoring $false -ErrorAction SilentlyContinue
    Start-Sleep 2
}
if (-not (Get-Protection)) { throw 'The real-time protection of Defender does not start' }
$covered = (Get-MpPreference).ExclusionPath | Where-Object { $_ -and $_.StartsWith($drive) }
if ($covered) { throw "Defender excludes $covered" }

foreach ($name in 'ZAN_CACHE_DIR', 'ZAN_CONFIG_DIR', 'ELAN_HOME', 'TMP', 'TEMP') {
    $dir = Join-Path $drive $name.ToLowerInvariant()
    New-Item -ItemType Directory $dir | Out-Null
    Set-Item "env:$name" $dir
}
Set-Location $drive

# The project.
$new = Measure-Command { & $Zan new first --mathlib | Out-Host }
Set-Location first
Add-Content First/Basic.lean -Encoding utf8NoBOM -Value @(
    ''
    'theorem two_is_prime : Nat.Prime 2 := Nat.prime_two'
)
$text = Get-Content First/Basic.lean -Raw
Set-Content First/Basic.lean -Encoding utf8NoBOM -NoNewline -Value "import Mathlib.Data.Nat.Prime.Basic`n`n$text"
$build = Measure-Command { & $Zan build | Out-Host }
if (-not (Test-Path .lake/build/lib/lean/First/Basic.olean)) { throw 'Lake did not build First.Basic' }

$on = Get-Protection
$rows = @(
    '| Step | Time |'
    '|---|---|'
    "| ``zan new --mathlib``, empty store | $([int]$new.TotalSeconds) s |"
    "| ``zan build`` of one file | $([int]$build.TotalSeconds) s |"
    ''
    "Real-time protection at the end: $on. Processor: $((Get-CimInstance Win32_Processor).Name)."
)
$rows | Out-Host
$rows | Add-Content $env:GITHUB_STEP_SUMMARY
if (-not $on) { throw 'The real-time protection of Defender went off during the test' }
