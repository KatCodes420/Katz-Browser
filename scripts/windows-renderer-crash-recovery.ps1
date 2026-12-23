[CmdletBinding()]
param(
    [string]$Url = 'https://example.com',
    [string]$ExecutablePath = '',
    [ValidateRange(1, 300)]
    [int]$StartupTimeoutSeconds = 20,
    [ValidateRange(1, 300)]
    [int]$RecoveryTimeoutSeconds = 20,
    [ValidateRange(1, 300)]
    [int]$ShutdownTimeoutSeconds = 20
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$RepoRoot = Split-Path -Parent $PSScriptRoot

if ([string]::IsNullOrWhiteSpace($ExecutablePath)) {
    $ExecutablePath = Join-Path $RepoRoot 'target\debug\katz-gui.exe'
}

if (-not (Test-Path -LiteralPath $ExecutablePath -PathType Leaf)) {
    throw "Browser executable not found: $ExecutablePath"
}

$script:ExecutablePath = (Resolve-Path -LiteralPath $ExecutablePath).Path
$script:ProcessName = [System.IO.Path]::GetFileName($script:ExecutablePath)

function Get-RendererChildren {
    param([Parameter(Mandatory)][int]$ParentProcessId)

    $filter = "Name='$($script:ProcessName)'"

    Get-CimInstance -ClassName Win32_Process -Filter $filter |
        Where-Object {
            $_.ParentProcessId -eq $ParentProcessId -and
            $_.CommandLine -match '--renderer-document-process'
        }
}

function Wait-ForRendererChild {
    param(
        [Parameter(Mandatory)][int]$ParentProcessId,
        [Parameter(Mandatory)][int]$TimeoutSeconds,
        [int]$ExcludeProcessId = 0
    )

    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)

    do {
        $parent = Get-Process -Id $ParentProcessId -ErrorAction SilentlyContinue
        if (-not $parent) {
            throw "Browser parent PID $ParentProcessId exited unexpectedly."
        }

        $candidates = @(
            Get-RendererChildren -ParentProcessId $ParentProcessId |
                Where-Object { $_.ProcessId -ne $ExcludeProcessId } |
                Sort-Object CreationDate -Descending
        )

        if ($candidates.Count -gt 1) {
            $ids = ($candidates | ForEach-Object { $_.ProcessId }) -join ', '
            throw "Multiple renderer children found under PID ${ParentProcessId}: $ids"
        }

        if ($candidates.Count -eq 1) {
            return $candidates[0]
        }

        Start-Sleep -Milliseconds 250
    } while ((Get-Date) -lt $deadline)

    return $null
}

function Wait-ForProcessExit {
    param(
        [Parameter(Mandatory)][int]$ProcessId,
        [Parameter(Mandatory)][int]$TimeoutSeconds
    )

    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)

    do {
        $process = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue
        if (-not $process) {
            return $true
        }

        Start-Sleep -Milliseconds 250
    } while ((Get-Date) -lt $deadline)

    return $false
}

Write-Host ''
Write-Host '===== KATZ BROWSER WINDOWS RENDERER RECOVERY TEST ====='
Write-Host "Executable: $script:ExecutablePath"
Write-Host "URL:        $Url"

$browser = Start-Process -FilePath $script:ExecutablePath `
    -ArgumentList @('--isolated-renderer', $Url) `
    -PassThru

$browserId = $browser.Id
Write-Host "Browser PID: $browserId"

$browserInfo = Get-CimInstance -ClassName Win32_Process `
    -Filter "ProcessId=$browserId"

if (-not $browserInfo -or $browserInfo.CommandLine -notmatch '--isolated-renderer') {
    throw 'Could not verify the isolated-renderer browser process.'
}

$renderer = Wait-ForRendererChild `
    -ParentProcessId $browserId `
    -TimeoutSeconds $StartupTimeoutSeconds

if (-not $renderer) {
    throw 'Initial renderer child was not found.'
}

$initialRendererId = [int]$renderer.ProcessId
Write-Host "PASS: initial renderer PID $initialRendererId"

$null = Read-Host 'Exercise the page with scrolling and keyboard input, then press Enter here'

# Re-identify the active child immediately before termination.
$currentChildren = @(
    Get-RendererChildren -ParentProcessId $browserId |
        Sort-Object CreationDate -Descending
)

if ($currentChildren.Count -ne 1) {
    $ids = ($currentChildren | ForEach-Object { $_.ProcessId }) -join ', '
    throw "Expected exactly one renderer child before termination; found $($currentChildren.Count): $ids"
}

$currentRenderer = $currentChildren[0]
$killedRendererId = [int]$currentRenderer.ProcessId

if ($killedRendererId -ne $initialRendererId) {
    Write-Warning "Renderer PID changed from $initialRendererId to $killedRendererId. Continuing only after verifying the current child."
}

# Re-query immediately before termination. The target must still be the
# sole direct renderer child of this exact browser process.
$verifiedChildren = @(
    Get-RendererChildren -ParentProcessId $browserId
)

if ($verifiedChildren.Count -ne 1 -or
    [int]$verifiedChildren[0].ProcessId -ne $killedRendererId) {
    throw 'Renderer identity changed during final verification. Refusing to terminate.'
}

$verifiedProcess = Get-Process -Id $killedRendererId -ErrorAction SilentlyContinue
if (-not $verifiedProcess) {
    throw 'Verified renderer exited before termination.'
}

Write-Host "Terminating verified renderer PID $killedRendererId"
Stop-Process -Id $killedRendererId -Force -ErrorAction Stop

if (-not (Wait-ForProcessExit -ProcessId $killedRendererId -TimeoutSeconds 10)) {
    throw 'Renderer did not exit after termination.'
}

if (-not (Get-Process -Id $browserId -ErrorAction SilentlyContinue)) {
    throw 'FAIL: browser parent exited with its renderer.'
}

$remainingChildren = @(Get-RendererChildren -ParentProcessId $browserId)
if ($remainingChildren.Count -gt 0) {
    throw 'A renderer child still exists after termination.'
}

Write-Host 'PASS: renderer terminated and browser parent survived.'

$recoveryAnswer = Read-Host "When the recovery screen is visible, press Enter to continue (type NO to abort)"
if ($recoveryAnswer -match '^\s*NO\s*$') {
    throw 'Recovery screen was not confirmed. Inspect the browser before continuing.'
}
Write-Host "PASS: recovery screen confirmation received."

Write-Host 'PASS: recovery screen visually confirmed.'

$null = Read-Host 'Press Ctrl+R in the browser, wait until the page reloads, then press Enter here'

$replacement = Wait-ForRendererChild `
    -ParentProcessId $browserId `
    -TimeoutSeconds $RecoveryTimeoutSeconds `
    -ExcludeProcessId $killedRendererId

if (-not $replacement) {
    throw 'Reload did not create a replacement renderer.'
}

if ($replacement.ParentProcessId -ne $browserId) {
    throw 'Replacement renderer has an unexpected parent process.'
}

Write-Host "PASS: replacement renderer PID $($replacement.ProcessId)"
Write-Host "Browser parent PID remains $browserId"

$null = Read-Host 'Close the browser window normally, then press Enter here'

$shutdownDeadline = (Get-Date).AddSeconds($ShutdownTimeoutSeconds)
$cleanShutdown = $false

do {
    $parentRunning = Get-Process -Id $browserId -ErrorAction SilentlyContinue
    $children = @(Get-RendererChildren -ParentProcessId $browserId)

    if (-not $parentRunning -and $children.Count -eq 0) {
        $cleanShutdown = $true
        break
    }

    Start-Sleep -Milliseconds 250
} while ((Get-Date) -lt $shutdownDeadline)

if (-not $cleanShutdown) {
    throw 'Clean shutdown failed: browser or renderer process remains.'
}

Write-Host 'PASS: browser parent exited.'
Write-Host 'PASS: no renderer child remains.'
Write-Host ''
Write-Host 'ALL WINDOWS RENDERER LIFECYCLE CHECKS PASSED.'
