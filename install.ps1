# Installs the latest arig release to %LOCALAPPDATA%\Programs\arig, or to
# ARIG_INSTALL_DIR if set, and adds that directory to the user PATH.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    if (-not [Environment]::Is64BitOperatingSystem) { throw 'arig needs 64-bit Windows' }

    $base = 'https://github.com/cienvita/arig/releases/latest/download'
    $asset = 'arig-x86_64-pc-windows-msvc.exe'
    $dir = $env:ARIG_INSTALL_DIR
    if (-not $dir) { $dir = Join-Path $env:LOCALAPPDATA 'Programs\arig' }
    $dir = (New-Item -ItemType Directory -Force -Path $dir).FullName
    $exe = Join-Path $dir 'arig.exe'
    $new = Join-Path $dir 'arig.new.exe'
    $sum = Join-Path $dir 'arig.new.exe.sha256'
    $old = Join-Path $dir 'arig.exe.old'

    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile $new
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset.sha256" -OutFile $sum
        $expected = ((Get-Content -Raw $sum).Trim() -split '\s+')[0]
        if ((Get-FileHash -Algorithm SHA256 $new).Hash -ne $expected) { throw 'checksum mismatch' }
        $version = & $new --version
        if ($LASTEXITCODE -ne 0) { throw 'downloaded binary does not run' }
        # A running supervisor keeps arig.exe locked against overwriting, but
        # not against renaming.
        if (Test-Path $exe) { Move-Item -Force $exe $old }
        try {
            Move-Item -Force $new $exe
        } catch {
            if (Test-Path $old) { Move-Item -Force $old $exe }
            throw
        }
    } finally {
        Remove-Item -Force -ErrorAction SilentlyContinue $new, $sum
    }
    Write-Output "installed $version to $exe"

    # Go through the registry so %VAR% entries in PATH are kept unexpanded.
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    try {
        $path = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
        $entries = @($path -split ';' | Where-Object { $_ })
        if ($entries -notcontains $dir) {
            $key.SetValue('Path', (($entries + $dir) -join ';'), 'ExpandString')
            # Clearing a user variable broadcasts the environment change.
            [Environment]::SetEnvironmentVariable('ARIG_PATH_REFRESH', $null, 'User')
            Write-Output "added $dir to your user PATH"
        }
    } finally {
        $key.Close()
    }
    if (($env:Path -split ';') -notcontains $dir) { $env:Path = "$env:Path;$dir" }
}
