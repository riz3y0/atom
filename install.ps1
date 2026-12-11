# Install Atom for the current Windows user. No administrator access needed.
& {
    $ErrorActionPreference = 'Stop'
    $version = '0.1.0'
    $base = "https://github.com/riz3y0/atom/releases/download/v$version"
    $asset = 'atom-windows-x86_64.exe'
    if (-not [Environment]::Is64BitOperatingSystem) { throw 'Atom needs 64-bit Windows.' }
    $dir = if ($env:ATOM_INSTALL_DIR) { $env:ATOM_INSTALL_DIR } else { Join-Path $HOME '.local\bin' }
    if (-not [IO.Path]::IsPathRooted($dir)) { throw 'ATOM_INSTALL_DIR must be an absolute path.' }
    [IO.Directory]::CreateDirectory($dir) | Out-Null
    $target = Join-Path $dir 'atom.exe'
    $tmp = Join-Path $dir ([guid]::NewGuid().ToString() + '.exe')
    try {
        $manifest = (Invoke-WebRequest -UseBasicParsing "$base/SHA256SUMS").Content
        if ($manifest -is [byte[]]) { $manifest = [Text.Encoding]::UTF8.GetString($manifest) }
        $pattern = '(?m)^([a-fA-F0-9]{64}) +'+[regex]::Escape($asset)+'\r?$'
        if ($manifest -notmatch $pattern) { throw 'Missing checksum for Atom.' }
        $expected = $Matches[1]
        Invoke-WebRequest -UseBasicParsing "$base/$asset" -OutFile $tmp
        if ((Get-FileHash -LiteralPath $tmp -Algorithm SHA256).Hash -ne $expected) { throw 'Checksum mismatch.' }
        if ((& $tmp --version) -ne "atom $version") { throw 'Unexpected Atom version.' }
        if ([IO.File]::Exists($target)) { [IO.File]::Replace($tmp, $target, [System.Management.Automation.Language.NullString]::Value) }
        else { [IO.File]::Move($tmp, $target) }
    } finally {
        if ([IO.File]::Exists($tmp)) { [IO.File]::Delete($tmp) }
    }
    if ($dir -notin ($env:Path -split ';')) { $env:Path = "$dir;$env:Path" }
    Write-Host "Installed Atom $version in $dir. Run atom login, then atom."
    Write-Host 'Add that directory to your user PATH to use Atom in future terminals.'
}
