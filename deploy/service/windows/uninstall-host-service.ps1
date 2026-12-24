#Requires -RunAsAdministrator
<#
.SYNOPSIS
    停止并移除 drift 的 Windows 后台自启计划任务。
#>
param(
    [Parameter(Mandatory = $false)]
    [string]$TaskName = "DriftHostAutoStart"
)

$ErrorActionPreference = "SilentlyContinue"

Stop-ScheduledTask -TaskName $TaskName
Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false

Get-Process -Name "drift-windows-x86_64" -ErrorAction SilentlyContinue | Stop-Process -Force
Get-Process -Name "drift" -ErrorAction SilentlyContinue | Stop-Process -Force

Write-Host "已停止并移除 Windows 自启任务：$TaskName" -ForegroundColor Yellow
