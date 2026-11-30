# uninstall-test.ps1 - remove the opacusrvdd virtual display and its
# test-signing trust. Run from an elevated PowerShell inside the unpacked
# artifact:
#   .\uninstall-test.ps1
#
# Removes, in order:
#   1. the persistent device node ROOT\OPACUSRVDD\0000 (the --persist
#      monitor; a live SWD monitor disappears with its activator process);
#   2. the staged driver package (pnputil /delete-driver /uninstall);
#   3. the opacusr test certificate from Root + TrustedPublisher.

#Requires -RunAsAdministrator
$ErrorActionPreference = 'Continue'
$pkg = if ($PSScriptRoot) { $PSScriptRoot } else { '.' }

Write-Host '[1/3] removing the device node'
pnputil /remove-device 'ROOT\OPACUSRVDD\0000'

Write-Host '[2/3] deleting the driver package'
$inf = Get-ChildItem -Path $pkg -Filter 'opacusrvdd.inf' | Select-Object -First 1
if ($inf) { pnputil /delete-driver $inf.FullName /uninstall }

Write-Host '[3/3] removing the test certificate'
Get-ChildItem Cert:\LocalMachine\Root,
              Cert:\LocalMachine\TrustedPublisher |
    Where-Object { $_.Subject -like '*opacusr*' } |
    Remove-Item

Write-Host 'Done - the virtual monitor and its package are gone.'
