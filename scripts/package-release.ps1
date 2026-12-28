$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
$root = Split-Path -Parent $PSScriptRoot

$contract = Join-Path $root 'scripts\release\package-contract.mjs'
if (-not (Test-Path -LiteralPath $contract)) { throw "release contract missing: $contract" }
if (-not (Get-Command node -ErrorAction SilentlyContinue)) { throw 'node is required to package the release (Node.js 20+)' }

function Invoke-Contract {
  param([string[]]$ContractArgs)
  $output = & node $contract @ContractArgs
  if ($LASTEXITCODE -ne 0) { throw ('release contract failed: node scripts/release/package-contract.mjs ' + ($ContractArgs -join ' ')) }
  return ($output | Out-String).Trim()
}

$manifest = Join-Path $root 'Cargo.toml'
$versionMatch = Select-String -LiteralPath $manifest -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $versionMatch) { throw "version not found in $manifest" }
$version = $versionMatch.Matches[0].Groups[1].Value

# 发行平台与布局唯一由 scripts/release/package-contract.mjs 提供，脚本内不再硬编码平台名、文件名或标记字段。
$platform = Invoke-Contract @('platform', '--os', 'windows', '--arch', 'x64')
$releaseName = Invoke-Contract @('staging-dir-name', '--version', $version, '--platform', $platform)
$packageName = Invoke-Contract @('package-name', '--version', $version, '--platform', $platform)
$exeName = Invoke-Contract @('field', '--platform', $platform, '--name', 'executableRelative')
$markerName = Invoke-Contract @('field', '--platform', $platform, '--name', 'markerRelative')
$entrypoint = Invoke-Contract @('field', '--platform', $platform, '--name', 'entrypoint')
$src = Join-Path $root ("release\" + $releaseName)
$dst = Join-Path $root ("release\" + $packageName)
if (-not (Test-Path -LiteralPath $src)) { throw "source missing: $src" }
$exe = Join-Path $src $exeName
if (-not (Test-Path -LiteralPath $exe)) { throw "release exe missing: $exe" }
$readme = Join-Path $src 'README.md'
if (-not (Test-Path -LiteralPath $readme)) { throw "release README missing: $readme" }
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

# 受管安装根标记必须按契约生成或覆盖，确保 zip 根含 launcher-install.json 且字段与版本/平台/入口一致。
$marker = Join-Path $src $markerName
Invoke-Contract @('write-marker', '--version', $version, '--platform', $platform, '--out', $marker) | Out-Null
if (-not (Test-Path -LiteralPath $marker)) { throw "release marker missing: $marker" }
$markerJson = Get-Content -LiteralPath $marker -Raw | ConvertFrom-Json
if ($markerJson.version -ne $version -or $markerJson.platform -ne $platform -or $markerJson.entrypoint -ne $entrypoint -or $markerJson.managed -ne $true) {
  throw "release marker mismatch: $marker"
}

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

# 通过包契约校验 zip 条目清单、必需文件、禁止 web/ 条目与受管安装标记，避免脚本自身维护第二份规则。
$entriesFile = [IO.Path]::GetTempFileName()
$markerExtract = Join-Path ([IO.Path]::GetTempPath()) ('launcher-install-' + [Guid]::NewGuid().ToString('N') + '.json')
try {
  [IO.File]::WriteAllLines($entriesFile, [string[]]$entryNames, (New-Object System.Text.UTF8Encoding($false)))
  if ($entryNames -notcontains $markerName) { throw "release zip missing $markerName" }
  # 从 zip 中读取真实 marker 内容做契约校验（而非直接信任 staging 里的那份）。
  $zipRead = [IO.Compression.ZipFile]::OpenRead($dst)
  try {
    $markerEntry = $zipRead.Entries | Where-Object { $_.FullName -eq $markerName } | Select-Object -First 1
    if (-not $markerEntry) { throw "release zip missing $markerName" }
    $reader = New-Object System.IO.StreamReader($markerEntry.Open())
    try { $markerText = $reader.ReadToEnd() } finally { $reader.Dispose() }
  } finally { $zipRead.Dispose() }
  [IO.File]::WriteAllText($markerExtract, $markerText, (New-Object System.Text.UTF8Encoding($false)))
  Invoke-Contract @('verify-archive', '--platform', $platform, '--version', $version, '--entries-file', $entriesFile, '--marker-file', $markerExtract) | Out-Null
} finally {
  if (Test-Path -LiteralPath $entriesFile) { Remove-Item -LiteralPath $entriesFile -Force -ErrorAction SilentlyContinue }
  if (Test-Path -LiteralPath $markerExtract) { Remove-Item -LiteralPath $markerExtract -Force -ErrorAction SilentlyContinue }
}

$fi = Get-Item -LiteralPath $dst
$sha = (Get-FileHash -LiteralPath $dst -Algorithm SHA256).Hash.ToLower()
Write-Output ('VERSION ' + $version + ' (' + $exeVersion + ')')
Write-Output ('PLATFORM ' + $platform)
Write-Output ('ZIP ' + $fi.Length + ' bytes sha256=' + $sha)
Write-Output 'MOTW: none (Zone.Identifier absent on release files and zip)'
