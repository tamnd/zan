<#
.SYNOPSIS
Test the real lean, lake, clang and git with paths over 260 characters.

.DESCRIPTION
The workflow long-paths.yml runs it each week on Windows:

    pwsh installer/long-paths.ps1 -Zan target\debug\zan.exe

It runs each case with the Windows setting LongPathsEnabled on and off, and
compares the result with the table $expected. `zan doctor` and the README
say what this table says, so change them together. The script changes the
setting in the registry and puts it back at the end, so it runs only when CI
is set.

It also measures `zan doctor` in a project with the source files of Mathlib.
#>
param([Parameter(Mandatory = $true)][string]$Zan)

Set-StrictMode -Version 3
$ErrorActionPreference = "Stop"
if (-not $env:CI) { throw "long-paths.ps1 changes a setting of Windows. Run it only in CI." }

$toolchain = "leanprover/lean4:v4.37.1"
$key = "HKLM:\SYSTEM\CurrentControlSet\Control\FileSystem"

# "ok" or "fails" for each case, first with LongPathsEnabled=1, then with 0.
$expected = [ordered]@{
    # Python can use long paths only with the setting. This shows that the
    # setting has an effect here.
    "control"            = @("ok", "fails")
    "lean source"        = @("fails", "fails")
    "lean output"        = @("fails", "fails")
    "lean import"        = @("fails", "fails")
    "clang"              = @("ok", "ok")
    "lake outputs"       = @("fails", "fails")
    "lake sources"       = @("fails", "fails")
    "zan git"            = @("ok", "ok")
    "lake build package" = @("fails", "fails")
    "lake git"           = @("fails", "fails")
    "lake git, set"      = @("ok", "ok")
}

$work = Join-Path $env:RUNNER_TEMP "lp"
$bin = Join-Path $work "bin"
New-Item -ItemType Directory -Force -Path $bin | Out-Null
Copy-Item -LiteralPath $Zan -Destination (Join-Path $bin "zan.exe")
foreach ($name in @("lean", "leanc", "lake")) {
    New-Item -ItemType HardLink -Path (Join-Path $bin "$name.exe") -Target (Join-Path $bin "zan.exe") | Out-Null
}
$env:PATH = "$bin;$env:PATH"
$env:ZAN_CACHE_DIR = Join-Path $work "cache"
$env:ZAN_CONFIG_DIR = Join-Path $work "config"
$env:ELAN_HOME = Join-Path $work "elan"

# A user who set nothing has no core.longpaths in the git config.
$env:GIT_CONFIG_NOSYSTEM = "1"
$gitConfig = Join-Path $work "gitconfig"
$gitConfigLong = Join-Path $work "gitconfig-long"
$env:GIT_CONFIG_GLOBAL = $gitConfig
$settings = "[user]`n`tname = zan test`n`temail = test@example.invalid`n[init]`n`tdefaultBranch = main`n[safe]`n`tdirectory = *`n"
[IO.File]::WriteAllText($gitConfig, $settings)
[IO.File]::WriteAllText($gitConfigLong, "${settings}[core]`n`tlongpaths = true`n")

function Write-Text([string]$Path, [string]$Text) {
    [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($Path)) | Out-Null
    [IO.File]::WriteAllText($Path, $Text)
}

# Run a program in $Dir and give its exit code. The output goes to the log.
function Invoke-In([string]$Dir, [string]$Program, [string[]]$Arguments) {
    Write-Host "> $Program $($Arguments -join ' ')"
    $old = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    Push-Location -LiteralPath $Dir
    try {
        & $Program @Arguments 2>&1 | ForEach-Object { "$_" } | Select-Object -Last 40 | Write-Host
        return $LASTEXITCODE
    } finally {
        Pop-Location
        $ErrorActionPreference = $old
    }
}

function Invoke-Setup([string]$Dir, [string]$Program, [string[]]$Arguments) {
    $code = Invoke-In $Dir $Program $Arguments
    if ($code -ne 0) { throw "$Program $($Arguments -join ' ') exits with $code" }
}

# The parts of a module name below $Top, so that its source file in $Dir has
# a path of $Length characters.
function New-ModuleName([string]$Dir, [string]$Top, [int]$Length) {
    $left = $Length - (Join-Path $Dir "$Top\Leaf.lean").Length
    $parts = @($Top)
    while ($left -gt 1) {
        # A part takes one character more, for the separator.
        $size = [Math]::Min($left, 61)
        if ($left - $size -eq 1) { $size -= 1 }
        $parts += "D" + "a" * ($size - 2)
        $left -= $size
    }
    return @($parts + "Leaf")
}

function Join-Parts([string]$Dir, [string[]]$Parts) {
    return (Join-Path $Dir ($Parts -join '\')) + ".lean"
}

# A project with the library $Top. `$Top.lean` imports one deep module.
function New-Library([string]$Dir, [string]$Top, [string]$Lakefile, [string[]]$Module) {
    Write-Text (Join-Path $Dir "lean-toolchain") "$toolchain`n"
    Write-Text (Join-Path $Dir "lakefile.toml") $Lakefile
    $source = Join-Parts $Dir $Module
    Write-Text $source "def deep : Nat := 7`n"
    Write-Text (Join-Path $Dir "$Top.lean") "import $($Module -join '.')`n`ntheorem deep_is_seven : deep = 7 := rfl`n"
    Write-Host "source path: $($source.Length) characters"
}

$library = "name = `"demo`"`ndefaultTargets = [`"Deep`"]`n`n[[lean_lib]]`nname = `"Deep`"`n"

# A project that needs the package `dep`, and its deep module.
function New-User([string]$Dir) {
    $url = "file:///" + $upstream.Replace('\', '/')
    Write-Text (Join-Path $Dir "lean-toolchain") "$toolchain`n"
    Write-Text (Join-Path $Dir "lakefile.toml") "name = `"user`"`ndefaultTargets = [`"User`"]`n`n[[require]]`nname = `"dep`"`ngit = `"$url`"`nrev = `"main`"`n`n[[lean_lib]]`nname = `"User`"`n"
    Write-Text (Join-Path $Dir "User.lean") "import Dep`n`nexample : deep = 7 := deep_is_seven`n"
    $source = Join-Parts (Join-Path $Dir ".lake\packages\dep") $depModule
    if ($source.Length -le 260) { throw "the path in the package has only $($source.Length) characters" }
    return $source
}

function Invoke-Cases([string]$Root) {
    $result = @{}
    $say = { param([bool]$Ok) if ($Ok) { "ok" } else { "fails" } }

    # lean and clang alone, because Lake can stop before it runs them. The
    # script makes the directories and copies the files.
    $dir = Join-Path $Root "alone"
    Write-Text (Join-Path $dir "lean-toolchain") "$toolchain`n"
    Write-Text (Join-Path $dir "Short.lean") "def deep : Nat := 7`n"
    Invoke-Setup $dir "lean" @("-o", "Short.olean", "-c", "Short.c", "Short.lean")
    $module = New-ModuleName $dir "Deep" 330
    $source = Join-Parts $dir $module
    $long = $source.Substring(0, $source.Length - ".lean".Length)
    Write-Text $source "def deep : Nat := 7`n"
    [IO.File]::Copy((Join-Path $dir "Short.c"), "$long.c")
    Write-Host "source path: $($source.Length) characters"

    Write-Host "`n== control: Python reads a file with a long path"
    $result["control"] = & $say ((Invoke-In $dir "python" @("-c", "import sys; open(sys.argv[1]).close()", $source)) -eq 0)

    Write-Host "`n== lean source: lean reads a source with a long path"
    $result["lean source"] = & $say ((Invoke-In $dir "lean" @($source)) -eq 0)

    Write-Host "`n== lean output: lean writes an .olean file with a long path"
    $code = Invoke-In $dir "lean" @("-o", "$long.new.olean", "Short.lean")
    $result["lean output"] = & $say ($code -eq 0 -and [IO.File]::Exists("$long.new.olean"))

    Write-Host "`n== lean import: lean imports an .olean file with a long path"
    [IO.File]::Copy((Join-Path $dir "Short.olean"), "$long.olean")
    Write-Text (Join-Path $dir "Use.lean") "import $($module -join '.')`n`nexample : deep = 7 := rfl`n"
    $env:LEAN_PATH = $dir
    $result["lean import"] = & $say ((Invoke-In $dir "lean" @("Use.lean")) -eq 0)
    Remove-Item env:LEAN_PATH

    Write-Host "`n== clang: clang reads and writes files with a long path"
    $code = Invoke-In $dir "leanc" @("-c", "-o", "$long.o", "$long.c")
    $result["clang"] = & $say ($code -eq 0 -and [IO.File]::Exists("$long.o"))

    Write-Host "`n== lake outputs: only the files in .lake/build have a long path"
    $dir = Join-Path $Root "outputs"
    New-Library $dir "Deep" $library (New-ModuleName $dir "Deep" 245)
    $result["lake outputs"] = & $say ((Invoke-In $dir "lake" @("build")) -eq 0)

    Write-Host "`n== lake sources: the sources have a long path too"
    $dir = Join-Path $Root "sources"
    New-Library $dir "Deep" $library (New-ModuleName $dir "Deep" 330)
    $result["lake sources"] = & $say ((Invoke-In $dir "lake" @("build")) -eq 0)

    Write-Host "`n== zan git: zan checks out a package with a long path"
    $dir = Join-Path $Root "zan"
    $source = New-User $dir
    $code = Invoke-In $dir "zan" @("update")
    $result["zan git"] = & $say ($code -eq 0 -and [IO.File]::Exists($source))

    Write-Host "`n== lake build package: Lake builds the package that zan checked out"
    $result["lake build package"] = & $say ((Invoke-In $dir "lake" @("build")) -eq 0)
    Invoke-In (Join-Path $dir ".lake\packages\dep") "git" @("status", "--short") | Out-Null

    Write-Host "`n== lake git: Lake checks out the package with its own git"
    $dir = Join-Path $Root "lake"
    $source = New-User $dir
    $code = Invoke-In $dir "lake" @("update")
    $result["lake git"] = & $say ($code -eq 0 -and [IO.File]::Exists($source))

    Write-Host "`n== lake git, set: the same with core.longpaths in the config of the user"
    $dir = Join-Path $Root "lake-set"
    $source = New-User $dir
    $env:GIT_CONFIG_GLOBAL = $gitConfigLong
    $code = Invoke-In $dir "lake" @("update")
    $env:GIT_CONFIG_GLOBAL = $gitConfig
    $result["lake git, set"] = & $say ($code -eq 0 -and [IO.File]::Exists($source))
    return $result
}

# The median time of 5 runs of `zan doctor` in $Dir, in milliseconds. The
# exit code has no meaning here: doctor can find a problem on the runner.
function Measure-Doctor([string]$Dir) {
    $times = @()
    Push-Location -LiteralPath $Dir
    try {
        foreach ($run in 1..5) {
            $watch = [Diagnostics.Stopwatch]::StartNew()
            $text = & zan doctor | Out-String
            $times += $watch.ElapsedMilliseconds
        }
    } finally {
        Pop-Location
    }
    if ($text -notmatch "project path") { throw "zan doctor does not give the path length:`n$text" }
    Write-Host "zan doctor in $($Dir): $($times -join ', ') ms"
    return ($times | Sort-Object)[2]
}

# What the names of the Mathlib source files add to the time of `zan doctor`.
function Test-DoctorTime {
    $small = Join-Path $work "small"
    $large = Join-Path $work "large"
    foreach ($dir in @($small, $large)) {
        Write-Text (Join-Path $dir "lean-toolchain") "$toolchain`n"
        Write-Text (Join-Path $dir "lakefile.toml") $library
        [IO.Directory]::CreateDirectory((Join-Path $dir ".lake\packages\mathlib")) | Out-Null
    }
    $mathlib = Join-Path $large ".lake\packages\mathlib"
    # The certificates for HTTPS can be in the system config of git.
    $env:GIT_CONFIG_NOSYSTEM = "0"
    Invoke-Setup $work "git" @("clone", "-q", "--depth", "1", "--branch", "v4.37.1", "https://github.com/leanprover-community/mathlib4", $mathlib)
    $env:GIT_CONFIG_NOSYSTEM = "1"
    $entries = @(Get-ChildItem -LiteralPath $mathlib -Recurse).Count
    $without = Measure-Doctor $small
    $with = Measure-Doctor $large
    $line = "zan doctor (median of 5): $without ms without the Mathlib files, $with ms with them ($entries files and directories)"
    Write-Host $line
    if ($env:GITHUB_STEP_SUMMARY) { "$line`n" | Out-File -Append -Encoding utf8 -FilePath $env:GITHUB_STEP_SUMMARY }
    if ($with - $without -gt 1000) { throw "the Mathlib files add more than 1 second to zan doctor" }
}

$before = (Get-ItemProperty -LiteralPath $key).LongPathsEnabled
Write-Host "LongPathsEnabled of this runner: $before"
Invoke-In $work "git" @("--version") | Out-Null
try {
    Invoke-Setup $work "zan" @("toolchain", "install", $toolchain)
    Test-DoctorTime

    $upstream = Join-Path $work "up"
    $depModule = New-ModuleName $upstream "Dep" 245
    New-Library $upstream "Dep" "name = `"dep`"`n`n[[lean_lib]]`nname = `"Dep`"`n" $depModule
    Invoke-Setup $upstream "git" @("init", "-q")
    Invoke-Setup $upstream "git" @("add", "-A")
    Invoke-Setup $upstream "git" @("commit", "-qm", "dep")

    $results = @{}
    foreach ($value in @(1, 0)) {
        Set-ItemProperty -LiteralPath $key -Name LongPathsEnabled -Value $value -Type DWord
        Write-Host "`n==== LongPathsEnabled=$value"
        $results[$value] = Invoke-Cases (Join-Path $work "s$value")
        Invoke-In $work "zan" @("doctor") | Out-Null
    }
} finally {
    Set-ItemProperty -LiteralPath $key -Name LongPathsEnabled -Value $before -Type DWord
}

$rows = @("| case | LongPathsEnabled=1 | LongPathsEnabled=0 |", "| --- | --- | --- |")
$wrong = @()
foreach ($case in $expected.Keys) {
    $got = @($results[1][$case], $results[0][$case])
    $rows += "| $case | $($got[0]) | $($got[1]) |"
    if (Compare-Object $got $expected[$case] -SyncWindow 0) {
        $wrong += "$($case): $($got -join ', '), not $($expected[$case] -join ', ')"
    }
}
$rows | Write-Host
if ($env:GITHUB_STEP_SUMMARY) { $rows | Out-File -Append -Encoding utf8 -FilePath $env:GITHUB_STEP_SUMMARY }
if ($wrong) { throw "not as expected (LongPathsEnabled 1, 0): $($wrong -join '; ')" }
