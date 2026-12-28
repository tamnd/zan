<#
.SYNOPSIS
Install zan, the Lean toolchain and package manager, on Windows.

.DESCRIPTION
Run it like this:

    powershell -ExecutionPolicy ByPass -c "irm https://zan.tamnd.com/install.ps1 | iex"

The installer downloads zan.exe from the GitHub release, checks its SHA-256,
puts it in %USERPROFILE%\.local\bin with the proxies (lean.exe, lake.exe and
the others) as hard links, writes an install receipt and adds the directory
to the Path of the user. `zan self update` and `zan self uninstall` read the
receipt.

Environment variables:
  ZAN_INSTALL_DIR             The install directory
  ZAN_NO_MODIFY_PATH=1        Do not change the Path of the user
  ZAN_UNMANAGED_INSTALL=<DIR> Install only the binary in DIR, with no receipt
                              and no Path change, for CI and containers
  ZAN_INSTALLER_DOWNLOAD_URL  A mirror with one directory for each release tag
  ZAN_HOME                    The data directory of zan, for the receipt
  ZAN_VERSION                 The version to install

.PARAMETER Version
Install this version, for example 0.1.0.

.PARAMETER InstallDir
Install in this directory.

.PARAMETER NoModifyPath
Do not change the Path of the user.

.PARAMETER NoProxies
Do not make the lean, lake and other proxies.

.PARAMETER AsElan
Also put zan at the names of elan, so that VS Code uses zan.
`zan elan restore` undoes it.

.PARAMETER Yes
Do not ask. Put zan before elan on the Path.

.PARAMETER Quiet
Show only warnings and errors.
#>
param(
    [string]$Version = $env:ZAN_VERSION,
    [string]$InstallDir = "",
    [switch]$NoModifyPath,
    [switch]$NoProxies,
    [switch]$AsElan,
    [switch]$Yes,
    [switch]$Quiet
)

Set-StrictMode -Version 3
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

# The release workflow writes the version and the checksums of the release
# into the two lines that end with "zan-stamp".
$ZanStampedVersion = "" # zan-stamp: version
$ZanStampedChecksums = "" # zan-stamp: checksums

$DefaultDownloadUrl = "https://github.com/tamnd/zan/releases/download"
# A copy of the newest release, for the days on which GitHub does not answer.
$DefaultMirrorUrl = "https://releases.zan.tamnd.com"
$DefaultReleasesUrl = "https://api.github.com/repos/tamnd/zan/releases"
$Proxies = @("zanx", "lean", "lake", "leanc", "leanmake", "leanchecker", "lean-beam", "lean-beam-mcp")
# zan also makes elan.exe, for VS Code, on a machine that has no elan.

function Say([string]$Text) {
    if (-not $Quiet) { [Console]::Error.WriteLine($Text) }
}

function Warn([string]$Text) {
    [Console]::Error.WriteLine("warning: $Text")
}

# Stop the install. The script does not call `exit`, because `irm | iex`
# runs it in the shell of the user, and `exit` would close that shell.
function Die([string]$Text) {
    throw [InvalidOperationException]::new($Text)
}

function Get-File([string]$Url, [string]$Path) {
    Invoke-WebRequest -Uri $Url -OutFile $Path -UseBasicParsing
}

function Get-LatestVersion {
    $url = if ($env:ZAN_RELEASES_URL) { $env:ZAN_RELEASES_URL } else { $DefaultReleasesUrl }
    try {
        $releases = Invoke-RestMethod -Uri "$($url)?per_page=100" -UseBasicParsing
    } catch {
        Die "cannot get the list of zan releases: $_. Use -Version to pick a version"
    }
    $best = $null
    foreach ($release in $releases) {
        if ($release.draft) { continue }
        if ($release.tag_name -notmatch '^v(\d+\.\d+\.\d+)$') { continue }
        $candidate = [version]$Matches[1]
        if ($null -eq $best -or $candidate -gt $best) { $best = $candidate }
    }
    if ($null -eq $best) { Die "the list of zan releases has no release" }
    return $best.ToString()
}

function Get-Sha256([string]$Path) {
    return (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
}

function Test-Inside([string]$Path, [string]$Dir) {
    $p = [IO.Path]::GetFullPath($Path).TrimEnd('\') + '\'
    $d = [IO.Path]::GetFullPath($Dir).TrimEnd('\') + '\'
    return $p.StartsWith($d, [StringComparison]::OrdinalIgnoreCase)
}

# Move $From to $To. Windows does not replace a running executable, but it
# renames one, so the old file moves aside first.
function Move-Over([string]$From, [string]$To) {
    if (Test-Path -LiteralPath $To) {
        $aside = "$To.old-$PID"
        Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue
        Move-Item -LiteralPath $To -Destination $aside -Force
        Move-Item -LiteralPath $From -Destination $To -Force
        Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue
    } else {
        Move-Item -LiteralPath $From -Destination $To -Force
    }
}

# Tell if two Path entries name the same directory. An entry can have %VAR%
# parts and a \ at the end.
function Test-SameDir([string]$Left, [string]$Right) {
    $l = [Environment]::ExpandEnvironmentVariables($Left).TrimEnd('\')
    $r = [Environment]::ExpandEnvironmentVariables($Right).TrimEnd('\')
    return $l -ieq $r
}

# Open the environment of the user in the registry. The Path is read and
# written there, and not with [Environment]::GetEnvironmentVariable, because
# that expands an entry such as %USERPROFILE%\bin and would write it back
# expanded.
function Open-UserEnvironment {
    return [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
}

function Get-UserPath($Key) {
    $raw = $Key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    if ($null -eq $raw) { return "" }
    return [string]$raw
}

# Write the user Path. The value keeps its kind, which is REG_EXPAND_SZ
# when it has %VAR% entries.
function Set-UserPath($Key, [string]$Value) {
    $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
    if ($Key.GetValueNames() -contains "Path") {
        $old = $Key.GetValueKind("Path")
        if ($old -eq [Microsoft.Win32.RegistryValueKind]::String) { $kind = $old }
    }
    $Key.SetValue("Path", $Value, $kind)
    # .NET tells the other programs, such as Explorer, that the environment
    # changed when it sets a variable. Removing a variable that does not
    # exist changes nothing else.
    [Environment]::SetEnvironmentVariable("ZAN_INSTALL_UNUSED", $null, "User")
}

# Tell if a file is a zan binary: a copy of the installed zan.exe, or a zan
# of another version. Each zan binary since 0.0.3 has these bytes.
function Test-ZanBinary([string]$Path, [string]$OldHash) {
    if ($OldHash -and (Get-Sha256 $Path) -eq $OldHash) { return $true }
    $text = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes($Path))
    return $text.Contains("zan-proxy-marker 5c1e")
}

# Find the directory of an elan on this machine: the home of elan, or a
# directory that has an elan.exe that is not zan. zan can write settings.toml
# in the home of elan, so a home with only that file is no elan.
function Find-Elan([string]$ElanHome, [string]$InstallDir, [string]$OldHash) {
    foreach ($name in @("bin", "toolchains")) {
        if (Test-Path -LiteralPath (Join-Path $ElanHome $name) -PathType Container) { return $ElanHome }
    }
    foreach ($dir in @($InstallDir) + @($env:Path -split ';' | Where-Object { $_ })) {
        $dir = [Environment]::ExpandEnvironmentVariables($dir).Trim('"')
        $exe = "$($dir.TrimEnd('\'))\elan.exe"
        if ([IO.File]::Exists($exe) -and -not (Test-ZanBinary $exe $OldHash)) { return $dir }
    }
    return $null
}

# Tell if the receipt at $Path says that zan put $Dir on the user Path.
function Test-ReceiptHasPath([string]$Path, [string]$Dir) {
    if (-not (Test-Path -LiteralPath $Path)) { return $false }
    try {
        $old = [IO.File]::ReadAllText($Path) | ConvertFrom-Json
    } catch {
        return $false
    }
    if ($null -eq $old) { return $false }
    $list = $old.PSObject.Properties["path_edits"]
    if ($null -eq $list) { return $false }
    foreach ($edit in @($list.Value)) {
        if ($null -eq $edit) { continue }
        $kind = $edit.PSObject.Properties["kind"]
        $editDir = $edit.PSObject.Properties["dir"]
        if ($kind -and $editDir -and $kind.Value -eq "windows_user_path" -and (Test-SameDir ([string]$editDir.Value) $Dir)) {
            return $true
        }
    }
    return $false
}

function Install-Zan {
    if ([Net.ServicePointManager]::SecurityProtocol -ne 0) {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    }

    $arch = $env:PROCESSOR_ARCHITECTURE
    if ($env:PROCESSOR_ARCHITEW6432) { $arch = $env:PROCESSOR_ARCHITEW6432 }
    switch ($arch) {
        "AMD64" { }
        "ARM64" { Say "zan has no ARM64 build for Windows yet. The x86_64 build runs in emulation." }
        default { Die "zan has no build for the $arch processor. Build it from source with ``cargo install --locked zan``" }
    }
    $target = "x86_64-pc-windows-msvc"
    $archive = "zan-$target.zip"

    $base = if ($env:ZAN_INSTALLER_DOWNLOAD_URL) { $env:ZAN_INSTALLER_DOWNLOAD_URL.TrimEnd('/') } else { $DefaultDownloadUrl }
    if ($base.StartsWith("http://")) { Warn "the download URL $base does not use HTTPS" }

    $unmanaged = [bool]$env:ZAN_UNMANAGED_INSTALL
    $modifyPath = -not ($NoModifyPath -or $env:ZAN_NO_MODIFY_PATH -eq "1" -or $unmanaged)
    if ($AsElan -and $NoProxies) { Die "-AsElan does not work with -NoProxies" }
    if ($AsElan -and $unmanaged) { Die "-AsElan does not work with ZAN_UNMANAGED_INSTALL" }

    if ($Version) { $Version = $Version.TrimStart('v') }
    elseif ($ZanStampedVersion) { $Version = $ZanStampedVersion }
    else { $Version = Get-LatestVersion }

    $tmp = Join-Path ([IO.Path]::GetTempPath()) "zan-install-$PID"
    New-Item -ItemType Directory -Force -Path $tmp | Out-Null
    try {
        Say "Installing zan $Version ($target)"
        $zip = Join-Path $tmp $archive
        $stamped = $Version -eq $ZanStampedVersion -and $ZanStampedChecksums
        try {
            Get-File "$base/v$Version/$archive" $zip
        } catch {
            $why = "cannot download $base/v$Version/$archive. Check that zan $Version exists: $_"
            # Try the copy of the release, but only if this script has the
            # checksums. A server that gives both the archive and its
            # checksum proves nothing.
            if (-not $stamped -or $env:ZAN_INSTALLER_DOWNLOAD_URL) { Die $why }
            Say "GitHub did not give the file. Trying $DefaultMirrorUrl"
            try { Get-File "$DefaultMirrorUrl/v$Version/$archive" $zip } catch { Die $why }
        }
        if ($stamped) {
            $sums = $ZanStampedChecksums
        } else {
            $sumsPath = Join-Path $tmp "sha256.sum"
            try {
                Get-File "$base/v$Version/sha256.sum" $sumsPath
            } catch {
                Die "cannot download the checksum file of zan $($Version): $_"
            }
            $sums = Get-Content -LiteralPath $sumsPath -Raw
        }
        $expected = $null
        foreach ($line in ($sums -split "`r?`n")) {
            $parts = $line.Trim() -split '\s+', 2
            # The name can have a directory before it. The file of zan 0.0.2
            # has "*dist/zan-x86_64-pc-windows-msvc.zip".
            if ($parts.Count -eq 2 -and ($parts[1].TrimStart('*') -split '[\\/]')[-1] -eq $archive) {
                $expected = $parts[0].ToLowerInvariant()
                break
            }
        }
        if (-not $expected) { Die "the checksum file of zan $Version has no line for $archive" }
        $actual = Get-Sha256 $zip
        if ($actual -ne $expected) {
            Die "$archive has SHA-256 $actual, but the release says $expected. zan installed nothing"
        }

        Expand-Archive -LiteralPath $zip -DestinationPath $tmp -Force
        $new = Join-Path $tmp "zan-$target\zan.exe"
        if (-not (Test-Path -LiteralPath $new)) { Die "$archive has no zan-$target\zan.exe" }
        $got = (& $new --version 2>&1 | Out-String).Trim()
        if ($got -ne "zan $Version" -and -not $got.StartsWith("zan $Version ")) {
            Die "the new zan binary does not run on this machine: $got"
        }

        if ($unmanaged) { $InstallDir = $env:ZAN_UNMANAGED_INSTALL }
        elseif (-not $InstallDir) {
            if ($env:ZAN_INSTALL_DIR) { $InstallDir = $env:ZAN_INSTALL_DIR }
            elseif ($env:XDG_BIN_HOME) { $InstallDir = $env:XDG_BIN_HOME }
            else { $InstallDir = Join-Path $env:USERPROFILE ".local\bin" }
        }
        $InstallDir = [IO.Path]::GetFullPath($InstallDir).TrimEnd('\')
        $elanHome = if ($env:ELAN_HOME) { $env:ELAN_HOME } else { Join-Path $env:USERPROFILE ".elan" }
        if (Test-Inside $InstallDir $elanHome) {
            Die "$InstallDir is a directory of elan. zan never changes the files of elan"
        }
        New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

        # Find the proxies that we may replace: missing ones, and copies or hard
        # links of the old zan.exe.
        $zanExe = Join-Path $InstallDir "zan.exe"
        $oldHash = if (Test-Path -LiteralPath $zanExe) { Get-Sha256 $zanExe } else { $null }
        $ourProxies = @()
        $elan = Find-Elan $elanHome $InstallDir $oldHash
        if (-not $NoProxies) {
            $names = $Proxies
            # An elan.exe that zan made before stays a proxy of zan.
            $elanExe = Join-Path $InstallDir "elan.exe"
            if (-not $elan -or ($oldHash -and (Test-Path -LiteralPath $elanExe) -and (Get-Sha256 $elanExe) -eq $oldHash)) {
                $names += "elan"
            }
            foreach ($name in $names) {
                $path = Join-Path $InstallDir "$name.exe"
                if (-not (Test-Path -LiteralPath $path)) {
                    $ourProxies += $name
                } elseif ($oldHash -and (Get-Sha256 $path) -eq $oldHash) {
                    $ourProxies += $name
                } else {
                    Warn "zan keeps $path, because it is not a link to zan"
                }
            }
        }

        $staged = Join-Path $InstallDir ".zan-new-$PID.exe"
        Copy-Item -LiteralPath $new -Destination $staged -Force
        Move-Over $staged $zanExe
        foreach ($name in $ourProxies) {
            $link = Join-Path $InstallDir ".zan-link-$PID.exe"
            Remove-Item -LiteralPath $link -Force -ErrorAction SilentlyContinue
            try {
                New-Item -ItemType HardLink -Path $link -Target $zanExe | Out-Null
            } catch {
                Copy-Item -LiteralPath $zanExe -Destination $link -Force
            }
            Move-Over $link (Join-Path $InstallDir "$name.exe")
        }

        if ($unmanaged) {
            Say "Installed zan $Version in $InstallDir"
            return
        }

        # If zan already took the names of elan, the end of this function
        # links them to the new zan.
        $takeOver = [bool]$AsElan -or (-not $NoProxies -and (Test-Path -LiteralPath (Join-Path $elanHome "zan-takeover.json")))

        # Tell the user about elan, and ask if zan goes before it on the Path.
        $envKey = Open-UserEnvironment
        $userPath = Get-UserPath $envKey
        $entries = @($userPath -split ';' | Where-Object { $_ })
        $elanBin = Join-Path $elanHome "bin"
        $elanFirst = $false
        $elanOnPath = $elan -eq $elanHome -and @(($env:Path -split ';') | Where-Object { $_ -and (Test-SameDir $_ $elanBin) }).Count -gt 0
        if ($elan -and -not $takeOver) {
            Say ""
            Say "elan is installed in $elan. zan does not change or remove it."
            Say "VS Code keeps using elan. To use zan in VS Code, run ``zan self install --as-elan``."
        }
        if ($elanOnPath -and -not $takeOver) {
            Say "zan and elan both provide lean and lake, and Windows runs the first one on the Path."
            Say "zan reads the toolchains of elan, so the two can live side by side."
            if ($modifyPath) {
                if ($Yes) {
                    $elanFirst = $true
                } elseif ([Environment]::UserInteractive -and -not [Console]::IsInputRedirected) {
                    $answer = Read-Host "Put zan before elan on the Path? [Y/n]"
                    $elanFirst = $answer -eq "" -or $answer -match '^(y|yes)$'
                } else {
                    Say "Run the installer with -Yes to put zan before elan on the Path."
                }
            }
        }

        $zanHome = if ($env:ZAN_HOME) { $env:ZAN_HOME } else { Join-Path $env:APPDATA "zan\data" }
        $receiptPath = Join-Path $zanHome "receipt.json"

        # An entry that was on the user Path before zan stays the entry of the
        # user, and `zan self uninstall` does not remove it. An entry that an
        # earlier install of zan added stays ours.
        $present = @($entries | Where-Object { Test-SameDir $_ $InstallDir }).Count -gt 0
        $ours = $present -and (Test-ReceiptHasPath $receiptPath $InstallDir)
        if ($modifyPath) {
            $newEntries = $null
            if ($elanFirst) {
                $rest = @($entries | Where-Object { -not (Test-SameDir $_ $InstallDir) })
                $newEntries = @($InstallDir) + $rest
            } elseif (-not $present) {
                $newEntries = $entries + @($InstallDir)
            }
            if ($null -ne $newEntries) {
                Set-UserPath $envKey ($newEntries -join ';')
                $env:Path = "$InstallDir;$env:Path"
                if (-not $present) {
                    $ours = $true
                    Say "Added $InstallDir to the Path of the user. Open a new terminal to use it."
                }
            }
        }
        $envKey.Close()
        if ($present -and -not (@($env:Path -split ';' | Where-Object { $_ -and (Test-SameDir $_ $InstallDir) }).Count -gt 0)) {
            Say "$InstallDir is on the Path of the user. Open a new terminal to use zan."
        }
        $edits = @()
        if ($ours) {
            $edits += [ordered]@{ kind = "windows_user_path"; dir = $InstallDir }
        }

        New-Item -ItemType Directory -Force -Path $zanHome | Out-Null
        $receipt = [ordered]@{
            schema = 1
            installer = "install.ps1"
            version = $Version
            target = $target
            install_dir = $InstallDir
            binary = "zan.exe"
            proxies = [string[]]$ourProxies
        }
        if ($env:ZAN_INSTALLER_DOWNLOAD_URL) { $receipt.download_url = $base }
        $receipt.path_edits = [object[]]$edits
        $json = ConvertTo-Json -InputObject $receipt -Depth 5
        $receiptTemp = "$receiptPath.tmp-$PID"
        [IO.File]::WriteAllText($receiptTemp, $json + "`n", (New-Object Text.UTF8Encoding $false))
        Move-Item -LiteralPath $receiptTemp -Destination $receiptPath -Force

        Say ""
        Say "Installed zan $Version in $InstallDir"

        if ($takeOver) {
            $options = @("self", "install", "--as-elan")
            if ($Quiet) { $options = @("--quiet") + $options }
            $savedPath = $env:Path
            $env:Path = "$InstallDir;$env:Path"
            # Windows PowerShell makes an error of the first line that a
            # program writes to a redirected stderr.
            $ErrorActionPreference = "Continue"
            try {
                & $zanExe @options
                $code = $LASTEXITCODE
            } finally {
                $ErrorActionPreference = "Stop"
                $env:Path = $savedPath
            }
            if ($code -ne 0) {
                Die "zan is installed, but it did not take the names of elan. Run ``zan self install --as-elan`` again"
            }
        }
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}

try {
    Install-Zan
} catch {
    [Console]::Error.WriteLine("error: $($_.Exception.Message)")
    if ($PSCommandPath) { exit 1 }
    $global:LASTEXITCODE = 1
}
