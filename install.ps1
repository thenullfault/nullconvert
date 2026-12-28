# Installs nullconvert to %LOCALAPPDATA%\Programs\nullconvert and adds it to your PATH.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$repo = if ($env:NULLCONVERT_REPO) { $env:NULLCONVERT_REPO } else { 'thenullfault/nullconvert' }
$dir = Join-Path $env:LOCALAPPDATA 'Programs\nullconvert'
$file = 'nullconvert-x86_64-pc-windows-msvc.zip'
$base = "https://github.com/$repo/releases/latest/download"
$zip = Join-Path $env:TEMP $file

Invoke-WebRequest "$base/$file" -OutFile $zip -UseBasicParsing
$sums = "$zip.sums"
Invoke-WebRequest "$base/SHA256SUMS" -OutFile $sums -UseBasicParsing
$expected = ((Get-Content $sums | Where-Object { $_ -like "*$file" }) -split '\s+')[0]
if ((Get-FileHash $zip -Algorithm SHA256).Hash -ne $expected) { throw 'The download is damaged. Please try again.' }
Expand-Archive $zip -DestinationPath $dir -Force
Remove-Item $zip, $sums

$path = [Environment]::GetEnvironmentVariable('Path', 'User')
if (($path -split ';') -notcontains $dir) {
    [Environment]::SetEnvironmentVariable('Path', (@($path, $dir) | Where-Object { $_ }) -join ';', 'User')
}
$env:Path += ";$dir"
Write-Host 'Installed. Run: nullconvert spotify deezer'
