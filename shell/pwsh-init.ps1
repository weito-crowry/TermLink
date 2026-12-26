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
    Write-TermLinkShellState 'idle'
    if ($global:TermLinkOriginalPrompt) {
        & $global:TermLinkOriginalPrompt
    } else {
        "PS $($executionContext.SessionState.Path.CurrentLocation)> "
    }
}
