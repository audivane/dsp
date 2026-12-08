/*
    Audivane DSP virtual audio driver: device callbacks.

    Copyright (c) Microsoft Corporation. All rights reserved.
    Copyright (c) 2026 Triet.

    Derived from the ACX AudioCodec sample (AudioCodec/Driver/Device.cpp).
    Licensed under the Microsoft Public License (MS-PL), see LICENSE in
    windows/driver/.

    Changes from the sample: two render circuits ("Audivane DSP" and
    "Audivane Direct") only, no idle power policy
    (a virtual device stays in D0), one device instance, and a control
    device per device instance (see control.cpp for its lifetime).

    THIS CODE AND INFORMATION IS PROVIDED "AS IS" WITHOUT WARRANTY OF ANY
    KIND, EITHER EXPRESSED OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
    IMPLIED WARRANTIES OF MERCHANTABILITY AND/OR FITNESS FOR A PARTICULAR
    PURPOSE.
*/

#include "driver.h"

// Component ID of the "Audivane DSP" render circuit.
// {998A0AC7-E38F-4EE0-BE5F-E84C78275DAD}
DEFINE_GUID(AV_DSP_COMPONENT_GUID,
    0x998a0ac7, 0xe38f, 0x4ee0, 0xbe, 0x5f, 0xe8, 0x4c, 0x78, 0x27, 0x5d, 0xad);

// Component ID of the "Audivane Direct" render circuit.
// {5E6A397A-E6B6-46F8-8629-73C08B8C41B6}
DEFINE_GUID(AV_DIRECT_COMPONENT_GUID,
    0x5e6a397a, 0xe6b6, 0x46f8, 0x86, 0x29, 0x73, 0xc0, 0x8b, 0x8c, 0x41, 0xb6);

// Must match KSNAME_Dsp and KSNAME_Direct in AudivaneDsp.inx.
DECLARE_CONST_UNICODE_STRING(kDspCircuitName, L"AudivaneDsp");
DECLARE_CONST_UNICODE_STRING(kDirectCircuitName, L"AudivaneDirect");

NTSTATUS AvEvtDeviceAdd(_In_ WDFDRIVER Driver, _Inout_ PWDFDEVICE_INIT DeviceInit)
{
    if (InterlockedCompareExchange(&g_Av.DeviceClaimed, 1, 0) != 0) {
        AV_LOG_ERROR("a second device instance is not supported");
        return STATUS_DEVICE_ALREADY_ATTACHED;
    }

    ACX_DEVICEINIT_CONFIG devInitCfg;
    ACX_DEVICEINIT_CONFIG_INIT(&devInitCfg);
    NTSTATUS status = AcxDeviceInitInitialize(DeviceInit, &devInitCfg);
    if (!NT_SUCCESS(status)) {
        InterlockedExchange(&g_Av.DeviceClaimed, 0);
        return status;
    }

    WDF_PNPPOWER_EVENT_CALLBACKS pnpPowerCallbacks;
    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&pnpPowerCallbacks);
    pnpPowerCallbacks.EvtDevicePrepareHardware = AvEvtDevicePrepareHardware;
    pnpPowerCallbacks.EvtDeviceReleaseHardware = AvEvtDeviceReleaseHardware;
    WdfDeviceInitSetPnpPowerEventCallbacks(DeviceInit, &pnpPowerCallbacks);

    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, AV_DEVICE_CONTEXT);
    attributes.EvtCleanupCallback = AvEvtDeviceContextCleanup;

    WDFDEVICE device = nullptr;
    status = WdfDeviceCreate(&DeviceInit, &attributes, &device);
    if (!NT_SUCCESS(status)) {
        InterlockedExchange(&g_Av.DeviceClaimed, 0);
        return status;
    }
    // From here the cleanup callback releases everything, including the claim.

    ACX_DEVICE_CONFIG devCfg;
    ACX_DEVICE_CONFIG_INIT(&devCfg);
    AV_RETURN_IF_FAILED(AcxDeviceInitialize(device, &devCfg));

    WDF_DEVICE_PNP_CAPABILITIES pnpCaps;
    WDF_DEVICE_PNP_CAPABILITIES_INIT(&pnpCaps);
    pnpCaps.SurpriseRemovalOK = WdfTrue;
    WdfDeviceSetPnpCapabilities(device, &pnpCaps);

    AV_RETURN_IF_FAILED(AvControlCreate(Driver));
    return STATUS_SUCCESS;
}

NTSTATUS AvEvtDevicePrepareHardware(_In_ WDFDEVICE Device, _In_ WDFCMRESLIST ResourceList,
                                    _In_ WDFCMRESLIST ResourceListTranslated)
{
    UNREFERENCED_PARAMETER(ResourceList);
    UNREFERENCED_PARAMETER(ResourceListTranslated);

    // ACX deletes each removed circuit. Recreate missing circuits on Prepare,
    // and leave any successful registrations for ReleaseHardware on failure.
    for (ULONG i = 0; i < AV_ENDPOINT_COUNT; ++i) {
        if (g_Av.CircuitAdded[i]) {
            continue;
        }
        AV_ENDPOINT* endpoint = &g_Av.Endpoints[i];
        if (endpoint->Circuit == nullptr) {
            const BOOLEAN dsp = i == AUDIVANE_ENDPOINT_DSP;
            AV_RETURN_IF_FAILED(AvCreateRenderCircuit(Device, i,
                dsp ? &AV_DSP_COMPONENT_GUID : &AV_DIRECT_COMPONENT_GUID,
                dsp ? &kDspCircuitName : &kDirectCircuitName,
                &endpoint->Circuit, &endpoint->Jack));
        }
        NTSTATUS status = AcxDeviceAddCircuit(Device, endpoint->Circuit);
        if (!NT_SUCCESS(status)) {
            AV_LOG_ERROR("AcxDeviceAddCircuit(%lu) failed: 0x%08X", i, status);
            return status;
        }
        g_Av.CircuitAdded[i] = TRUE;
    }
    AvEndpointsAvailable(TRUE);
    return STATUS_SUCCESS;
}

NTSTATUS AvEvtDeviceReleaseHardware(_In_ WDFDEVICE Device, _In_ WDFCMRESLIST ResourceListTranslated)
{
    UNREFERENCED_PARAMETER(ResourceListTranslated);

    AvEndpointsAvailable(FALSE);
    NTSTATUS releaseStatus = STATUS_SUCCESS;
    for (ULONG i = 0; i < AV_ENDPOINT_COUNT; ++i) {
        if (!g_Av.CircuitAdded[i]) {
            continue;
        }
        AV_ENDPOINT* endpoint = &g_Av.Endpoints[i];
        NTSTATUS status = AcxDeviceRemoveCircuit(Device, endpoint->Circuit);
        if (NT_SUCCESS(status)) {
            endpoint->Circuit = nullptr;
            endpoint->Jack = nullptr;
            g_Av.CircuitAdded[i] = FALSE;
        } else {
            AV_LOG_ERROR("AcxDeviceRemoveCircuit(%lu) failed: 0x%08X", i, status);
            if (NT_SUCCESS(releaseStatus)) {
                releaseStatus = status;
            }
        }
    }
    return releaseStatus;
}

VOID AvEvtDeviceContextCleanup(_In_ WDFOBJECT Object)
{
    UNREFERENCED_PARAMETER(Object);

    // The control device is not a child of this device, so it is still
    // intact here even though this device's children are already disposed.
    AvControlRetire();
    for (ULONG i = 0; i < AV_ENDPOINT_COUNT; ++i) {
        g_Av.Endpoints[i].Circuit = nullptr;
        g_Av.Endpoints[i].Jack = nullptr;
        g_Av.CircuitAdded[i] = FALSE;
    }
    InterlockedExchange(&g_Av.DeviceClaimed, 0);
}
