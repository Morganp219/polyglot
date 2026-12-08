param([string]$Name = "world")
Get-ChildItem -Path . -Filter *.log | Remove-Item -WhatIf
Write-Host "Hello, $Name"
