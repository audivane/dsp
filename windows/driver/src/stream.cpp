/*
    Audivane DSP virtual audio driver: render stream engine.

    Copyright (c) Microsoft Corporation. All rights reserved.
    Copyright (c) 2026 Triet.

    Derived from the ACX samples' virtual streaming engine
    (Common/StreamEngine.cpp). Licensed under the Microsoft Public License
    (MS-PL), see LICENSE in windows/driver/.

    Changes from the sample: render only, no file saving or peak meter;
    packets are copied into a FIFO that the daemon empties through
    EXCHANGE (or a free-run timer discards at the nominal rate), with
    paced priming, a watchdog, a position published by the daemon, clock
    state in frames under a spin lock, ordered packet notifications outside
    the lock, and counters reported through the control device.

    THIS CODE AND INFORMATION IS PROVIDED "AS IS" WITHOUT WARRANTY OF ANY
    KIND, EITHER EXPRESSED OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
    IMPLIED WARRANTIES OF MERCHANTABILITY AND/OR FITNESS FOR A PARTICULAR
    PURPOSE.
*/

#include "stream.h"

namespace {

// Bound both the nonpaged storage and the packet copy under m_Lock.
const ULONG kMaxPacketMs = 500;
// Shortest timer delay.
const LONGLONG kMinTimerHns = 10000;  // 1 ms
// Minimum watchdog interval.
const ULONGLONG kWatchdogMinHns = 100 * 10000;

VOID FreePacketArray(_In_ PACX_RTPACKET Packets, _In_ ULONG PacketCount)
{
    for (ULONG i = 0; i < PacketCount; ++i) {
        PMDL mdl = Packets[i].RtPacketBuffer.u.MdlType.Mdl;
        if (mdl != nullptr) {
            PVOID buffer = MmGetMdlVirtualAddress(mdl);
            IoFreeMdl(mdl);
            ExFreePoolWithTag(buffer, AV_POOL_TAG);
        }
    }
    ExFreePoolWithTag(Packets, AV_POOL_TAG);
}

UINT32 StreamStateOf(_In_ ACX_STREAM_STATE State)
{
    switch (State) {
    case AcxStreamStateRun:   return AUDIVANE_STREAM_RUN;
    case AcxStreamStatePause: return AUDIVANE_STREAM_PAUSE;
    default:                  return AUDIVANE_STREAM_STOP;
    }
}

} // namespace

AvStream::AvStream(_In_ ACXSTREAM Stream, _In_ ACXDATAFORMAT Format, _In_ ULONG Endpoint)
    : m_Stream(Stream),
      m_Endpoint(Endpoint),
      m_SampleRate(AcxDataFormatGetSampleRate(Format)),
      m_BlockAlign(AcxDataFormatGetBlockAlign(Format)),
      m_PacketCount(0),
      m_PacketSize(0),
      m_FramesPerPacket(0),
      m_FirstPacketOffset(0),
      m_Fifo(nullptr),
      m_FifoCapacity(0),
      m_FifoRead(0),
      m_FifoFrames(0),
      m_Timer(nullptr),
      m_TimerDueHns(0),
      m_State(AcxStreamStateStop),
      m_ClockMode(AUDIVANE_CLOCK_FREE_RUN),
      m_TargetUs(AUDIVANE_DEFAULT_TARGET_US),
      m_PeriodUs(0),
      m_TargetFrames(0),
      m_Paced(FALSE),
      m_Primed(FALSE),
      m_ReadySignalled(FALSE),
      m_WatchdogFired(FALSE),
      m_LastExchangeHns(0),
      m_RefillDueHns(0),
      m_WaitingForWrite(FALSE),
      m_Generation(0),
      m_CurrentPacket(0),
      m_Committed(0),
      m_RenderPacketSeen(FALSE),
      m_Eos(FALSE),
      m_EosDone(FALSE),
      m_EosPacket(0),
      m_EosFrames(0),
      m_LastCompleteHns(0),
      m_LastCompleteQpc(0),
      m_RunGuardHns(0),
      m_SchedHns(0),
      m_SchedPacket(0),
      m_FreeConsumed(0),
      m_CompletedFrames(0),
      m_ConsumedFrames(0),
      m_ReportedFrames(0),
      m_ReportedQpc(0),
      m_FreePosFrames(0),
      m_FreePosHns(0),
      m_NotifiedPacket(0),
      m_NotifyInProgress(FALSE),
      m_Notifying(FALSE)
{
    KeInitializeSpinLock(&m_Lock);
    KeQueryPerformanceCounter(&m_QpcFrequency);
    RtlZeroMemory(m_Packets, sizeof(m_Packets));
    RtlZeroMemory(m_CompleteQpc, sizeof(m_CompleteQpc));
    ExInitializeRundownProtection(&m_NotifyRef);
}

AvStream::~AvStream()
{
    // Nonblocking: the timer is a child of the ACX stream (WDF deleted it
    // already), and the stream's cleanup callback waited for EXCHANGE and
    // for notifiers.
}

VOID AvStream::WaitForNotifiers()
{
    NT_ASSERT(KeGetCurrentIrql() == PASSIVE_LEVEL);
    ExWaitForRundownProtectionRelease(&m_NotifyRef);
}

//
// Time.
//
ULONGLONG AvStream::NowHns(_Out_opt_ PLARGE_INTEGER Qpc) const
{
    LARGE_INTEGER qpc = KeQueryPerformanceCounter(nullptr);
    if (Qpc != nullptr) {
        *Qpc = qpc;
    }
    return KSCONVERT_PERFORMANCE_TIME(m_QpcFrequency.QuadPart, qpc);
}

ULONGLONG AvStream::FramesToHns(_In_ ULONGLONG Frames) const
{
    // Split so the multiply never overflows: (Frames % rate) * 1e7 < 2^42.
    return (Frames / m_SampleRate) * AV_HNS_PER_SEC
        + ((Frames % m_SampleRate) * AV_HNS_PER_SEC) / m_SampleRate;
}

ULONGLONG AvStream::FramesToHnsCeil(_In_ ULONGLONG Frames) const
{
    return (Frames / m_SampleRate) * AV_HNS_PER_SEC
        + ((Frames % m_SampleRate) * AV_HNS_PER_SEC + m_SampleRate - 1) / m_SampleRate;
}

ULONGLONG AvStream::HnsToFrames(_In_ ULONGLONG Hns) const
{
    return (Hns / AV_HNS_PER_SEC) * m_SampleRate
        + ((Hns % AV_HNS_PER_SEC) * m_SampleRate) / AV_HNS_PER_SEC;
}

//
// Clock helpers, all under m_Lock.
//
VOID AvStream::UpdateTargetLocked()
{
    if (m_FramesPerPacket == 0 || m_FifoCapacity <= m_FramesPerPacket) {
        m_TargetFrames = 0;
        return;
    }
    // The audio ahead of the daemon's pulls, plus one packet.
    ULONGLONG target = ((ULONGLONG)m_TargetUs * m_SampleRate + 999999) / 1000000 + m_FramesPerPacket;
    // A completion adds a packet while the level is below the target.
    const ULONG max = m_FifoCapacity - m_FramesPerPacket;
    m_TargetFrames = (ULONG)(target < max ? target : max);
}

// Restarts the nominal-rate schedule and free-run interpolation from now,
// at the current packet and position.
VOID AvStream::RebaseLocked(_In_ ULONGLONG NowHns)
{
    m_RefillDueHns = 0;
    m_WaitingForWrite = FALSE;
    m_SchedHns = NowHns;
    m_SchedPacket = (ULONG)m_CurrentPacket;
    m_FreeConsumed = 0;
    m_FreePosFrames = m_ReportedFrames;
    m_FreePosHns = NowHns;
}

BOOLEAN AvStream::ScheduleAllowsLocked(_In_ ULONG Packet, _In_ ULONGLONG NowHns) const
{
    if (NowHns < m_SchedHns) {
        return FALSE;  // Run starts the schedule a packet ahead
    }
    const ULONGLONG start = (ULONGLONG)(ULONG)(Packet - m_SchedPacket) * m_FramesPerPacket;
    const ULONGLONG elapsed = NowHns > m_SchedHns ? NowHns - m_SchedHns : 0;
    return start <= HnsToFrames(elapsed);
}

// Can the current packet complete now? Silent: it completes as silence
// (the client reports its writes and missed this one).
BOOLEAN AvStream::ReadableLocked(_In_ ULONGLONG NowHns, _Out_ ULONG* Frames, _Out_ BOOLEAN* Silent) const
{
    const ULONG packet = (ULONG)m_CurrentPacket;
    *Frames = m_FramesPerPacket;
    *Silent = FALSE;
    if (m_Eos) {
        const LONG after = (LONG)(packet - m_EosPacket);
        if (after > 0) {
            return FALSE;  // nothing after the end of stream until the client writes again
        }
        if (after == 0) {
            *Frames = m_EosFrames;  // committed with the end-of-stream flag
            return TRUE;
        }
    }
    if (m_Committed & 1) {
        return TRUE;
    }
    // At the fallback deadline, a timer-driven client owns the packet.
    // For a client that reports writes, an uncommitted packet is silence.
    if (m_RefillDueHns != 0 && NowHns >= m_RefillDueHns) {
        *Silent = m_RenderPacketSeen;
        return TRUE;
    }
    return FALSE;
}

// Paced priming is over: the FIFO reached the target, or holds the
// stream's tail (the end-of-stream packet is in it).
BOOLEAN AvStream::PrimedNowLocked() const
{
    return (m_TargetFrames != 0 && m_FifoFrames >= m_TargetFrames) || m_EosDone;
}

// The one completion path: copies readable packets into the FIFO while it
// is below the target (and, except while paced and primed, no faster than
// the nominal rate), then advances the packet. Nothing completes within a
// packet of Run, however primed. Returns the packets completed; the caller
// runs NotifyCompleted after releasing m_Lock.
ULONG AvStream::TopUpLocked(_In_ ULONGLONG NowHns)
{
    if (m_State != AcxStreamStateRun || m_Fifo == nullptr || m_FramesPerPacket == 0 || m_PacketCount == 0) {
        return 0;
    }
    // Completing during the Run transition loses the notification: the
    // client misses its wake-up and the next packet goes out unwritten.
    if (NowHns < m_RunGuardHns) {
        return 0;
    }
    if (m_FifoFrames >= m_TargetFrames || m_EosDone) {
        m_RefillDueHns = 0;
        return 0;
    }
    // ACX exposes one completion per event. The writer may commit while
    // ACX publishes it, but another copy waits for publication to finish.
    if (NotifyPendingLocked() || m_NotifyInProgress) {
        return 0;
    }
    if (m_RefillDueHns == 0) {
        m_RefillDueHns = NowHns + PacketHns();
    }
    if (m_WaitingForWrite && NowHns < m_RefillDueHns) {
        return 0;
    }
    const ULONG packet = (ULONG)m_CurrentPacket;
    if (!(m_Paced && m_Primed) && !ScheduleAllowsLocked(packet, NowHns)) {
        return 0;
    }
    ULONG frames = 0;
    BOOLEAN silent = FALSE;
    if (!ReadableLocked(NowHns, &frames, &silent)) {
        return 0;
    }
    const ULONG index = packet % m_PacketCount;
    if (m_Packets[index] == nullptr || m_FifoFrames + frames > m_FifoCapacity) {
        return 0;
    }
    AV_ENDPOINT* ep = &g_Av.Endpoints[m_Endpoint];

    // Copy before the completion tells the OS it may refill the buffer.
    const ULONG write = (m_FifoRead + m_FifoFrames) % m_FifoCapacity;
    const ULONG first = min(frames, m_FifoCapacity - write);
    if (silent) {
        // Every supported format is signed PCM or float: silence is 0.
        RtlZeroMemory(m_Fifo + (SIZE_T)write * m_BlockAlign, (SIZE_T)first * m_BlockAlign);
        if (frames > first) {
            RtlZeroMemory(m_Fifo, (SIZE_T)(frames - first) * m_BlockAlign);
        }
        InterlockedIncrement64(&ep->LatePackets);
    } else {
        PUCHAR src = (PUCHAR)m_Packets[index] + (index == 0 ? m_FirstPacketOffset : 0);
        RtlCopyMemory(m_Fifo + (SIZE_T)write * m_BlockAlign, src, (SIZE_T)first * m_BlockAlign);
        if (frames > first) {
            RtlCopyMemory(m_Fifo, src + (SIZE_T)first * m_BlockAlign, (SIZE_T)(frames - first) * m_BlockAlign);
        }
    }
    m_FifoFrames += frames;
    m_CompletedFrames += frames;
    if (m_Eos && packet == m_EosPacket) {
        m_EosDone = TRUE;
        if (m_Paced) {
            m_Primed = TRUE;
        }
    }
    m_Committed >>= 1;
    InterlockedExchange(&m_CurrentPacket, (LONG)(packet + 1));
    if (NowHns > m_LastCompleteHns) {
        m_LastCompleteHns = NowHns;
    }
    // Stamped under the lock, so stamps follow completion order.
    ULONGLONG qpc = (ULONGLONG)KeQueryPerformanceCounter(nullptr).QuadPart;
    if (qpc < m_LastCompleteQpc) {
        qpc = m_LastCompleteQpc;
    }
    m_LastCompleteQpc = qpc;
    m_CompleteQpc[packet % kStampRing] = qpc;
    m_WaitingForWrite = TRUE;
    m_RefillDueHns = 0;
    return 1;
}

VOID AvStream::PopLocked(_In_ ULONG Frames, _Out_writes_bytes_opt_(Frames * m_BlockAlign) PUCHAR Dst)
{
    if (Frames == 0) {
        return;
    }
    if (Dst != nullptr) {
        const ULONG first = min(Frames, m_FifoCapacity - m_FifoRead);
        RtlCopyMemory(Dst, m_Fifo + (SIZE_T)m_FifoRead * m_BlockAlign, (SIZE_T)first * m_BlockAlign);
        if (Frames > first) {
            RtlCopyMemory(Dst + (SIZE_T)first * m_BlockAlign, m_Fifo, (SIZE_T)(Frames - first) * m_BlockAlign);
        }
    }
    m_FifoRead = (m_FifoRead + Frames) % m_FifoCapacity;
    m_FifoFrames -= Frames;
    m_ConsumedFrames += Frames;
}

// Free-run: consume (discard) at the nominal rate since the last rebase. A
// shortfall (the client fell behind) is forgiven, not caught up later.
VOID AvStream::FreeRunPopLocked(_In_ ULONGLONG NowHns)
{
    if (m_Fifo == nullptr) {
        return;
    }
    const ULONGLONG due = HnsToFrames(NowHns > m_SchedHns ? NowHns - m_SchedHns : 0);
    if (due <= m_FreeConsumed) {
        return;
    }
    const ULONGLONG owed = due - m_FreeConsumed;
    m_FreeConsumed = due;
    PopLocked((ULONG)min(owed, (ULONGLONG)m_FifoFrames), nullptr);
}

// Position at NowHns, and the QPC it refers to. Paced: the last position
// EXCHANGE published (with its QPC). Free-run: interpolated at the nominal
// rate from the last rebase, never past the frames completed. Paused or
// stopped: held. Never goes back.
ULONGLONG AvStream::PositionLocked(_In_ ULONGLONG NowHns, _In_ ULONGLONG NowQpc, _Out_ PULONGLONG Qpc)
{
    if (m_State == AcxStreamStateRun && !m_Paced) {
        const ULONGLONG elapsed = NowHns > m_FreePosHns ? NowHns - m_FreePosHns : 0;
        ULONGLONG position = m_FreePosFrames + HnsToFrames(elapsed);
        if (position > m_CompletedFrames) {
            position = m_CompletedFrames;
        }
        if (position > m_ReportedFrames) {
            m_ReportedFrames = position;
        }
        if (NowQpc > m_ReportedQpc) {
            m_ReportedQpc = NowQpc;
        }
        *Qpc = m_ReportedQpc;
        return m_ReportedFrames;
    }
    if (m_State == AcxStreamStateRun && m_ReportedQpc != 0) {
        *Qpc = m_ReportedQpc;
    } else {
        // Held, or paced before the first report: the position as of now.
        if (NowQpc > m_ReportedQpc) {
            m_ReportedQpc = NowQpc;
        }
        *Qpc = m_ReportedQpc;
    }
    return m_ReportedFrames;
}

ULONGLONG AvStream::WatchdogHns() const
{
    return max(max(kWatchdogMinHns, 4 * PacketHns()), 30ULL * m_PeriodUs);
}

LONGLONG AvStream::NextTimerDelayLocked(_In_ ULONGLONG NowHns) const
{
    const ULONGLONG packetHns = PacketHns();
    const ULONGLONG watchdog = WatchdogHns();
    ULONGLONG due;
    if (m_Paced && m_Primed) {
        // The refill deadline lets a client advance between DAC wakes.
        // It only services the producer side of the FIFO.
        due = m_LastExchangeHns + watchdog;
        if (m_RefillDueHns != 0 && m_RefillDueHns < due) {
            due = m_RefillDueHns;
        }
        if (NowHns < m_RunGuardHns && m_RunGuardHns < due) {
            due = m_RunGuardHns;
        }
    } else {
        // The next packet's slot on the nominal schedule, or, when that has
        // passed (the client has not written it), the timing fallback.
        const ULONG packet = (ULONG)m_CurrentPacket;
        due = m_SchedHns + FramesToHnsCeil((ULONGLONG)(ULONG)(packet - m_SchedPacket) * m_FramesPerPacket);
        if (due <= NowHns) {
            due = m_LastCompleteHns + packetHns;
        }
        if (due > NowHns + packetHns) {
            due = NowHns + packetHns;
        }
        if (m_WaitingForWrite && due < m_RefillDueHns) {
            due = m_RefillDueHns;
        }
    }
    LONGLONG delay = due > NowHns ? (LONGLONG)(due - NowHns) : 0;
    return delay < kMinTimerHns ? kMinTimerHns : delay;
}

VOID AvStream::ArmTimerLocked(_In_ LONGLONG DelayHns)
{
    if (m_Timer != nullptr && m_State == AcxStreamStateRun) {
        m_TimerDueHns = NowHns() + (ULONGLONG)DelayHns;
        WdfTimerStart(m_Timer, -DelayHns);
    }
}

VOID AvStream::ArmPacedRefillLocked(_In_ ULONGLONG NowHns)
{
    if (m_State != AcxStreamStateRun || !m_Paced || !m_Primed) {
        return;
    }
    if (m_FifoFrames >= m_TargetFrames || m_EosDone) {
        m_RefillDueHns = 0;
    }
    const LONGLONG delay = NextTimerDelayLocked(NowHns);
    if (m_TimerDueHns > NowHns + (ULONGLONG)delay) {
        ArmTimerLocked(delay);
    }
}

UINT32 AvStream::FlagsLocked() const
{
    UINT32 flags = AUDIVANE_EP_STREAM;
    if (m_State == AcxStreamStateRun) {
        flags |= AUDIVANE_EP_RUNNING;
        if (m_Paced) {
            flags |= AUDIVANE_EP_PACED;
            if (!m_Primed && !m_EosDone) {
                flags |= AUDIVANE_EP_PRIMING;
            }
        }
    }
    if (m_Eos) {
        flags |= AUDIVANE_EP_EOS;
    }
    if (m_EosDone) {
        flags |= AUDIVANE_EP_DRAINING;
    }
    return flags;
}

//
// Ordered notification. Completions only advance m_CurrentPacket and
// stamp the packet under m_Lock; one thread at a time (m_Notifying) tells
// ACX about each completed packet in order, with its own stamp, outside
// the lock. A thread that completes packets while another notifies leaves
// them to it: the notifier checks for more under the lock before it stops.
// A notifier tells at most kStampRing packets; the timer picks up the rest.
// Outside Run nothing is told, except by Pause's flush.
//
VOID AvStream::NotifyCompleted(_In_ BOOLEAN Flush)
{
    AV_ENDPOINT* ep = &g_Av.Endpoints[m_Endpoint];
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);
    if (m_Notifying || !NotifyPendingLocked() || (!Flush && m_State != AcxStreamStateRun)) {
        KeReleaseSpinLock(&m_Lock, irql);
        return;
    }
    // Pause and ReleaseHardware wait for this.
    if (!ExAcquireRundownProtection(&m_NotifyRef)) {
        KeReleaseSpinLock(&m_Lock, irql);
        return;
    }
    m_Notifying = TRUE;
    ULONG budget = kStampRing;
    while (NotifyPendingLocked() && budget != 0 && (Flush || m_State == AcxStreamStateRun)) {
        const ULONG packet = m_NotifiedPacket++;
        m_NotifyInProgress = TRUE;
        const ULONGLONG qpc = m_CompleteQpc[packet % kStampRing];
        --budget;
        KeReleaseSpinLock(&m_Lock, irql);

        const NTSTATUS status = AcxRtStreamNotifyPacketComplete(m_Stream, packet, qpc);
        if (!NT_SUCCESS(status)) {
            InterlockedIncrement64(&ep->NotifyFailures);
        }
        InterlockedIncrement64(&ep->PacketsCompleted);

        KeAcquireSpinLock(&m_Lock, &irql);
        m_NotifyInProgress = FALSE;
        if (!Flush && m_State == AcxStreamStateRun) {
            // Allow a full writer window after the notification returns.
            // Preserve any fresh write that raced with delivery.
            const ULONGLONG published = NowHns();
            if (m_FifoFrames < m_TargetFrames && !m_EosDone) {
                m_RefillDueHns = published + PacketHns();
            }
            if (!m_WaitingForWrite && budget != 0) {
                (void)TopUpLocked(published);
            }
            ArmPacedRefillLocked(published);
        }
    }
    m_Notifying = FALSE;
    if (budget == 0 && NotifyPendingLocked()) {
        ArmTimerLocked(kMinTimerHns);
    }
    KeReleaseSpinLock(&m_Lock, irql);
    ExReleaseRundownProtection(&m_NotifyRef);
}

//
// ACX callbacks.
//
NTSTATUS AvStream::AllocateRtPackets(_In_ ULONG PacketCount, _In_ ULONG PacketSize, _Out_ PACX_RTPACKET* Packets)
{
    NTSTATUS status = STATUS_SUCCESS;
    PACX_RTPACKET packets = nullptr;
    PUCHAR fifo = nullptr;
    PVOID buffers[AV_MAX_PACKET_COUNT] = {};
    ULONG allocPages = 0;
    ULONG allocBytes = 0;
    size_t packetsSize = 0;
    ULONG framesPerPacket = 0;
    ULONG capacity = 0;
    ULONG fifoBytes = 0;

    *Packets = nullptr;

    if (PacketCount == 0 || PacketCount > AV_MAX_PACKET_COUNT || m_BlockAlign == 0 ||
        m_SampleRate == 0 || PacketSize == 0 || (PacketSize % m_BlockAlign) != 0) {
        AV_LOG_ERROR("AllocateRtPackets: rejected count %lu size %lu", PacketCount, PacketSize);
        return STATUS_INVALID_PARAMETER;
    }
    framesPerPacket = PacketSize / m_BlockAlign;
    if ((ULONGLONG)framesPerPacket * 1000 > (ULONGLONG)m_SampleRate * kMaxPacketMs) {
        AV_LOG_ERROR("AllocateRtPackets: rejected packet of %lu frames at %lu Hz", framesPerPacket, m_SampleRate);
        return STATUS_INVALID_PARAMETER;
    }

    // FIFO: the largest target (AUDIVANE_MAX_TARGET_US plus a packet) and
    // one more packet, so a completion always fits below the target.
    {
        const ULONGLONG maxTarget = ((ULONGLONG)AUDIVANE_MAX_TARGET_US * m_SampleRate + 999999) / 1000000;
        const ULONGLONG frames = maxTarget + 2ULL * framesPerPacket;
        const ULONGLONG bytes = frames * m_BlockAlign;
        if (frames > MAXULONG || bytes > MAXULONG) {
            AV_LOG_ERROR("AllocateRtPackets: FIFO too large for packet size %lu", PacketSize);
            return STATUS_INVALID_PARAMETER;
        }
        capacity = (ULONG)frames;
        fifoBytes = (ULONG)bytes;
    }

    status = RtlSizeTMult(PacketCount, sizeof(ACX_RTPACKET), &packetsSize);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    packets = (PACX_RTPACKET)ExAllocatePool2(POOL_FLAG_NON_PAGED, packetsSize, AV_POOL_TAG);
    if (packets == nullptr) {
        return STATUS_NO_MEMORY;
    }
    for (ULONG i = 0; i < PacketCount; ++i) {
        ACX_RTPACKET_INIT(&packets[i]);
    }

    // Page-aligned buffers so no other kernel memory shares a page that is
    // mapped to user mode: packet 0 ends on a page boundary and packet 1
    // starts on one.
    status = RtlULongAdd(PacketSize, PAGE_SIZE - 1, &allocPages);
    if (!NT_SUCCESS(status)) {
        goto exit;
    }
    allocPages /= PAGE_SIZE;
    allocBytes = PAGE_SIZE * allocPages;

    for (ULONG i = 0; i < PacketCount; ++i) {
        // Zeroed by ExAllocatePool2.
        PVOID packetBuffer = ExAllocatePool2(POOL_FLAG_NON_PAGED, allocBytes, AV_POOL_TAG);
        if (packetBuffer == nullptr) {
            status = STATUS_NO_MEMORY;
            goto exit;
        }
        PMDL mdl = IoAllocateMdl(packetBuffer, allocBytes, FALSE, FALSE, nullptr);
        if (mdl == nullptr) {
            ExFreePoolWithTag(packetBuffer, AV_POOL_TAG);
            status = STATUS_NO_MEMORY;
            goto exit;
        }
        MmBuildMdlForNonPagedPool(mdl);

        WDF_MEMORY_DESCRIPTOR_INIT_MDL(&packets[i].RtPacketBuffer, mdl, allocBytes);
        packets[i].RtPacketSize = PacketSize;
        packets[i].RtPacketOffset = (i == 0) ? allocBytes - PacketSize : 0;
        buffers[i] = packetBuffer;
    }

    fifo = (PUCHAR)ExAllocatePool2(POOL_FLAG_NON_PAGED, fifoBytes, AV_POOL_TAG);
    if (fifo == nullptr) {
        status = STATUS_NO_MEMORY;
        goto exit;
    }

    {
        PUCHAR oldFifo = nullptr;
        KIRQL irql;
        KeAcquireSpinLock(&m_Lock, &irql);
        for (ULONG i = 0; i < AV_MAX_PACKET_COUNT; ++i) {
            m_Packets[i] = buffers[i];
        }
        m_PacketCount = PacketCount;
        m_PacketSize = PacketSize;
        m_FramesPerPacket = framesPerPacket;
        m_FirstPacketOffset = allocBytes - PacketSize;
        oldFifo = m_Fifo;
        m_Fifo = fifo;
        m_FifoCapacity = capacity;
        m_FifoRead = 0;
        m_FifoFrames = 0;
        UpdateTargetLocked();
        KeReleaseSpinLock(&m_Lock, irql);
        fifo = nullptr;
        if (oldFifo != nullptr) {
            AV_LOG_ERROR("AllocateRtPackets: packets allocated twice");
            ExFreePoolWithTag(oldFifo, AV_POOL_TAG);
        }
    }

    *Packets = packets;
    packets = nullptr;

    AvEndpointPackets(m_Endpoint, PacketCount, PacketSize);

exit:
    if (fifo != nullptr) {
        ExFreePoolWithTag(fifo, AV_POOL_TAG);
    }
    if (packets != nullptr) {
        FreePacketArray(packets, PacketCount);
    }
    return status;
}

VOID AvStream::FreeRtPackets(_In_ PACX_RTPACKET Packets, _In_ ULONG PacketCount)
{
    // Withdraw the memory under the lock first: every FIFO and packet copy
    // runs under it.
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);
    for (ULONG i = 0; i < AV_MAX_PACKET_COUNT; ++i) {
        m_Packets[i] = nullptr;
    }
    PUCHAR fifo = m_Fifo;
    m_Fifo = nullptr;
    m_FifoCapacity = 0;
    m_FifoRead = 0;
    m_FifoFrames = 0;
    m_PacketCount = 0;
    m_TargetFrames = 0;
    KeReleaseSpinLock(&m_Lock, irql);

    FreePacketArray(Packets, PacketCount);
    if (fifo != nullptr) {
        ExFreePoolWithTag(fifo, AV_POOL_TAG);
    }
}

NTSTATUS AvStream::PrepareHardware()
{
    if (m_State == AcxStreamStatePause) {
        return STATUS_SUCCESS;
    }
    if (m_State != AcxStreamStateStop) {
        return STATUS_INVALID_STATE_TRANSITION;
    }

    WDF_TIMER_CONFIG timerConfig;
    WDF_TIMER_CONFIG_INIT(&timerConfig, AvStream::s_EvtTimer);
    timerConfig.AutomaticSerialization = FALSE;
    timerConfig.UseHighResolutionTimer = WdfTrue;
    timerConfig.Period = 0;

    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, AV_TIMER_CONTEXT);
    attributes.ParentObject = m_Stream;

    WDFTIMER timer = nullptr;
    AV_RETURN_IF_FAILED(WdfTimerCreate(&timerConfig, &attributes, &timer));
    AvGetTimerContext(timer)->Stream = this;

    // A fresh FIFO lifetime under a new generation (Prepared, under
    // g_Av.Lock), so an EXCHANGE planned for the previous one consumes
    // nothing from this one.
    AvEndpointStreamPrepared(m_Endpoint, this, timer);
    return STATUS_SUCCESS;
}

VOID AvStream::Prepared(_In_ UINT32 Generation, _In_ WDFTIMER Timer)
{
    // Empty FIFO, packets and position from 0. Packet 0 is written before
    // Run (the client fills it before it starts the stream).
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);
    m_Generation = Generation;
    m_Timer = Timer;
    m_FifoRead = 0;
    m_FifoFrames = 0;
    m_CurrentPacket = 0;
    m_NotifiedPacket = 0;
    m_Committed = 1;
    m_RenderPacketSeen = FALSE;
    m_Eos = FALSE;
    m_EosDone = FALSE;
    m_LastCompleteQpc = 0;
    m_RunGuardHns = 0;
    m_CompletedFrames = 0;
    m_ConsumedFrames = 0;
    m_ReportedFrames = 0;
    m_ReportedQpc = 0;
    m_Paced = FALSE;
    m_Primed = FALSE;
    m_ReadySignalled = FALSE;
    m_WatchdogFired = FALSE;
    m_State = AcxStreamStatePause;
    KeReleaseSpinLock(&m_Lock, irql);
}

VOID AvStream::SetGeneration(_In_ UINT32 Generation)
{
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);
    m_Generation = Generation;
    KeReleaseSpinLock(&m_Lock, irql);
}

NTSTATUS AvStream::ReleaseHardware()
{
    if (m_State == AcxStreamStateStop) {
        return STATUS_SUCCESS;
    }

    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);
    m_State = AcxStreamStateStop;
    m_Paced = FALSE;
    m_Primed = FALSE;
    WDFTIMER timer = m_Timer;
    m_Timer = nullptr;
    KeReleaseSpinLock(&m_Lock, irql);

    // A pass that read Run before the state change may still re-arm the
    // timer; it does so under m_Lock and only in Run, so after the stop no
    // pass can start again. Nothing completes outside Run.
    if (timer != nullptr) {
        WdfTimerStop(timer, TRUE);
        WdfObjectDelete(timer);
    }
    KeFlushQueuedDpcs();

    // Let notifications in flight finish; none start until the next run.
    ExWaitForRundownProtectionRelease(&m_NotifyRef);
    ExReInitializeRundownProtection(&m_NotifyRef);

    AvEndpointStreamState(m_Endpoint, AUDIVANE_STREAM_STOP);
    return STATUS_SUCCESS;
}

NTSTATUS AvStream::Run()
{
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);

    if (m_State == AcxStreamStateRun) {
        KeReleaseSpinLock(&m_Lock, irql);
        return STATUS_SUCCESS;
    }
    if (m_State != AcxStreamStatePause || m_Timer == nullptr || m_FramesPerPacket == 0 || m_Fifo == nullptr) {
        KeReleaseSpinLock(&m_Lock, irql);
        return STATUS_INVALID_STATE_TRANSITION;
    }

    // Continue from the held position on the same packet grid. As on
    // hardware, the first packet completes once it has played, a packet
    // after Run, and the position starts moving then (m_RunGuardHns, which
    // holds even when a resumed FIFO is still primed). A paced stream
    // primes first.
    const ULONGLONG now = NowHns();
    m_State = AcxStreamStateRun;
    m_LastCompleteHns = now;
    m_RunGuardHns = now + PacketHns();
    RebaseLocked(m_RunGuardHns);
    m_Paced = m_ClockMode == AUDIVANE_CLOCK_DAEMON_PACED;
    m_Primed = FALSE;
    m_ReadySignalled = FALSE;
    m_LastExchangeHns = now;
    ArmTimerLocked(NextTimerDelayLocked(now));

    KeReleaseSpinLock(&m_Lock, irql);

    AvEndpointStreamState(m_Endpoint, AUDIVANE_STREAM_RUN);
    return STATUS_SUCCESS;
}

NTSTATUS AvStream::Pause()
{
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);

    if (m_State == AcxStreamStatePause) {
        KeReleaseSpinLock(&m_Lock, irql);
        return STATUS_SUCCESS;
    }
    if (m_State != AcxStreamStateRun) {
        KeReleaseSpinLock(&m_Lock, irql);
        return STATUS_INVALID_STATE_TRANSITION;
    }

    // Hold the position where readers last saw it; Run continues from here.
    LARGE_INTEGER qpc;
    const ULONGLONG now = NowHns(&qpc);
    ULONGLONG at = 0;
    (void)PositionLocked(now, (ULONGLONG)qpc.QuadPart, &at);
    m_State = AcxStreamStatePause;
    m_Paced = FALSE;
    m_Primed = FALSE;
    WDFTIMER timer = m_Timer;

    KeReleaseSpinLock(&m_Lock, irql);

    WdfTimerStop(timer, TRUE);

    // Notifiers stop at their next packet outside Run. Wait for those in
    // flight, then tell ACX about the packets completed in Run, so nothing
    // reaches it after Pause returns (or during the next Run transition).
    ExWaitForRundownProtectionRelease(&m_NotifyRef);
    ExReInitializeRundownProtection(&m_NotifyRef);
    NotifyCompleted(TRUE);

    AvEndpointStreamState(m_Endpoint, AUDIVANE_STREAM_PAUSE);
    return STATUS_SUCCESS;
}

NTSTATUS AvStream::GetPresentationPosition(_Out_ PULONGLONG PositionInBlocks, _Out_ PULONGLONG QpcPosition)
{
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);
    LARGE_INTEGER qpc;
    const ULONGLONG now = NowHns(&qpc);
    *PositionInBlocks = PositionLocked(now, (ULONGLONG)qpc.QuadPart, QpcPosition);
    KeReleaseSpinLock(&m_Lock, irql);
    return STATUS_SUCCESS;
}

NTSTATUS AvStream::GetCurrentPacket(_Out_ PULONG CurrentPacket)
{
    *CurrentPacket = (ULONG)InterlockedCompareExchange(&m_CurrentPacket, 0, 0);
    return STATUS_SUCCESS;
}

NTSTATUS AvStream::GetHwLatency(_Out_ ULONG* FifoSize, _Out_ ULONG* Delay)
{
    // The sample's values. Reporting the FIFO target here (as FifoSize or
    // as Delay) makes Windows' format probing reject every format, and
    // clients then fail with ERROR_NOT_SUPPORTED. The FIFO's latency
    // reaches clients through the presentation position instead.
    *FifoSize = 128;
    *Delay = 0;
    return STATUS_SUCCESS;
}

NTSTATUS AvStream::SetRenderPacket(_In_ ULONG Packet, _In_ ULONG Flags, _In_ ULONG EosPacketLength)
{
    AV_ENDPOINT* ep = &g_Av.Endpoints[m_Endpoint];
    NTSTATUS status = STATUS_SUCCESS;

    InterlockedIncrement64(&ep->RenderPacketCalls);
    AvEndpointRenderFlags(m_Endpoint, Flags);

    const ULONGLONG now = NowHns();
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);
    const ULONG current = (ULONG)m_CurrentPacket;
    m_RenderPacketSeen = TRUE;
    // The client may write the packet in progress (not copied yet) and the
    // ones after it, up to the number of packets.
    if ((LONG)(Packet - current) < 0) {
        InterlockedIncrement64(&ep->RenderPacketLate);
        status = STATUS_DATA_LATE_ERROR;
    } else if (m_PacketCount == 0 || Packet - current >= m_PacketCount) {
        InterlockedIncrement64(&ep->RenderPacketAhead);
        status = STATUS_DATA_OVERRUN;
    } else {
        // Packet - current < m_PacketCount <= AV_MAX_PACKET_COUNT.
        const ULONG bit = 1u << (Packet - current);
        if ((m_Committed & bit) == 0) {
            m_WaitingForWrite = FALSE;
        }
        m_Committed |= bit;
        if (Flags & KSSTREAM_HEADER_OPTIONSF_ENDOFSTREAM) {
            m_Eos = TRUE;
            m_EosDone = FALSE;
            m_EosPacket = Packet;
            m_EosFrames = m_BlockAlign != 0 ? min(EosPacketLength / m_BlockAlign, m_FramesPerPacket) : 0;
        } else if (m_Eos && (LONG)(Packet - m_EosPacket) > 0) {
            m_Eos = FALSE;  // writing again after the end of stream
            m_EosDone = FALSE;
        }
    }
    if (Flags & KSSTREAM_HEADER_OPTIONSF_ENDOFSTREAM) {
        InterlockedIncrement64(&ep->EosCount);
    }
    (void)TopUpLocked(now);
    ArmPacedRefillLocked(now);
    const BOOLEAN notify = NotifyPendingLocked();
    KeReleaseSpinLock(&m_Lock, irql);

    if (notify) {
        NotifyCompleted();
    }
    return status;
}

VOID AvStream::s_EvtTimer(_In_ WDFTIMER Timer)
{
    AvGetTimerContext(Timer)->Stream->TimerPass();
}

// Free-run: consume at the nominal rate and complete on the schedule.
// Priming: complete on the schedule until the FIFO reaches the target.
// Paced and primed: packet fallback and the watchdog.
VOID AvStream::TimerPass()
{
    AV_ENDPOINT* ep = &g_Av.Endpoints[m_Endpoint];
    BOOLEAN signalReady = FALSE;

    const ULONGLONG now = NowHns();
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);
    if (m_State != AcxStreamStateRun || m_Timer == nullptr) {
        KeReleaseSpinLock(&m_Lock, irql);
        return;
    }
    if (now >= m_TimerDueHns + PacketHns()) {
        InterlockedIncrement64(&ep->TimerGlitches);
    }

    if (m_Paced && now > m_LastExchangeHns && now - m_LastExchangeHns >= WatchdogHns()) {
        // The daemon stalled: free-run from the current position. The next
        // EXCHANGE takes the clock back.
        m_Paced = FALSE;
        m_Primed = FALSE;
        m_WatchdogFired = TRUE;
        // Discard audio staged before the transport gap. Free-run can
        // then fill from the writer's current packets.
        PopLocked(m_FifoFrames, nullptr);
        RebaseLocked(now);
        InterlockedIncrement64(&ep->WatchdogTrips);
    }
    if (!m_Paced) {
        FreeRunPopLocked(now);
    }
    (void)TopUpLocked(now);
    if (m_Paced && !m_Primed && PrimedNowLocked()) {
        m_Primed = TRUE;
    }
    if (m_Paced && m_Primed && !m_ReadySignalled) {
        m_ReadySignalled = TRUE;
        signalReady = TRUE;
    }
    ArmTimerLocked(NextTimerDelayLocked(now));
    const BOOLEAN notify = NotifyPendingLocked();
    KeReleaseSpinLock(&m_Lock, irql);

    if (notify) {
        NotifyCompleted();
    }
    if (signalReady) {
        AvEndpointPrimed(m_Endpoint);
    }
}

//
// Control device side.
//
VOID AvStream::SetClock(_In_ UINT32 Mode, _In_ UINT32 TargetUs, _In_ UINT32 PeriodUs)
{
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);
    m_ClockMode = Mode;
    m_TargetUs = TargetUs;
    m_PeriodUs = PeriodUs;
    UpdateTargetLocked();
    if (m_State == AcxStreamStateRun && Mode == AUDIVANE_CLOCK_FREE_RUN && m_Paced) {
        // Free-run from the position the daemon last published.
        m_Paced = FALSE;
        m_Primed = FALSE;
        RebaseLocked(NowHns());
        ArmTimerLocked(1);
    }
    ArmPacedRefillLocked(NowHns());
    // To daemon-paced: the next EXCHANGE takes the clock.
    KeReleaseSpinLock(&m_Lock, irql);
}

VOID AvStream::Snapshot(_Inout_ AUDIVANE_ENDPOINT_STATE* State)
{
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);
    LARGE_INTEGER qpc;
    const ULONGLONG now = NowHns(&qpc);
    ULONGLONG at = 0;
    State->PositionFrames = PositionLocked(now, (ULONGLONG)qpc.QuadPart, &at);
    State->Flags = FlagsLocked();
    State->TargetFrames = m_TargetFrames;
    State->FifoFrames = m_FifoFrames;
    State->FifoCapacity = m_FifoCapacity;
    State->FramesConsumed = m_ConsumedFrames;
    KeReleaseSpinLock(&m_Lock, irql);
}

VOID AvStream::Exchange(_In_ LONG OwnerEpoch, _In_ const AUDIVANE_EXCHANGE_ENDPOINT_IN* In, _In_ ULONGLONG Qpc,
                        _Out_writes_bytes_opt_(DstBytes) PUCHAR Dst, _In_ ULONG DstBytes,
                        _Inout_ AUDIVANE_EXCHANGE_ENDPOINT_OUT* Out)
{
    AV_ENDPOINT* ep = &g_Av.Endpoints[m_Endpoint];
    const BOOLEAN keep = (In->Flags & AUDIVANE_EXCHANGE_KEEP) != 0;
    ULONG frames = 0;
    UINT32 flags = 0;

    const ULONGLONG now = NowHns();
    KIRQL irql;
    KeAcquireSpinLock(&m_Lock, &irql);
    const BOOLEAN running = m_State == AcxStreamStateRun;
    const BOOLEAN ownsClock = ReadAcquire(&g_Av.OwnerEpoch) == OwnerEpoch;
    const BOOLEAN validGeneration = m_Generation != 0 && In->Generation == m_Generation;
    if (ownsClock && validGeneration && m_WatchdogFired) {
        m_WatchdogFired = FALSE;
        flags |= AUDIVANE_EP_WATCHDOG;
    }

    // Validity at the FIFO operation: still the owner that was validated
    // (a detach bumps the epoch before it switches the stream to free-run),
    // and the FIFO lifetime the daemon planned for (Prepare and unpublish
    // change the generation under this lock).
    if (!ownsClock) {
        flags |= AUDIVANE_EP_STALE;
    } else if (m_ClockMode == AUDIVANE_CLOCK_DAEMON_PACED) {
        InterlockedIncrement64(&ep->Exchanges);
        m_LastExchangeHns = now;
        if (!validGeneration) {
            flags |= AUDIVANE_EP_STALE;
        } else {
            BOOLEAN shortPull = FALSE;
            if (running && !m_Paced) {
                // Take the clock (back): prime again from the current level.
                m_Paced = TRUE;
                m_Primed = FALSE;
                m_ReadySignalled = FALSE;
                RebaseLocked(now);
            }
            if (running && !m_Primed && PrimedNowLocked()) {
                m_Primed = TRUE;
            }
            // While priming nothing is consumed; paused or stopped, the
            // daemon may drain what is left.
            // The owner resets its processing history on the recovery reply.
            // Preserve this FIFO's first frames for the following exchange.
            if (m_Fifo != nullptr && !(running && !m_Primed) && !(flags & AUDIVANE_EP_WATCHDOG)) {
                const ULONG level = m_FifoFrames;
                frames = min(In->MaxFrames, level);
                if (keep) {
                    // No room in the reply: nothing is consumed.
                    frames = Dst != nullptr ? min(frames, DstBytes / m_BlockAlign) : 0;
                }
                PopLocked(frames, keep ? Dst : nullptr);
                shortPull = running && frames < In->MaxFrames && frames == level;
            }
            if (running && !(flags & AUDIVANE_EP_WATCHDOG)) {
                // Published position: consumed - in flight - kept now, at
                // Qpc. The pair is published together, and only when
                // neither goes back from the last pair reported (a read in
                // free-run or before the first EXCHANGE may have stamped a
                // later time); otherwise the last pair holds.
                ULONGLONG lag = In->InFlightFrames > 0 ? (ULONGLONG)In->InFlightFrames : 0;
                if (lag > m_ConsumedFrames) {
                    lag = m_ConsumedFrames;
                }
                if (keep) {
                    lag += frames;
                }
                const ULONGLONG position = m_ConsumedFrames > lag ? m_ConsumedFrames - lag : 0;
                if (position >= m_ReportedFrames && Qpc >= m_ReportedQpc) {
                    m_ReportedFrames = position;
                    m_ReportedQpc = Qpc;
                } else {
                    flags |= AUDIVANE_EP_HELD;
                }
            }
            (void)TopUpLocked(now);
            ArmPacedRefillLocked(now);
            // Report the FIFO state after top-up. The pull that exposes
            // the terminal packet starts draining without an underrun.
            if (shortPull && !m_EosDone) {
                InterlockedIncrement64(&ep->Underruns);
                flags |= AUDIVANE_EP_UNDERRUN;
            }
        }
    }

    Out->Generation = m_Generation;
    Out->Flags = flags | FlagsLocked();
    Out->StreamState = StreamStateOf(m_State);
    Out->BlockAlign = m_BlockAlign;
    Out->Frames = frames;
    Out->FifoFrames = m_FifoFrames;
    Out->TargetFrames = m_TargetFrames;
    Out->PositionFrames = m_ReportedFrames;
    Out->FramesConsumed = m_ConsumedFrames;
    const BOOLEAN notify = NotifyPendingLocked();
    KeReleaseSpinLock(&m_Lock, irql);

    if (notify) {
        NotifyCompleted();
    }
}
