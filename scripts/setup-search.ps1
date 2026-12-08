$ErrorActionPreference = 'Stop'
$version = '15.2.0'
# The archive's SHA-256, pinned here and recorded in resources/search/VERSION.txt. The download is
# checked against this value, never against a checksum fetched from the same release: a replaced
# release asset would bring its own matching checksum. Raising $version means updating this hash
# from an independent source.
$expected = '71b2fef860abe467217a538ff31de02f5258807c0129f771846f87bd029aafc5'
$asset = "ripgrep-$version-x86_64-pc-windows-msvc.zip"
$base = "https://github.com/BurntSushi/ripgrep/releases/download/$version"
$destination = Join-Path $PSScriptRoot '../src-tauri/resources/search'
New-Item -ItemType Directory -Force -Path $destination | Out-Null
$archive = Join-Path $destination $asset
if (!(Test-Path -LiteralPath $archive)) { Invoke-WebRequest "$base/$asset" -OutFile $archive -UseBasicParsing }
$checksum = (Invoke-WebRequest "$base/$asset.sha256" -UseBasicParsing).Content
if ($checksum -is [byte[]]) { $checksum = [Text.Encoding]::UTF8.GetString($checksum) }
$expected = [regex]::Match($checksum, '(?i)\b[0-9a-f]{64}\b').Value
if (!$expected) { throw "Invalid upstream checksum: $checksum" }
if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne $expected) { throw 'ripgrep checksum mismatch' }
Expand-Archive -LiteralPath $archive -DestinationPath $destination -Force
$extracted = Join-Path $destination "ripgrep-$version-x86_64-pc-windows-msvc"
Copy-Item -LiteralPath (Join-Path $extracted 'rg.exe') -Destination $destination
# The licences and VERSION.txt are tracked with LF endings (.gitattributes); written the same way
# here, so running this script leaves the working tree clean.
$utf8 = New-Object Text.UTF8Encoding($false)
foreach ($name in 'COPYING', 'LICENSE-MIT', 'UNLICENSE') {
  $text = [IO.File]::ReadAllText((Join-Path $extracted $name)) -replace "`r`n", "`n"
  [IO.File]::WriteAllText((Join-Path $destination $name), $text, $utf8)
}
[IO.File]::WriteAllText((Join-Path $destination 'VERSION.txt'), "$version`nSHA256 archive: $expected`n$base/$asset`n", $utf8)
Remove-Item -LiteralPath $archive
Write-Output "Packaged ripgrep $version (verified SHA256)"
