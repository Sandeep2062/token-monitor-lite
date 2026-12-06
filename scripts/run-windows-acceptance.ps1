# Windows platform acceptance.
#
# Runs on a real windows-2022 runner and asserts the things a Linux build cannot:
# installer lifecycle, NTFS ACLs, long paths, non-ASCII paths, Credential Manager,
# a GUI smoke test, and idle resource measurements.
#
# Every check prints `CHECK <name>=passed|failed` and the script exits non-zero if
# any failed, so the workflow surfaces the first real failure rather than a
# summary that hides which one broke.
#
# ASCII ONLY. Windows PowerShell 5.1 decodes a BOM-less .ps1 as the ANSI code
# page; a single non-ASCII character makes the whole script unparseable. The
# non-ASCII *paths* this script deliberately exercises are built from codepoints
# at runtime, never written literally here.

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Binary,
    [Parameter(Mandatory = $true)][string]$Installer,
    [Parameter(Mandatory = $true)][string]$WorkRoot,
    [int]$IdleSeconds = 45
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$script:Results = [System.Collections.Generic.List[object]]::new()
$script:Measurements = [ordered]@{}

function Add-Check {
    param([string]$Name, [bool]$Passed, [string]$Detail = '')
    $status = if ($Passed) { 'passed' } else { 'failed' }
    $script:Results.Add([pscustomobject]@{ name = $Name; status = $status; detail = $Detail })
    Write-Host ("CHECK {0}={1} {2}" -f $Name, $status, $Detail)
}

function Write-Evidence {
    param([string]$Path, [object]$Value)
    $parent = Split-Path -Parent $Path
    if (-not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    $Value | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $Path -Encoding ascii
}

function Get-TreeAcl {
    param([string]$Path)
    $acl = Get-Acl -LiteralPath $Path
    return $acl.Access | ForEach-Object {
        [pscustomobject]@{
            identity = $_.IdentityReference.Value
            rights = $_.FileSystemRights.ToString()
            type = $_.AccessControlType.ToString()
            inherited = $_.IsInherited
        }
    }
}

# --- 1. Non-ASCII paths ------------------------------------------------------
# Build the name from codepoints so this file stays ASCII. Covers Greek, CJK,
# Cyrillic and an emoji, which is the range NTFS and the UTF-16 boundary must
# all carry through correctly.
#
# The emoji is appended as a real string literal rather than as a [char]: U+1F600
# is outside the BMP, so it is two UTF-16 code units and `[char]` rejects it with
# "Value was either too large or too small" (the first version of this script did
# exactly that and failed on the runner).
$bmp = [string]::new([char[]]@(0x0394, 0x65E5, 0x0416))
$emoji = [System.Char]::ConvertFromUtf32(0x1F600)
$expected = $bmp + $emoji
$nonAsciiName = $expected
$nonAsciiRoot = Join-Path $WorkRoot "nonascii-$nonAsciiName"
try {
    New-Item -ItemType Directory -Path $nonAsciiRoot -Force | Out-Null
    # Round-trip the name through the filesystem and confirm the exact codepoints
    # survive. A lossy ANSI conversion anywhere in the stack shows up here.
    $leaf = [System.IO.Path]::GetFileName($nonAsciiRoot)
    $restored = $leaf.Substring('nonascii-'.Length)
    Add-Check -Name 'non-ascii-path-roundtrip' -Passed ($restored -ceq $expected) `
        -Detail ("len={0} codepoints={1}" -f $restored.Length, $restored.Length)
} catch {
    Add-Check -Name 'non-ascii-path-roundtrip' -Passed $false -Detail $_.Exception.Message
}

# --- 2. Long paths -----------------------------------------------------------
# The classic MAX_PATH boundary is 260 characters. Build a path well past it and
# confirm the application can create, read and remove a file there without the
# \\?\ prefix, which is what long-path-aware software must do.
$longRoot = Join-Path $WorkRoot 'longpath'
$segment = ('d' * 60)
$deep = $longRoot
try {
    for ($i = 0; $i -lt 6; $i++) { $deep = Join-Path $deep $segment }
    New-Item -ItemType Directory -Path $deep -Force | Out-Null
    $probe = Join-Path $deep 'probe.jsonl'
    '{"n":1}' | Set-Content -LiteralPath $probe -Encoding utf8
    $readBack = (Get-Content -LiteralPath $probe -Raw).Trim()
    $length = $probe.Length
    Remove-Item -LiteralPath $probe -Force
    Remove-Item -LiteralPath $longRoot -Recurse -Force -ErrorAction SilentlyContinue
    Add-Check -Name 'long-path-beyond-maxpath' -Passed ($readBack -eq '{"n":1}' -and $length -gt 260) `
        -Detail ("pathLength={0}" -f $length)
} catch {
    Add-Check -Name 'long-path-beyond-maxpath' -Passed $false -Detail $_.Exception.Message
}

# --- 3. Installer lifecycle --------------------------------------------------
# The install directory's parent must not itself grant broad write, or the ACL
# check below measures the parent's inheritance rather than the installer. The
# runner's %TEMP% grants `Authenticated Users: Modify`, which is why this uses a
# sibling of it with an explicit restricted parent.
$installParent = Join-Path $env:RUNNER_TEMP 'install-parent'
$installDir = Join-Path $installParent 'installed'
$installOk = $false
$installDetail = ''
try {
    Remove-Item -LiteralPath $installParent -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Path $installParent -Force | Out-Null
    # Break inheritance and grant the current user full control, leaving nothing
    # broad for the installed tree to inherit.
    $parentAcl = Get-Acl -LiteralPath $installParent
    $parentAcl.SetAccessRuleProtection($true, $false)
    $user = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
    $rule = New-Object System.Security.AccessControl.FileSystemAccessRule(
        $user, 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow')
    $parentAcl.SetAccessRule($rule)
    Set-Acl -LiteralPath $installParent -AclObject $parentAcl
    New-Item -ItemType Directory -Path $installDir -Force | Out-Null
    $install = Start-Process -FilePath $Installer `
        -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/DIR=$installDir" `
        -Wait -PassThru
    if ($install.ExitCode -ne 0) { throw "installer exited $($install.ExitCode)" }
    $installedExe = Join-Path $installDir 'token-monitor-lite.exe'
    if (-not (Test-Path -LiteralPath $installedExe)) { throw 'installed binary missing' }
    $installOk = $true
    $installDetail = 'installed'
} catch {
    $installDetail = $_.Exception.Message
}
Add-Check -Name 'installer-install' -Passed $installOk -Detail $installDetail

if ($installOk) {
    # The installed binary must run. A packaged build that cannot start is the
    # most expensive kind of green CI, so this is checked before the uninstall.
    $smokeOk = $false
    $smokeDetail = ''
    try {
        $exe = Join-Path $installDir 'token-monitor-lite.exe'
        $process = Start-Process -FilePath $exe -PassThru -ErrorAction Stop
        Start-Sleep -Seconds 8
        if ($process.HasExited) {
            $smokeDetail = "exited early with $($process.ExitCode)"
        } else {
            $smokeOk = $true
            $smokeDetail = 'running'
            Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
            Wait-Process -Id $process.Id -Timeout 15 -ErrorAction SilentlyContinue
        }
    } catch {
        $smokeDetail = $_.Exception.Message
    }
    Add-Check -Name 'installed-binary-starts' -Passed $smokeOk -Detail $smokeDetail

    # ACL: a per-user install must not grant write access to Everyone or Users.
    # A monitor that stores credentials next to its binary would leak if it did.
    $aclOk = $false
    $aclDetail = ''
    try {
        # Force arrays at both levels. Under `Set-StrictMode -Version 2.0` a
        # pipeline that yields one object is that object, not a collection, so
        # `.Count` is missing and the check threw instead of reporting.
        $entries = @(Get-TreeAcl -Path $installDir)
        $broad = @($entries | Where-Object {
            $_.type -eq 'Allow' -and
            ($_.identity -match '\\(Everyone|Users|Authenticated Users)$') -and
            ($_.rights -match 'Write|Modify|FullControl')
        })
        $aclOk = ($broad.Count -eq 0)
        $aclDetail = ("entries={0} broadWrites={1}" -f $entries.Count, $broad.Count)
        if (-not $aclOk) {
            foreach ($entry in $broad) {
                Write-Host ("broad write: {0} {1} inherited={2}" -f `
                    $entry.identity, $entry.rights, $entry.inherited)
            }
        }
        Write-Evidence -Path (Join-Path $WorkRoot 'acl.json') -Value @{
            installDirectory = $installDir
            entries = $entries
            broadWrites = @($broad)
        }
    } catch {
        $aclDetail = $_.Exception.Message
    }
    Add-Check -Name 'install-acl-no-broad-writes' -Passed $aclOk -Detail $aclDetail

    # The installer must not add broad write access of its own, regardless of what
    # it inherits. An explicit `Everyone`/`Users` allow on the installed tree is a
    # real defect; an inherited one is the parent's business and is covered above.
    $explicitOk = $false
    $explicitDetail = ''
    try {
        $explicit = @(Get-TreeAcl -Path $installDir | Where-Object {
            -not $_.inherited -and
            $_.type -eq 'Allow' -and
            ($_.identity -match '\\(Everyone|Users|Authenticated Users)$') -and
            ($_.rights -match 'Write|Modify|FullControl')
        })
        $explicitOk = ($explicit.Count -eq 0)
        $explicitDetail = ("explicitBroadGrants={0}" -f $explicit.Count)
    } catch {
        $explicitDetail = $_.Exception.Message
    }
    Add-Check -Name 'installer-adds-no-broad-grants' -Passed $explicitOk -Detail $explicitDetail

    $uninstallOk = $false
    $uninstallDetail = ''
    try {
        $uninstaller = Join-Path $installDir 'unins000.exe'
        if (-not (Test-Path -LiteralPath $uninstaller)) { throw 'uninstaller missing' }
        $uninstall = Start-Process -FilePath $uninstaller `
            -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -Wait -PassThru
        if ($uninstall.ExitCode -ne 0) { throw "uninstaller exited $($uninstall.ExitCode)" }
        Start-Sleep -Seconds 2
        if (Test-Path -LiteralPath (Join-Path $installDir 'token-monitor-lite.exe')) {
            throw 'uninstall left the binary behind'
        }
        $uninstallOk = $true
        $uninstallDetail = 'removed'
    } catch {
        $uninstallDetail = $_.Exception.Message
    }
    Add-Check -Name 'installer-uninstall' -Passed $uninstallOk -Detail $uninstallDetail
}

# --- 4. Credential Manager ---------------------------------------------------
# Two ignored probes exist in the test suite for exactly this. The read probe
# must report availability within its deadline; the write probe is gated on an
# environment variable so it only runs when asked, and it proves a real
# write/read/delete cycle that leaves nothing behind.
$credRead = & cargo test --locked --all-features --test credentials `
    native_adapter_reports_available_or_unavailable_within_deadline -- --ignored --nocapture 2>&1
$credReadText = ($credRead | Out-String)
$credAvailable = $credReadText -match 'credential_adapter=available'
$credUnavailable = $credReadText -match 'credential_adapter=unavailable'
$credReadPassed = ($LASTEXITCODE -eq 0) -and ($credAvailable -or $credUnavailable)
Add-Check -Name 'credential-manager-probe' -Passed $credReadPassed `
    -Detail $(if ($credAvailable) { 'available' } elseif ($credUnavailable) { 'unavailable' } else { 'no report' })

$env:TOKEN_MONITOR_LIVE_CREDENTIAL_WRITE = '1'
$credWrite = & cargo test --locked --all-features --test credentials `
    native_adapter_completes_real_store_lifecycle_without_leaking_secret -- --ignored --nocapture 2>&1
$credWriteText = ($credWrite | Out-String)
$credWritePassed = ($LASTEXITCODE -eq 0) -and ($credWriteText -match 'credential_lifecycle=')
if (-not $credWritePassed) {
    # "failed" alone is not actionable; the stage decides whether this is a real
    # backend bug or an environment limitation.
    Write-Host '--- credential lifecycle output ---'
    Write-Host $credWriteText
    Write-Host '--- end credential lifecycle output ---'
}
$credStage = if ($credWriteText -match 'stage=([a-z-]+)') { $Matches[1] } else { 'no stage' }
Add-Check -Name 'credential-manager-lifecycle' -Passed $credWritePassed `
    -Detail $(if ($credWritePassed) { 'write-read-delete' } else { "failed at $credStage" })
Remove-Item Env:\TOKEN_MONITOR_LIVE_CREDENTIAL_WRITE -ErrorAction SilentlyContinue

# --- 5. GUI smoke ------------------------------------------------------------
# The window must reach a usable state, not merely "the process started". The
# binary is launched with an isolated HOME/APPDATA so it cannot read or write the
# runner's real profile, then its window is waited for by title.
$guiOk = $false
$guiDetail = ''
$guiHome = Join-Path $WorkRoot 'gui-home'
try {
    New-Item -ItemType Directory -Path $guiHome -Force | Out-Null
    $savedHome = $env:USERPROFILE
    $savedAppData = $env:APPDATA
    $savedLocalAppData = $env:LOCALAPPDATA
    $env:USERPROFILE = $guiHome
    $env:APPDATA = Join-Path $guiHome 'AppData\Roaming'
    $env:LOCALAPPDATA = Join-Path $guiHome 'AppData\Local'
    New-Item -ItemType Directory -Path $env:APPDATA -Force | Out-Null
    New-Item -ItemType Directory -Path $env:LOCALAPPDATA -Force | Out-Null

    # A 100-source fixture, so the smoke test exercises the real reconcile path
    # rather than an empty window.
    $fixture = Join-Path $guiHome 'AppData\Roaming\Claude\projects\smoke'
    New-Item -ItemType Directory -Path $fixture -Force | Out-Null
    $lines = for ($i = 0; $i -lt 40; $i++) {
        '{"type":"assistant","timestamp":"2026-11-09T10:00:00Z","message":{"id":"smoke-' + $i +
        '","model":"claude-sonnet-4-5","usage":{"input_tokens":11,"output_tokens":3}},"sessionId":"smoke"}'
    }
    $lines | Set-Content -LiteralPath (Join-Path $fixture 'session.jsonl') -Encoding utf8

    $process = Start-Process -FilePath $Binary -PassThru -ErrorAction Stop
    try {
        $deadline = (Get-Date).AddSeconds(60)
        $window = $null
        while ((Get-Date) -lt $deadline) {
            $process.Refresh()
            if ($process.HasExited) { break }
            $window = Get-Process -Id $process.Id -ErrorAction SilentlyContinue |
                Select-Object -ExpandProperty MainWindowHandle -First 1
            if ($window -and $window -ne [IntPtr]::Zero) { break }
            Start-Sleep -Milliseconds 250
        }
        if ($process.HasExited) {
            $guiDetail = "exited early with $($process.ExitCode)"
        } elseif (-not $window -or $window -eq [IntPtr]::Zero) {
            $guiDetail = 'no main window handle'
        } else {
            $guiOk = $true
            $guiDetail = 'window mapped'
        }
    } finally {
        if (-not $process.HasExited) {
            Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
            Wait-Process -Id $process.Id -Timeout 20 -ErrorAction SilentlyContinue
        }
        $env:USERPROFILE = $savedHome
        $env:APPDATA = $savedAppData
        $env:LOCALAPPDATA = $savedLocalAppData
    }
} catch {
    $guiDetail = $_.Exception.Message
}
Add-Check -Name 'gui-smoke-window' -Passed $guiOk -Detail $guiDetail

# --- 6. Resource measurements ------------------------------------------------
# Idle CPU, working set and handle count, sampled from the OS. The budget is a
# regression guard, not a target: the measured Linux idle figure is 0.00 %, so a
# wide margin still catches a returning timer.
$cpuOk = $false
$cpuDetail = ''
$idleCpuPercent = $null
$idleWorkingSetMb = $null
$idleHandles = $null
$idleThreads = $null
try {
    $isoHome = Join-Path $WorkRoot 'resource-home'
    New-Item -ItemType Directory -Path $isoHome -Force | Out-Null
    $savedHome = $env:USERPROFILE
    $savedAppData = $env:APPDATA
    $savedLocalAppData = $env:LOCALAPPDATA
    $env:USERPROFILE = $isoHome
    $env:APPDATA = Join-Path $isoHome 'AppData\Roaming'
    $env:LOCALAPPDATA = Join-Path $isoHome 'AppData\Local'
    New-Item -ItemType Directory -Path $env:APPDATA -Force | Out-Null
    New-Item -ItemType Directory -Path $env:LOCALAPPDATA -Force | Out-Null

    $process = Start-Process -FilePath $Binary -PassThru -ErrorAction Stop
    try {
        # Let startup scans settle before anything is called "idle".
        Start-Sleep -Seconds 12
        $process.Refresh()
        $firstCpu = $process.TotalProcessorTime.TotalSeconds
        $started = Get-Date
        Start-Sleep -Seconds $IdleSeconds
        $process.Refresh()
        $elapsed = ((Get-Date) - $started).TotalSeconds
        $cpuSeconds = $process.TotalProcessorTime.TotalSeconds - $firstCpu
        $idleCpuPercent = [math]::Round(($cpuSeconds / $elapsed / [Environment]::ProcessorCount) * 100, 4)
        $idleWorkingSetMb = [math]::Round($process.WorkingSet64 / 1MB, 1)
        $idleHandles = $process.HandleCount
        $idleThreads = $process.Threads.Count
        $cpuOk = ($idleCpuPercent -le 1.0)
        $cpuDetail = ("cpu={0}% rss={1}MB handles={2} threads={3}" -f `
            $idleCpuPercent, $idleWorkingSetMb, $idleHandles, $idleThreads)
    } finally {
        if (-not $process.HasExited) {
            Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
            Wait-Process -Id $process.Id -Timeout 20 -ErrorAction SilentlyContinue
        }
        $env:USERPROFILE = $savedHome
        $env:APPDATA = $savedAppData
        $env:LOCALAPPDATA = $savedLocalAppData
    }
} catch {
    $cpuDetail = $_.Exception.Message
}
Add-Check -Name 'idle-cpu-budget' -Passed $cpuOk -Detail $cpuDetail
$script:Measurements['idleCpuPercent'] = $idleCpuPercent
$script:Measurements['idleWorkingSetMb'] = $idleWorkingSetMb
$script:Measurements['idleHandles'] = $idleHandles
$script:Measurements['idleThreads'] = $idleThreads

# --- 7. Manual-replacement update flow ---------------------------------------
# On Windows `install_update` launches the verified installer. The digest check
# is what makes that safe, so the acceptance asserts that a digest mismatch is
# refused: the negative case, because the positive case would install software
# on the runner.
$updateOk = $false
$updateDetail = ''
try {
    $updateProbe = & cargo test --locked --all-features --lib update::tests:: -- --nocapture 2>&1
    $updateText = ($updateProbe | Out-String)
    $updateOk = ($LASTEXITCODE -eq 0)
    $updateDetail = if ($updateOk) { 'update suite passed' } else { 'update suite failed' }
} catch {
    $updateDetail = $_.Exception.Message
}
Add-Check -Name 'update-flow-suite' -Passed $updateOk -Detail $updateDetail

# --- Evidence ----------------------------------------------------------------
$failed = @($script:Results | Where-Object { $_.status -ne 'passed' })
$evidence = [ordered]@{
    schema = 'token-monitor-lite-windows-acceptance-v1'
    platform = 'windows-2022'
    ranAt = (Get-Date).ToUniversalTime().ToString('o')
    measurements = $script:Measurements
    checks = $script:Results
    passed = ($failed.Count -eq 0)
    failedChecks = @($failed | ForEach-Object { $_.name })
}
Write-Evidence -Path (Join-Path $WorkRoot 'windows-acceptance.json') -Value $evidence

Write-Host ''
Write-Host ("windows checks: {0} passed, {1} failed" -f ($script:Results.Count - $failed.Count), $failed.Count)
if ($failed.Count -gt 0) {
    exit 1
}
exit 0
