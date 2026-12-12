# installs the latest proj release on windows; PROJ_VERSION pins a release, PROJ_INSTALL_DIR overrides ~\.local\bin
# usage: irm https://proj.sh/install.ps1 | iex
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3.0

function Install-Proj {
    $repo = 'CoreTools-Org/proj'
    $dest = if ($env:PROJ_INSTALL_DIR) { $env:PROJ_INSTALL_DIR } else { Join-Path $HOME '.local\bin' }
    $version = if ($env:PROJ_VERSION) { $env:PROJ_VERSION } else { 'latest' }

    function Say([string]$m) { Write-Host "proj-install: $m" }
    function Die([string]$m) { throw "proj-install: error: $m" }

    # an x64 shell on arm64 windows reports the emulated architecture, the os reports the real one
    $arch = $env:PROCESSOR_ARCHITEW6432
    if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    try {
        $os = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
        if ($os) { $arch = $os }
    } catch {}
    switch -regex ($arch) {
        '^(ARM64|Arm64)$' { $arch = 'aarch64' }
        '^(AMD64|X64|x64)$' { $arch = 'x86_64' }
        default { Die "unsupported architecture $arch" }
    }
    $target = "$arch-pc-windows-msvc"
    $archive = "proj-$target.zip"

    if ($version -eq 'latest') {
        $base = "https://github.com/$repo/releases/latest/download"
    } elseif ($version -notmatch '^[0-9A-Za-z.+-]+$') {
        Die "invalid PROJ_VERSION '$version'"
    } elseif ($version.StartsWith('v')) {
        $base = "https://github.com/$repo/releases/download/$version"
    } else {
        $base = "https://github.com/$repo/releases/download/v$version"
    }

    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("proj-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        Say "downloading $archive ($version)"
        $zip = Join-Path $tmp $archive
        $sum = "$zip.sha256"
        $old = $ProgressPreference
        $ProgressPreference = 'SilentlyContinue'
        try {
            try { Invoke-WebRequest -UseBasicParsing -Uri "$base/$archive" -OutFile $zip } catch { Die "download failed; no release asset $archive" }
            try { Invoke-WebRequest -UseBasicParsing -Uri "$base/$archive.sha256" -OutFile $sum } catch { Die 'checksum download failed' }
        } finally {
            $ProgressPreference = $old
        }

        $expected = ((Get-Content -LiteralPath $sum -TotalCount 1) -split '\s+')[0]
        if ($expected -notmatch '^[0-9a-f]{64}$') { Die 'malformed checksum file' }
        $actual = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($expected -ne $actual) { Die "checksum mismatch (expected $expected, got $actual)" }

        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $z = [IO.Compression.ZipFile]::OpenRead($zip)
        try {
            [string[]]$names = @($z.Entries | ForEach-Object { $_.FullName -replace '^\./', '' })
            [Array]::Sort($names, [StringComparer]::Ordinal)
            $listing = ($names -join ' ')
            if ($listing -cne 'LICENSE README.md proj.exe') { Die "unexpected archive contents: $listing" }
            $entry = $z.Entries | Where-Object { ($_.FullName -replace '^\./', '') -ceq 'proj.exe' }
            New-Item -ItemType Directory -Force -Path $dest | Out-Null
            $new = Join-Path $dest 'proj.exe.new'
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $new, $true)
        } finally {
            $z.Dispose()
        }

        # a running proj.exe cannot be overwritten but can be renamed, so the old one moves aside first
        $exe = Join-Path $dest 'proj.exe'
        # an old copy still running stays locked, so each one moves aside under its own name and is swept when free
        Get-ChildItem -LiteralPath $dest -Filter 'proj.exe.old-*' -ErrorAction SilentlyContinue |
            ForEach-Object { Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue }
        $aside = Join-Path $dest ('proj.exe.old-' + [Guid]::NewGuid().ToString('N'))
        if (Test-Path -LiteralPath $exe) { Move-Item -LiteralPath $exe -Destination $aside }
        Move-Item -LiteralPath $new -Destination $exe -Force
        if (Test-Path -LiteralPath $aside) { Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue }

        $reported = try { & $exe --version 2>$null } catch { 'proj' }
        Say "installed $reported to $dest"

        # the raw value keeps %VAR% entries and the registry type unexpanded
        $envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        try {
            $userPath = [string]$envKey.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $parts = @($userPath -split ';' | Where-Object { $_ })
            $expanded = @($parts | ForEach-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') })
            if ($expanded -inotcontains $dest.TrimEnd('\')) {
                $kind = if ($userPath) { $envKey.GetValueKind('Path') } else { [Microsoft.Win32.RegistryValueKind]::ExpandString }
                $envKey.SetValue('Path', ((@($parts) + $dest) -join ';'), $kind)
                Add-Type -Namespace ProjInstall -Name Native -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
                $result = [UIntPtr]::Zero
                [void][ProjInstall.Native]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$result)
                $env:Path = "$env:Path;$dest"
                Say "added $dest to your user PATH; open a new terminal to pick it up"
            }
        } finally {
            $envKey.Close()
        }

        $winfsp = $null
        foreach ($k in 'HKLM:\SOFTWARE\WOW6432Node\WinFsp', 'HKLM:\SOFTWARE\WinFsp') {
            try { $winfsp = (Get-ItemProperty -LiteralPath $k -Name InstallDir -ErrorAction Stop).InstallDir; break } catch {}
        }
        if (-not $winfsp) {
            Say "'proj join' mounts through WinFsp, which is not installed:"
            Say '  winget install WinFsp.WinFsp   (or https://winfsp.dev/rel/)'
        }
        Say "run 'proj doctor' to check your environment"
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Install-Proj
