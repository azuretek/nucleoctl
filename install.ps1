# Installs nucleoctl on Windows: picks the binary for this machine from a release of azuretek/nucleoctl,
# checks it against the release's SHA256SUMS, and puts it in %LOCALAPPDATA%\nucleoctl\bin, adding that
# folder to your user PATH. It needs no administrator rights and changes nothing else.
#
#   & ([scriptblock]::Create((irm https://nucleo.azuretek.com/install.ps1))) -Channel dev
#
# -Channel stable|dev  stable (the default) takes full releases; dev takes the newest release of any kind
# -Version <tag>       installs that release exactly, for example v0.1.0-dev.51
# -Dir <path>          where to put nucleoctl (default: $env:NUCLEOCTL_INSTALL_DIR, or %LOCALAPPDATA%\nucleoctl\bin)
#
# The channel is saved where nucleoctl self-update reads it, so a later self-update follows the same one;
# -Version alone pins a release and saves no channel. Set GITHUB_TOKEN to avoid GitHub's anonymous rate limit.

param(
  [ValidateSet('stable', 'dev')] [string] $Channel,
  [string] $Version,
  [string] $Dir
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$Repo = 'azuretek/nucleoctl'
function Fail([string] $Message) { [Console]::Error.WriteLine("nucleoctl install: $Message"); exit 1 }

$channelNamed = [bool] $Channel
if (-not $Channel) { $Channel = 'stable' }
if (-not $Dir) { $Dir = if ($env:NUCLEOCTL_INSTALL_DIR) { $env:NUCLEOCTL_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'nucleoctl\bin' } }
$headers = @{ 'User-Agent' = 'nucleoctl-install' }
if ($env:GITHUB_TOKEN) { $headers['Authorization'] = "Bearer $env:GITHUB_TOKEN" }

# The asset CI publishes for this machine, the same names nucleoctl self-update uses.
$arch = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()) {
  'X64' { 'x86_64' }
  'Arm64' { 'aarch64' }
  default { Fail "nucleoctl publishes no build for $_ Windows" }
}
$asset = "nucleoctl-$arch-pc-windows-msvc.exe"

$pinned = [bool] $Version
if (-not $Version) {
  try { $releases = Invoke-RestMethod -Headers $headers "https://api.github.com/repos/$Repo/releases?per_page=100" }
  catch { Fail "could not read the releases of $($Repo): $($_.Exception.Message)" }
  $release = $releases | Where-Object { -not $_.draft -and ($Channel -eq 'dev' -or -not $_.prerelease) } | Select-Object -First 1
  if (-not $release) {
    if ($Channel -eq 'stable') { Fail "no stable release of $Repo yet; pass -Channel dev for the newest dev build" }
    Fail "$Repo has no published release"
  }
  $Version = $release.tag_name
}

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("nucleoctl-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
  $base = "https://github.com/$Repo/releases/download/$Version"
  Write-Output "Downloading $asset from release $Version"
  try { Invoke-WebRequest -Headers $headers -Uri "$base/$asset" -OutFile (Join-Path $tmp $asset) } catch { Fail "release $Version has no $asset" }
  try { Invoke-WebRequest -Headers $headers -Uri "$base/SHA256SUMS" -OutFile (Join-Path $tmp 'SHA256SUMS') } catch { Fail "release $Version has no SHA256SUMS" }
  $expected = Get-Content (Join-Path $tmp 'SHA256SUMS') | ForEach-Object {
    $parts = $_ -split '\s+', 2
    if ($parts.Count -eq 2 -and $parts[1].TrimStart('*') -eq $asset) { $parts[0].ToLowerInvariant() }
  } | Select-Object -First 1
  if (-not $expected) { Fail "SHA256SUMS in $Version does not list $asset" }
  $actual = (Get-FileHash -Algorithm SHA256 (Join-Path $tmp $asset)).Hash.ToLowerInvariant()
  if ($actual -ne $expected) { Fail "$asset does not match SHA256SUMS ($actual, expected $expected); nothing was installed" }

  & (Join-Path $tmp $asset) --version *> $null
  if ($LASTEXITCODE -ne 0) { Fail "the downloaded nucleoctl does not run on this machine; nothing was installed" }

  New-Item -ItemType Directory -Force -Path $Dir | Out-Null
  $target = Join-Path $Dir 'nucleoctl.exe'
  $staged = Join-Path $Dir '.nucleoctl.new.exe'
  Copy-Item -Force (Join-Path $tmp $asset) $staged
  Move-Item -Force $staged $target
} finally {
  Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}

# Where nucleoctl keeps its state, the same rule it uses itself, so self-update follows this channel.
if (-not $pinned -or $channelNamed) {
  $state = if ($env:NUCLEOCTL_STATE_DIR) { $env:NUCLEOCTL_STATE_DIR } else { Join-Path $env:LOCALAPPDATA 'nucleoctl' }
  try {
    New-Item -ItemType Directory -Force -Path $state | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $state 'self-update-channel'), ('{0}{1}' -f $Channel, [char]10))
  } catch { }
}

Write-Output "Installed $(& $target --version) at $target"
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (-not (($userPath -split ';') -contains $Dir)) {
  [Environment]::SetEnvironmentVariable('Path', ((@($userPath, $Dir) | Where-Object { $_ }) -join ';'), 'User')
  $env:Path = "$env:Path;$Dir"
  Write-Output "Added $Dir to your user PATH; open a new terminal to pick it up."
}
if ($Channel -eq 'dev') { Write-Output 'Next: nucleoctl install --channel dev' } else { Write-Output 'Next: nucleoctl install' }
