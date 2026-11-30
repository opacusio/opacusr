// opacusrvdd-activate — creates the OpacusR virtual display device node.
//
// The driver package must be staged first (install-test.ps1 runs
// `pnputil /add-driver opacusrvdd.inf /install`) so PnP can match the
// created device node against opacusrvdd.inf in the driver store.
//
// Two modes:
//
//   (default)  a software device (SWD) tied to this process — the
//              Microsoft IddSample flow: the virtual monitor lives while
//              this process runs; press 'x' to remove it.
//
//   --persist  a persistent root-enumerated devnode
//              (ROOT\OPACUSRVDD\0000) created via SetupDiCreateDeviceInfo
//              + DIF_REGISTERDEVICE (the canonical devcon-install recipe):
//              the monitor survives reboots and this process may exit —
//              remove it with uninstall-test.ps1 (or
//              `pnputil /remove-device ROOT\OPACUSRVDD\0000`).
//
// Requires elevation (the driver store and device registration are
// machine-wide).

#include <iostream>
#include <windows.h>
#include <swdevice.h>
#include <conio.h>
#include <setupapi.h>
#include <devguid.h>

VOID WINAPI
CreationCallback(
    _In_ HSWDEVICE hSwDevice,
    _In_ HRESULT hrCreateResult,
    _In_opt_ PVOID pContext,
    _In_opt_ PCWSTR pszDeviceInstanceId
    )
{
    HANDLE hEvent = *(HANDLE*) pContext;

    SetEvent(hEvent);
    UNREFERENCED_PARAMETER(hSwDevice);
    UNREFERENCED_PARAMETER(hrCreateResult);
    UNREFERENCED_PARAMETER(pszDeviceInstanceId);
}

static int RunSwdDevice()
{
    HANDLE hEvent = CreateEvent(nullptr, FALSE, FALSE, nullptr);
    HSWDEVICE hSwDevice;
    SW_DEVICE_CREATE_INFO createInfo = { 0 };
    PCWSTR description = L"opacusr Virtual Display Adapter";

    // These match the Pnp ids in the inf file so OS will load the driver
    // when the device is created.
    PCWSTR instanceId = L"opacusrvdd";
    PCWSTR hardwareIds = L"opacusrvdd\0\0";
    PCWSTR compatibleIds = L"opacusrvdd\0\0";

    createInfo.cbSize = sizeof(createInfo);
    createInfo.pszzCompatibleIds = compatibleIds;
    createInfo.pszInstanceId = instanceId;
    createInfo.pszzHardwareIds = hardwareIds;
    createInfo.pszDeviceDescription = description;

    createInfo.CapabilityFlags = SWDeviceCapabilitiesRemovable |
                                 SWDeviceCapabilitiesSilentInstall |
                                 SWDeviceCapabilitiesDriverRequired;

    // Create the device
    HRESULT hr = SwDeviceCreate(L"opacusrvdd",
                                L"HTREE\\ROOT\\0",
                                &createInfo,
                                0,
                                nullptr,
                                CreationCallback,
                                &hEvent,
                                &hSwDevice);
    if (FAILED(hr))
    {
        printf("SwDeviceCreate failed with 0x%lx\n", hr);
        return 1;
    }

    // Wait for callback to signal that the device has been created
    printf("Waiting for device to be created....\n");
    DWORD waitResult = WaitForSingleObject(hEvent, 10*1000);
    if (waitResult != WAIT_OBJECT_0)
    {
        printf("Wait for device creation failed\n");
        return 1;
    }
    printf("Device created\n\n");

    // Now wait for user to indicate the device should be stopped
    printf("Press 'x' to exit and destroy the software device\n");
    bool bExit = false;
    do
    {
        // Wait for key press
        int key = _getch();

        if (key == 'x' || key == 'X')
        {
            bExit = true;
        }
    }while (!bExit);

    // Stop the device, this will cause the driver to be unloaded
    SwDeviceClose(hSwDevice);

    return 0;
}

static int RunPersistentDevice()
{
    GUID classGuid = GUID_DEVCLASS_DISPLAY;

    HDEVINFO set = SetupDiCreateDeviceInfoList(&classGuid, nullptr);
    if (set == INVALID_HANDLE_VALUE)
    {
        printf("SetupDiCreateDeviceInfoList failed with %lu\n", GetLastError());
        return 1;
    }

    SP_DEVINFO_DATA dev = {};
    dev.cbSize = sizeof(dev);
    if (!SetupDiCreateDeviceInfo(set,
                                 L"ROOT\\OPACUSRVDD\\0000",
                                 &classGuid,
                                 L"opacusr Virtual Display Adapter",
                                 nullptr,
                                 0,
                                 &dev))
    {
        printf("SetupDiCreateDeviceInfo failed with %lu\n", GetLastError());
        SetupDiDestroyDeviceInfoList(set);
        return 1;
    }

    if (!SetupDiCallClassInstaller(set, nullptr, &dev, DIF_REGISTERDEVICE))
    {
        printf("DIF_REGISTERDEVICE failed with %lu\n", GetLastError());
        SetupDiDestroyDeviceInfoList(set);
        return 1;
    }

    SetupDiDestroyDeviceInfoList(set);
    printf("Root device ROOT\\OPACUSRVDD\\0000 registered.\n");
    printf("PnP matches it against the staged opacusrvdd.inf — the monitor\n");
    printf("arrives once the driver loads and persists across reboots.\n");
    return 0;
}

int __cdecl main(int argc, wchar_t *argv[])
{
    if (argc > 1 && wcscmp(argv[1], L"--persist") == 0)
    {
        return RunPersistentDevice();
    }
    return RunSwdDevice();
}
