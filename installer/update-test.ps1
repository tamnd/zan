<#
.SYNOPSIS
Test `zan self update` from one release to a newer one on Windows.

.DESCRIPTION
The release workflow runs it after it publishes a release:

    pwsh installer/update-test.ps1 -From 0.0.3 -To 0.0.4
    pwsh installer/update-test.ps1 -From 0.0.4-rc.1 -To 0.0.4 -Pin

It installs -From with the install.ps1 of that release, and then the zan of
-From updates itself. Without -Pin, zan looks for the newest release, and
that must be -To. With -Pin, zan gets `--version <To>`. It changes the Path
of the user in the registry and puts it back at the end, so it runs only
when CI is set.
#>
param(
    [Parameter(Mandatory = $true)][string]$From,
    [Parameter(Mandatory = $true)][string]$To,
    [switch]$Pin
)

Set-StrictMode -Version 3
$ErrorActionPreference = "Stop"
if (-not $env:CI) { throw "update-test.ps1 changes the Path of the user. Run it only in CI." }

$base = if ($env:ZAN_INSTALLER_DOWNLOAD_URL) { $env:ZAN_INSTALLER_DOWNLOAD_URL } else { "https://github.com/tamnd/zan/releases/download" }
$bin = Join-Path $env:USERPROFILE ".local\bin"
$exe = Join-Path $bin "zan.exe"
$receipt = Join-Path $env:APPDATA "zan\data\receipt.json"
$proxies = @("zanx", "lean", "lake", "leanc", "leanmake", "leanchecker", "lean-beam", "lean-beam-mcp")
$work = Join-Path ([IO.Path]::GetTempPath()) "zan-update-test-$PID"
New-Item -ItemType Directory -Force -Path $work | Out-Null
foreach ($name in @("ZAN_HOME", "ZAN_INSTALL_DIR", "ZAN_NO_MODIFY_PATH", "ZAN_UNMANAGED_INSTALL", "ZAN_VERSION", "XDG_BIN_HOME")) {
    Remove-Item -LiteralPath "env:$name" -ErrorAction SilentlyContinue
}

function Step([string]$Text) { Write-Host "`n== $Text" }

function Fail([string]$Text) {
    if (Test-Path -LiteralPath $receipt) { Get-Content -LiteralPath $receipt | Write-Host }
    throw "FAIL: $Text"
}

# Run a program. Its output goes to the log and to the screen.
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

function Test-Said([string]$Log, [string]$Text) {
    if (-not (Select-String -LiteralPath $Log -SimpleMatch $Text -Quiet)) { Fail "zan does not say: $Text" }
}

function Test-Version([string]$Version) {
    $got = (& $exe --version | Out-String).Trim()
    if ($got -ne "zan $Version" -and -not $got.StartsWith("zan $Version ")) { Fail "zan --version says: $got, not zan $Version" }
    $hash = (Get-FileHash -LiteralPath $exe).Hash
    foreach ($name in $proxies) {
        $path = Join-Path $bin "$name.exe"
        if (-not (Test-Path -LiteralPath $path)) { Fail "no $path" }
        if ((Get-FileHash -LiteralPath $path).Hash -ne $hash) { Fail "$path is not zan $Version" }
    }
    $json = [IO.File]::ReadAllText($receipt) | ConvertFrom-Json
    if ($json.version -ne $Version) { Fail "the receipt says version $($json.version), not $Version" }
}

# zan.exe runs while it removes itself, so a cmd process deletes it a moment
# later. Wait for that.
function Test-Removed {
    $names = @("zan.exe") + ($proxies | ForEach-Object { "$_.exe" })
    for ($i = 0; $i -lt 20; $i++) {
        $left = @(Get-ChildItem -LiteralPath $bin -Force -ErrorAction SilentlyContinue |
            Where-Object { $names -contains $_.Name -or $_.Name -like "zan.exe.old-*" })
        if ($left.Count -eq 0) { return }
        Start-Sleep -Milliseconds 500
    }
    Fail "files are left in $($bin): $($left.Name -join ', ')"
}

$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment")
try {
    $hadPath = $key.GetValueNames() -contains "Path"
    if ($hadPath) {
        $savedPath = [string]$key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $savedKind = $key.GetValueKind("Path")
    }
} finally {
    $key.Close()
}

try {
    Step "Install zan $From with the install.ps1 of zan $From"
    $installer = Join-Path $work "install.ps1"
    Invoke-WebRequest -UseBasicParsing -Uri "$base/v$From/install.ps1" -OutFile $installer
    Invoke-Logged (Join-Path $work "install.log") "pwsh" @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $installer, "-Version", $From)
    Test-Version $From

    # install.ps1 of zan 0.0.10 and older makes no elan.exe. Add it as a
    # newer install.ps1 does, so that the update must link it again.
    $elan = Join-Path $bin "elan.exe"
    if (-not (Test-Path -LiteralPath $elan)) {
        New-Item -ItemType HardLink -Path $elan -Target $exe | Out-Null
        $json = [IO.File]::ReadAllText($receipt) | ConvertFrom-Json
        $json.proxies = @($json.proxies) + @("elan")
        [IO.File]::WriteAllText($receipt, (ConvertTo-Json -InputObject $json -Depth 5), (New-Object Text.UTF8Encoding $false))
    }
    $proxies += "elan"
    Test-Version $From

    $pinned = @()
    if ($Pin) { $pinned = @("--version", $To) }

    Step "zan self update --dry-run $pinned"
    $log = Join-Path $work "dry-run.log"
    Invoke-Logged $log $exe (@("self", "update", "--dry-run") + $pinned)
    Test-Said $log "Would update zan from $From to $To"
    Test-Version $From

    Step "zan self update $pinned"
    $log = Join-Path $work "update.log"
    Invoke-Logged $log $exe (@("self", "update") + $pinned)
    Test-Said $log "Updated zan from $From to $To"
    Test-Version $To

    Step "zan self update again"
    $log = Join-Path $work "again.log"
    Invoke-Logged $log $exe (@("self", "update") + $pinned)
    Test-Said $log "zan $To is up to date"
    Test-Version $To
    $old = @(Get-ChildItem -LiteralPath $bin -Force -Filter "*.old-*")
    if ($old.Count -ne 0) { Fail "the update left $($old.Name -join ', ')" }

    Step "zan self uninstall with zan $To"
    Invoke-Logged (Join-Path $work "uninstall.log") $exe @("self", "uninstall")
    Test-Removed
    if (Test-Path -LiteralPath $receipt) { Fail "the receipt is still there" }

    Write-Host "`nzan $From updated itself to $To."
} finally {
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
    try {
        if ($hadPath) { $key.SetValue("Path", $savedPath, $savedKind) }
        else { $key.DeleteValue("Path", $false) }
    } finally {
        $key.Close()
    }
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
