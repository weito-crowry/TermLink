# TermLink shell integration for PowerShell 7.
#
# Embedded into the executable and loaded for TermLink sessions.
# M4 implements history capture here: executed command, working
# directory before execution, multi-line input and shell kind are
# reported per tab/project so history survives restarts and can be
# re-run explicitly. Nothing is auto-executed on restore.
