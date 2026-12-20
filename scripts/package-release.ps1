$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
$root = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $root 'Cargo.toml'
$versionMatch = Select-String -LiteralPath $manifest -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $versionMatch) { throw "version not found in $manifest" }
$version = $versionMatch.Matches[0].Groups[1].Value
$releaseName = "dsh-web-launcher-$version"
$src = Join-Path $root "release\$releaseName"
$dst = Join-Path $root "release\$releaseName-win-x64.zip"
if (-not (Test-Path -LiteralPath $src)) { throw "source missing: $src" }
$exe = Join-Path $src 'dsh-web-launcher.exe'
if (-not (Test-Path -LiteralPath $exe)) { throw "release exe missing: $exe" }
$exeVersion = (@(& $exe --version) -join ' ').Trim()
if ($LASTEXITCODE -ne 0 -or $exeVersion -notmatch ('\b' + [regex]::Escape($version) + '\b')) {
  throw "release exe version mismatch: Cargo.toml is $version, exe reports '$exeVersion' ($exe)"
}

# Package only the versioned staging directory; never touch legacy release/dsh-web-launcher or old archives.
# Since 0.1.3 the frontend is embedded in the exe; remove stale web/ only under this versioned directory.
$legacyWeb = Join-Path $src 'web'
if (Test-Path -LiteralPath $legacyWeb) { Remove-Item -LiteralPath $legacyWeb -Recurse -Force }
if (Test-Path -LiteralPath $legacyWeb) { throw "release directory must not contain web/: $legacyWeb" }

# Input methods (e.g. Sogou) may leave debug.log in the working directory; never ship it.
$imeLogs = @((Join-Path $src 'debug.log'), (Join-Path $root 'debug.log'))
foreach ($log in $imeLogs) { if (Test-Path -LiteralPath $log) { Remove-Item -LiteralPath $log -Force } }

function Unblock-ReleaseFile([string]$Path) {
  Unblock-File -LiteralPath $Path -ErrorAction Stop
  $zone = Get-Item -LiteralPath $Path -Stream * -ErrorAction SilentlyContinue | Where-Object { $_.Stream -eq 'Zone.Identifier' }
  if ($zone) { Remove-Item -LiteralPath ($Path + ':Zone.Identifier') -Force -ErrorAction SilentlyContinue }
}

# Clear Mark-of-the-Web (Zone.Identifier) from every staged release file.
Get-ChildItem -LiteralPath $src -Recurse -File | ForEach-Object { Unblock-ReleaseFile $_.FullName }

if (Test-Path -LiteralPath $dst) { Remove-Item -LiteralPath $dst -Force }
[IO.Compression.ZipFile]::CreateFromDirectory($src, $dst, [IO.Compression.CompressionLevel]::Optimal, $false)
Unblock-ReleaseFile $dst

$stillBlocked = @()
Get-ChildItem -LiteralPath $src -Recurse -File | ForEach-Object {
  if (Get-Item -LiteralPath $_.FullName -Stream 'Zone.Identifier' -ErrorAction SilentlyContinue) { $stillBlocked += $_.FullName }
}
if (Get-Item -LiteralPath $dst -Stream 'Zone.Identifier' -ErrorAction SilentlyContinue) { $stillBlocked += $dst }
if ($stillBlocked.Count -gt 0) { throw ('Zone.Identifier still present: ' + ($stillBlocked -join ', ')) }

$zip = [IO.Compression.ZipFile]::OpenRead($dst)
$entryNames = @()
try {
  $entryNames = @($zip.Entries | ForEach-Object { $_.FullName })
  $zip.Entries | ForEach-Object { Write-Output ($_.FullName + ' ' + $_.Length) }
} finally { $zip.Dispose() }
foreach ($required in @('dsh-web-launcher.exe', 'README.md')) {
  if ($entryNames -notcontains $required) { throw "release zip missing $required" }
}
$webEntries = @($entryNames | Where-Object { $_ -match '^web(/|$)' })
if ($webEntries.Count -gt 0) { throw ('release zip must not contain web/ entries: ' + ($webEntries -join ', ')) }
$fi = Get-Item -LiteralPath $dst
$sha = (Get-FileHash -LiteralPath $dst -Algorithm SHA256).Hash.ToLower()
Write-Output ('VERSION ' + $version + ' (' + $exeVersion + ')')
Write-Output ('ZIP ' + $fi.Length + ' bytes sha256=' + $sha)
Write-Output 'MOTW: none (Zone.Identifier absent on release files and zip)'
