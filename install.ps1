<#
.SYNOPSIS
  HK GeoTiles installer for Windows.

.DESCRIPTION
  Downloads the release build (or builds from source), installs it, writes a
  starter config, optionally sets the admin password and registers the server
  to start automatically.

  Run as Administrator for a machine-wide install (Program Files, ProgramData,
  a startup task running as SYSTEM). Otherwise it installs per user
  (%LOCALAPPDATA%) and starts at logon.

.PARAMETER Version      Release tag to install (default: latest), e.g. v1.1.1.
.PARAMETER InstallDir   Directory for the binary.
.PARAMETER DataDir      Directory for config, database, tiles and logs.
.PARAMETER BindHost     Listen address for a new config (default 127.0.0.1).
.PARAMETER Port         Listen port for a new config (default 3000).
.PARAMETER Service      Start automatically in the background (at boot as
                        Administrator, at logon otherwise) and start it now.
.PARAMETER FromSource   Build with cargo instead of downloading a release.
.PARAMETER NoPassword   Do not prompt for the admin password.
.PARAMETER Uninstall    Remove the binary and background startup entry.
.PARAMETER Purge        With -Uninstall, also delete config and data.

.EXAMPLE
  irm https://raw.githubusercontent.com/hkjamesho/HKGeotiles-Rust-Geoserver/main/install.ps1 | iex

.EXAMPLE
  & ([scriptblock]::Create((irm https://raw.githubusercontent.com/hkjamesho/HKGeotiles-Rust-Geoserver/main/install.ps1))) -Service
#>
[CmdletBinding()]
param(
  [string]$Version = 'latest',
  [string]$InstallDir,
  [string]$DataDir,
  [string]$BindHost = '127.0.0.1',
  [ValidateRange(1, 65535)][int]$Port = 3000,
  [switch]$Service,
  [switch]$FromSource,
  [switch]$NoPassword,
  [switch]$Uninstall,
  [switch]$Purge
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$Repo = if ($env:HKGEOTILES_REPO) { $env:HKGEOTILES_REPO } else { 'hkjamesho/HKGeotiles-Rust-Geoserver' }
$BinName = 'hkgeotiles-server'
$TaskName = 'HKGeoTiles'
$RunKeyPath = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$RunKeyName = 'HKGeoTiles'

function Write-Step([string]$Message) { Write-Host $Message }

if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
  throw 'This installer is for Windows. On Linux or macOS use install.sh.'
}

$IsAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
  ).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)

if ($Version -ne 'latest') {
  if ($Version -notmatch '^[vV]?[0-9A-Za-z._+-]+$') { throw "Invalid -Version: $Version" }
  if ($Version -notmatch '^[vV]') { $Version = "v$Version" }
}
if ($BindHost -notmatch '^[0-9A-Za-z.:_-]+$') { throw "Invalid -BindHost: $BindHost" }

if (-not $InstallDir) {
  $InstallDir = if ($IsAdmin) { Join-Path $env:ProgramFiles 'HKGeoTiles' } else { Join-Path $env:LOCALAPPDATA 'Programs\HKGeoTiles' }
}
if (-not $DataDir) {
  $DataDir = if ($IsAdmin) { Join-Path $env:ProgramData 'HKGeoTiles' } else { Join-Path $env:LOCALAPPDATA 'HKGeoTiles' }
}
$InstallDir = [IO.Path]::GetFullPath($InstallDir)
$DataDir = [IO.Path]::GetFullPath($DataDir)
foreach ($p in @($InstallDir, $DataDir)) {
  # Paths are embedded in TOML and PowerShell single-quoted strings.
  if ($p.Contains("'") -or $p.Contains('"')) { throw "Unsupported quote character in path: $p" }
}

$Exe = Join-Path $InstallDir "$BinName.exe"
$Config = Join-Path $DataDir 'config.toml'
$Helper = Join-Path $InstallDir 'run-server.ps1'
$Database = Join-Path $DataDir 'hkgeotiles.db'

function Stop-Server {
  if ($IsAdmin -and (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue)) {
    Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
  }
  # The helper restarts a crashed server, so stop it before the server itself.
  Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" -ErrorAction SilentlyContinue |
    Where-Object { $_.CommandLine -and $_.CommandLine.Contains($Helper) } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
  Get-Process -Name $BinName -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -eq $Exe } |
    ForEach-Object { $_ | Stop-Process -Force -ErrorAction SilentlyContinue; $_.WaitForExit(10000) | Out-Null }
}

function Test-ServerStartupRegistered {
  if ($IsAdmin -and (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue)) { return $true }
  return [bool](Get-ItemProperty -Path $RunKeyPath -Name $RunKeyName -ErrorAction SilentlyContinue)
}

function Start-Server {
  if ($IsAdmin -and (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue)) {
    Start-ScheduledTask -TaskName $TaskName
  } else {
    Start-Process -FilePath 'powershell.exe' -WindowStyle Hidden -ArgumentList (Get-HelperArguments) | Out-Null
  }
}

function Get-HelperArguments {
  return "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$Helper`""
}

function Update-PathVariable([string]$Dir, [bool]$Remove) {
  $scope = if ($IsAdmin) { 'Machine' } else { 'User' }
  $entries = @(([Environment]::GetEnvironmentVariable('Path', $scope) -split ';') | Where-Object { $_ })
  $has = $entries | Where-Object { $_.TrimEnd('\') -ieq $Dir.TrimEnd('\') }
  if ($Remove) {
    if ($has) {
      $kept = $entries | Where-Object { $_.TrimEnd('\') -ine $Dir.TrimEnd('\') }
      [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), $scope)
    }
  } elseif (-not $has) {
    [Environment]::SetEnvironmentVariable('Path', (($entries + $Dir) -join ';'), $scope)
    Write-Step "Added $Dir to the $scope PATH (open a new terminal to use it)"
  }
}

function Remove-Startup {
  if ($IsAdmin -and (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue)) {
    Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
  }
  Remove-ItemProperty -Path $RunKeyPath -Name $RunKeyName -ErrorAction SilentlyContinue
}

if ($Uninstall) {
  Stop-Server
  Remove-Startup
  Update-PathVariable $InstallDir $true
  if (Test-Path $InstallDir) { Remove-Item -Recurse -Force $InstallDir }
  Write-Step "Removed $InstallDir and the background startup entry"
  if ($Purge) {
    if (Test-Path $DataDir) { Remove-Item -Recurse -Force $DataDir }
    Write-Step "Deleted $DataDir"
  } else {
    Write-Step "Kept config and data in $DataDir; add -Purge to delete them"
  }
  return
}

$Arch = $env:PROCESSOR_ARCHITECTURE
if ($env:PROCESSOR_ARCHITEW6432) { $Arch = $env:PROCESSOR_ARCHITEW6432 }
switch ($Arch) {
  'AMD64' { }
  'ARM64' { Write-Warning 'Using the x64 build under emulation (Windows 11 on ARM is required).' }
  default { throw "Unsupported CPU architecture: $Arch" }
}
$Target = 'x86_64-pc-windows-msvc'

$Tmp = Join-Path ([IO.Path]::GetTempPath()) ("hkgeotiles-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $Tmp | Out-Null

function Get-ReleaseFile([string]$Base, [string]$Name, [string]$Destination) {
  if (Test-Path -LiteralPath $Base -PathType Container) {
    Copy-Item -LiteralPath (Join-Path $Base $Name) -Destination $Destination
  } else {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -UseBasicParsing -Uri "$Base/$Name" -OutFile $Destination
  }
}

try {
  $SourceExe = $null
  if ($FromSource) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { throw 'cargo is required for -FromSource (https://rustup.rs)' }
    $local = if ($PSScriptRoot) { Join-Path $PSScriptRoot 'Cargo.toml' } else { $null }
    if ($local -and (Test-Path $local) -and (Select-String -Path $local -Pattern "name = `"$BinName`"" -Quiet)) {
      Write-Step "Building from $PSScriptRoot"
      & cargo install --locked --path $PSScriptRoot --root $Tmp --bin $BinName
    } elseif ($Version -eq 'latest') {
      Write-Step "Building the default branch of $Repo"
      & cargo install --locked --git "https://github.com/$Repo" --root $Tmp --bin $BinName
    } else {
      Write-Step "Building $Repo $Version"
      & cargo install --locked --git "https://github.com/$Repo" --tag $Version --root $Tmp --bin $BinName
    }
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    $SourceExe = Join-Path $Tmp "bin\$BinName.exe"
  } else {
    $asset = "$BinName-$Target.zip"
    $base = if ($env:HKGEOTILES_DOWNLOAD_BASE) { $env:HKGEOTILES_DOWNLOAD_BASE }
            elseif ($Version -eq 'latest') { "https://github.com/$Repo/releases/latest/download" }
            else { "https://github.com/$Repo/releases/download/$Version" }
    Write-Step "Downloading $asset ($Version)"
    try {
      Get-ReleaseFile $base $asset (Join-Path $Tmp $asset)
      Get-ReleaseFile $base "$asset.sha256" (Join-Path $Tmp "$asset.sha256")
    } catch {
      throw "Could not download $asset from $base (no release published yet? try -FromSource): $($_.Exception.Message)"
    }
    $expected = ((Get-Content -LiteralPath (Join-Path $Tmp "$asset.sha256") -TotalCount 1) -split '\s+')[0].ToLowerInvariant()
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $Tmp $asset)).Hash.ToLowerInvariant()
    if (-not $expected -or $expected -ne $actual) { throw "Checksum mismatch for $asset (expected $expected, got $actual)" }
    Expand-Archive -LiteralPath (Join-Path $Tmp $asset) -DestinationPath $Tmp -Force
    $SourceExe = Join-Path $Tmp "$BinName-$Target\$BinName.exe"
    if (-not (Test-Path $SourceExe)) { throw "Archive did not contain $BinName-$Target\$BinName.exe" }
  }

  $wasRegistered = Test-ServerStartupRegistered
  Stop-Server
  New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
  Copy-Item -LiteralPath $SourceExe -Destination "$Exe.new" -Force
  Move-Item -LiteralPath "$Exe.new" -Destination $Exe -Force
  Write-Step "Installed $Exe"
  Update-PathVariable $InstallDir $false

  foreach ($d in @($DataDir, (Join-Path $DataDir 'mbtiles'), (Join-Path $DataDir 'geojson'))) {
    New-Item -ItemType Directory -Force -Path $d | Out-Null
  }
  if ($IsAdmin) {
    # The database holds the admin password hash: restrict to SYSTEM and Administrators.
    & icacls.exe $DataDir /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' | Out-Null
  }

  $ConfigIsNew = -not (Test-Path $Config)
  if ($ConfigIsNew) {
    # TOML literal (single-quoted) strings keep backslashes intact.
    $toml = @"
# HK GeoTiles server configuration. See config.example.toml in the repository
# for every option.
[server]
host = "$BindHost"
port = $Port
# Set to the number of reverse proxies in front of this server, if any.
trust_proxy = 0
# public_url = "https://tiles.example.org"

[storage]
mbtiles_dir = '$(Join-Path $DataDir 'mbtiles')'
geojson_dir = '$(Join-Path $DataDir 'geojson')'
chunks_dir = '$(Join-Path $DataDir 'chunks')'
db_path = '$Database'

[upload]
chunk_size_bytes = 5242880
max_single_upload_bytes = 107374182400
max_total_chunks = 40000
"@
    [IO.File]::WriteAllText($Config, $toml, (New-Object Text.UTF8Encoding($false)))
    Write-Step "Wrote $Config"
  } else {
    Write-Step "Keeping existing config $Config"
  }

  $PasswordHint = $null
  if (-not $NoPassword) {
    if (Test-Path $Database) {
      Write-Step 'Database already exists; keeping the current admin password.'
    } elseif ([Console]::IsInputRedirected) {
      $PasswordHint = "& `"$Exe`" --config `"$Config`" set-admin-password"
    } else {
      Write-Host ''
      Write-Step 'Choose an admin password (at least 10 characters).'
      & $Exe --config $Config set-admin-password
      if ($LASTEXITCODE -ne 0) {
        Write-Warning 'Could not set the admin password.'
        $PasswordHint = "& `"$Exe`" --config `"$Config`" set-admin-password"
      }
    }
  }

  if ($Service) {
    $log = Join-Path $DataDir 'hkgeotiles.log'
    $errLog = Join-Path $DataDir 'hkgeotiles.err.log'
    $script = @"
`$ErrorActionPreference = 'Continue'
`$env:RUST_LOG = 'info'
while (`$true) {
  foreach (`$f in @('$log', '$errLog')) {
    if (Test-Path -LiteralPath `$f) { Move-Item -LiteralPath `$f -Destination "`$f.1" -Force }
  }
  Start-Process -FilePath '$Exe' -ArgumentList @('--config', '"$Config"', 'serve') -WorkingDirectory '$DataDir' -NoNewWindow -Wait -RedirectStandardOutput '$log' -RedirectStandardError '$errLog'
  Start-Sleep -Seconds 3
}
"@
    [IO.File]::WriteAllText($Helper, $script, (New-Object Text.UTF8Encoding($false)))

    if ($IsAdmin) {
      $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument (Get-HelperArguments) -WorkingDirectory $DataDir
      $trigger = New-ScheduledTaskTrigger -AtStartup
      $principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
      $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable `
        -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew -RestartCount 5 -RestartInterval (New-TimeSpan -Minutes 1)
      Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Principal $principal -Settings $settings `
        -Description 'HK GeoTiles map server' -Force | Out-Null
      Write-Step "Registered the '$TaskName' startup task (runs as SYSTEM at boot)"
    } else {
      New-ItemProperty -Path $RunKeyPath -Name $RunKeyName -PropertyType String -Force `
        -Value "powershell.exe $(Get-HelperArguments)" | Out-Null
      Write-Step 'Registered the server to start at logon'
    }
    Start-Server
    Write-Step "Started. Logs: $log"
  } elseif ($wasRegistered -and (Test-Path $Helper)) {
    Start-Server
    Write-Step 'Restarted the background server'
  }

  Write-Host ''
  Write-Step 'HK GeoTiles is installed.'
  Write-Step "  config: $Config"
  Write-Step "  data:   $DataDir"
  if ($PasswordHint) { Write-Step "  Set the admin password with: $PasswordHint" }
  if (-not $Service -and -not $wasRegistered) {
    Write-Step "  run:    & `"$Exe`" --config `"$Config`" serve"
  }
  if ($ConfigIsNew) {
    Write-Step "  admin:  http://${BindHost}:$Port/admin/"
    if ($BindHost -notin @('127.0.0.1', 'localhost', '::1')) {
      Write-Step '  note:   allow the port through Windows Firewall if clients connect remotely'
    }
  } else {
    Write-Step '  admin:  /admin/ on the host and port set in the config'
  }
} finally {
  Remove-Item -Recurse -Force $Tmp -ErrorAction SilentlyContinue
}
