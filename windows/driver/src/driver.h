/*
    Audivane DSP virtual audio driver: shared declarations.

    Copyright (c) Microsoft Corporation. All rights reserved.
    Copyright (c) 2026 Triet.

    Derived from the ACX AudioCodec sample (Windows-driver-samples,
    audio/Acx/Samples, Common/Private.h and Shared/Public.h). Licensed under
    the Microsoft Public License (MS-PL), see LICENSE in windows/driver/.

    THIS CODE AND INFORMATION IS PROVIDED "AS IS" WITHOUT WARRANTY OF ANY
    KIND, EITHER EXPRESSED OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
    IMPLIED WARRANTIES OF MERCHANTABILITY AND/OR FITNESS FOR A PARTICULAR
    PURPOSE.
*/

#pragma once

#include <ntddk.h>
#include <windef.h>
#define NOBITMAP
#include <mmreg.h>     // before ksmedia.h: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
#include <mmsystem.h>
#include <ks.h>
#include <ksmedia.h>

extern "C" {
#include <initguid.h>
#include <ntstrsafe.h>
#include <ntintsafe.h>
#include <wdf.h>
#include <acx.h>
}

#include "audivane_ioctl.h"

#define INIT_CODE_SEG __declspec(code_seg("INIT"))

#define AV_POOL_TAG 'DvuA'

// "Audivane DSP" (index 0) and "Audivane Direct" (index 1).
#define AV_ENDPOINT_COUNT 2u
static_assert(AV_ENDPOINT_COUNT <= AUDIVANE_MAX_ENDPOINTS, "endpoint count");

// Report the endpoint as unplugged this long after the owner detaches, so a
// daemon restart keeps app streams alive.
#define AV_JACK_GRACE_MS 5000

#define AV_MAX_CHANNELS 2
#define AV_ALL_CHANNELS UINT32_MAX

// Volume element range in 1/65536 dB. Fine stepping (1/256 dB) so Windows'
// volume scalar survives the round trip through the node.
#define AV_VOLUME_MIN (-96 * 0x10000)
#define AV_VOLUME_MAX 0
#define AV_VOLUME_STEP 0x100

#define AV_MAX_PACKET_COUNT 2

#define AV_HNS_PER_SEC 10000000ULL

#define AV_LOG_ERROR(fmt, ...) \
    DbgPrintEx(DPFLTR_IHVAUDIO_ID, DPFLTR_ERROR_LEVEL, "AudivaneDsp: " fmt "\n", __VA_ARGS__)
#define AV_LOG_INFO(fmt, ...) \
    DbgPrintEx(DPFLTR_IHVAUDIO_ID, DPFLTR_INFO_LEVEL, "AudivaneDsp: " fmt "\n", __VA_ARGS__)

#define AV_RETURN_IF_FAILED(expr)                                               \
    do {                                                                        \
        NTSTATUS av_status_ = (expr);                                           \
        if (!NT_SUCCESS(av_status_)) {                                          \
            AV_LOG_ERROR("%s failed: 0x%08X (line %d)", #expr, av_status_, __LINE__); \
            return av_status_;                                                  \
        }                                                                       \
    } while (0)

class AvStream;

//
// Per-endpoint state. Circuit and Jack are set at device add and prepare
// hardware; the reported fields are protected by g_Av.Lock; counters are
// updated with interlocked operations.
//
struct AV_ENDPOINT {
    ACXCIRCUIT Circuit;
    ACXJACK    Jack;          // used under g_Av.JackLock while JacksValid

    // Protected by g_Av.Lock.
    AvStream*       Stream;   // the one stream instance, or nullptr
    UINT32          Generation;   // the stream's FIFO lifetime: create, Prepare, delete
    UINT32          StreamState;
    UINT32          OpenerPid;
    UINT32          PacketCount;
    UINT32          PacketSize;
    INT32           VolumeLevel;
    UINT32          Mute;
    UINT32          LastRenderFlags;
    AUDIVANE_FORMAT Format;

    // Clock the owner asked for (SET_CLOCK), under g_Av.Lock and pushed
    // into the stream. Reset to free-run and the default target on detach.
    UINT32          ClockMode;
    UINT32          TargetUs;
    UINT32          PeriodUs;

    // EXCHANGE holds Stream through this outside g_Av.Lock; deleting the
    // stream waits for it.
    EX_RUNDOWN_REF  StreamRef;

    // Per stream; reset when a stream is created.
    volatile LONG64 PacketsCompleted;
    volatile LONG64 NotifyFailures;
    volatile LONG64 RenderPacketCalls;
    volatile LONG64 RenderPacketLate;
    volatile LONG64 RenderPacketAhead;
    volatile LONG64 EosCount;
    volatile LONG64 TimerGlitches;
    volatile LONG64 Exchanges;
    volatile LONG64 Underruns;
    volatile LONG64 LatePackets;
    volatile LONG64 WatchdogTrips;
};

//
// Driver-wide state. The driver supports one device instance; a second
// root devnode fails AddDevice.
//
// Lock order: JackLock (wait lock) before Lock (spin lock) before a
// stream's m_Lock. ACX jack notifications run under JackLock only.
//
struct AV_GLOBALS {
    KSPIN_LOCK      Lock;
    // Under Lock. Ready, OwnerFile and JackPresent change together, in one
    // critical section with a Sequence bump, so GET_STATE sees them as one.
    UINT32          Sequence;
    BOOLEAN         Ready;         // circuits added: ATTACH is allowed
    WDFDEVICE       ControlDevice; // the current control device, or null
    WDFFILEOBJECT   OpenFile;      // the one open handle on ControlDevice
    // Creates on ControlDevice being failed (STATUS_DEVICE_BUSY). Retirement
    // waits for CreatesDrained before deleting the control device, so a
    // failed create never drops KMDF's open-handle count to zero.
    ULONG           FailingCreates;
    KEVENT          CreatesDrained; // notification, set while FailingCreates is 0
    WDFFILEOBJECT   OwnerFile;     // the attached file object
    // Bumps (under Lock) on every attach and detach. EXCHANGE checks it
    // again under the stream lock at the FIFO operation, so a request that
    // passed validation before a detach consumes nothing after it.
    volatile LONG   OwnerEpoch;
    PKEVENT         StateEvent;    // referenced
    PKEVENT         ReadyEvent;    // referenced, may be null
    volatile LONG   JackPresent;   // logical jack; also read by ACX
    // Interrupt time (100 ns) at which the latest detach's grace period
    // ends, or 0: no unplug pending. Set by the owner's detach, cleared by
    // ATTACH and by every other unplug.
    ULONGLONG       GraceDeadline;

    WDFWAITLOCK     JackLock;
    BOOLEAN         JacksValid;    // under JackLock: ACXJACK handles usable
    LONG            NotifiedJack;  // under JackLock: value last sent to ACX
    WDFTIMER        GraceTimer;    // under JackLock: the current control device's

    volatile LONG   DeviceClaimed; // one device instance
    BOOLEAN         CircuitAdded[AV_ENDPOINT_COUNT]; // PnP callbacks are serialised
    ULONG           ControlInstance; // per-instance control device NT name
    BOOLEAN         LinkCreated;   // \DosDevices\Global\AudivaneDsp points at ControlDevice

    AV_ENDPOINT     Endpoints[AV_ENDPOINT_COUNT];

    // Control device SDDL from Parameters\ControlSddl (empty: use default).
    UNICODE_STRING  Sddl;
    WCHAR           SddlBuffer[512];
};

extern AV_GLOBALS g_Av;

//
// Object contexts.
//
struct AV_DEVICE_CONTEXT {
    BOOLEAN Unused;
};
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AV_DEVICE_CONTEXT, AvGetDeviceContext)

struct AV_CIRCUIT_CONTEXT {
    ULONG     Endpoint;
    ACXVOLUME VolumeElement;
    ACXMUTE   MuteElement;
};
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AV_CIRCUIT_CONTEXT, AvGetCircuitContext)

struct AV_ELEMENT_CONTEXT {
    ULONG Endpoint;
    LONG  Level[AV_MAX_CHANNELS];  // volume level or mute state per channel
};
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AV_ELEMENT_CONTEXT, AvGetElementContext)

struct AV_JACK_CONTEXT {
    ULONG Endpoint;
};
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AV_JACK_CONTEXT, AvGetJackContext)

struct AV_STREAM_CONTEXT {
    AvStream* Stream;
    BOOLEAN   Leak;  // cleanup could not wait for EXCHANGE: never free Stream
};
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AV_STREAM_CONTEXT, AvGetStreamContext)

struct AV_TIMER_CONTEXT {
    AvStream* Stream;
};
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AV_TIMER_CONTEXT, AvGetTimerContext)

struct AV_FILE_CONTEXT {
    BOOLEAN Closing;  // under g_Av.Lock: cleanup has run, ATTACH is refused
};
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AV_FILE_CONTEXT, AvGetFileContext)

struct AV_REQUEST_CONTEXT {
    PKEVENT StateEvent;
    PKEVENT ReadyEvent;
};
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AV_REQUEST_CONTEXT, AvGetRequestContext)

//
// Kernel new/delete (newdelete.cpp).
//
PVOID operator new(size_t size, POOL_FLAGS flags, ULONG tag);
void __cdecl operator delete(PVOID buffer);
void __cdecl operator delete(PVOID buffer, size_t size);

//
// driver.cpp
//
extern "C" DRIVER_INITIALIZE DriverEntry;
EVT_WDF_DRIVER_UNLOAD AvEvtDriverUnload;

//
// device.cpp
//
EVT_WDF_DRIVER_DEVICE_ADD        AvEvtDeviceAdd;
EVT_WDF_DEVICE_PREPARE_HARDWARE  AvEvtDevicePrepareHardware;
EVT_WDF_DEVICE_RELEASE_HARDWARE  AvEvtDeviceReleaseHardware;
EVT_WDF_DEVICE_CONTEXT_CLEANUP   AvEvtDeviceContextCleanup;

//
// render.cpp
//
NTSTATUS AvCreateRenderCircuit(
    _In_ WDFDEVICE Device,
    _In_ ULONG Endpoint,
    _In_ const GUID* ComponentGuid,
    _In_ const UNICODE_STRING* CircuitName,
    _Out_ ACXCIRCUIT* Circuit,
    _Out_ ACXJACK* Jack);

//
// control.cpp: control device and the reported state.
//
VOID     AvReadSddlFromRegistry(_In_ WDFDRIVER Driver);
// AddDevice: creates this instance's control device and grace timer.
NTSTATUS AvControlCreate(_In_ WDFDRIVER Driver);
// Device cleanup: withdraws and deletes them. Open handles on the retired
// control device get STATUS_DEVICE_REMOVED from then on.
VOID     AvControlRetire();
// PrepareHardware (TRUE, after the circuits are added) and ReleaseHardware
// (FALSE, before they are removed): readiness, owner and jack together.
VOID     AvEndpointsAvailable(_In_ BOOLEAN Available);

EVT_ACX_JACK_RETRIEVE_PRESENCE_STATE AvEvtJackRetrievePresence;

// Reported-state updates; each bumps Sequence and sets the state event.
VOID AvEndpointStreamCreated(_In_ ULONG Endpoint, _In_ AvStream* Stream,
                             _In_ ACXDATAFORMAT Format, _In_ UINT32 OpenerPid);
// Stream cleanup: unpublishes the stream and waits for EXCHANGE to let go
// of it. FALSE: called above PASSIVE_LEVEL, could not wait, so the stream
// must not be freed.
BOOLEAN AvEndpointStreamDeleted(_In_ ULONG Endpoint, _In_ AvStream* Stream);
// Stream PrepareHardware: a new generation and an empty FIFO, in Pause.
VOID AvEndpointStreamPrepared(_In_ ULONG Endpoint, _In_ AvStream* Stream, _In_ WDFTIMER Timer);
VOID AvEndpointStreamState(_In_ ULONG Endpoint, _In_ UINT32 StreamState);
VOID AvEndpointPackets(_In_ ULONG Endpoint, _In_ UINT32 PacketCount, _In_ UINT32 PacketSize);
VOID AvEndpointVolume(_In_ ULONG Endpoint, _In_ INT32 Level);
VOID AvEndpointMute(_In_ ULONG Endpoint, _In_ UINT32 Mute);
VOID AvEndpointRenderFlags(_In_ ULONG Endpoint, _In_ UINT32 Flags);
// A daemon-paced stream reached its FIFO target: sets the owner's ready
// event. DISPATCH_LEVEL or below, no stream lock held.
VOID AvEndpointPrimed(_In_ ULONG Endpoint);
