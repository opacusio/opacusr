# install-test.ps1 - stage and activate the test-signed opacusrvdd package.
#
# Run from an elevated PowerShell inside the unpacked artifact:
#   .\install-test.ps1
#
# What it does:
#   1. imports opacusrvdd-test.cer into LocalMachine\Root and
#      LocalMachine\TrustedPublisher (a self-signed test certificate is
#      trusted only where you put it);
#   2. stages the driver package: pnputil /add-driver opacusrvdd.inf
#      /install (UMDF-only, so no test-signing boot mode is needed);
#   3. registers the persistent root devnode ROOT\OPACUSRVDD\0000 via
#      opacusrvdd-activate.exe --persist - the monitor survives reboots
#      with no helper process. Omit -Persist to keep the default SWD flow
#      instead (the monitor lives while the activator process runs).

[CmdletBinding()]
param(
    # The monitor appears after the driver package is staged and the
    # device node is registered; PnP matches the node against the INF.
    [switch]$Persist
)

#Requires -RunAsAdministrator
$ErrorActionPreference = 'Stop'

$pkg = if ($PSScriptRoot) { $PSScriptRoot } else { '.' }
$cer = Join-Path $pkg 'opacusrvdd-test.cer'
$inf = Join-Path $pkg 'opacusrvdd.inf'
$exe = Join-Path $pkg 'opacusrvdd-activate.exe'

Write-Host '[1/3] importing the test certificate (Root + TrustedPublisher)'
Import-Certificate -FilePath $cer -CertStoreLocation Cert:\LocalMachine\Root | Out-Null
Import-Certificate -FilePath $cer -CertStoreLocation Cert:\LocalMachine\TrustedPublisher | Out-Null

Write-Host '[2/3] staging the driver package (pnputil)'
pnputil /add-driver $inf /install
if ($LASTEXITCODE -ne 0) { throw "pnputil /add-driver failed with $LASTEXITCODE" }

Write-Host '[3/3] creating the virtual display device node'
& $exe @(' --persist' | Where-Object { $Persist })
if ($LASTEXITCODE -ne 0) { throw "opacusrvdd-activate failed with $LASTEXITCODE" }

Write-Host 'Done - the "opacusr Virtual Display Adapter" monitor should appear in display settings.'
Write-Host 'Uninstall: .\uninstall-test.ps1'
