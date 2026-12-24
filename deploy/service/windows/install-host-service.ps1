#Requires -RunAsAdministrator
<#
.SYNOPSIS
    将统一应用 drift 注册为 Windows 登录后自动运行的后台高权限被控服务（--host-only）。
.DESCRIPTION
    Windows 的 Session 0 系统服务无法直接访问交互式桌面（Session 0 Isolation），
    因此使用任务计划程序（Task Scheduler）在用户登录时以最高权限（Highest）在当前桌面会话静默启动 drift --host-only，
    并在异常退出时自动重启。
.EXAMPLE
    .\install-host-service.ps1 -ExePath "C:\drift\drift-windows-x86_64.exe" -WorkDir "C:\drift"
#>
param(
    [Parameter(Mandatory = $false)]
    [string]$TaskName = "DriftHostAutoStart",

    [Parameter(Mandatory = $false)]
    [string]$ExePath = (Join-Path $PSScriptRoot "drift-windows-x86_64.exe"),

    [Parameter(Mandatory = $false)]
    [string]$WorkDir = "",

    [Parameter(Mandatory = $false)]
    [string]$ExtraArgs = ""
)

$ErrorActionPreference = "Stop"

$ResolvedExe = (Resolve-Path $ExePath -ErrorAction Stop).Path
if ([string]::IsNullOrWhiteSpace($WorkDir)) {
    $WorkDir = Split-Path -Parent $ResolvedExe
}
$ResolvedWorkDir = (Resolve-Path $WorkDir -ErrorAction Stop).Path

$ConfigPath = Join-Path $ResolvedWorkDir "drift.toml"
if (-not (Test-Path $ConfigPath)) {
    Write-Warning "未在 $ResolvedWorkDir 发现 drift.toml。建议先配置 drift.toml（包含 relay_url 与 allow_peers / access_token）。"
}

$LogDir = Join-Path $ResolvedWorkDir "logs"
New-Item -ItemType Directory -Force -Path $LogDir | Out-Null
$WrapperPath = Join-Path $ResolvedWorkDir "run-drift-host-hidden.vbs"
$CmdLine = "`"$ResolvedExe`" --host-only"
if (-not [string]::IsNullOrWhiteSpace($ExtraArgs)) {
    $CmdLine = "$CmdLine $ExtraArgs"
}

$BatPath = Join-Path $ResolvedWorkDir "run-drift-host.cmd"
$BatContent = @"
@echo off
cd /d "$ResolvedWorkDir"
$CmdLine >> "$LogDir\drift-host.log" 2>&1
"@
Set-Content -Path $BatPath -Value $BatContent -Encoding ASCII

$VbsContent = @"
Set WshShell = CreateObject("WScript.Shell")
WshShell.CurrentDirectory = "$ResolvedWorkDir"
WshShell.Run """$BatPath""", 0, False
"@
Set-Content -Path $WrapperPath -Value $VbsContent -Encoding ASCII

$Action = New-ScheduledTaskAction -Execute "wscript.exe" -Argument "`"$WrapperPath`"" -WorkingDirectory $ResolvedWorkDir
$Trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
$Principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Highest
$Settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -StartWhenAvailable `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -RestartCount 999 `
    -RestartInterval (New-TimeSpan -Minutes 1) `
    -MultipleInstances IgnoreNew

Register-ScheduledTask `
    -TaskName $TaskName `
    -Action $Action `
    -Trigger $Trigger `
    -Principal $Principal `
    -Settings $Settings `
    -Description "drift unified remote desktop host background auto-start (interactive desktop session)" `
    -Force | Out-Null

Start-ScheduledTask -TaskName $TaskName

Write-Host "============================================================" -ForegroundColor Green
Write-Host "drift Windows 后台被控自启任务已安装并启动！" -ForegroundColor Green
Write-Host "任务名称 : $TaskName"
Write-Host "程序路径 : $ResolvedExe --host-only"
Write-Host "工作目录 : $ResolvedWorkDir"
Write-Host "日志文件 : $LogDir\drift-host.log"
Write-Host "查看状态 : Get-ScheduledTask -TaskName $TaskName"
Write-Host "卸载命令 : .\uninstall-host-service.ps1 -TaskName $TaskName"
Write-Host "============================================================" -ForegroundColor Green
