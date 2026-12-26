# TermLink shell integration for PowerShell 7 (M4).
#
# Loaded only inside TermLink sessions (dot-sourced at spawn);
# the user's profile is never modified. History capture:
#
# - PSReadLine AddToHistoryHandler fires when a command is
#   accepted, before execution, so the recorded cwd is the
#   pre-execution directory. Multi-line input arrives as one
#   string and stays one record. Japanese text is kept as-is.
# - The prompt wrapper runs after execution and appends one
#   JSONL record to the per-session inbox file named by
#   $env:TERMLINK_HISTORY_INBOX. Core (or the GUI in local
#   fallback) ingests the inbox into the history store; this
#   script never writes the shared history directly.
# - Exit code: the handler resets $LASTEXITCODE before
#   execution so a stale native exit code cannot leak into a
#   later cmdlet result. At prompt time: a set $LASTEXITCODE
#   wins, success without one is 0, failure without one is 1
#   (cmdlet error). This is a heuristic, not an exact capture
#   for every pipeline shape.
# - Nothing is auto-executed on restore. Re-running history is
#   always an explicit GUI action.
# - Up-arrow history: PSReadLine's default history file is
#   shared by every pwsh on the machine, so commands typed in
#   other tabs (or outside TermLink entirely) would surface
#   with the up arrow here, and this tab's commands would leak
#   into the shared file. When TERMLINK_PSREADLINE_HISTORY is
#   set, point PSReadLine at this tab's own history file
#   instead and drop any shared history already loaded into
#   memory. The shared file itself is never touched.
# - Shell state: the prompt wrapper also appends a
#   {"kind":"shell_state","state":"idle"} record and the
#   history handler a "busy" one, so Core/GUI can show whether
#   this tab is waiting for input or running a command (tab
#   status dot). These records share the inbox file; ingest
#   separates them from history by kind.
# - Tab restore state (2026-12-26): at load, the current
#   environment is snapshotted as this session's baseline.
#   That snapshot is the parent environment plus any diff
#   restored for this tab (named by TERMLINK_RESTORE_STATE)
#   plus profile changes, so the restored entries are folded
#   back out of the baseline: an "added" entry means the
#   parent did not have the variable, a "changed"/"removed"
#   entry means the parent had it with a value this script
#   does not need to know. At each prompt the current
#   environment is diffed against the baseline (undefined /
#   empty / defined kept distinct, names case-insensitive)
#   and, when it or the working directory changed, one
#   {"kind":"shell_env",...} record is appended to the
#   inbox. Core/GUI persists it per stable tab id and a
#   restarted tab starts in the recorded directory with the
#   diff applied over the then-current parent environment.
#   Secret-looking names (TERMLINK_ENV_SECRET_PATTERNS,
#   supplied by the spawner from the same list the recorder
#   uses) are reported by name and change kind only; their
#   values never leave this process. TERM and TERMLINK_*
#   are TermLink's own and never part of the diff. Oversized
#   entries are omitted and counted, never truncated.
#
# - Startup script (2026-12-26): when a script is
#   registered for this tab it runs here, after the
#   restore state above has been applied by the spawner
#   (recorded directory and environment diff) and after
#   the baseline snapshot, before the first prompt. Two
#   forms, never both: TERMLINK_STARTUP_SCRIPT names a
#   .ps1/.cmd/.bat file, or TERMLINK_STARTUP_SCRIPT_BODY
#   carries an inline body typed in the GUI with
#   TERMLINK_STARTUP_SCRIPT_INLINE_KIND saying
#   powershell or batch. The inline variables are removed
#   from the environment before the body runs, so child
#   processes do not inherit the body. PowerShell (file
#   or inline script block) is dot-sourced into this
#   session, so directory and environment changes it
#   makes stay in the tab and are then recorded as
#   environment diff like any other change
#   (secret-looking names still excluded); plain
#   variables and functions defined in the script do not
#   outlive the call, exactly as with a dot-sourced .ps1
#   here, so use $global: / function:global: for those.
#   Batch runs through cmd.exe /d /c inheriting the
#   restored directory and environment; changes it makes
#   do not come back into pwsh. An inline batch body goes
#   through a temporary .cmd file (written in the system
#   OEM code page, which is what cmd.exe reads batch
#   files in, with line endings normalised to CRLF) that
#   is deleted when cmd.exe returns. A missing file, an
#   unsupported extension, or a failing script prints an
#   error line in the tab and the shell continues; nothing
#   fails silently. The header line prints before running
#   so a long script does not look like a frozen tab; for
#   an inline body it names the kind only, never the body.
#   Ctrl+C interrupts it like any other command. Note a
#   PowerShell script that calls exit ends the tab's
#   shell, as dot-sourcing implies.
#
# If the inbox variable is absent the script does nothing, so
# dot-sourcing it outside TermLink is harmless.

if (-not $env:TERMLINK_HISTORY_INBOX) { return }
if ($global:TermLinkHistoryInstalled) { return }
$global:TermLinkHistoryInstalled = $true
$global:TermLinkPendingHistory = $null

function global:Write-TermLinkShellState {
    param([string]$State)
    try {
        if (-not $env:TERMLINK_HISTORY_INBOX) { return }
        $record = [ordered]@{
            kind  = 'shell_state'
            state = $State
            ts    = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
        }
        $line = $record | ConvertTo-Json -Compress
        $dir = Split-Path -Parent $env:TERMLINK_HISTORY_INBOX
        if ($dir -and -not (Test-Path -LiteralPath $dir)) {
            [void](New-Item -ItemType Directory -Path $dir -Force)
        }
        [IO.File]::AppendAllText(
            $env:TERMLINK_HISTORY_INBOX,
            $line + "`n",
            [Text.UTF8Encoding]::new($false))
    } catch {
        # Shell state must never break the shell.
    }
}

$global:TermLinkEnvBaseline = $null
$global:TermLinkLastEnvReport = $null
$global:TermLinkLastCwd = ''

function global:Test-TermLinkSecretEnvName {
    param([string]$FoldedName)
    foreach ($pattern in $global:TermLinkSecretEnvPatterns) {
        if ($pattern -and $FoldedName.Contains($pattern)) { return $true }
    }
    return $false
}

function global:Get-TermLinkEnvSnapshot {
    # Folded name -> @{ Name; Value }. TERM and TERMLINK_*
    # are TermLink's own spawn settings, never diff entries.
    $snapshot = @{}
    $variables = [Environment]::GetEnvironmentVariables()
    foreach ($key in $variables.Keys) {
        $name = [string]$key
        if ($name -ieq 'TERM' -or $name.StartsWith('TERMLINK_', [StringComparison]::OrdinalIgnoreCase)) {
            continue
        }
        $snapshot[$name.ToUpperInvariant()] = @{
            Name  = $name
            Value = [string]$variables[$key]
        }
    }
    return $snapshot
}

function global:Initialize-TermLinkEnvBaseline {
    try {
        $patterns = $env:TERMLINK_ENV_SECRET_PATTERNS
        if ($patterns) {
            $global:TermLinkSecretEnvPatterns = @(
                $patterns.Split(',') | ForEach-Object { $_.Trim().ToUpperInvariant() } |
                    Where-Object { $_ }
            )
        } else {
            # Fallback for a spawner that does not pass the
            # list; keep in sync with SECRET_ENV_PATTERNS in
            # termlink-core tab_restore.rs.
            $global:TermLinkSecretEnvPatterns = @(
                'TOKEN', 'SECRET', 'PASSWORD', 'PASSWD', 'KEY', 'AUTH',
                'CREDENTIAL', 'PRIVATE', 'BEARER', 'SESSION', 'COOKIE', 'API_KEY'
            )
        }
        $baseline = @{}
        $snapshot = Get-TermLinkEnvSnapshot
        foreach ($folded in $snapshot.Keys) {
            $baseline[$folded] = @{
                Name    = $snapshot[$folded].Name
                Value   = $snapshot[$folded].Value
                Unknown = $false
            }
        }
        # Fold the restored diff back out (see header): the
        # baseline is the parent environment, so a restored
        # variable keeps showing as a diff and is recorded
        # again for the next restart instead of vanishing.
        $restorePath = $env:TERMLINK_RESTORE_STATE
        if ($restorePath -and (Test-Path -LiteralPath $restorePath)) {
            foreach ($line in [IO.File]::ReadAllLines($restorePath)) {
                if (-not $line.Trim()) { continue }
                try { $entry = $line | ConvertFrom-Json } catch { continue }
                if ($entry.kind -ne 'env' -or -not $entry.name) { continue }
                $folded = ([string]$entry.name).ToUpperInvariant()
                if ($entry.state -eq 'added') {
                    $baseline.Remove($folded)
                } elseif ($entry.state -eq 'changed' -or $entry.state -eq 'removed') {
                    $baseline[$folded] = @{
                        Name    = [string]$entry.name
                        Value   = $null
                        Unknown = $true
                    }
                }
            }
        }
        $global:TermLinkEnvBaseline = $baseline
        $location = Get-Location
        if ($location.Provider.Name -eq 'FileSystem') {
            $global:TermLinkLastCwd = $location.Path
        }
    } catch {
        # Restore reporting must never break the shell; a
        # missing baseline simply disables it.
        $global:TermLinkEnvBaseline = $null
    }
}

function global:Write-TermLinkEnvState {
    try {
        if (-not $env:TERMLINK_HISTORY_INBOX) { return }
        if ($null -eq $global:TermLinkEnvBaseline) { return }
        $location = Get-Location
        if ($location.Provider.Name -eq 'FileSystem') {
            $global:TermLinkLastCwd = $location.Path
        }
        $baseline = $global:TermLinkEnvBaseline
        $current = Get-TermLinkEnvSnapshot
        $changes = [Collections.Generic.List[object]]::new()
        foreach ($folded in $current.Keys) {
            $entry = $current[$folded]
            if (-not $baseline.ContainsKey($folded)) {
                $changes.Add(@{ Name = $entry.Name; State = 'added'; Value = $entry.Value })
            } elseif ($baseline[$folded].Unknown) {
                # Parent had it with an unknown value (restored
                # changed/removed): still present means it
                # still differs from the parent.
                $changes.Add(@{ Name = $entry.Name; State = 'changed'; Value = $entry.Value })
            } elseif ($entry.Value -cne $baseline[$folded].Value) {
                $changes.Add(@{ Name = $entry.Name; State = 'changed'; Value = $entry.Value })
            }
        }
        foreach ($folded in $baseline.Keys) {
            if (-not $current.ContainsKey($folded)) {
                $changes.Add(@{
                    Name  = $baseline[$folded].Name
                    State = 'removed'
                    Value = $null
                })
            }
        }
        $sorted = @($changes | Sort-Object { $_.Name.ToUpperInvariant() })
        $entryLines = [Collections.Generic.List[string]]::new()
        $excludedLines = [Collections.Generic.List[string]]::new()
        $omitted = 0
        $totalBytes = 0
        foreach ($change in $sorted) {
            if (Test-TermLinkSecretEnvName $change.Name.ToUpperInvariant()) {
                # Name and kind only; the value stays in this
                # process.
                if ($excludedLines.Count -ge 512) { $omitted++; continue }
                $excludedLines.Add(([ordered]@{
                    name  = $change.Name
                    state = $change.State
                } | ConvertTo-Json -Compress))
                continue
            }
            $valueBytes = 0
            if ($null -ne $change.Value) {
                $valueBytes = [Text.Encoding]::UTF8.GetByteCount([string]$change.Value)
            }
            $size = [Text.Encoding]::UTF8.GetByteCount($change.Name) + $valueBytes
            if ($valueBytes -gt 32768 -or $entryLines.Count -ge 512 -or
                ($totalBytes + $size) -gt 131072) {
                $omitted++
                continue
            }
            $totalBytes += $size
            $record = [ordered]@{ name = $change.Name; state = $change.State }
            if ($change.State -ne 'removed') { $record.value = [string]$change.Value }
            $entryLines.Add(($record | ConvertTo-Json -Compress))
        }
        $entriesText = $entryLines -join "`n"
        $excludedText = $excludedLines -join "`n"
        $reportKey = "$($global:TermLinkLastCwd)`n$entriesText`n$excludedText`n$omitted"
        if ($reportKey -ceq $global:TermLinkLastEnvReport) { return }
        $global:TermLinkLastEnvReport = $reportKey
        $record = [ordered]@{
            kind     = 'shell_env'
            cwd      = [string]$global:TermLinkLastCwd
            entries  = $entriesText
            excluded = $excludedText
            omitted  = $omitted
            ts       = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
        }
        $line = $record | ConvertTo-Json -Compress
        $dir = Split-Path -Parent $env:TERMLINK_HISTORY_INBOX
        if ($dir -and -not (Test-Path -LiteralPath $dir)) {
            [void](New-Item -ItemType Directory -Path $dir -Force)
        }
        [IO.File]::AppendAllText(
            $env:TERMLINK_HISTORY_INBOX,
            $line + "`n",
            [Text.UTF8Encoding]::new($false))
    } catch {
        # Restore reporting must never break the prompt.
    }
}


function global:Invoke-TermLinkStartupScript {
    $scriptPath = $env:TERMLINK_STARTUP_SCRIPT
    $inlineKind = $env:TERMLINK_STARTUP_SCRIPT_INLINE_KIND
    $inlineBody = $env:TERMLINK_STARTUP_SCRIPT_BODY
    if (-not $scriptPath -and -not $inlineBody) { return }
    # The body must not leak into child processes through
    # the environment; take it out before running anything.
    Remove-Item Env:TERMLINK_STARTUP_SCRIPT_INLINE_KIND -ErrorAction SilentlyContinue
    Remove-Item Env:TERMLINK_STARTUP_SCRIPT_BODY -ErrorAction SilentlyContinue
    if ($inlineBody) {
        $label = if ($inlineKind -eq 'batch') { 'cmd/bat' } else { 'PowerShell' }
        try {
            Write-Host "[TermLink] 起動スクリプト（直接入力・$label）" -ForegroundColor DarkCyan
            if ($inlineKind -eq 'powershell') {
                # Dot-source the body as a script block:
                # environment and directory changes stay in
                # this tab, as with a .ps1 file. There is no
                # $PSScriptRoot for an inline body.
                . ([ScriptBlock]::Create($inlineBody))
            } elseif ($inlineKind -eq 'batch') {
                # cmd.exe reads batch files in the OEM code
                # page and wants CRLF line endings (labels
                # and goto misbehave on bare LF).
                $tempPath = [IO.Path]::Combine(
                    [IO.Path]::GetTempPath(),
                    'termlink-startup-' + [guid]::NewGuid().ToString('N') + '.cmd')
                try {
                    $text = $inlineBody -replace "`r`n", "`n" -replace "`r", "`n" -replace "`n", "`r`n"
                    if (-not $text.EndsWith("`r`n")) { $text += "`r`n" }
                    $oem = [Text.Encoding]::GetEncoding(
                        [Globalization.CultureInfo]::CurrentCulture.TextInfo.OEMCodePage)
                    [IO.File]::WriteAllText($tempPath, $text, $oem)
                    & cmd.exe /d /c "`"$tempPath`""
                    $exitCode = $LASTEXITCODE
                } finally {
                    Remove-Item -LiteralPath $tempPath -Force -ErrorAction SilentlyContinue
                }
                if ($exitCode -ne 0) {
                    Write-Host "[TermLink] 起動スクリプト（直接入力・cmd/bat）が終了コード $exitCode で失敗しました" -ForegroundColor Red
                }
            } else {
                Write-Host "[TermLink] 未対応の種別のため起動スクリプト（直接入力）を実行しません: $inlineKind（対応: powershell / batch）" -ForegroundColor Red
            }
        } catch {
            Write-Host "[TermLink] 起動スクリプト（直接入力・$label）の実行に失敗しました" -ForegroundColor Red
            Write-Host $_.Exception.Message -ForegroundColor Red
        }
        return
    }
    try {
        Write-Host "[TermLink] 起動スクリプト: $scriptPath" -ForegroundColor DarkCyan
        if (-not (Test-Path -LiteralPath $scriptPath -PathType Leaf)) {
            Write-Host "[TermLink] 起動スクリプトが見つかりません: $scriptPath" -ForegroundColor Red
            return
        }
        $extension = [IO.Path]::GetExtension($scriptPath).ToLowerInvariant()
        if ($extension -eq '.ps1') {
            # Dot-source: environment and directory changes
            # stay in this tab's session.
            . $scriptPath
        } elseif ($extension -eq '.cmd' -or $extension -eq '.bat') {
            # Batch inherits the restored directory and
            # environment; its own changes do not return.
            & cmd.exe /d /c "`"$scriptPath`""
            if ($LASTEXITCODE -ne 0) {
                Write-Host "[TermLink] 起動スクリプトが終了コード $LASTEXITCODE で失敗しました: $scriptPath" -ForegroundColor Red
            }
        } else {
            Write-Host "[TermLink] 未対応の拡張子のため起動スクリプトを実行しません: $scriptPath（対応: .ps1 / .cmd / .bat）" -ForegroundColor Red
        }
    } catch {
        Write-Host "[TermLink] 起動スクリプトの実行に失敗しました: $scriptPath" -ForegroundColor Red
        Write-Host $_.Exception.Message -ForegroundColor Red
    }
}

Initialize-TermLinkEnvBaseline

try {
    if ($env:TERMLINK_PSREADLINE_HISTORY) {
        $historyDir = Split-Path -Parent $env:TERMLINK_PSREADLINE_HISTORY
        if ($historyDir -and -not (Test-Path -LiteralPath $historyDir)) {
            [void](New-Item -ItemType Directory -Path $historyDir -Force)
        }
        Set-PSReadLineOption -HistorySavePath $env:TERMLINK_PSREADLINE_HISTORY -HistorySaveStyle SaveIncrementally
        # Drop shared history loaded before this script ran;
        # ClearHistory only clears memory, not the file, and
        # the per-tab file loads on the first prompt.
        try { [Microsoft.PowerShell.PSConsoleReadLine]::ClearHistory() } catch { }
    }
    Set-PSReadLineOption -AddToHistoryHandler {
        param($line)
        try {
            if (-not [string]::IsNullOrWhiteSpace($line)) {
                $global:TermLinkPendingHistory = @{
                    command    = [string]$line
                    cwd_before = (Get-Location).Path
                    ts         = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
                }
                $global:LASTEXITCODE = $null
                Write-TermLinkShellState 'busy'
            }
        } catch {
            # History capture must never break the shell.
        }
        return $true
    }
} catch {
    # PSReadLine unavailable: capture disabled, shell keeps working.
    return
}

$global:TermLinkOriginalPrompt = $function:prompt
function global:prompt {
    $succeeded = $?
    $nativeExit = $global:LASTEXITCODE
    try {
        $pending = $global:TermLinkPendingHistory
        if ($null -ne $pending -and $env:TERMLINK_HISTORY_INBOX) {
            $global:TermLinkPendingHistory = $null
            $exitCode = if ($null -ne $nativeExit) {
                [int]$nativeExit
            } elseif ($succeeded) {
                0
            } else {
                1
            }
            $record = [ordered]@{
                kind       = 'history'
                id         = [guid]::NewGuid().ToString('N')
                ts         = [int64]$pending.ts
                project_id = [string]$env:TERMLINK_PROJECT_ID
                tab_id     = if ($env:TERMLINK_TAB_ID) { [string]$env:TERMLINK_TAB_ID } else { [string]$env:TERMLINK_SESSION_ID }
                shell      = 'pwsh'
                cwd_before = [string]$pending.cwd_before
                command    = [string]$pending.command
                exit_code  = $exitCode
                source     = 'manual'
                pinned     = $false
            }
            $line = $record | ConvertTo-Json -Compress
            $dir = Split-Path -Parent $env:TERMLINK_HISTORY_INBOX
            if ($dir -and -not (Test-Path -LiteralPath $dir)) {
                [void](New-Item -ItemType Directory -Path $dir -Force)
            }
            [IO.File]::AppendAllText(
                $env:TERMLINK_HISTORY_INBOX,
                $line + "`n",
                [Text.UTF8Encoding]::new($false))
        }
    } catch {
        # Never let history capture break the prompt.
    }
    Write-TermLinkEnvState
    Write-TermLinkShellState 'idle'
    if ($global:TermLinkOriginalPrompt) {
        & $global:TermLinkOriginalPrompt
    } else {
        "PS $($executionContext.SessionState.Path.CurrentLocation)> "
    }
}

Invoke-TermLinkStartupScript
