/*
    Audivane DSP virtual audio driver: driver entry.

    Copyright (c) Microsoft Corporation. All rights reserved.
    Copyright (c) 2026 Triet.

    Derived from the ACX AudioCodec sample (AudioCodec/Driver/Driver.cpp).
    Licensed under the Microsoft Public License (MS-PL), see LICENSE in
    windows/driver/.

    Changes from the sample: no WPP tracing (DbgPrintEx instead), and the
    control device ACL read from the service's Parameters key.

    THIS CODE AND INFORMATION IS PROVIDED "AS IS" WITHOUT WARRANTY OF ANY
    KIND, EITHER EXPRESSED OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
    IMPLIED WARRANTIES OF MERCHANTABILITY AND/OR FITNESS FOR A PARTICULAR
    PURPOSE.
*/

#include "driver.h"

VOID AvEvtDriverUnload(_In_ WDFDRIVER Driver)
{
    UNREFERENCED_PARAMETER(Driver);
}

extern "C" INIT_CODE_SEG NTSTATUS DriverEntry(_In_ PDRIVER_OBJECT DriverObject, _In_ PUNICODE_STRING RegistryPath)
{
    KeInitializeSpinLock(&g_Av.Lock);
    KeInitializeEvent(&g_Av.CreatesDrained, NotificationEvent, TRUE);
    for (ULONG i = 0; i < AV_ENDPOINT_COUNT; ++i) {
        g_Av.Endpoints[i].ClockMode = AUDIVANE_CLOCK_FREE_RUN;
        g_Av.Endpoints[i].TargetUs = AUDIVANE_DEFAULT_TARGET_US;
        ExInitializeRundownProtection(&g_Av.Endpoints[i].StreamRef);
    }

    WDF_DRIVER_CONFIG wdfCfg;
    WDF_DRIVER_CONFIG_INIT(&wdfCfg, AvEvtDeviceAdd);
    wdfCfg.EvtDriverUnload = AvEvtDriverUnload;

    WDFDRIVER driver = nullptr;
    AV_RETURN_IF_FAILED(WdfDriverCreate(DriverObject, RegistryPath, WDF_NO_OBJECT_ATTRIBUTES, &wdfCfg, &driver));

    ACX_DRIVER_CONFIG acxCfg;
    ACX_DRIVER_CONFIG_INIT(&acxCfg);
    AV_RETURN_IF_FAILED(AcxDriverInitialize(driver, &acxCfg));

    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ParentObject = driver;
    AV_RETURN_IF_FAILED(WdfWaitLockCreate(&attributes, &g_Av.JackLock));

    AvReadSddlFromRegistry(driver);

    AV_LOG_INFO("loaded, contract %u", AUDIVANE_CONTRACT_VERSION);
    return STATUS_SUCCESS;
}
