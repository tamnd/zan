<#
.SYNOPSIS
Check a published release of zan on Windows as a new user gets it.

.DESCRIPTION
The script takes the install command from the install page of the docs and
runs it. Then it reads PATH from the registry, as a new terminal does, and
runs `zan --version`, `zan new demo`, `lake build` and `lake exe demo`.
`zan --version` must say the version, and the program must print
"Hello, world!".

The ways:

  irm          The `irm ... | iex` command of the docs.
  irm-version  The same command with the version in the link.
  scoop        Install Scoop as https://scoop.sh says, then run the two
               scoop commands of the docs.

The docs come from site/docs/installation.md of tamnd/zan-site, branch main.
-Docs uses a local copy, and -SiteRef another branch or commit. Run each way
on a new machine, because the script changes PATH and the profile of the
user. The release-check workflow does that on windows-latest:

  ./installer/release-check.ps1 -Version 0.0.4 -Way irm
#>
param(
    [Parameter(Mandatory = $true)] [string] $Version,
    [Parameter(Mandatory = $true)] [ValidateSet('irm', 'irm-version', 'scoop')] [string] $Way,
    [string] $Docs = '',
    [string] $SiteRef = 'main'
)

$ErrorActionPreference = 'Stop'
$Version = $Version -replace '^v', ''
$work = Join-Path ([IO.Path]::GetTempPath()) "zan-release-check-$PID"
New-Item -ItemType Directory -Force -Path $work | Out-Null

function Fail([string] $Message) {
    Write-Host "FAIL: $Message"
    exit 1
}

function Step([string] $Message) {
    Write-Host ''
    Write-Host "== $Message"
}

# Run a command as a user types it, and stop if it fails.
function Run([string] $Command) {
    Step $Command
    $global:LASTEXITCODE = 0
    Invoke-Expression $Command
    if ($LASTEXITCODE -ne 0) { Fail "$Command exits with $LASTEXITCODE" }
}

# A new terminal gets PATH from the registry, with the changes of the
# installer.
function New-Terminal {
    $machine = [Environment]::GetEnvironmentVariable('Path', 'Machine')
    $user = [Environment]::GetEnvironmentVariable('Path', 'User')
    $env:Path = "$machine;$user"
}

if (-not $Docs) {
    $Docs = Join-Path $work 'installation.md'
    Invoke-WebRequest -UseBasicParsing -OutFile $Docs `
        -Uri "https://raw.githubusercontent.com/tamnd/zan-site/$SiteRef/site/docs/installation.md"
}
if (-not (Test-Path $Docs)) { Fail "there is no file $Docs" }

# The lines in the code blocks of the docs.
$commands = @()
$inside = $false
foreach ($line in Get-Content $Docs) {
    if ($line -match '^```') {
        $inside = -not $inside
        continue
    }
    if ($inside) { $commands += $line }
}

function Get-DocsCommand([string] $Pattern) {
    $found = @($commands | Where-Object { $_ -match $Pattern })
    if ($found.Count -ne 1) { Fail "the docs have $($found.Count) commands that match $Pattern, not 1" }
    $found[0]
}

$link = 'https://zan.tamnd.com/install.ps1'
$irm = Get-DocsCommand ('irm ' + [regex]::Escape($link) + ' \| iex')

switch ($Way) {
    'irm' {
        Run $irm
    }
    'irm-version' {
        if ((Get-Content -Raw $Docs) -notmatch 'https://zan\.tamnd\.com/[0-9][^/ ]*/install\.ps1') {
            Fail 'the docs do not show a link with a version'
        }
        Run $irm.Replace($link, "https://zan.tamnd.com/$Version/install.ps1")
    }
    'scoop' {
        if (Get-Command scoop -ErrorAction SilentlyContinue) { Fail 'Scoop is already on this machine' }
        Step 'Install Scoop as https://scoop.sh says'
        $identity = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
        if ($identity.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
            # A runner of GitHub runs as an administrator, and the installer
            # of Scoop then needs -RunAsAdmin.
            Invoke-Expression "& {$(Invoke-RestMethod -Uri https://get.scoop.sh)} -RunAsAdmin"
        } else {
            Invoke-RestMethod -Uri https://get.scoop.sh | Invoke-Expression
        }
        New-Terminal
        foreach ($command in @($commands | Where-Object { $_ -match '^scoop ' })) {
            Run $command
        }
        if (-not ($commands -match '^scoop install ')) { Fail 'the docs have no scoop install command' }
    }
}

Step 'In a new terminal: zan --version, zan new demo, lake build, lake exe demo'
New-Terminal
$got = (zan --version) -join "`n"
Write-Host $got
if ($got -notmatch ('^zan ' + [regex]::Escape($Version) + '( |$)')) { Fail "zan --version says: $got, not zan $Version" }
$project = Join-Path $work 'project'
New-Item -ItemType Directory -Force -Path $project | Out-Null
Set-Location $project
Run 'zan new demo'
Set-Location demo
Run 'lake build'
$global:LASTEXITCODE = 0
$out = (lake exe demo) -join "`n"
Write-Host $out
if ($LASTEXITCODE -ne 0) { Fail "lake exe demo exits with $LASTEXITCODE" }
if ($out -ne 'Hello, world!') { Fail "lake exe demo says: $out" }

Write-Host ''
Write-Host "zan $Version works on Windows with the way $Way."
