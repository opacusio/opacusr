# ---------------------------------------------------------------------------
# OpacusR virtual-printer helper (driven by
# `opacusr-agent printer install|remove|status`).
#
# Creates a machine-wide printer "OpacusR-Print" backed by the built-in
# "Microsoft Print To PDF" driver and a Local Port pointing at
# <print_spool_dir>\print-to-opacusr.pdf: the driver renders every job to
# PDF and the port writes it straight into the spool directory, silently —
# no dialogs. The per-session OpacusR watcher picks the file up and offers
# it to the connected viewer; nothing ever prints on the host.
#
# The Local Port list lives in
#   HKLM\SYSTEM\CurrentControlSet\Control\Print\Monitors\Local Port\Ports
# so the port registration (and its removal) requires admin rights plus a
# Print Spooler restart — restarting the spooler cancels jobs queued on
# OTHER printers, which the installer only does when (re)installing.
#
# install/remove are idempotent: an existing queue of the same name is
# recreated; an existing port value is overwritten.
# ---------------------------------------------------------------------------

param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('install', 'remove', 'status')]
    [string]$Action,
    [string]$SpoolPath
)

$ErrorActionPreference = 'Stop'

$PrinterName = 'OpacusR-Print'
$DriverName  = 'Microsoft Print To PDF'
$PortFile    = 'print-to-opacusr.pdf'
$LocalPortsKey = 'HKLM:\SYSTEM\CurrentControlSet\Control\Print\Monitors\Local Port\Ports'

function Require-Admin {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'administrator rights are required — run this command from an elevated prompt'
    }
}

function Get-PortPath {
    if ($SpoolPath) { return (Join-Path $SpoolPath $PortFile) }
    return (Join-Path (Join-Path $env:USERPROFILE 'OpacusR-Print') $PortFile)
}

function Restart-Spooler {
    Restart-Service -Name Spooler -Force
    for ($i = 0; $i -lt 30; $i++) {
        if ((Get-Service -Name Spooler).Status -eq 'Running') { return }
        Start-Sleep -Seconds 1
    }
    throw 'the Print Spooler did not come back to Running within 30 s'
}

switch ($Action) {

    'install' {
        Require-Admin
        if (-not (Get-PrinterDriver -Name $DriverName -ErrorAction SilentlyContinue)) {
            throw "driver '$DriverName' is not available on this Windows installation"
        }
        $port = Get-PortPath
        New-Item -ItemType Directory -Force -Path (Split-Path $port) | Out-Null
        New-ItemProperty -Path $LocalPortsKey -Name $port -Value '' `
            -PropertyType String -Force | Out-Null
        Restart-Spooler
        Remove-Printer -Name $PrinterName -ErrorAction SilentlyContinue
        Add-Printer -Name $PrinterName -DriverName $DriverName -PortName $port
        Write-Output "printer '$PrinterName' installed — print jobs land in $port"
    }

    'remove' {
        Require-Admin
        Remove-Printer -Name $PrinterName -ErrorAction SilentlyContinue
        # Remove every port value we could have created (the spool dir is
        # configurable, so the exact name is not known at remove time).
        $ports = Get-ItemProperty -Path $LocalPortsKey
        $ours = $ports.PSObject.Properties.Name | Where-Object { $_.EndsWith($PortFile) }
        foreach ($name in $ours) {
            Remove-ItemProperty -Path $LocalPortsKey -Name $name `
                -ErrorAction SilentlyContinue
        }
        if ($ours) { Restart-Spooler }
        Write-Output "printer '$PrinterName' removed"
    }

    'status' {
        $printer = Get-Printer -Name $PrinterName -ErrorAction SilentlyContinue
        if ($printer) {
            Write-Output "printer=yes driver=$($printer.DriverName) port=$($printer.PortName)"
        } else {
            Write-Output 'printer=no'
        }
    }
}
