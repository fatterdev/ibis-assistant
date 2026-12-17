' Hidden launcher for the Ibis nightly live-eval task (WQ-12 F10).
' The scheduled task runs wscript.exe //B //Nologo this file; the PowerShell
' window never appears. The PS1 keeps its own run log under artifacts/eval.
Option Explicit
Dim fso, shell, dir, ps1, cmd
Set fso = CreateObject("Scripting.FileSystemObject")
Set shell = CreateObject("WScript.Shell")
dir = fso.GetParentFolderName(WScript.ScriptFullName)
ps1 = dir & "\nightly-live-eval.ps1"
cmd = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File """ & ps1 & """ -Quiet"
shell.Run cmd, 0, True
