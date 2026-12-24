[CmdletBinding()]
param(
    [Parameter(Mandatory=$true)][string]$OutputDirectory,
    [Parameter(Mandatory=$true)][string]$BuiltExecutable
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$out = [IO.Path]::GetFullPath($OutputDirectory)
if (Test-Path -LiteralPath $out) { throw "Output directory must not exist: $out" }
$stage = Join-Path $out 'stage'
$assets = Join-Path $stage 'Assets'
New-Item -ItemType Directory -Path $assets -Force | Out-Null

$identityName = 'LanceOsom.CursorPop-ShaketoFindCursor'
$publisher = 'CN=DC6408B8-6E55-4D91-9655-E697797980D1'
$version = '1.0.1.0'
$pfn = 'LanceOsom.CursorPop-ShaketoFindCursor_kc9h8xtxswwya'
$sourceExe = (Resolve-Path -LiteralPath $BuiltExecutable).Path
$expectedHash = (Get-FileHash -LiteralPath $sourceExe -Algorithm SHA256).Hash
$sourceCommit = (& git -C $repo rev-parse HEAD).Trim()
if ($LASTEXITCODE -ne 0 -or $sourceCommit -cnotmatch '^[0-9a-f]{40}$') { throw 'Unable to resolve source commit' }
$exe = Join-Path $stage 'cursorpop.exe'
$manifest = Join-Path $stage 'AppxManifest.xml'
$icon = Join-Path $repo 'assets\cursorpop.ico'
$expectedIconBlob = '7cbf8f08e570aea42a566ad27987f2b20f146621'

function Assert-Hash([string]$Path, [string]$Expected) {
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
    Write-Host "SHA256 $actual $Path"
    if ($actual -cne $Expected) { throw "SHA256 mismatch: $Path" }
}
function Invoke-Native {
    param([string]$Command, [string[]]$Arguments)
    Write-Host "$Command $($Arguments -join ' ')"
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Command failed: $LASTEXITCODE" }
}
function Find-SdkTool([string]$Name) {
    $sdk = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    $tools = @(Get-ChildItem -LiteralPath $sdk -Directory | Where-Object Name -Match '^\d+\.\d+\.\d+\.\d+$' | Sort-Object { [version]$_.Name } -Descending | ForEach-Object { Join-Path $_.FullName "x64\$Name" } | Where-Object { Test-Path -LiteralPath $_ })
    if ($tools.Count -eq 0) { throw "Windows SDK tool not installed: $Name" }
    return $tools[0]
}

Get-CimInstance Win32_OperatingSystem | Select-Object Caption, Version, OSArchitecture | Format-List
Write-Host "Source commit: $sourceCommit"
Write-Host "Source-built x64 candidate: $sourceExe"
Copy-Item -LiteralPath $sourceExe -Destination $exe
Assert-Hash $exe $expectedHash
# Verify the actual PE machine type, not a filename or an architecture label.
$bytes = [IO.File]::ReadAllBytes($exe)
$pe = [BitConverter]::ToInt32($bytes, 60)
if ([BitConverter]::ToUInt16($bytes, 0) -ne 0x5A4D -or [BitConverter]::ToUInt32($bytes,$pe) -ne 0x4550 -or [BitConverter]::ToUInt16($bytes, $pe+4) -ne 0x8664) {
    throw 'Expected the source-built AMD64 PE executable'
}
Write-Host 'PASS: source-built x64 executable bytes verified.'
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'AppxManifest.xml') -Destination $manifest
Copy-Item -LiteralPath (Join-Path $repo 'LICENSE') -Destination $stage
$iconBlob = (& git -C $repo hash-object -- $icon).Trim()
if ($LASTEXITCODE -ne 0 -or $iconBlob -cne $expectedIconBlob) { throw 'Original icon Git blob mismatch' }
Write-Host "PASS: original icon Git blob $iconBlob."

# Resize only the existing, checked-in application artwork; no new artwork.
Add-Type -AssemblyName System.Drawing.Common
$sourceIcon = [System.Drawing.Icon]::new($icon, 256, 256)
$bitmap = $sourceIcon.ToBitmap()
try {
    foreach ($size in @(50, 150, 44)) {
        $name = switch ($size) { 50 { 'StoreLogo.png' }; 150 { 'Square150x150Logo.png' }; 44 { 'Square44x44Logo.png' } }
        $target = [System.Drawing.Bitmap]::new($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
        $graphics = [System.Drawing.Graphics]::FromImage($target)
        try {
            $graphics.Clear([System.Drawing.Color]::Transparent)
            $graphics.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
            $graphics.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
            $graphics.DrawImage($bitmap, [System.Drawing.Rectangle]::new(0,0,$size,$size))
            $dest = Join-Path $assets $name
            $target.Save($dest, [System.Drawing.Imaging.ImageFormat]::Png)
            Write-Host "PASS: $name $($target.Width)x$($target.Height) generated from original icon."
        } finally { $graphics.Dispose(); $target.Dispose() }
    }
} finally { $bitmap.Dispose(); $sourceIcon.Dispose() }

$makeappx = Find-SdkTool 'makeappx.exe'
Write-Host "Windows SDK: $((Get-Item -LiteralPath $makeappx).VersionInfo.FileVersion)"
$package = Join-Path $out 'CursorPop_1.0.1.0_x64_unsigned.msix'
Invoke-Native $makeappx @('pack','/d',$stage,'/p',$package,'/h','SHA256','/o')
$unpacked = Join-Path $out 'unpacked'
Invoke-Native $makeappx @('unpack','/p',$package,'/d',$unpacked,'/o')
$unpackedExe = Join-Path $unpacked 'cursorpop.exe'
Assert-Hash $unpackedExe $expectedHash
$mt = Find-SdkTool 'mt.exe'
$embedded = Join-Path $out 'embedded.manifest'
Invoke-Native $mt @("-inputresource:$unpackedExe;#1","-out:$embedded")
[xml]$embeddedXml = Get-Content -LiteralPath $embedded -Raw
$dpi = $embeddedXml.SelectSingleNode("//*[local-name()='dpiAwareness' and namespace-uri()='http://schemas.microsoft.com/SMI/2016/WindowsSettings']")
$level = $embeddedXml.SelectSingleNode("//*[local-name()='requestedExecutionLevel']")
if (!$dpi -or $dpi.InnerText -cne 'PerMonitorV2, system' -or !$level -or $level.GetAttribute('level') -cne 'asInvoker' -or $level.GetAttribute('uiAccess') -cne 'false') { throw 'Embedded executable DPI or privilege manifest mismatch' }
Write-Host "PASS: actual packaged PE resource declares PerMonitorV2 with system fallback and asInvoker; no UI access elevation."
"sourceCommit=$sourceCommit`npayloadSha256=$expectedHash" | Set-Content -LiteralPath (Join-Path $out 'payload-provenance.txt') -Encoding ascii
[xml]$xml = Get-Content -LiteralPath (Join-Path $unpacked 'AppxManifest.xml') -Raw
$ns = [Xml.XmlNamespaceManager]::new($xml.NameTable)
$ns.AddNamespace('a','http://schemas.microsoft.com/appx/manifest/foundation/windows10')
$ns.AddNamespace('uap10','http://schemas.microsoft.com/appx/manifest/uap/windows10/10')
$ns.AddNamespace('desktop','http://schemas.microsoft.com/appx/manifest/desktop/windows10')
$ns.AddNamespace('rescap','http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities')
$id = $xml.SelectSingleNode('/a:Package/a:Identity',$ns)
$app = $xml.SelectSingleNode('/a:Package/a:Applications/a:Application',$ns)
if ($id.GetAttribute('Name') -cne $identityName -or $id.GetAttribute('Publisher') -cne $publisher -or $id.GetAttribute('Version') -cne $version -or $id.GetAttribute('ProcessorArchitecture') -cne 'x64') { throw 'Unpacked MSIX identity mismatch' }
if ($xml.SelectSingleNode('/a:Package/a:Properties/a:PublisherDisplayName',$ns).InnerText -cne 'LanceOsom') { throw 'Publisher display name mismatch' }
if ($app.GetAttribute('Id') -cne 'CursorPop' -or $app.GetAttribute('Executable') -cne 'cursorpop.exe' -or $app.GetAttribute('RuntimeBehavior','http://schemas.microsoft.com/appx/manifest/uap/windows10/10') -cne 'packagedClassicApp' -or $app.GetAttribute('TrustLevel','http://schemas.microsoft.com/appx/manifest/uap/windows10/10') -cne 'mediumIL') { throw 'Application activation manifest mismatch' }
$extension = $app.SelectSingleNode('a:Extensions/desktop:Extension',$ns)
$startup = $extension.SelectSingleNode('desktop:StartupTask',$ns)
if ($extension.GetAttribute('Category') -cne 'windows.startupTask' -or $extension.GetAttribute('Executable') -cne 'cursorpop.exe' -or $extension.GetAttribute('EntryPoint') -cne 'Windows.FullTrustApplication' -or $startup.GetAttribute('TaskId') -cne 'CursorPopStartup' -or $startup.GetAttribute('Enabled') -cne 'false' -or $startup.GetAttribute('DisplayName') -cne 'CursorPop') { throw 'Startup task manifest mismatch' }
Write-Host 'PASS: packaged Windows startup task declared, initially disabled (opt-in); no user login test performed.'
$capabilities = @($xml.SelectNodes('/a:Package/a:Capabilities/*',$ns))
if ($capabilities.Count -ne 1 -or $capabilities[0].GetAttribute('Name') -cne 'runFullTrust') { throw 'Unexpected capability declaration' }
foreach ($file in @('LICENSE','Assets\StoreLogo.png','Assets\Square150x150Logo.png','Assets\Square44x44Logo.png','AppxBlockMap.xml')) {
    if (!(Test-Path -LiteralPath (Join-Path $unpacked $file))) { throw "Missing package file: $file" }
}
if (Test-Path -LiteralPath (Join-Path $unpacked 'AppxSignature.p7x')) { throw 'Unsigned upload artifact unexpectedly contains signature' }
Write-Host "PASS: unpacked identity $identityName / $publisher / $version / x64; expected PFN $pfn; full trust only."
Write-Host 'PASS: unsigned MSIX payload matches the source-built EXE and includes original artwork and MIT license.'
$packageHash = (Get-FileHash -LiteralPath $package -Algorithm SHA256).Hash
Write-Host "Unsigned MSIX SHA256: $packageHash"
"$packageHash  $([IO.Path]::GetFileName($package))" | Set-Content -LiteralPath (Join-Path $out 'SHA256SUMS.txt') -Encoding ascii
