# Install Atom for the current Windows user. No administrator access needed.
& {
    $ErrorActionPreference = 'Stop'
    # Windows PowerShell 5.1's progress bar slows downloads to a crawl, and older
    # .NET defaults can't negotiate TLS 1.2 with GitHub.
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $version = '0.3.14'
    $base = "https://github.com/riz3y0/atom/releases/download/v$version"
    # x64 PowerShell emulated on ARM64 sees AMD64 in its own environment; the
    # machine-wide value in the registry names the native architecture.
    $arch = @($env:PROCESSOR_ARCHITEW6432, $env:PROCESSOR_ARCHITECTURE,
        (Get-ItemProperty -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment' -ErrorAction SilentlyContinue).PROCESSOR_ARCHITECTURE)
    try { $arch += [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() } catch {}
    $asset = if ($arch -contains 'ARM64') { 'atom-windows-arm64.exe' } else { 'atom-windows-x86_64.exe' }
    if (-not [Environment]::Is64BitOperatingSystem) { throw 'Atom needs 64-bit Windows.' }
    # Whether atom's release key signed $data. CI runs these lines too.
    $signed = { param([byte[]]$data, [byte[]]$signature)
        $key = New-Object Security.Cryptography.RSAParameters
        $key.Modulus = [Convert]::FromBase64String('zYpDvBko8ouUXBcBnFhKbckwq5I63msfOO2W0f6Q31sa+nJPPGSlmWZLKnbWJbJG2rhHnl4VxtjMLHlmY3IAPqQdAlDH5d+kIkdsORf2auBQEzuZ7WOl2b+acDMkCUCxdK+XnQA5o8u6cy1kiPl8aVLPc5Lz0Hx+xETFiblNW+d9net1KpRhHBoyvXO0VS0oRD1XSiWr90kHbhGthrDJhhQfCvcfCXk5hvfraD/a7wqKigpTtYFGhEjjO5kuj2FntjfggTIxIy0+H90gpjI3FnRO0p3hGeN+3mHiRPo2VRY9XVfFUMpwYKIQCB3flscl8oaq7LTeKfZevUqhl8X8BkooFUl5Q/mOw3wRplmkDaBp1GuUKAnlmOQO3kZ7z+12WzOUzX1wu9zzf+UaqWw++R94fjnsSAdGugd81txOSHPo5V7cTduIuARC99RDi/aDOwtT+GrNc8uuGkrJHgUz+GftApptL1MA/YIgggiaNjKOydVm3SxP3KormbRbtYL/')
        $key.Exponent = [byte[]](1, 0, 1)
        $rsa = New-Object Security.Cryptography.RSACryptoServiceProvider
        $rsa.ImportParameters($key)
        $rsa.VerifyData($data, 'SHA256', $signature)
    }
    $dir = if ($env:ATOM_INSTALL_DIR) { $env:ATOM_INSTALL_DIR } else { Join-Path $HOME '.local\bin' }
    if (-not [IO.Path]::IsPathRooted($dir)) { throw 'ATOM_INSTALL_DIR must be an absolute path.' }
    [IO.Directory]::CreateDirectory($dir) | Out-Null
    $target = Join-Path $dir 'atom.exe'
    $tmp = Join-Path $dir ([guid]::NewGuid().ToString() + '.exe')
    try {
        $manifest = (Invoke-WebRequest -UseBasicParsing "$base/SHA256SUMS").Content
        if ($manifest -is [string]) { $manifest = [Text.Encoding]::UTF8.GetBytes($manifest) }
        $signature = (Invoke-WebRequest -UseBasicParsing "$base/SHA256SUMS.sig").Content
        if (-not (& $signed $manifest $signature)) { throw "SHA256SUMS isn't signed by Atom's release key." }
        $manifest = [Text.Encoding]::UTF8.GetString($manifest)
        $pattern = '(?m)^([a-fA-F0-9]{64}) +'+[regex]::Escape($asset)+'\r?$'
        if ($manifest -notmatch $pattern) { throw 'Missing checksum for Atom.' }
        $expected = $Matches[1]
        Invoke-WebRequest -UseBasicParsing "$base/$asset" -OutFile $tmp
        if ((Get-FileHash -LiteralPath $tmp -Algorithm SHA256).Hash -ne $expected) { throw 'Checksum mismatch.' }
        if ((& $tmp --version) -ne "atom $version") { throw 'Unexpected Atom version.' }
        # A running atom.exe can't be overwritten or deleted, but it can be renamed.
        Get-ChildItem -LiteralPath $dir -Filter 'atom.old*.exe' -ErrorAction SilentlyContinue |
            ForEach-Object { Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue }
        $old = Join-Path $dir ('atom.old-' + [guid]::NewGuid().ToString('N') + '.exe')
        if ([IO.File]::Exists($target)) { [IO.File]::Move($target, $old) }
        try { [IO.File]::Move($tmp, $target) }
        catch { if ([IO.File]::Exists($old)) { [IO.File]::Move($old, $target) }; throw }
        Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
    } finally {
        if ([IO.File]::Exists($tmp)) { [IO.File]::Delete($tmp) }
    }
    $norm = { param($p) $p.Trim().TrimEnd('\').ToLowerInvariant() }
    # Read and write the raw registry value so entries like %USERPROFILE%\x stay unexpanded.
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    try {
        $userPath = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $entries = @($userPath -split ';' | Where-Object { $_ })
        $expanded = @($entries | ForEach-Object { & $norm ([Environment]::ExpandEnvironmentVariables($_)) })
        if ($expanded -notcontains (& $norm $dir)) {
            $key.SetValue('Path', ((@($entries) + $dir) -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
            # Setting any user variable broadcasts the change, so new terminals see the PATH.
            [Environment]::SetEnvironmentVariable('ATOM_INSTALL_REFRESH', '1', 'User')
            [Environment]::SetEnvironmentVariable('ATOM_INSTALL_REFRESH', $null, 'User')
            Write-Host "Added $dir to your user PATH."
        }
    } finally { $key.Close() }
    if (-not (($env:Path -split ';') | Where-Object { $_ -and (& $norm $_) -eq (& $norm $dir) })) { $env:Path = "$dir;$env:Path" }
    Write-Host "Installed Atom $version in $dir. Run atom login, then atom."
}
