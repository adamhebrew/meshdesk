#Requires -RunAsAdministrator
<#
.SYNOPSIS
    停止并移除 drift-host 的 Windows 后台自启计划任务。
#>
param(
    [Parameter(Mandatory = $false)]
    [string]$TaskName = "DriftHostAutoStart"
)

$ErrorActionPreference = "SilentlyContinue"

Stop-ScheduledTask -TaskName $TaskName
Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false

Get-Process -Name "drift-host-windows-x86_64" -ErrorAction SilentlyContinue | Stop-Process -Force

Write-Host "已停止并移除 Windows 自启任务：$TaskName" -ForegroundColor Yellow
