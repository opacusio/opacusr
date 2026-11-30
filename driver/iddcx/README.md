# opacusrvdd — the OpacusR virtual display driver (IddCx, UMDF)

A Windows virtual monitor for [privacy mode v2](../../docs/platforms.md#privacy-mode):
while a remote session runs on the virtual display, the host's physical
screens keep showing the user's own desktop — nothing sensitive ever
appears on them. The agent prefers this monitor automatically when
privacy mode is on (`privacy_display = off` forces the v1 blanking path).

## Provenance

Vendored from the Microsoft **IddSample** (Windows-driver-samples,
`video/IndirectDisplay`, MIT license, copyright headers preserved) and
adapted by `scripts/ckpt_iddcx_driver.py` (exact-match-asserted
transforms — upstream drift aborts the generator loudly instead of
producing silently-wrong output):

- **One OpacusR-branded monitor** instead of the three sample ones, with
  a generated checksum-verified EDID (1.4, digital, sRGB
  chromaticities, 597x336 mm, name "OpacusR VDD", preferred DTD
  1920x1080@60 @ 148.5 MHz, CEA-861 blanking). The DTD byte layout was
  pinned empirically by decoding the two real monitor EDIDs shipped in
  the upstream sample (Dell 2560x1440, Lenovo 3840x2160).
- **Branding**: `opacusrvdd.inf/.dll/.cat`, adapter description
  "opacusr Virtual Display Adapter" (the INF `DriverDesc` — exactly how
  the agent recognizes the adapter, see the agent integration below),
  own WPP tracing GUID. The INF pins a dedicated `DeviceGroupId`
  `opacusrvddGroup` (UMDF host pooling: a driver crash cannot take
  unrelated UMDF devices down), hw-ids `Root/opacusrvdd` + `opacusrvdd`.
- **`opacusrvdd-activate.exe`** (from IddSampleApp): the default flow is
  the sample's SWD device (the monitor lives while the process runs);
  the new `--persist` mode registers a persistent root devnode
  `ROOT\OPACUSRVDD\0000` via `SetupDiCreateDeviceInfo` +
  `DIF_REGISTERDEVICE` (the canonical devcon-install recipe) — the
  monitor survives reboots, no helper process needed. `setupapi.lib`
  added to the app project for it.

## Layout

```
driver/iddcx/
  opacusrvdd.sln            # driver + activator, x64
  driver/                   # the UMDF IddCx driver
    Driver.cpp/.h           #   adapter init, monitor/mode enumeration
    Trace.h                 #   WPP tracing (own GUID)
    opacusrvdd.inf          #   Display-class install (DriverVer stamped by CI)
    opacusrvdd.rc/.vcxproj/.filters
  activate/                 # opacusrvdd-activate.exe (SWD / --persist)
  install-test.ps1          # stage + activate (elevated)
  uninstall-test.ps1        # node + package + cert removal
```

## Build & test-signing (CI)

`.github/workflows/driver.yml` builds the package in the EWDK ISO (VS
Build Tools + WDK; the `EWDK_ISO_URL` repo variable pins an ISO when the
stable fwlink refresh breaks things), stamps `DriverVer` (build date +
run number), signs `opacusrvdd.dll` with an ephemeral self-signed
`CodeSigningCert`, runs `inf2cat /os:10_X64`, signs the `.cat`, and
uploads the **opacusrvdd-testsigned-x64** artifact (inf/dll/cat/cer/exe +
install/uninstall helpers + README + SHA256SUMS).

UMDF-only means the target machine needs **no test-signing boot mode**:
the certificate just has to be trusted (the install helper does it).

## Install (test-signed artifact)

```powershell
# elevated
.\install-test.ps1            # cert → stores, pnputil /add-driver, activator --persist
.\uninstall-test.ps1          # node ROOT\OPACUSRVDD\0000, package, cert
```

`install-test.ps1 -Persist:$false` keeps the default SWD flow instead of
the persistent devnode.

## Agent integration

`opacusr-capture::dxgi` enumerates the adapter description per output
(`GetDesc1`); `opacusr-capture::virtual_monitor::is_opacusr_virtual_display`
matches the plain case-insensitive `opacusr` substring in the adapter
description — foreign IddCx drivers (the Microsoft sample, third-party
monitors) are NEVER auto-preferred. When privacy mode is on and
`privacy_display != off`, `spawn_host` captures
`virtual_monitor_capture()` — the session runs on the virtual monitor
with a notice; any failure degrades honestly to v1 display blanking.

## Production signing (follow-up)

The CI artifact is test-signed and stays CI-only — it is **not attached
to releases**. Release distribution needs attestation signing with an EV
certificate via the Microsoft Hardware Dev Center (the attested catalog
replaces the test-signed one; the INF and the build are unchanged).
