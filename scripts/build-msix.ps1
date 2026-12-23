# Packs the release binary into an MSIX for the Microsoft Store.
# Build it first WITHOUT the updater key (the Store delivers updates):
#   cd app; cargo tauri build --no-bundle
# The package is unsigned on purpose: the Store signs it after certification.
param(
  [Parameter(Mandatory)][ValidatePattern('^[1-9]\d*\.\d+\.\d+$')][string]$Version,
  # Folder with makeappx.exe and makepri.exe. Defaults to the newest Windows SDK.
  [string]$SdkBin
)
$ErrorActionPreference = 'Stop'

$tauri = Join-Path $PSScriptRoot '..\app\src-tauri' | Resolve-Path
$release = Join-Path $tauri 'target\release'
$layout = Join-Path $release 'msix'
$output = Join-Path $release "DevGitCenter_${Version}_x64.msix"

if (-not $SdkBin) {
  $SdkBin = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\10.*\x64\makeappx.exe" |
    Sort-Object { [version]$_.Directory.Parent.Name } | Select-Object -Last 1 -ExpandProperty DirectoryName
  if (-not $SdkBin) { throw 'Windows SDK not found. Install it or pass -SdkBin.' }
}

if (Test-Path $layout) { Remove-Item $layout -Recurse -Force }
$assets = New-Item -ItemType Directory -Force (Join-Path $layout 'Assets')
Copy-Item (Join-Path $release 'app.exe') $layout
# GNU toolchain builds load this at runtime; MSVC builds link it statically.
$loader = Join-Path $release 'WebView2Loader.dll'
if (Test-Path $loader) { Copy-Item $loader $layout }

$icons = Join-Path $tauri 'icons'
Copy-Item "$icons\StoreLogo.png", "$icons\Square150x150Logo.png", "$icons\Square44x44Logo.png" $assets
# Unplated variants stop Windows drawing a coloured tile behind the taskbar icon.
@{ 32 = '32x32.png'; 44 = 'Square44x44Logo.png'; 256 = '128x128@2x.png' }.GetEnumerator() | ForEach-Object {
  Copy-Item (Join-Path $icons $_.Value) "$assets\Square44x44Logo.targetsize-$($_.Key)_altform-unplated.png"
}

# The Store requires the fourth version part to be 0.
[xml]$manifest = Get-Content (Join-Path $tauri 'msix\AppxManifest.xml') -Raw
$manifest.Package.Identity.Version = "$Version.0"
$manifest.Save((Join-Path $layout 'AppxManifest.xml'))

$priConfig = Join-Path $release 'priconfig.xml'
& "$SdkBin\makepri.exe" createconfig /cf $priConfig /dq en-US /o | Out-Null
if ($LASTEXITCODE) { throw "makepri createconfig failed ($LASTEXITCODE)" }
& "$SdkBin\makepri.exe" new /pr $layout /cf $priConfig /of "$layout\resources.pri" /o | Out-Null
if ($LASTEXITCODE) { throw "makepri new failed ($LASTEXITCODE)" }
& "$SdkBin\makeappx.exe" pack /d $layout /p $output /o
if ($LASTEXITCODE) { throw "makeappx failed ($LASTEXITCODE)" }
Write-Host "Created $output"
