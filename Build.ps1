param(
    [string]$Work = (Join-Path $env:TEMP "VIctory-Tour30-build"),
    [string]$Output = (Join-Path $PSScriptRoot "dist\GTA6-4K-Tour-Launcher.exe")
)
$ErrorActionPreference = "Stop"
$Work = [IO.Path]::GetFullPath($Work)
$payload = Join-Path $Work "payload"
foreach ($sub in @("engine","host","python","sample-saves","licenses")) {
    [IO.Directory]::CreateDirectory((Join-Path $payload $sub)) | Out-Null
}
function Dependency($Name,$Address,$Digest) {
    $file = Join-Path $Work $Name
    if (!(Test-Path $file)) { Invoke-WebRequest -UseBasicParsing $Address -OutFile $file }
    if ((Get-FileHash $file).Hash -ne $Digest) { throw "Unexpected SHA-256 for $Name" }
    return $file
}
$env:CARGO_TARGET_DIR = Join-Path $Work "target"
$env:VICTORY_BUILD_NAME = "Tour-3.0-Public"
# Keep workstation paths out of Rust panic locations and the PE debug record.
$cargoRoot = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
$rustupRoot = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE ".rustup" }
$rendererRoot = (Resolve-Path (Join-Path $PSScriptRoot "renderer")).Path
$remaps = @(
    "--remap-path-prefix=$env:USERPROFILE=/home/builder",
    "--remap-path-prefix=$cargoRoot=/cargo",
    "--remap-path-prefix=$rustupRoot=/rustup",
    "--remap-path-prefix=$PSScriptRoot=/tour",
    "--remap-path-prefix=$rendererRoot=/tour/renderer",
    "--remap-path-prefix=$Work=/build"
)
$env:CARGO_ENCODED_RUSTFLAGS = (@($remaps) + @("-C", "link-arg=/PDBALTPATH:%_PDB%")) -join [char]31
Push-Location (Join-Path $PSScriptRoot "renderer")
try {
    cargo build --locked --profile diag -p victory --features diagnostics
    if ($LASTEXITCODE) { throw "Rust build failed" }
} finally { Pop-Location }
Copy-Item "$env:CARGO_TARGET_DIR\diag\victory.exe" "$payload\engine\victory.exe"
$vswhere = Join-Path ([Environment]::GetFolderPath("ProgramFilesX86")) "Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products "*" -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw "Install Visual Studio C++ desktop build tools." }
$cmdFile = Join-Path $Work "build-host.cmd"
@(
    "@echo off",
    ('call "{0}\VC\Auxiliary\Build\vcvars64.bat" >nul' -f $vs),
    'if errorlevel 1 exit /b 1',
    ('cl.exe /nologo /std:c++17 /O2 /MT /EHsc /utf-8 "{0}\host\offline-run.cpp" /Fe:"{1}\offline-run.exe" /Fo:"{2}\offline-run.obj"' -f $PSScriptRoot,$payload,$Work)
) | Set-Content -Encoding Default $cmdFile
& $cmdFile
if ($LASTEXITCODE) { throw "AppContainer helper build failed" }
$py = Dependency "python-3.12.10-embed-amd64.zip" "https://www.python.org/ftp/python/3.12.10/python-3.12.10-embed-amd64.zip" "4ACBED6DD1C744B0376E3B1CF57CE906F9DC9E95E68824584C8099A63025A3C3"
$sdl = Dependency "SDL3-3.4.20-win32-x64.zip" "https://github.com/libsdl-org/SDL/releases/download/release-3.4.20/SDL3-3.4.20-win32-x64.zip" "368BED8B24E44AD9EA372990814F2343FCFB9E468ABB7F8F4A3BC146C7304752"
Add-Type -AssemblyName System.IO.Compression.FileSystem
Expand-Archive -LiteralPath $py -DestinationPath "$payload\python" -Force
$archive = [IO.Compression.ZipFile]::OpenRead($sdl)
try { [IO.Compression.ZipFileExtensions]::ExtractToFile($archive.GetEntry("SDL3.dll"),"$payload\host\SDL3.dll",$true) } finally { $archive.Dispose() }
if ((Get-FileHash "$payload\host\SDL3.dll").Hash -ne "66844F10251CC1C10619ED5D8E4E3224F564900EE6D69BA87D63DE782ADDAE40") { throw "Unexpected SDL3.dll" }
foreach ($name in @("defaults.json","settings.xml","title.json","session.py","switch_pro.py","pipeline_prep.py","cheats.txt")) { Copy-Item "$PSScriptRoot\host\$name" "$payload\host\" }
Copy-Item "$PSScriptRoot\renderer\bindings.ini" "$payload\host\"
Copy-Item "$PSScriptRoot\renderer\scripts\get-nvidia-sdks.ps1" "$payload\host\"
Copy-Item "$PSScriptRoot\host\SDL-LICENSE.txt","$PSScriptRoot\host\THIRD-PARTY.txt","$PSScriptRoot\LICENSE","$PSScriptRoot\NOTICE.md" "$payload\licenses\"
Copy-Item "$PSScriptRoot\README.md" "$payload\"
foreach ($name in @("day-road","night-road","cheat-visit","beach","airport")) { Copy-Item "$PSScriptRoot\sample-saves\$name.zip" "$payload\sample-saves\" }
$zip = Join-Path $Work "payload.zip"
# Build an explicit manifest so leftovers in a reused working directory cannot enter a release.
$files = @("engine/victory.exe","offline-run.exe","README.md","licenses/SDL-LICENSE.txt","licenses/THIRD-PARTY.txt","licenses/LICENSE","licenses/NOTICE.md")
$files += @("defaults.json","settings.xml","title.json","session.py","switch_pro.py","pipeline_prep.py","cheats.txt","SDL3.dll","get-nvidia-sdks.ps1") | ForEach-Object { "host/$_" }
$files += "host/bindings.ini"
$files += @("day-road","night-road","cheat-visit","beach","airport") | ForEach-Object { "sample-saves/$_.zip" }
$archive = [IO.Compression.ZipFile]::OpenRead($py)
try { $files += $archive.Entries | Where-Object { $_.Name } | ForEach-Object { "python/$($_.FullName)" } } finally { $archive.Dispose() }
$filesList = Join-Path $Work "payload.files"
[IO.File]::WriteAllLines($filesList,[string[]]@($files | ForEach-Object { (Get-FileHash (Join-Path $payload $_)).Hash + "  " + $_ }))
$stream = [IO.File]::Open($zip,[IO.FileMode]::Create)
try {
    $z = New-Object IO.Compression.ZipArchive($stream,[IO.Compression.ZipArchiveMode]::Create)
    try { foreach ($relative in $files) { [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($z,(Join-Path $payload $relative),$relative) | Out-Null } } finally { $z.Dispose() }
} finally { $stream.Dispose() }
$id = Join-Path $Work "payload.id"
[IO.File]::WriteAllText($id,(Get-FileHash $zip).Hash.Substring(0,16))
$fx = Join-Path $env:WINDIR "Microsoft.NET\Framework64\v4.0.30319"
$ui = Join-Path $PSScriptRoot "launcher"
[IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($Output))) | Out-Null
$refs = @("WindowsBase","PresentationCore","PresentationFramework") | ForEach-Object { "/reference:$fx\WPF\$_.dll" }
$refs += @("System.Xaml","System.Drawing","System.Windows.Forms","System.Web.Extensions","System.Xml.Linq","System.IO.Compression","System.IO.Compression.FileSystem") | ForEach-Object { "/reference:$fx\$_.dll" }
& "$fx\csc.exe" /nologo /target:winexe /platform:x64 /optimize+ /codepage:65001 @refs "/win32icon:$ui\SightseeingLauncher.ico" "/win32manifest:$ui\SightseeingLauncher.manifest" "/resource:$ui\Launcher.xaml,Launcher.xaml" "/resource:$ui\SightseeingSunset.jpg,Sunset.jpg" "/resource:$id,Payload.id" "/resource:$filesList,Payload.files" "/resource:$zip,Payload.zip" "/out:$Output" "$ui\Launcher.cs" "$ui\LauncherBindings.cs"
if ($LASTEXITCODE) { throw "Launcher build failed" }
Get-FileHash $Output