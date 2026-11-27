$ErrorActionPreference = "Stop"

Write-Host ""
Write-Host "  Installing ghostshare..." -ForegroundColor Cyan
cargo install --path $PSScriptRoot

Write-Host "  Setting up Windows 'Send to -> Ghostshare' shortcut..." -ForegroundColor Magenta
& ghostshare setup
Write-Host ""
