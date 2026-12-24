# CursorPop Windows Store packaging (Windows desktop, x64)

This directory adds a **separate** MSIX distribution path. The candidate is compiled from the current feature-branch source with the
embedded Windows DPI manifest; source commit and exact payload SHA-256 are
recorded with the unsigned MSIX. The published portable v1.0.0 executable and
WinGet manifests remain unchanged. This distinct Store candidate is 1.0.1.0;
the original Cargo version/debug banner remains 0.1.0.

## Build and review

Run on Windows with the Windows SDK, Git and PowerShell 7:

    cargo +stable-x86_64-pc-windows-gnu build --locked --release
    pwsh -File packaging/msix/build-msix.ps1 -OutputDirectory C:\path\to\new-directory -BuiltExecutable target\release\cursorpop.exe

The output directory must not already exist. The script extracts the checked-in
CursorPop ICO to create package logo PNGs, uses MakeAppx.exe (validation enabled),
unpacks the result, checks the payload and exact reserved Store identity, asserts
the startup-task declaration and writes SHA256SUMS.txt. The upload candidate is
CursorPop_1.0.1.0_x64_unsigned.msix. This is not a signed sideload installer.

The branch-specific CI workflow builds the upload candidate and publishes it as
a seven-day Actions artifact, then tests a separately copied MSIX using a
non-exportable disposable test certificate on the GitHub-hosted runner only.
The script cleans up that package and the temporary trust entries. Never install
the CI test certificate on a user PC; Microsoft signs the submission as part of
Store publishing if it passes certification.

Store reservation: CursorPop - Shake to Find Cursor (9N0TDTZKJ6DH), package
family LanceOsom.CursorPop-ShaketoFindCursor_kc9h8xtxswwya. Target Windows 11
(build 22000+) x64 initially. Windows 10 and ARM64 compatibility are not claimed.

The manifest declares the Windows startup task **disabled initially**.
After install and first launch, users can opt in via Windows Settings > Apps >
Startup or Task Manager > Startup apps, and can turn it back off. This uses OS
package registration rather than changes to CursorPop's registry or portable EXE.
Actual user toggle and log-in behavior require a real Windows 11 desktop test.
Portable users can choose Windows' Startup folder shortcut separately.

## Release gate

- Exact package identity, source-built EXE hash and commit, extracted DPI manifest, logo resources, restricted
  runFullTrust capability only, disabled startup-task default.
- Real packaged AUMID launch and debug startup verifying active PerMonitorV2 context, install/uninstall/cleanup.
- Windows App Certification Kit report and Rust regression suite.
- **Physical Windows 11 x64 validation still required**: first launch, tray menu
  and Explorer restart, actual shake and cursor restoration, fullscreen/game
  suppression, mixed-DPI/multi-monitor rebasing, Windows Magnifier coexistence,
  config open/edit/reload/persistence (notably MSIX AppData virtualization),
  update/uninstall, portable version coexistence and opt-in startup/login.
- DevKit map/run/check/audit on owner-approved local environment before merge.
  Hosted CI does not have DevKit; do not infer a local pass from a CI result.
- Review privacy disclosures and reviewer notes, especially native Raw Input,
  full-trust desktop behavior and opt-in local debug logging. No Store submission
  nor release changes without Lance's separate approval.

Reference: [Microsoft manual desktop packaging](https://learn.microsoft.com/en-us/windows/msix/desktop/desktop-to-uwp-manual-conversion),
[Store signing](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/code-signing-options),
[StartupTask](https://learn.microsoft.com/en-us/uwp/api/windows.applicationmodel.startuptask).
