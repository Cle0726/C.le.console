# Only run inside a disposable Windows runner. Exercise an actual released proxy.
param([Parameter(Mandatory)][string]$Installer, [switch]$Probe)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:CLE_RUNNER_ENV -ne 'github-hosted') {
    throw 'Requires a fresh GitHub-hosted Windows VM'
}
$root = Join-Path $env:RUNNER_TEMP ("睡不醒的懒羊羊 升级验证 " + [guid]::NewGuid().ToString('N'))
$null = New-Item -Type Directory $root
$dir = Join-Path $root 'C.le.控制台'
$main = Join-Path $dir 'C.le.控制台.exe'
$proxy = Join-Path $dir 'cle-cliproxy.exe'
$old = Join-Path $root 'baseline.exe'
$env:CLE_CONSOLE_DATA_DIR = Join-Path $root 'test-profile'
$env:TAURI_SIGNING_PRIVATE_KEY = $null
$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $null
$Installer = (Resolve-Path $Installer).Path
function Invoke-Setup([string]$File, [string]$Flags, [switch]$ExpectBlocked) {
    $process = Start-Process -FilePath $File -ArgumentList "$Flags /D=$dir" -PassThru
    if (!$process.WaitForExit(120000)) {
        $process.Kill()
        throw "Installer timed out ($Flags)"
    }
    if ($ExpectBlocked) {
        if ($process.ExitCode -eq 0) { throw 'Installer unexpectedly succeeded with a locked file' }
    } elseif ($process.ExitCode -ne 0) { throw "Setup failed ($Flags): $($process.ExitCode)" }
}
function Start-TestProxy([string]$Exe, [int]$Port) {
    $config = Join-Path $root "$Port.yaml"
    $manifest = Join-Path $root "$Port.json"
    $auth = New-Item -ItemType Directory -Path (Join-Path $root "auth-$Port")
    @"
host: '127.0.0.1'
port: $Port
auth-dir: '$($auth.FullName)'
api-keys: ['local-fixture']
remote-management:
  disable-control-panel: true
"@ | Set-Content $config -Encoding utf8NoBOM
    '{}' | Set-Content $manifest -Encoding utf8NoBOM
    $child = Start-Process -FilePath $Exe -WorkingDirectory $root -ArgumentList @('--config',('"'+$config+'"'),'--manifest',('"'+$manifest+'"')) -PassThru
    for ($i = 0; $i -lt 60; $i++) {
        if ($child.HasExited) { throw "Test proxy exited: $($child.ExitCode)" }
        $socket = [Net.Sockets.TcpClient]::new()
        try { $socket.Connect('127.0.0.1',$Port); return $child }
        catch { Start-Sleep -Milliseconds 250 }
        finally { $socket.Dispose() }
    }
    throw 'Old proxy did not start listening'
}
Invoke-WebRequest -Uri 'https://github.com/Cle0726/C.le.console/releases/download/v1.1.64/C.le.console_1.1.64_x64_setup.exe' -OutFile $old -MaximumRetryCount 3
if ((Get-FileHash $old).Hash -ne 'aff74e40537851d1a99f4a48a3fb6d7d5ebfb17f1d2233a81389d0e3d6680b96') { throw 'Baseline digest mismatch' }
Invoke-Setup $old '/S /NS'
$before = (Get-FileHash $main).Hash
$outside = Join-Path $root 'cle-cliproxy.exe'
Copy-Item $proxy $outside
$other = Start-TestProxy $outside 38121
try {
    $sentinel = Join-Path $dir 'keep.txt'
    'retained' | Set-Content $sentinel
    $child = Start-TestProxy $proxy 38122
    $locked = $false
    try { [IO.File]::Open($proxy, 'Open', 'Write', 'ReadWrite').Dispose() }
    catch [IO.IOException] { $locked = $true }
    catch [UnauthorizedAccessException] { $locked = $true }
    if (!$locked) { throw 'Did not reproduce original file lock' }
    Write-Host 'REPRODUCED: 1.1.64 proxy listening, Windows denies file replacement'
    $lock = [IO.File]::Open($proxy,'Open','Read','Read')
    try {
        Invoke-Setup $Installer '/S /UPDATE /NS' -ExpectBlocked
        if (!$child.WaitForExit(5000)) { throw 'Orphan proxy was not stopped' }
        if ((Get-FileHash $main).Hash -ne $before -or (Test-Path "$dir/test-ok")) { throw 'Partial update' }
        Write-Host 'PASS: foreign lock stopped installation before copying'
    } finally { $lock.Dispose() }
    $child = Start-TestProxy $proxy 38123
    Invoke-Setup $Installer '/S /NS'
    if (!$child.WaitForExit(5000) -or $other.HasExited) { throw 'Wrong process targeted' }
    if ($Probe) {
        if (!(Test-Path "$dir/test-ok")) { throw 'Probe did not reach copy stage' }
    } else {
        if ((Get-FileHash $main).Hash -eq $before) { throw 'Application not replaced' }
        $version = (Get-Content package.json -Raw | ConvertFrom-Json).version
        if (!(Get-Item $main).VersionInfo.ProductVersion.StartsWith($version)) { throw 'Unexpected installed version' }
        foreach ($item in (Get-Content src-tauri/tauri.windows.conf.json -Raw | ConvertFrom-Json).bundle.externalBin) {
            $base = Split-Path $item -Leaf
            $source = Join-Path 'src-tauri' "$item-x86_64-pc-windows-msvc.exe"
            if ((Get-FileHash "$dir/$base.exe").Hash -ne (Get-FileHash $source).Hash) { throw "Wrong binary: $base" }
        }
    }
    Write-Host 'PASS: direct install, exact path cleanup, same-name proxy outside installation survived'
    if (!$Probe) {
        $current = (Get-FileHash $main).Hash
        Invoke-Setup $old '/S /UPDATE /NS'
        if ((Get-FileHash $main).Hash -ne $before) { throw 'Failed to restore old baseline' }
        $child = Start-TestProxy $proxy 38124
        Invoke-Setup $Installer '/P /R /UPDATE /ARGS'
        if (!$child.WaitForExit(5000) -or $other.HasExited -or (Get-FileHash $main).Hash -ne $current) { throw 'Passive upgrade failed' }
        Start-Sleep -Seconds 10
        $app = Get-Process -Name 'C.le.控制台' -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $main }
        if (!$app) { throw 'Updated app did not restart' }
        Write-Host 'PASS: passive update from 1.1.64, app restarted'
        $app | Stop-Process
    }
    if ((Get-Content $sentinel) -ne 'retained') { throw 'Unrelated file removed' }
    Write-Host 'PASS: unrelated data preserved'
} finally {
    if ($child -and !$child.HasExited) { $child.Kill() }
    if (!$other.HasExited) { $other.Kill() }
}
