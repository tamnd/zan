# Make an empty Dev Drive in a virtual disk, for the tests of block cloning.
# A Dev Drive is a ReFS volume for developers. NTFS has no block cloning.
#
# usage: dev-drive.ps1 -Letter V -Image C:\path\dev.vhdx
#
# It needs an administrator, and it stops with an error if Windows does not
# make a Dev Drive.
param(
    [Parameter(Mandatory)] [string] $Letter,
    [Parameter(Mandatory)] [string] $Image
)
$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# A Dev Drive needs 50 GB. The file grows only with the data in it.
$script = "$Image.txt"
Set-Content -LiteralPath $script -Encoding ascii -Value @(
    "create vdisk file=`"$Image`" maximum=51300 type=expandable"
    "attach vdisk"
)
diskpart /s $script | Write-Host
if ($LASTEXITCODE -ne 0) { throw "diskpart ended with exit code $LASTEXITCODE" }

$disk = Get-DiskImage -ImagePath $Image | Get-Disk
if (-not $disk) { throw "Windows did not attach $Image" }
$disk | Initialize-Disk -PartitionStyle GPT
$disk | New-Partition -UseMaximumSize -DriveLetter $Letter | Out-Null
Format-Volume -DriveLetter $Letter -DevDrive -Force | Out-Null

$volume = Get-Volume -DriveLetter $Letter
$volume | Format-List DriveLetter, FileSystem, FileSystemType, AllocationUnitSize, Size, SizeRemaining | Out-String | Write-Host
if ($volume.FileSystem -ne "ReFS") { throw "the volume ${Letter}: is $($volume.FileSystem), not ReFS" }
# The exit code of fsutil is 0 for each volume, so read its text:
# "This is a trusted developer volume." or "This is not a developer volume."
$query = (fsutil devdrv query "${Letter}:" 2>&1 | Out-String).Trim()
Write-Host $query
if ($query -notmatch "developer volume" -or $query -match "not a developer volume") {
    throw "the volume ${Letter}: is not a Dev Drive"
}
exit 0
