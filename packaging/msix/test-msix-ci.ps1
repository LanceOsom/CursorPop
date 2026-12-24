[CmdletBinding()]
param([Parameter(Mandatory=$true)][string]$OutputDirectory)

$ErrorActionPreference = 'Stop'
# Trust is changed only on the isolated, disposable hosted Windows runner.
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or !$env:RUNNER_TEMP) {
    throw 'This signing/install test is restricted to a GitHub-hosted disposable runner.'
}
$identityName = 'LanceOsom.CursorPop-ShaketoFindCursor'
$publisher = 'CN=DC6408B8-6E55-4D91-9655-E697797980D1'
$pfn = 'LanceOsom.CursorPop-ShaketoFindCursor_kc9h8xtxswwya'
$out = (Resolve-Path -LiteralPath $OutputDirectory).Path
$provenance = Get-Content -LiteralPath (Join-Path $out 'payload-provenance.txt') -Raw | ConvertFrom-StringData
$expectedHash = $provenance.payloadSha256
if ($expectedHash -cnotmatch '^[0-9A-F]{64}$' -or $provenance.sourceCommit -cne $env:GITHUB_SHA) { throw 'Payload provenance mismatch' }
$unsigned = Join-Path $out 'CursorPop_1.0.1.0_x64_unsigned.msix'
$originalPackageHash = (Get-FileHash -LiteralPath $unsigned -Algorithm SHA256).Hash
$sdk = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
$signTool = @(Get-ChildItem -LiteralPath $sdk -Directory | Where-Object Name -Match '^\d+\.\d+\.\d+\.\d+$' | Sort-Object { [version]$_.Name } -Descending | ForEach-Object { Join-Path $_.FullName 'x64\signtool.exe' } | Where-Object { Test-Path -LiteralPath $_ })[0]
if (!$signTool) { throw 'Windows SDK signtool.exe not found' }
$testRoot = Join-Path $env:RUNNER_TEMP ('cursorpop-msix-test-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $testRoot | Out-Null
$signed = Join-Path $testRoot 'test-only.msix'
$cer = Join-Path $testRoot 'test-only.cer'
$log = Join-Path $env:TEMP 'cursorpop-debug.log'
$cert = $null
$proc = $null
$pkg = $null
$installedExe = $null
$installedPackageFullName = $null
if (Get-AppxPackage -Name $identityName) { throw 'Unexpected preexisting package on runner' }
if (Get-Process -Name cursorpop -ErrorAction SilentlyContinue) { throw 'Unexpected preexisting CursorPop process' }
if (Test-Path -LiteralPath $log) { throw 'Unexpected preexisting CursorPop debug log' }

function Invoke-Native {
    param([string]$Command, [string[]]$Arguments)
    Write-Host "$Command $($Arguments -join ' ')"
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Command failed: $LASTEXITCODE" }
}
function Stop-PackageProcess {
    if ($script:proc) {
        $script:proc.Refresh()
        if (!$script:proc.HasExited) {
            $script:proc.Kill()
            if (!$script:proc.WaitForExit(5000)) { throw 'Packaged process did not exit' }
        }
        $script:proc.Dispose()
        $script:proc = $null
    }
}

try {
    Copy-Item -LiteralPath $unsigned -Destination $signed
    $cert = New-SelfSignedCertificate -Type Custom -Subject $publisher -KeyUsage DigitalSignature -KeyExportPolicy NonExportable -CertStoreLocation Cert:\CurrentUser\My -FriendlyName 'CursorPop disposable CI test only' -NotAfter (Get-Date).AddHours(8) -TextExtension @('2.5.29.37={text}1.3.6.1.5.5.7.3.3','2.5.29.19={text}')
    Export-Certificate -Cert $cert -FilePath $cer | Out-Null
    Import-Certificate -FilePath $cer -CertStoreLocation Cert:\LocalMachine\TrustedPeople | Out-Null
    Invoke-Native $signTool @('sign','/fd','SHA256','/sha1',$cert.Thumbprint,'/s','My',$signed)
    Invoke-Native $signTool @('verify','/pa','/v',$signed)
    Write-Host 'PASS: temporary test copy signed and verified; original unsigned MSIX untouched.'
    Add-AppxPackage -Path $signed -ErrorAction Stop
    $all = @(Get-AppxPackage -Name $identityName)
    if ($all.Count -ne 1) { throw "Expected exactly one installed package; found $($all.Count)" }
    $pkg = $all[0]
    $installedPackageFullName = [string]$pkg.PackageFullName
    $pkg | Select-Object Name, PackageFullName, PackageFamilyName, Publisher, Architecture, Version, InstallLocation | Format-List
    if ($pkg.Name -cne $identityName -or $pkg.PackageFamilyName -cne $pfn -or $pkg.Publisher -cne $publisher -or $pkg.Version.ToString() -cne '1.0.1.0' -or $pkg.Architecture.ToString() -ine 'x64') {
        throw 'Installed package identity mismatch'
    }
    [xml]$installedManifest = Get-Content -LiteralPath (Join-Path $pkg.InstallLocation 'AppxManifest.xml') -Raw
    $ns = [Xml.XmlNamespaceManager]::new($installedManifest.NameTable)
    $ns.AddNamespace('a','http://schemas.microsoft.com/appx/manifest/foundation/windows10')
    $ns.AddNamespace('desktop','http://schemas.microsoft.com/appx/manifest/desktop/windows10')
    $startup = $installedManifest.SelectSingleNode('/a:Package/a:Applications/a:Application/a:Extensions/desktop:Extension/desktop:StartupTask',$ns)
    if (!$startup -or $startup.GetAttribute('TaskId') -cne 'CursorPopStartup' -or $startup.GetAttribute('Enabled') -cne 'false') { throw 'Installed startup task manifest mismatch' }
    Write-Host 'PASS: installed package declares CursorPopStartup with Enabled=false; actual user toggle/login not exercised.'
    $installedExe = Join-Path $pkg.InstallLocation 'cursorpop.exe'
    $actual = (Get-FileHash -LiteralPath $installedExe -Algorithm SHA256).Hash
    Write-Host "Installed payload SHA256: $actual"
    if ($actual -cne $expectedHash) { throw 'Installed executable mismatch' }
    Write-Host 'PASS: installed MSIX family, architecture, version and source-built EXE bytes match.'

    # Activate the actual installed app by its AppUserModelID; running the loose
    # exe from the build directory would not prove packaged activation.
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class CursorPopActivation {
    [ComImport, Guid("2e941141-7f97-4756-ba1d-9decde894a3d"),
     InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    private interface IApplicationActivationManager {
        [PreserveSig] int ActivateApplication(
            [MarshalAs(UnmanagedType.LPWStr)] string appUserModelId,
            [MarshalAs(UnmanagedType.LPWStr)] string arguments,
            uint options, out uint processId);
    }
    public static uint Launch(string aumid) {
        Type type = Type.GetTypeFromCLSID(new Guid("45BA127D-10A8-46EA-8AB7-56EA9078943C"), true);
        object manager = Activator.CreateInstance(type);
        try {
            uint processId;
            int hr = ((IApplicationActivationManager)manager).ActivateApplication(aumid, "--debug", 0, out processId);
            Marshal.ThrowExceptionForHR(hr);
            return processId;
        } finally { Marshal.FinalReleaseComObject(manager); }
    }
}
'@
    $aumid = $pfn + '!CursorPop'
    $activatedId = [CursorPopActivation]::Launch($aumid)
    Write-Host "Activated $aumid with process ID $activatedId."
    if (!$activatedId) { throw 'Activation manager returned no process ID' }
    $proc = Get-Process -Id $activatedId -ErrorAction Stop
    if ($proc.Path -ine $installedExe) { throw "Activation path mismatch: $($proc.Path)" }
    $packageData = Join-Path $env:LOCALAPPDATA "Packages\$pfn"
    $startupLog = $null
    for ($i=0; $i -lt 20; $i++) {
        Start-Sleep -Seconds 1
        $proc.Refresh()
        if ($proc.HasExited) { throw 'Packaged app exited during startup' }
        $candidates = @(if (Test-Path -LiteralPath $log) { Get-Item -LiteralPath $log }; if (Test-Path -LiteralPath $packageData) { Get-ChildItem -LiteralPath $packageData -Filter 'cursorpop-debug.log' -File -Recurse -ErrorAction SilentlyContinue })
        $startupLog = $candidates | Where-Object { Select-String -LiteralPath $_.FullName -Pattern 'main: startup complete' -SimpleMatch -Quiet } | Select-Object -First 1
        if ($startupLog) { break }
    }
    if (!$startupLog) { throw 'Packaged app did not report completed raw-input/tray startup within 20 seconds' }
    Get-Content -LiteralPath $startupLog.FullName
    if (!(Select-String -LiteralPath $startupLog.FullName -Pattern 'main: DPI awareness = per-monitor-v2' -SimpleMatch -Quiet)) { throw 'Packaged runtime did not verify its active per-monitor-v2 context' }
    Write-Host 'PASS: active packaged thread verified per-monitor-v2 via Windows DPI awareness context comparison.'
    Write-Host 'PASS: installed package activated by AUMID, stayed alive, and reported raw-input/tray startup.'
    Stop-PackageProcess

    # WACK must be attempted explicitly and its actual report examined. A runner
    # lacking the kit / active desktop is not counted as a certification pass.
    $wack = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\App Certification Kit\appcert.exe'
    if (!(Test-Path -LiteralPath $wack)) { throw 'Windows App Certification Kit unavailable on this runner; WACK not verified.' }
    if ((Get-Process -Id $PID).SessionId -eq 0) { throw 'Windows App Certification Kit requires an active user session; WACK not verified.' }
    $report = Join-Path $out 'WACK.xml'
    Invoke-Native $wack @('reset')
    Invoke-Native $wack @('test','-packagefullname',$pkg.PackageFullName,'-reportoutputpath',$report)
    if (!(Test-Path -LiteralPath $report)) { throw 'WACK did not generate its XML report' }
    Get-Content -LiteralPath $report
    [xml]$result = Get-Content -LiteralPath $report -Raw
    $overall = $result.DocumentElement.GetAttribute('OVERALL_RESULT')
    if (!$overall) { $node = $result.SelectSingleNode("//*[local-name()='OVERALL_RESULT']"); if ($node) { $overall = $node.InnerText } }
    if ($overall -ine 'PASS') { throw "WACK did not report PASS: '$overall'" }
    Write-Host 'PASS: WACK overall result PASS (local hosted-runner result, not Microsoft Store certification).'
} finally {
    try {
        Stop-PackageProcess
        if ($installedExe) {
            # Keep the pre-WACK path: the package object can lose InstallLocation
            # if the certification kit changes the package registration.
            Get-Process -Name cursorpop -ErrorAction SilentlyContinue | Where-Object { $_.Path -ieq $installedExe } | ForEach-Object { $_.Kill(); if (!$_.WaitForExit(5000)) { throw 'Packaged process did not stop' } }
        }
        $remaining = @(Get-AppxPackage -Name $identityName)
        foreach ($registered in $remaining) {
            $registeredName = [string]$registered.PackageFullName
            if (!$registeredName) { throw 'Registered MSIX has no full package name; cleanup cannot proceed.' }
            if ($installedPackageFullName -and $registeredName -cne $installedPackageFullName) { throw 'Unexpected package found during cleanup' }
            Remove-AppxPackage -Package $registeredName -ErrorAction Stop
        }
        if (Get-AppxPackage -Name $identityName) { throw 'MSIX registration remains after uninstall' }
        if ($installedExe -and (Test-Path -LiteralPath $installedExe)) { throw 'Packaged executable still exists after uninstall' }
        if ($installedPackageFullName) { Write-Host 'PASS: after WACK and cleanup, installed MSIX executable and registration are absent.' }
    } finally {
        if ($cert) {
            $paths = @("Cert:\LocalMachine\TrustedPeople\$($cert.Thumbprint)","Cert:\CurrentUser\My\$($cert.Thumbprint)")
            foreach ($path in $paths) { if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Force } }
            foreach ($path in $paths) { if (Test-Path -LiteralPath $path) { throw 'Temporary CI certificate still present' } }
            Write-Host 'PASS: temporary test certificate removed from both stores.'
        }
        Remove-Item -LiteralPath $testRoot -Recurse -Force
        if ((Get-FileHash -LiteralPath $unsigned -Algorithm SHA256).Hash -cne $originalPackageHash) { throw 'Unsigned upload artifact changed during test' }
        Write-Host 'PASS: unsigned upload artifact hash unchanged.'
    }
}
Write-Host 'Manual cursor shaking, overlay/restore, config editing/reload, full-screen/game suppression, mixed DPI, Magnifier coexistence, portable coexistence, and physical Windows 11 tests remain outstanding.'
