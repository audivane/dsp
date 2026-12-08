/*
    Audivane DSP virtual audio driver: control device and reported state.

    Copyright (c) 2026 Triet. Licensed under the Microsoft Public License
    (MS-PL), see LICENSE in windows/driver/.

    \\.\AudivaneDsp is a KMDF control device:
    - its ACL comes from Parameters\ControlSddl (written by the installer),
      default SYSTEM and Administrators only;
    - one open handle at a time (a second open gets STATUS_DEVICE_BUSY);
    - the handle that sends ATTACH owns the endpoints and gets the state
      event set after every reported change. ATTACH needs the endpoints to
      be available (STATUS_DEVICE_NOT_READY otherwise: retry);
    - while an owner is attached the endpoints' jacks report "plugged in";
      AV_JACK_GRACE_MS after it detaches (or at boot, before any attach)
      they report "unplugged", so Windows does not keep a silent endpoint
      as the default device.

    Lifetime. Each PnP device instance has its own control device, named
    \Device\AudivaneDsp<n>, with the grace timer as its child. The link
    \DosDevices\Global\AudivaneDsp is created and deleted here, not by
    KMDF, which would keep it until the last handle closes. When the PnP
    device goes away the control device is retired: the owner is detached,
    the timer withdrawn and drained, the link deleted and the device
    deleted. KMDF keeps a deleted control device (and its NT name) until
    its last handle closes; the per-instance name and our own link keep
    that from blocking the next instance. Requests on a retired device fail
    with STATUS_DEVICE_REMOVED, so a client closes its handle and opens
    \\.\AudivaneDsp again.

    Failed creates. KMDF holds a create request in an internal queue while
    EvtDeviceFileCreate runs. If failing it drops the open-handle count to
    zero after WdfObjectDelete, KMDF deletes the control device inline and
    the queue's dispose waits for that same request: a hang. So creates on
    a retired device succeed (their requests get STATUS_DEVICE_REMOVED),
    and the one failure, STATUS_DEVICE_BUSY on the current device, is
    counted in FailingCreates; retirement waits for those to finish before
    it deletes the device.

    Jack state. Ready, OwnerFile and JackPresent change together under
    g_Av.Lock. ApplyJack then pushes the latest JackPresent to ACX under
    JackLock, outside the spin lock; it always reads the newest value, so
    concurrent updates converge. The owner's detach sets GraceDeadline and
    arms the timer; ATTACH and every other unplug clear the deadline. The
    timer callback unplugs only when the deadline it finds has passed, so
    neither a late ATTACH nor a stale expiry can cut a grace period short
    or leave a detached endpoint plugged in.
*/

#include "stream.h"

AV_GLOBALS g_Av;

namespace {

DECLARE_CONST_UNICODE_STRING(kDefaultSddl, L"D:P(A;;GA;;;SY)(A;;GA;;;BA)");

// Bumps the sequence and wakes the owner. Under g_Av.Lock.
VOID SignalLocked()
{
    g_Av.Sequence++;
    if (g_Av.StateEvent != nullptr) {
        KeSetEvent(g_Av.StateEvent, IO_NO_INCREMENT, FALSE);
    }
}

// Under g_Av.Lock.
VOID SetJackLocked(_In_ BOOLEAN Present)
{
    InterlockedExchange(&g_Av.JackPresent, Present ? 1 : 0);
}

// Detaches the owner, if any; returns its events for ReleaseEvents. Both
// endpoints go back to free-run with the default target, at their current
// position. Under g_Av.Lock.
VOID DetachOwnerLocked(_Out_ PKEVENT* State, _Out_ PKEVENT* Ready)
{
    *State = nullptr;
    *Ready = nullptr;
    if (g_Av.OwnerFile != nullptr) {
        g_Av.OwnerFile = nullptr;
        // Before the streams switch: an EXCHANGE that passed validation
        // finds the new epoch at its FIFO operation and consumes nothing.
        InterlockedIncrement(&g_Av.OwnerEpoch);
        for (ULONG i = 0; i < AV_ENDPOINT_COUNT; ++i) {
            AV_ENDPOINT& e = g_Av.Endpoints[i];
            e.ClockMode = AUDIVANE_CLOCK_FREE_RUN;
            e.TargetUs = AUDIVANE_DEFAULT_TARGET_US;
            e.PeriodUs = 0;
            if (e.Stream != nullptr) {
                e.Stream->SetClock(e.ClockMode, e.TargetUs, e.PeriodUs);
            }
        }
        SignalLocked();
        *State = g_Av.StateEvent;
        *Ready = g_Av.ReadyEvent;
        g_Av.StateEvent = nullptr;
        g_Av.ReadyEvent = nullptr;
    }
}

VOID ReleaseEvents(_In_opt_ PKEVENT State, _In_opt_ PKEVENT Ready)
{
    if (State != nullptr) {
        ObDereferenceObject(State);
    }
    if (Ready != nullptr) {
        ObDereferenceObject(Ready);
    }
}

// Sends the logical jack state to ACX if it changed. PASSIVE_LEVEL.
VOID ApplyJack()
{
    WdfWaitLockAcquire(g_Av.JackLock, nullptr);
    const LONG present = InterlockedCompareExchange(&g_Av.JackPresent, 0, 0);
    if (g_Av.JacksValid && present != g_Av.NotifiedJack) {
        g_Av.NotifiedJack = present;
        for (ULONG i = 0; i < AV_ENDPOINT_COUNT; ++i) {
            if (g_Av.Endpoints[i].Jack != nullptr) {
                AcxJackChangeStateNotification(g_Av.Endpoints[i].Jack);
            }
        }
        AV_LOG_INFO("jack %s", present ? "plugged" : "unplugged");
    }
    WdfWaitLockRelease(g_Av.JackLock);
}

// Detaches File if it is the owner and marks it closing. Idempotent.
VOID ReleaseFile(_In_ WDFFILEOBJECT File)
{
    PKEVENT state = nullptr;
    PKEVENT ready = nullptr;

    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    AV_FILE_CONTEXT* fileCtx = AvGetFileContext(File);
    if (fileCtx != nullptr) {
        fileCtx->Closing = TRUE;
    }
    if (g_Av.OpenFile == File) {
        g_Av.OpenFile = nullptr;
    }
    const BOOLEAN wasOwner = g_Av.OwnerFile == File;
    if (wasOwner) {
        DetachOwnerLocked(&state, &ready);
        // The jack stays present until the deadline; the timer callback
        // unplugs only once the latest deadline has passed.
        g_Av.GraceDeadline = KeQueryInterruptTime() + (ULONGLONG)AV_JACK_GRACE_MS * 10000;
    }
    KeReleaseSpinLock(&g_Av.Lock, irql);

    ReleaseEvents(state, ready);

    if (wasOwner) {
        // Arm this file's control device's timer only. The timer is
        // published while its device is current; retirement takes it under
        // JackLock before stopping and deleting it. Started after the
        // deadline was set, it fires at or after the deadline.
        AV_LOG_INFO("owner detached; unplugging in %d ms", AV_JACK_GRACE_MS);
        const WDFDEVICE device = WdfFileObjectGetDevice(File);
        WdfWaitLockAcquire(g_Av.JackLock, nullptr);
        if (g_Av.GraceTimer != nullptr && WdfTimerGetParentObject(g_Av.GraceTimer) == device) {
            WdfTimerStart(g_Av.GraceTimer, WDF_REL_TIMEOUT_IN_MS(AV_JACK_GRACE_MS));
        }
        WdfWaitLockRelease(g_Av.JackLock);
    }
}

VOID AvEvtGraceTimer(_In_ WDFTIMER Timer)
{
    const WDFDEVICE device = (WDFDEVICE)WdfTimerGetParentObject(Timer);
    LONGLONG remaining = 0;

    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    // Only for the current instance, only with no owner, and only once the
    // latest detach's grace period is over: an attach clears the deadline,
    // and an expiry queued by an earlier detach must not cut a newer grace
    // period short.
    if (g_Av.ControlDevice == device && g_Av.OwnerFile == nullptr && g_Av.GraceDeadline != 0) {
        const ULONGLONG now = KeQueryInterruptTime();
        if (now >= g_Av.GraceDeadline) {
            g_Av.GraceDeadline = 0;
            if (g_Av.JackPresent != 0) {
                SetJackLocked(FALSE);
                SignalLocked();
            }
        } else {
            remaining = (LONGLONG)(g_Av.GraceDeadline - now);
        }
    }
    KeReleaseSpinLock(&g_Av.Lock, irql);

    if (remaining > 0) {
        // Early: wait for the rest of the grace period, unless this timer
        // has been withdrawn.
        WdfWaitLockAcquire(g_Av.JackLock, nullptr);
        if (g_Av.GraceTimer == Timer) {
            WdfTimerStart(Timer, -remaining);
        }
        WdfWaitLockRelease(g_Av.JackLock);
        return;
    }
    ApplyJack();
}

// Under g_Av.Lock: is Device the current control device?
BOOLEAN IsCurrentLocked(_In_ WDFDEVICE Device)
{
    return g_Av.ControlDevice != nullptr && g_Av.ControlDevice == Device;
}

BOOLEAN IsCurrent(_In_ WDFDEVICE Device)
{
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    const BOOLEAN current = IsCurrentLocked(Device);
    KeReleaseSpinLock(&g_Av.Lock, irql);
    return current;
}

//
// File object callbacks.
//
VOID AvEvtDeviceFileCreate(_In_ WDFDEVICE Device, _In_ WDFREQUEST Request, _In_ WDFFILEOBJECT File)
{
    // See "Failed creates" above: a create on a retired device succeeds,
    // and a busy failure is counted until it has been completed.
    NTSTATUS status = STATUS_SUCCESS;
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    if (IsCurrentLocked(Device)) {
        if (g_Av.OpenFile != nullptr) {
            status = STATUS_DEVICE_BUSY;
            if (g_Av.FailingCreates++ == 0) {
                KeClearEvent(&g_Av.CreatesDrained);
            }
        } else {
            g_Av.OpenFile = File;
        }
    }
    KeReleaseSpinLock(&g_Av.Lock, irql);

    WdfRequestComplete(Request, status);

    if (!NT_SUCCESS(status)) {
        KeAcquireSpinLock(&g_Av.Lock, &irql);
        if (--g_Av.FailingCreates == 0) {
            KeSetEvent(&g_Av.CreatesDrained, IO_NO_INCREMENT, FALSE);
        }
        KeReleaseSpinLock(&g_Av.Lock, irql);
    }
}

VOID AvEvtFileCleanup(_In_ WDFFILEOBJECT File)
{
    ReleaseFile(File);
}

VOID AvEvtFileClose(_In_ WDFFILEOBJECT File)
{
    // Normally a no-op after cleanup; covers a close without cleanup.
    ReleaseFile(File);
}

//
// Requests.
//
VOID AvEvtRequestContextCleanup(_In_ WDFOBJECT Object)
{
    AV_REQUEST_CONTEXT* ctx = AvGetRequestContext(Object);
    ReleaseEvents(ctx->StateEvent, ctx->ReadyEvent);
    ctx->StateEvent = nullptr;
    ctx->ReadyEvent = nullptr;
}

PKEVENT ReferenceEvent(_In_ UINT64 Handle, _In_ KPROCESSOR_MODE Mode, _Out_ NTSTATUS* Status)
{
    PVOID object = nullptr;
    *Status = ObReferenceObjectByHandle((HANDLE)(ULONG_PTR)Handle, EVENT_MODIFY_STATE,
                                        *ExEventObjectType, Mode, &object, nullptr);
    return NT_SUCCESS(*Status) ? (PKEVENT)object : nullptr;
}

// Checks a request header: the declared size covers the struct and fits
// in the bytes actually supplied, and the version matches.
NTSTATUS CheckHeader(_In_ const AUDIVANE_HEADER* Header, _In_ size_t StructSize, _In_ size_t Supplied)
{
    if (Header->Size < StructSize || Header->Size > Supplied) {
        return STATUS_INVALID_PARAMETER;
    }
    if (Header->Version != AUDIVANE_CONTRACT_VERSION) {
        return STATUS_REVISION_MISMATCH;
    }
    return STATUS_SUCCESS;
}

// ATTACH carries user handles: reference them here, in the caller's
// process, before the request is queued.
NTSTATUS ReferenceAttachEvents(_In_ WDFREQUEST Request)
{
    AUDIVANE_ATTACH_IN* in = nullptr;
    size_t length = 0;
    AV_RETURN_IF_FAILED(WdfRequestRetrieveInputBuffer(Request, sizeof(*in), (PVOID*)&in, &length));
    AV_RETURN_IF_FAILED(CheckHeader((const AUDIVANE_HEADER*)in, sizeof(*in), length));
    if (in->StateEvent == 0) {
        return STATUS_INVALID_PARAMETER;
    }

    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, AV_REQUEST_CONTEXT);
    attributes.EvtCleanupCallback = AvEvtRequestContextCleanup;
    AV_REQUEST_CONTEXT* ctx = nullptr;
    AV_RETURN_IF_FAILED(WdfObjectAllocateContext(Request, &attributes, (PVOID*)&ctx));

    const KPROCESSOR_MODE mode = WdfRequestGetRequestorMode(Request);
    NTSTATUS status;
    ctx->StateEvent = ReferenceEvent(in->StateEvent, mode, &status);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    if (in->ReadyEvent != 0) {
        ctx->ReadyEvent = ReferenceEvent(in->ReadyEvent, mode, &status);
        if (!NT_SUCCESS(status)) {
            return status;
        }
    }
    return STATUS_SUCCESS;
}

VOID AvEvtIoInCallerContext(_In_ WDFDEVICE Device, _In_ WDFREQUEST Request)
{
    WDF_REQUEST_PARAMETERS params;
    WDF_REQUEST_PARAMETERS_INIT(&params);
    WdfRequestGetParameters(Request, &params);

    // A retired device fails every request the same way, before any
    // validation. Handlers check again under the lock at dispatch.
    if (!IsCurrent(Device)) {
        WdfRequestComplete(Request, STATUS_DEVICE_REMOVED);
        return;
    }

    if (params.Type == WdfRequestTypeDeviceControl &&
        params.Parameters.DeviceIoControl.IoControlCode == IOCTL_AUDIVANE_ATTACH) {
        NTSTATUS status = ReferenceAttachEvents(Request);
        if (!NT_SUCCESS(status)) {
            WdfRequestComplete(Request, status);
            return;
        }
    }

    NTSTATUS status = WdfDeviceEnqueueRequest(Device, Request);
    if (!NT_SUCCESS(status)) {
        WdfRequestComplete(Request, status);
    }
}

NTSTATUS HandleAttach(_In_ WDFDEVICE Device, _In_ WDFREQUEST Request, _Out_ size_t* Information)
{
    *Information = 0;

    AUDIVANE_ATTACH_OUT* out = nullptr;
    AV_RETURN_IF_FAILED(WdfRequestRetrieveOutputBuffer(Request, sizeof(*out), (PVOID*)&out, nullptr));

    AV_REQUEST_CONTEXT* ctx = AvGetRequestContext(Request);
    if (ctx == nullptr || ctx->StateEvent == nullptr) {
        return STATUS_INVALID_PARAMETER;
    }

    WDFFILEOBJECT file = WdfRequestGetFileObject(Request);
    AV_FILE_CONTEXT* fileCtx = AvGetFileContext(file);
    NTSTATUS status = STATUS_SUCCESS;

    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    if (!IsCurrentLocked(Device)) {
        status = STATUS_DEVICE_REMOVED;
    } else if (fileCtx == nullptr || fileCtx->Closing) {
        status = STATUS_DELETE_PENDING;
    } else if (g_Av.OwnerFile != nullptr) {
        status = STATUS_DEVICE_BUSY;
    } else if (!g_Av.Ready) {
        status = STATUS_DEVICE_NOT_READY;
    } else {
        // One transition: owner, events and jack, with one Sequence bump.
        g_Av.OwnerFile = file;
        InterlockedIncrement(&g_Av.OwnerEpoch);
        g_Av.StateEvent = ctx->StateEvent;
        g_Av.ReadyEvent = ctx->ReadyEvent;
        ctx->StateEvent = nullptr;
        ctx->ReadyEvent = nullptr;
        // No pending unplug: a grace timer that still fires finds no
        // deadline and does nothing.
        g_Av.GraceDeadline = 0;
        SetJackLocked(TRUE);
        SignalLocked();
    }
    KeReleaseSpinLock(&g_Av.Lock, irql);

    if (!NT_SUCCESS(status)) {
        return status;
    }

    AV_LOG_INFO("owner attached");
    ApplyJack();

    RtlZeroMemory(out, sizeof(*out));
    out->Size = sizeof(*out);
    out->Version = AUDIVANE_CONTRACT_VERSION;
    out->EndpointCount = AV_ENDPOINT_COUNT;
    *Information = sizeof(*out);
    return STATUS_SUCCESS;
}

NTSTATUS HandleGetState(_In_ WDFDEVICE Device, _In_ WDFREQUEST Request, _Out_ size_t* Information)
{
    *Information = 0;

    AUDIVANE_HEADER* in = nullptr;
    size_t length = 0;
    AV_RETURN_IF_FAILED(WdfRequestRetrieveInputBuffer(Request, sizeof(*in), (PVOID*)&in, &length));
    AV_RETURN_IF_FAILED(CheckHeader(in, sizeof(*in), length));

    AUDIVANE_STATE* out = nullptr;
    AV_RETURN_IF_FAILED(WdfRequestRetrieveOutputBuffer(Request, sizeof(*out), (PVOID*)&out, nullptr));

    // METHOD_BUFFERED: in and out share the system buffer; the input is
    // fully read above.
    RtlZeroMemory(out, sizeof(*out));
    out->Size = sizeof(*out);
    out->Version = AUDIVANE_CONTRACT_VERSION;
    out->EndpointCount = AV_ENDPOINT_COUNT;

    NTSTATUS status = STATUS_SUCCESS;
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    if (!IsCurrentLocked(Device)) {
        status = STATUS_DEVICE_REMOVED;
    } else {
        // One snapshot: sequence, flags and jack from the same critical
        // section as the transitions that change them.
        out->Sequence = g_Av.Sequence;
        out->Flags = (g_Av.OwnerFile != nullptr ? AUDIVANE_STATE_ATTACHED : 0) |
                     (g_Av.Ready ? AUDIVANE_STATE_READY : 0);
        const UINT32 jackPresent = (UINT32)g_Av.JackPresent;
        for (ULONG i = 0; i < AV_ENDPOINT_COUNT; ++i) {
            const AV_ENDPOINT& e = g_Av.Endpoints[i];
            AUDIVANE_ENDPOINT_STATE& s = out->Endpoints[i];
            s.Generation = e.Generation;
            s.StreamState = e.StreamState;
            s.ClockMode = e.ClockMode;
            s.JackPresent = jackPresent;
            s.OpenerPid = e.OpenerPid;
            s.PacketCount = e.PacketCount;
            s.PacketSize = e.PacketSize;
            s.VolumeLevel = e.VolumeLevel;
            s.Mute = e.Mute;
            s.LastRenderFlags = e.LastRenderFlags;
            s.Format = e.Format;
            s.NotifyFailures = (UINT32)min((UINT64)ReadNoFence64(&e.NotifyFailures), MAXUINT32);
            s.PacketsCompleted = (UINT64)ReadNoFence64(&e.PacketsCompleted);
            s.RenderPacketCalls = (UINT64)ReadNoFence64(&e.RenderPacketCalls);
            s.RenderPacketLate = (UINT64)ReadNoFence64(&e.RenderPacketLate);
            s.RenderPacketAhead = (UINT64)ReadNoFence64(&e.RenderPacketAhead);
            s.EosCount = (UINT64)ReadNoFence64(&e.EosCount);
            s.TimerGlitches = (UINT64)ReadNoFence64(&e.TimerGlitches);
            s.Exchanges = (UINT64)ReadNoFence64(&e.Exchanges);
            s.Underruns = (UINT64)ReadNoFence64(&e.Underruns);
            s.LatePackets = (UINT64)ReadNoFence64(&e.LatePackets);
            s.WatchdogTrips = (UINT64)ReadNoFence64(&e.WatchdogTrips);
            if (e.Stream != nullptr) {
                e.Stream->Snapshot(&s);
            }
        }
    }
    KeReleaseSpinLock(&g_Av.Lock, irql);

    if (!NT_SUCCESS(status)) {
        RtlZeroMemory(out, sizeof(*out));
        return status;
    }
    *Information = sizeof(*out);
    return STATUS_SUCCESS;
}

// Under g_Av.Lock: is File the owner on the current control device?
NTSTATUS CheckOwnerLocked(_In_ WDFDEVICE Device, _In_ WDFFILEOBJECT File)
{
    if (!IsCurrentLocked(Device)) {
        return STATUS_DEVICE_REMOVED;
    }
    if (g_Av.OwnerFile == nullptr || g_Av.OwnerFile != File) {
        return STATUS_INVALID_DEVICE_STATE;
    }
    return STATUS_SUCCESS;
}

NTSTATUS HandleSetClock(_In_ WDFDEVICE Device, _In_ WDFREQUEST Request)
{
    AUDIVANE_SET_CLOCK_IN* in = nullptr;
    size_t length = 0;
    AV_RETURN_IF_FAILED(WdfRequestRetrieveInputBuffer(Request, sizeof(*in), (PVOID*)&in, &length));
    AV_RETURN_IF_FAILED(CheckHeader((const AUDIVANE_HEADER*)in, sizeof(*in), length));

    const UINT32 periodUs = in->PeriodUs;
    if (in->Reserved != 0 || periodUs > AUDIVANE_MAX_PERIOD_US) {
        return STATUS_INVALID_PARAMETER;
    }

    AUDIVANE_CLOCK clocks[AUDIVANE_MAX_ENDPOINTS];
    for (ULONG i = 0; i < AUDIVANE_MAX_ENDPOINTS; ++i) {
        clocks[i] = in->Endpoints[i];
        if (clocks[i].Mode != AUDIVANE_CLOCK_FREE_RUN && clocks[i].Mode != AUDIVANE_CLOCK_DAEMON_PACED) {
            return STATUS_INVALID_PARAMETER;
        }
        if (clocks[i].TargetUs > AUDIVANE_MAX_TARGET_US) {
            return STATUS_INVALID_PARAMETER;
        }
        if (clocks[i].TargetUs == 0) {
            clocks[i].TargetUs = AUDIVANE_DEFAULT_TARGET_US;
        }
    }

    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    NTSTATUS status = CheckOwnerLocked(Device, WdfRequestGetFileObject(Request));
    if (NT_SUCCESS(status)) {
        BOOLEAN changed = FALSE;
        for (ULONG i = 0; i < AV_ENDPOINT_COUNT; ++i) {
            AV_ENDPOINT& e = g_Av.Endpoints[i];
            changed |= e.ClockMode != clocks[i].Mode || e.TargetUs != clocks[i].TargetUs
                || e.PeriodUs != periodUs;
            e.ClockMode = clocks[i].Mode;
            e.TargetUs = clocks[i].TargetUs;
            e.PeriodUs = periodUs;
            if (e.Stream != nullptr) {
                e.Stream->SetClock(e.ClockMode, e.TargetUs, e.PeriodUs);
            }
        }
        if (changed) {
            SignalLocked();
        }
    }
    KeReleaseSpinLock(&g_Av.Lock, irql);
    return status;
}

// One bounded call for both endpoints: no waits, spin locks only. The
// streams are held through StreamRef outside g_Av.Lock; each endpoint's
// FIFO operation re-checks the owner epoch and the stream's generation
// under the stream lock, and reports the generation it found.
NTSTATUS HandleExchange(_In_ WDFDEVICE Device, _In_ WDFREQUEST Request, _Out_ size_t* Information)
{
    *Information = 0;

    AUDIVANE_EXCHANGE_IN* inBuffer = nullptr;
    size_t length = 0;
    AV_RETURN_IF_FAILED(WdfRequestRetrieveInputBuffer(Request, sizeof(*inBuffer), (PVOID*)&inBuffer, &length));
    AV_RETURN_IF_FAILED(CheckHeader((const AUDIVANE_HEADER*)inBuffer, sizeof(*inBuffer), length));
    const AUDIVANE_EXCHANGE_IN in = *inBuffer;
    for (ULONG i = 0; i < AUDIVANE_MAX_ENDPOINTS; ++i) {
        if ((in.Endpoints[i].Flags & ~AUDIVANE_EXCHANGE_KEEP) != 0 || in.Endpoints[i].Reserved != 0) {
            return STATUS_INVALID_PARAMETER;
        }
    }

    // METHOD_OUT_DIRECT: the output buffer is the caller's locked pages,
    // mapped to system space here at PASSIVE_LEVEL.
    PUCHAR out = nullptr;
    size_t outLength = 0;
    AV_RETURN_IF_FAILED(WdfRequestRetrieveOutputBuffer(Request, sizeof(AUDIVANE_EXCHANGE_OUT), (PVOID*)&out, &outLength));
    const ULONG outBytes = outLength > MAXULONG ? MAXULONG : (ULONG)outLength;

    // The time the published position refers to.
    LARGE_INTEGER frequency;
    const LARGE_INTEGER now = KeQueryPerformanceCounter(&frequency);
    ULONGLONG qpc = in.Qpc;
    if (qpc == 0 || qpc > (ULONGLONG)now.QuadPart || (ULONGLONG)now.QuadPart - qpc > (ULONGLONG)frequency.QuadPart) {
        qpc = (ULONGLONG)now.QuadPart;
    }

    AUDIVANE_EXCHANGE_OUT header = {};
    header.Size = sizeof(header);
    header.Version = AUDIVANE_CONTRACT_VERSION;
    AvStream* streams[AV_ENDPOINT_COUNT] = {};
    LONG epoch = 0;

    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    NTSTATUS status = CheckOwnerLocked(Device, WdfRequestGetFileObject(Request));
    if (NT_SUCCESS(status)) {
        epoch = g_Av.OwnerEpoch;
        header.Sequence = g_Av.Sequence;
        for (ULONG i = 0; i < AV_ENDPOINT_COUNT; ++i) {
            AV_ENDPOINT& e = g_Av.Endpoints[i];
            header.Endpoints[i].Generation = e.Generation;
            if (e.Stream != nullptr && ExAcquireRundownProtection(&e.StreamRef)) {
                streams[i] = e.Stream;
            }
        }
    }
    KeReleaseSpinLock(&g_Av.Lock, irql);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    ULONG used = sizeof(header);
    for (ULONG i = 0; i < AV_ENDPOINT_COUNT; ++i) {
        if (streams[i] == nullptr) {
            continue;
        }
        AUDIVANE_EXCHANGE_ENDPOINT_OUT& o = header.Endpoints[i];
        const ULONG offset = (used + 15) & ~15u;
        // A KEEP request with no room left consumes nothing (never a discard).
        const BOOLEAN room = offset < outBytes;
        streams[i]->Exchange(epoch, &in.Endpoints[i], qpc, room ? out + offset : nullptr,
                             room ? outBytes - offset : 0, &o);
        ExReleaseRundownProtection(&g_Av.Endpoints[i].StreamRef);
        const BOOLEAN keep = (in.Endpoints[i].Flags & AUDIVANE_EXCHANGE_KEEP) != 0;
        if (keep && o.Frames != 0) {
            o.DataOffset = offset;
            used = offset + o.Frames * o.BlockAlign;
        }
    }

    RtlCopyMemory(out, &header, sizeof(header));
    *Information = used;
    return STATUS_SUCCESS;
}

VOID AvEvtIoDeviceControl(_In_ WDFQUEUE Queue, _In_ WDFREQUEST Request, _In_ size_t OutputBufferLength,
                          _In_ size_t InputBufferLength, _In_ ULONG IoControlCode)
{
    UNREFERENCED_PARAMETER(OutputBufferLength);
    UNREFERENCED_PARAMETER(InputBufferLength);

    WDFDEVICE device = WdfIoQueueGetDevice(Queue);
    size_t information = 0;
    NTSTATUS status;
    if (!IsCurrent(device)) {
        WdfRequestComplete(Request, STATUS_DEVICE_REMOVED);
        return;
    }
    switch (IoControlCode) {
    case IOCTL_AUDIVANE_ATTACH:
        status = HandleAttach(device, Request, &information);
        break;
    case IOCTL_AUDIVANE_GET_STATE:
        status = HandleGetState(device, Request, &information);
        break;
    case IOCTL_AUDIVANE_SET_CLOCK:
        status = HandleSetClock(device, Request);
        break;
    case IOCTL_AUDIVANE_EXCHANGE:
        status = HandleExchange(device, Request, &information);
        break;
    default:
        status = STATUS_INVALID_DEVICE_REQUEST;
        break;
    }
    WdfRequestCompleteWithInformation(Request, status, information);
}

// Points \DosDevices\Global\AudivaneDsp at Target. Retirement deletes
// the previous instance's link before the next instance can be added, so
// a collision means someone else owns the name: fail rather than take it.
NTSTATUS CreateLink(_In_ PCUNICODE_STRING Target)
{
    DECLARE_CONST_UNICODE_STRING(link, AUDIVANE_CONTROL_SYMLINK_NAME);
    NTSTATUS status = IoCreateSymbolicLink(const_cast<PUNICODE_STRING>(&link), const_cast<PUNICODE_STRING>(Target));
    if (!NT_SUCCESS(status)) {
        AV_LOG_ERROR("control device link not created: 0x%08X", status);
    }
    return status;
}

VOID DeleteLink()
{
    DECLARE_CONST_UNICODE_STRING(link, AUDIVANE_CONTROL_SYMLINK_NAME);
    NTSTATUS status = IoDeleteSymbolicLink(const_cast<PUNICODE_STRING>(&link));
    if (!NT_SUCCESS(status)) {
        AV_LOG_ERROR("control device link not deleted: 0x%08X", status);
    }
}

NTSTATUS CreateControlDevice(_In_ WDFDRIVER Driver, _In_ PCUNICODE_STRING Sddl, _In_ ULONG Instance)
{
    PWDFDEVICE_INIT init = WdfControlDeviceInitAllocate(Driver, Sddl);
    if (init == nullptr) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    WdfDeviceInitSetIoType(init, WdfDeviceIoBuffered);
    WdfDeviceInitSetCharacteristics(init, FILE_DEVICE_SECURE_OPEN, FALSE);

    // A fresh NT name per instance: a retired control device keeps its name
    // until its last handle closes.
    WCHAR nameBuffer[64];
    NTSTATUS status = RtlStringCchPrintfW(nameBuffer, RTL_NUMBER_OF(nameBuffer), L"%ws%lu",
                                          AUDIVANE_CONTROL_DEVICE_NAME, Instance);
    UNICODE_STRING name;
    if (NT_SUCCESS(status)) {
        RtlInitUnicodeString(&name, nameBuffer);
        status = WdfDeviceInitAssignName(init, &name);
    }
    if (!NT_SUCCESS(status)) {
        WdfDeviceInitFree(init);
        return status;
    }

    WDF_FILEOBJECT_CONFIG fileConfig;
    WDF_FILEOBJECT_CONFIG_INIT(&fileConfig, AvEvtDeviceFileCreate, AvEvtFileClose, AvEvtFileCleanup);
    WDF_OBJECT_ATTRIBUTES fileAttributes;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&fileAttributes, AV_FILE_CONTEXT);
    WdfDeviceInitSetFileObjectConfig(init, &fileConfig, &fileAttributes);

    WdfDeviceInitSetIoInCallerContextCallback(init, AvEvtIoInCallerContext);

    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ExecutionLevel = WdfExecutionLevelPassive;

    WDFDEVICE control = nullptr;
    status = WdfDeviceCreate(&init, &attributes, &control);
    if (!NT_SUCCESS(status)) {
        if (init != nullptr) {
            WdfDeviceInitFree(init);
        }
        return status;
    }

    WDF_IO_QUEUE_CONFIG queueConfig;
    WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&queueConfig, WdfIoQueueDispatchParallel);
    queueConfig.EvtIoDeviceControl = AvEvtIoDeviceControl;
    status = WdfIoQueueCreate(control, &queueConfig, WDF_NO_OBJECT_ATTRIBUTES, nullptr);

    // The grace timer is a child of the control device: it lives exactly as
    // long as the device whose file callbacks start it.
    WDFTIMER timer = nullptr;
    if (NT_SUCCESS(status)) {
        WDF_TIMER_CONFIG timerConfig;
        WDF_TIMER_CONFIG_INIT(&timerConfig, AvEvtGraceTimer);
        timerConfig.AutomaticSerialization = FALSE;
        WDF_OBJECT_ATTRIBUTES timerAttributes;
        WDF_OBJECT_ATTRIBUTES_INIT(&timerAttributes);
        timerAttributes.ParentObject = control;
        timerAttributes.ExecutionLevel = WdfExecutionLevelPassive;
        status = WdfTimerCreate(&timerConfig, &timerAttributes, &timer);
    }

    // Last, so a failure above has no link to undo. Nobody can open the
    // device before WdfControlFinishInitializing.
    if (NT_SUCCESS(status)) {
        status = CreateLink(&name);
    }

    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(control);
        return status;
    }

    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    g_Av.ControlDevice = control;
    g_Av.OpenFile = nullptr;
    g_Av.LinkCreated = TRUE;
    KeReleaseSpinLock(&g_Av.Lock, irql);

    WdfWaitLockAcquire(g_Av.JackLock, nullptr);
    g_Av.GraceTimer = timer;
    WdfWaitLockRelease(g_Av.JackLock);

    WdfControlFinishInitializing(control);
    AV_LOG_INFO("control device %lu created", Instance);
    return STATUS_SUCCESS;
}

} // namespace

VOID AvReadSddlFromRegistry(_In_ WDFDRIVER Driver)
{
    g_Av.Sddl.Buffer = g_Av.SddlBuffer;
    g_Av.Sddl.Length = 0;
    g_Av.Sddl.MaximumLength = sizeof(g_Av.SddlBuffer) - sizeof(WCHAR);

    WDFKEY key = nullptr;
    if (!NT_SUCCESS(WdfDriverOpenParametersRegistryKey(Driver, KEY_READ, WDF_NO_OBJECT_ATTRIBUTES, &key))) {
        return;
    }
    DECLARE_CONST_UNICODE_STRING(valueName, L"ControlSddl");
    USHORT length = 0;
    NTSTATUS status = WdfRegistryQueryUnicodeString(key, &valueName, &length, &g_Av.Sddl);
    WdfRegistryClose(key);

    if (!NT_SUCCESS(status)) {
        g_Av.Sddl.Length = 0;
        return;
    }
    // Drop trailing NULs from the REG_SZ data.
    while (g_Av.Sddl.Length >= sizeof(WCHAR) &&
           g_Av.Sddl.Buffer[g_Av.Sddl.Length / sizeof(WCHAR) - 1] == L'\0') {
        g_Av.Sddl.Length -= sizeof(WCHAR);
    }
}


NTSTATUS AvControlCreate(_In_ WDFDRIVER Driver)
{
    // PnP callbacks for the one device instance are serialised.
    const ULONG instance = g_Av.ControlInstance++;

    NTSTATUS status = STATUS_UNSUCCESSFUL;
    if (g_Av.Sddl.Length > 0) {
        status = CreateControlDevice(Driver, &g_Av.Sddl, instance);
        if (!NT_SUCCESS(status)) {
            AV_LOG_ERROR("ControlSddl rejected (0x%08X); using the default ACL", status);
        }
    }
    if (!NT_SUCCESS(status)) {
        status = CreateControlDevice(Driver, &kDefaultSddl, instance);
    }
    if (!NT_SUCCESS(status)) {
        AV_LOG_ERROR("control device not created: 0x%08X", status);
    }
    return status;
}

VOID AvControlRetire()
{
    // 1. Withdraw the grace timer, then drain it outside JackLock (its
    //    callback takes JackLock). File callbacks only start the published
    //    timer, under JackLock, so none can reach it after this.
    WdfWaitLockAcquire(g_Av.JackLock, nullptr);
    WDFTIMER timer = g_Av.GraceTimer;
    g_Av.GraceTimer = nullptr;
    WdfWaitLockRelease(g_Av.JackLock);
    if (timer != nullptr) {
        WdfTimerStop(timer, TRUE);
    }

    // 2. Retire the control device: detach the owner, forget the open
    //    handle (it now gets STATUS_DEVICE_REMOVED) and unplug. From here
    //    on no create on it fails.
    PKEVENT state = nullptr;
    PKEVENT ready = nullptr;
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    WDFDEVICE control = g_Av.ControlDevice;
    const BOOLEAN link = g_Av.LinkCreated;
    g_Av.ControlDevice = nullptr;
    g_Av.LinkCreated = FALSE;
    g_Av.OpenFile = nullptr;
    g_Av.Ready = FALSE;
    DetachOwnerLocked(&state, &ready);
    g_Av.GraceDeadline = 0;
    SetJackLocked(FALSE);
    SignalLocked();
    KeReleaseSpinLock(&g_Av.Lock, irql);
    ReleaseEvents(state, ready);

    // 3. Let busy creates that were already failing finish completing (see
    //    "Failed creates"), then free the link for the next instance.
    KeWaitForSingleObject(&g_Av.CreatesDrained, Executive, KernelMode, FALSE, nullptr);
    if (link) {
        DeleteLink();
    }

    // 4. Delete it. KMDF defers the final teardown (and keeps the NT name)
    //    until any open handle closes; the timer goes with it.
    if (control != nullptr) {
        WdfObjectDelete(control);
        AV_LOG_INFO("control device retired");
    }
}

VOID AvEndpointsAvailable(_In_ BOOLEAN Available)
{
    PKEVENT state = nullptr;
    PKEVENT ready = nullptr;

    if (Available) {
        // The circuits are added: ACX may query the jack from now on.
        WdfWaitLockAcquire(g_Av.JackLock, nullptr);
        g_Av.JacksValid = TRUE;
        g_Av.NotifiedJack = InterlockedCompareExchange(&g_Av.JackPresent, 0, 0);
        WdfWaitLockRelease(g_Av.JackLock);

        KIRQL irql;
        KeAcquireSpinLock(&g_Av.Lock, &irql);
        g_Av.Ready = TRUE;
        SignalLocked();
        KeReleaseSpinLock(&g_Av.Lock, irql);
    } else {
        // Before the circuits go: no more ACX notifications, then one
        // transition to not ready, detached and unplugged.
        WdfWaitLockAcquire(g_Av.JackLock, nullptr);
        g_Av.JacksValid = FALSE;
        WdfWaitLockRelease(g_Av.JackLock);

        KIRQL irql;
        KeAcquireSpinLock(&g_Av.Lock, &irql);
        g_Av.Ready = FALSE;
        DetachOwnerLocked(&state, &ready);
        g_Av.GraceDeadline = 0;
        SetJackLocked(FALSE);
        SignalLocked();
        KeReleaseSpinLock(&g_Av.Lock, irql);
        ReleaseEvents(state, ready);
    }
}

NTSTATUS NTAPI AvEvtJackRetrievePresence(_In_ ACXJACK Jack, _Out_ PBOOLEAN IsConnected)
{
    UNREFERENCED_PARAMETER(Jack);
    *IsConnected = InterlockedCompareExchange(&g_Av.JackPresent, 0, 0) != 0;
    return STATUS_SUCCESS;
}

//
// Reported-state updates.
//

namespace {

// Under g_Av.Lock: the endpoint's next generation (never 0, which names
// no stream).
UINT32 NextGenerationLocked(_Inout_ AV_ENDPOINT& e)
{
    e.Generation = e.Generation + 1 != 0 ? e.Generation + 1 : 1;
    return e.Generation;
}

} // namespace

VOID AvEndpointStreamCreated(_In_ ULONG Endpoint, _In_ AvStream* Stream,
                             _In_ ACXDATAFORMAT Format, _In_ UINT32 OpenerPid)
{
    AUDIVANE_FORMAT f = {};
    f.SampleRate = AcxDataFormatGetSampleRate(Format);
    f.Channels = (UINT16)AcxDataFormatGetChannelsCount(Format);
    f.ContainerBits = (UINT16)AcxDataFormatGetBitsPerSample(Format);
    f.ValidBits = (UINT16)AcxDataFormatGetValidBitsPerSample(Format);
    f.BlockAlign = (UINT16)AcxDataFormatGetBlockAlign(Format);
    f.ChannelMask = (UINT32)AcxDataFormatGetChannelMask(Format);
    GUID subtype = AcxDataFormatGetSubFormat(Format);
    if (IsEqualGUID(subtype, KSDATAFORMAT_SUBTYPE_PCM)) {
        f.SampleType = AUDIVANE_SAMPLE_PCM;
    } else if (IsEqualGUID(subtype, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT)) {
        f.SampleType = AUDIVANE_SAMPLE_FLOAT;
    } else {
        f.SampleType = AUDIVANE_SAMPLE_UNKNOWN;
    }

    AV_ENDPOINT& e = g_Av.Endpoints[Endpoint];
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    e.Stream = Stream;
    Stream->SetClock(e.ClockMode, e.TargetUs, e.PeriodUs);
    Stream->SetGeneration(NextGenerationLocked(e));
    e.StreamState = AUDIVANE_STREAM_STOP;
    e.OpenerPid = OpenerPid;
    e.PacketCount = 0;
    e.PacketSize = 0;
    e.LastRenderFlags = 0;
    e.Format = f;
    InterlockedExchange64(&e.PacketsCompleted, 0);
    InterlockedExchange64(&e.NotifyFailures, 0);
    InterlockedExchange64(&e.RenderPacketCalls, 0);
    InterlockedExchange64(&e.RenderPacketLate, 0);
    InterlockedExchange64(&e.RenderPacketAhead, 0);
    InterlockedExchange64(&e.EosCount, 0);
    InterlockedExchange64(&e.TimerGlitches, 0);
    InterlockedExchange64(&e.Exchanges, 0);
    InterlockedExchange64(&e.Underruns, 0);
    InterlockedExchange64(&e.LatePackets, 0);
    InterlockedExchange64(&e.WatchdogTrips, 0);
    SignalLocked();
    KeReleaseSpinLock(&g_Av.Lock, irql);

    AV_LOG_INFO("endpoint %lu stream created: %lu Hz, %u bit, type %u, pid %lu",
                Endpoint, f.SampleRate, f.ContainerBits, f.SampleType, OpenerPid);
}

BOOLEAN AvEndpointStreamDeleted(_In_ ULONG Endpoint, _In_ AvStream* Stream)
{
    AV_ENDPOINT& e = g_Av.Endpoints[Endpoint];
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    if (e.Stream == Stream) {
        e.Stream = nullptr;
        NextGenerationLocked(e);
        e.StreamState = AUDIVANE_STREAM_NONE;
        e.OpenerPid = 0;
        e.PacketCount = 0;
        e.PacketSize = 0;
        SignalLocked();
    }
    // An EXCHANGE that still holds it matches nothing from here on.
    Stream->SetGeneration(0);
    KeReleaseSpinLock(&g_Av.Lock, irql);

    // An EXCHANGE may still hold this stream (or, if a newer stream already
    // replaced it, the one it found before): wait, then accept new holders.
    // The stream's cleanup runs when its handle closes, at PASSIVE_LEVEL;
    // WDF allows DISPATCH_LEVEL in general, and then the caller must not
    // free the stream.
    if (KeGetCurrentIrql() != PASSIVE_LEVEL) {
        AV_LOG_ERROR("endpoint %lu stream cleanup above PASSIVE_LEVEL", Endpoint);
        return FALSE;
    }
    ExWaitForRundownProtectionRelease(&e.StreamRef);
    ExReInitializeRundownProtection(&e.StreamRef);
    return TRUE;
}

VOID AvEndpointStreamPrepared(_In_ ULONG Endpoint, _In_ AvStream* Stream, _In_ WDFTIMER Timer)
{
    AV_ENDPOINT& e = g_Av.Endpoints[Endpoint];
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    UINT32 generation = 0;
    if (e.Stream == Stream) {
        generation = NextGenerationLocked(e);
        e.StreamState = AUDIVANE_STREAM_PAUSE;
        SignalLocked();
    }
    Stream->Prepared(generation, Timer);
    KeReleaseSpinLock(&g_Av.Lock, irql);
}

VOID AvEndpointStreamState(_In_ ULONG Endpoint, _In_ UINT32 StreamState)
{
    AV_ENDPOINT& e = g_Av.Endpoints[Endpoint];
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    if (e.StreamState != StreamState) {
        e.StreamState = StreamState;
        SignalLocked();
    }
    KeReleaseSpinLock(&g_Av.Lock, irql);
}

VOID AvEndpointPackets(_In_ ULONG Endpoint, _In_ UINT32 PacketCount, _In_ UINT32 PacketSize)
{
    AV_ENDPOINT& e = g_Av.Endpoints[Endpoint];
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    e.PacketCount = PacketCount;
    e.PacketSize = PacketSize;
    SignalLocked();
    KeReleaseSpinLock(&g_Av.Lock, irql);
}

VOID AvEndpointVolume(_In_ ULONG Endpoint, _In_ INT32 Level)
{
    AV_ENDPOINT& e = g_Av.Endpoints[Endpoint];
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    if (e.VolumeLevel != Level) {
        e.VolumeLevel = Level;
        SignalLocked();
    }
    KeReleaseSpinLock(&g_Av.Lock, irql);
}

VOID AvEndpointMute(_In_ ULONG Endpoint, _In_ UINT32 Mute)
{
    AV_ENDPOINT& e = g_Av.Endpoints[Endpoint];
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    if (e.Mute != Mute) {
        e.Mute = Mute;
        SignalLocked();
    }
    KeReleaseSpinLock(&g_Av.Lock, irql);
}

VOID AvEndpointPrimed(_In_ ULONG Endpoint)
{
    UNREFERENCED_PARAMETER(Endpoint);
    KIRQL irql;
    KeAcquireSpinLock(&g_Av.Lock, &irql);
    if (g_Av.ReadyEvent != nullptr) {
        KeSetEvent(g_Av.ReadyEvent, IO_NO_INCREMENT, FALSE);
    }
    KeReleaseSpinLock(&g_Av.Lock, irql);
}

VOID AvEndpointRenderFlags(_In_ ULONG Endpoint, _In_ UINT32 Flags)
{
    // Per packet: recorded without waking the owner.
    InterlockedExchange((volatile LONG*)&g_Av.Endpoints[Endpoint].LastRenderFlags, (LONG)Flags);
}
