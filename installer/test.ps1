<#
.SYNOPSIS
Test install.ps1 with a real release, and remove the install with a zan
binary from this tree.

.DESCRIPTION
CI runs it on Windows:

    pwsh installer/test.ps1 -Version 0.0.2 -Zan target\debug\zan.exe

It installs with Windows PowerShell 5.1, again with pwsh, and again through
`iex` as the documented command does. Then it puts the zan of this tree in
place and runs `zan self uninstall`. It changes the Path of the user in the
registry and puts it back at the end, so it runs only when CI is set.
#>
param(
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$Zan
)

Set-StrictMode -Version 3
$ErrorActionPreference = "Stop"
if (-not $env:CI) { throw "test.ps1 changes the Path of the user. Run it only in CI." }

$installer = Join-Path $PSScriptRoot "install.ps1"
$prZan = (Resolve-Path -LiteralPath $Zan).Path
$bin = Join-Path $env:USERPROFILE ".local\bin"
$receipt = Join-Path $env:APPDATA "zan\data\receipt.json"
# This machine has no elan, so zan also makes elan.exe.
$proxies = @("zanx", "lean", "lake", "leanc", "leanmake", "leanchecker", "lean-beam", "lean-beam-mcp", "elan")
$work = Join-Path ([IO.Path]::GetTempPath()) "zan-test-$PID"
New-Item -ItemType Directory -Force -Path $work | Out-Null
foreach ($name in @("ZAN_HOME", "ZAN_INSTALL_DIR", "ZAN_NO_MODIFY_PATH", "ZAN_UNMANAGED_INSTALL", "ZAN_VERSION", "XDG_BIN_HOME")) {
    Remove-Item -LiteralPath "env:$name" -ErrorAction SilentlyContinue
}

function Step([string]$Text) { Write-Host "`n== $Text" }

function Fail([string]$Text) {
    if (Test-Path -LiteralPath $receipt) { Get-Content -LiteralPath $receipt | Write-Host }
    throw "FAIL: $Text"
}

function Get-RawPath {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment")
    try {
        if (-not ($key.GetValueNames() -contains "Path")) { return @{ Value = $null; Kind = $null } }
        return @{
            Value = [string]$key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            Kind = $key.GetValueKind("Path")
        }
    } finally {
        $key.Close()
    }
}

function Set-RawPath($Saved) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
    try {
        if ($null -eq $Saved.Value) { $key.DeleteValue("Path", $false) }
        else { $key.SetValue("Path", $Saved.Value, $Saved.Kind) }
    } finally {
        $key.Close()
    }
}

# Run a program. Its error output goes to the log and to the screen.
function Invoke-Logged([string]$Log, [string]$Program, [string[]]$Arguments) {
    $old = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & $Program @Arguments 2>&1 | ForEach-Object { "$_" } | Tee-Object -FilePath $Log | Write-Host
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $old
    }
    if ($code -ne 0) { Fail "$Program $($Arguments -join ' ') exits with $code" }
}

function Get-PathEdits {
    $json = [IO.File]::ReadAllText($receipt) | ConvertFrom-Json
    return @($json.path_edits | Where-Object { $null -ne $_ })
}

function Test-Install([string]$Dir, [int]$Edits) {
    $exe = Join-Path $Dir "zan.exe"
    if (-not (Test-Path -LiteralPath $exe)) { Fail "no $exe" }
    $got = (& $exe --version | Out-String).Trim()
    if ($got -ne "zan $Version" -and -not $got.StartsWith("zan $Version ")) { Fail "zan --version says: $got" }
    $hash = (Get-FileHash -LiteralPath $exe).Hash
    foreach ($name in $proxies) {
        $path = Join-Path $Dir "$name.exe"
        if (-not (Test-Path -LiteralPath $path)) { Fail "no $path" }
        if ((Get-FileHash -LiteralPath $path).Hash -ne $hash) { Fail "$path is not zan" }
    }
    if (-not (Test-Path -LiteralPath $receipt)) { Fail "no receipt" }
    $list = @(Get-PathEdits)
    if ($list.Count -ne $Edits) { Fail "the receipt has $($list.Count) path edits, not $Edits" }
}

# Put the zan of this tree in place of zan $Version, which has no
# `self uninstall`. This does what `zan self update` does.
function Set-PrZan([string]$Dir) {
    $exe = Join-Path $Dir "zan.exe"
    Remove-Item -LiteralPath $exe -Force
    Copy-Item -LiteralPath $prZan -Destination $exe
    foreach ($name in $proxies) {
        $path = Join-Path $Dir "$name.exe"
        if (-not (Test-Path -LiteralPath $path)) { continue }
        Remove-Item -LiteralPath $path -Force
        New-Item -ItemType HardLink -Path $path -Target $exe | Out-Null
    }
}

# zan.exe runs while it removes itself, so a cmd process deletes it a moment
# later. Wait for that.
function Test-Removed([string]$Dir) {
    for ($i = 0; $i -lt 20; $i++) {
        $left = @(Get-ChildItem -LiteralPath $Dir -Force -ErrorAction SilentlyContinue)
        if ($left.Count -eq 0) { return }
        Start-Sleep -Milliseconds 500
    }
    Fail "files are left in $($Dir): $($left.Name -join ', ')"
}

$original = Get-RawPath
try {
    # An entry with a variable must stay as it is, and so must the kind of
    # the value.
    $userEntry = "%USERPROFILE%\zan-ci-test"
    $start = (@([string]$original.Value -split ';' | Where-Object { $_ }) + @($userEntry)) -join ';'
    Set-RawPath @{ Value = $start; Kind = [Microsoft.Win32.RegistryValueKind]::ExpandString }
    Write-Host "The user Path before the test: $start"

    Step "Install zan $Version with Windows PowerShell $((& powershell -NoProfile -Command '$PSVersionTable.PSVersion.ToString()'))"
    Invoke-Logged (Join-Path $work "1.log") "powershell" @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $installer, "-Version", $Version)
    Test-Install $bin 1
    $now = Get-RawPath
    if ($now.Value -ne "$start;$bin") { Fail "the user Path is $($now.Value)" }
    if ($now.Kind -ne [Microsoft.Win32.RegistryValueKind]::ExpandString) { Fail "the user Path is $($now.Kind)" }

    Step "Install again with pwsh $($PSVersionTable.PSVersion), with $bin on Path"
    $savedPath = $env:Path
    $env:Path = "$bin;$env:Path"
    try {
        Invoke-Logged (Join-Path $work "2.log") "pwsh" @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $installer, "-Version", $Version)
    } finally {
        $env:Path = $savedPath
    }
    Test-Install $bin 1
    if ((Get-RawPath).Value -ne "$start;$bin") { Fail "the user Path is $((Get-RawPath).Value)" }

    Step "Install again through iex"
    $command = "`$env:ZAN_VERSION = '$Version'; Get-Content -Raw -LiteralPath '$installer' | iex; exit `$LASTEXITCODE"
    $log = Join-Path $work "3.log"
    Invoke-Logged $log "powershell" @("-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", $command)
    if (-not (Select-String -LiteralPath $log -SimpleMatch "Open a new terminal" -Quiet)) { Fail "install.ps1 does not say to open a new terminal" }
    Test-Install $bin 1
    if ((Get-RawPath).Value -ne "$start;$bin") { Fail "the user Path is $((Get-RawPath).Value)" }

    Step "zan self uninstall"
    Set-PrZan $bin
    Invoke-Logged (Join-Path $work "4.log") (Join-Path $bin "zan.exe") @("self", "uninstall")
    Test-Removed $bin
    if (Test-Path -LiteralPath $receipt) { Fail "the receipt is still there" }
    $now = Get-RawPath
    if ($now.Value -ne $start) { Fail "the user Path is $($now.Value), not $start" }
    if ($now.Kind -ne [Microsoft.Win32.RegistryValueKind]::ExpandString) { Fail "the user Path is $($now.Kind)" }

    Step "An entry of the user stays after zan self uninstall"
    # $userEntry names this directory, so install.ps1 adds nothing, and the
    # receipt does not claim the entry.
    $own = Join-Path $env:USERPROFILE "zan-ci-test"
    Invoke-Logged (Join-Path $work "5.log") "pwsh" @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $installer, "-Version", $Version, "-InstallDir", $own)
    Test-Install $own 0
    if ((Get-RawPath).Value -ne $start) { Fail "the user Path is $((Get-RawPath).Value)" }
    Set-PrZan $own
    Invoke-Logged (Join-Path $work "6.log") (Join-Path $own "zan.exe") @("self", "uninstall")
    Test-Removed $own
    $now = Get-RawPath
    if ($now.Value -ne $start) { Fail "the user Path is $($now.Value), not $start" }

    Step "Install next to an elan"
    # With the home of elan, and with an elan.exe in another directory on
    # Path, zan makes no elan.exe and does not change the one that is there.
    $elanHome = Join-Path $work "elan-home"
    $savedPath = $env:Path
    $savedElan = $env:ELAN_HOME
    try {
        $env:ELAN_HOME = $elanHome
        foreach ($elanDir in @((Join-Path $elanHome "bin"), (Join-Path $work "other"))) {
            New-Item -ItemType Directory -Force -Path $elanDir | Out-Null
            $elan = Join-Path $elanDir "elan.exe"
            [IO.File]::WriteAllText($elan, "not zan")
            $env:Path = "$elanDir;$savedPath"
            $log = Join-Path $work "7.log"
            Invoke-Logged $log "powershell" @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $installer, "-Version", $Version, "-NoModifyPath")
            if (-not (Select-String -LiteralPath $log -SimpleMatch "VS Code keeps using elan." -Quiet)) { Fail "install.ps1 does not say that VS Code uses elan" }
            if (-not (Test-Path -LiteralPath (Join-Path $bin "lean.exe"))) { Fail "no lean.exe" }
            if (Test-Path -LiteralPath (Join-Path $bin "elan.exe")) { Fail "install.ps1 made elan.exe next to $elan" }
            $listed = ([IO.File]::ReadAllText($receipt) | ConvertFrom-Json).proxies
            if ($listed -contains "elan") { Fail "the receipt lists elan" }
            Set-PrZan $bin
            Invoke-Logged (Join-Path $work "8.log") (Join-Path $bin "zan.exe") @("self", "uninstall")
            Test-Removed $bin
            if ([IO.File]::ReadAllText($elan) -ne "not zan") { Fail "zan changed $elan" }
            Remove-Item -LiteralPath $elanDir -Recurse -Force
        }
    } finally {
        $env:Path = $savedPath
        $env:ELAN_HOME = $savedElan
    }

    Write-Host "`nAll installer checks passed."
} finally {
    Set-RawPath $original
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
