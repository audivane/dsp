/*
    Audivane DSP virtual audio driver: render stream engine.

    Copyright (c) Microsoft Corporation. All rights reserved.
    Copyright (c) 2026 Triet.

    Derived from the ACX samples' virtual streaming engine
    (Common/StreamEngine.h). Licensed under the Microsoft Public License
    (MS-PL), see LICENSE in windows/driver/.

    THIS CODE AND INFORMATION IS PROVIDED "AS IS" WITHOUT WARRANTY OF ANY
    KIND, EITHER EXPRESSED OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
    IMPLIED WARRANTIES OF MERCHANTABILITY AND/OR FITNESS FOR A PARTICULAR
    PURPOSE.
*/

#pragma once

#include "driver.h"

//
// One render stream on one endpoint: the OS's packets, a FIFO the
// completed packets are copied into, and the clock that empties it (the
// daemon's EXCHANGE, or a driver timer in free-run). The contract header
// describes the behaviour ("Clock").
//
// Locking. m_Lock protects every field below. Packet completion happens
// under m_Lock in one place (TopUpLocked); ACX is told about completions
// in order by NotifyCompleted, outside the lock. The stream never takes
// g_Av.Lock while holding m_Lock; the control device takes m_Lock while
// holding g_Av.Lock (SetClock, Snapshot).
//
// Lifetime. The control device reaches the stream under g_Av.Lock, or
// through the endpoint's StreamRef (EXCHANGE); the stream's cleanup
// callback unpublishes it and waits for StreamRef. Notifications run under
// m_NotifyRef and only in Run; Pause and ReleaseHardware wait for them, so
// ACX hears nothing after either returns. Packet and FIFO memory is
// published and withdrawn under m_Lock. m_Generation names one FIFO
// lifetime (Prepare to the next Prepare, or to unpublish); EXCHANGE checks
// it under m_Lock at the FIFO operation.
//
class AvStream
{
public:
    AvStream(_In_ ACXSTREAM Stream, _In_ ACXDATAFORMAT Format, _In_ ULONG Endpoint);
    ~AvStream();

    NTSTATUS AllocateRtPackets(_In_ ULONG PacketCount, _In_ ULONG PacketSize, _Out_ PACX_RTPACKET* Packets);
    VOID     FreeRtPackets(_In_ PACX_RTPACKET Packets, _In_ ULONG PacketCount);
    NTSTATUS PrepareHardware();
    NTSTATUS ReleaseHardware();
    NTSTATUS Run();
    NTSTATUS Pause();
    NTSTATUS GetPresentationPosition(_Out_ PULONGLONG PositionInBlocks, _Out_ PULONGLONG QpcPosition);
    NTSTATUS GetCurrentPacket(_Out_ PULONG CurrentPacket);
    NTSTATUS GetHwLatency(_Out_ ULONG* FifoSize, _Out_ ULONG* Delay);
    NTSTATUS SetRenderPacket(_In_ ULONG Packet, _In_ ULONG Flags, _In_ ULONG EosPacketLength);

    // Under g_Av.Lock: the owner's clock request (SET_CLOCK, detach).
    VOID SetClock(_In_ UINT32 Mode, _In_ UINT32 TargetUs, _In_ UINT32 PeriodUs);
    // Under g_Av.Lock: the endpoint's generation for this stream (0 once
    // unpublished: EXCHANGE then matches nothing).
    VOID SetGeneration(_In_ UINT32 Generation);
    // Under g_Av.Lock, from PrepareHardware: a fresh FIFO lifetime (empty
    // FIFO, packets and position from 0) under a new generation, in Pause.
    VOID Prepared(_In_ UINT32 Generation, _In_ WDFTIMER Timer);
    // Stream cleanup, PASSIVE_LEVEL: waits for notifications in flight.
    VOID WaitForNotifiers();
    // Under g_Av.Lock: the clock fields of GET_STATE.
    VOID Snapshot(_Inout_ AUDIVANE_ENDPOINT_STATE* State);

    // One endpoint's part of EXCHANGE, with the endpoint's StreamRef held.
    // OwnerEpoch: g_Av.OwnerEpoch when the request was validated.
    // Dst: where kept frames go (DstBytes of room; null or 0 bytes when the
    // reply has no room, so a KEEP request consumes nothing).
    VOID Exchange(_In_ LONG OwnerEpoch, _In_ const AUDIVANE_EXCHANGE_ENDPOINT_IN* In, _In_ ULONGLONG Qpc,
                  _Out_writes_bytes_opt_(DstBytes) PUCHAR Dst, _In_ ULONG DstBytes,
                  _Inout_ AUDIVANE_EXCHANGE_ENDPOINT_OUT* Out);

    ULONG Endpoint() const { return m_Endpoint; }

private:
    static EVT_WDF_TIMER s_EvtTimer;
    VOID TimerPass();

    ULONGLONG NowHns(_Out_opt_ PLARGE_INTEGER Qpc = nullptr) const;
    ULONGLONG FramesToHns(_In_ ULONGLONG Frames) const;
    ULONGLONG FramesToHnsCeil(_In_ ULONGLONG Frames) const;
    ULONGLONG HnsToFrames(_In_ ULONGLONG Hns) const;
    ULONGLONG PacketHns() const { return FramesToHns(m_FramesPerPacket); }

    // All under m_Lock.
    VOID      UpdateTargetLocked();
    VOID      RebaseLocked(_In_ ULONGLONG NowHns);
    BOOLEAN   ScheduleAllowsLocked(_In_ ULONG Packet, _In_ ULONGLONG NowHns) const;
    BOOLEAN   ReadableLocked(_In_ ULONGLONG NowHns, _Out_ ULONG* Frames, _Out_ BOOLEAN* Silent) const;
    BOOLEAN   PrimedNowLocked() const;
    ULONG     TopUpLocked(_In_ ULONGLONG NowHns);
    BOOLEAN   NotifyPendingLocked() const { return m_NotifiedPacket != (ULONG)m_CurrentPacket; }
    VOID      PopLocked(_In_ ULONG Frames, _Out_writes_bytes_opt_(Frames * m_BlockAlign) PUCHAR Dst);
    VOID      FreeRunPopLocked(_In_ ULONGLONG NowHns);
    ULONGLONG PositionLocked(_In_ ULONGLONG NowHns, _In_ ULONGLONG NowQpc, _Out_ PULONGLONG Qpc);
    ULONGLONG WatchdogHns() const;
    LONGLONG  NextTimerDelayLocked(_In_ ULONGLONG NowHns) const;
    UINT32    FlagsLocked() const;
    VOID      ArmTimerLocked(_In_ LONGLONG DelayHns);
    VOID      ArmPacedRefillLocked(_In_ ULONGLONG NowHns);

    // Tells ACX about completed packets, in order, outside m_Lock, while
    // in Run (Flush: also outside Run, for Pause).
    VOID NotifyCompleted(_In_ BOOLEAN Flush = FALSE);

    // Completion stamps kept for notification; also bounds the packets
    // completed but not yet notified.
    static const ULONG kStampRing = 32;

    KSPIN_LOCK      m_Lock;
    ACXSTREAM       m_Stream;
    ULONG           m_Endpoint;
    ULONG           m_SampleRate;
    ULONG           m_BlockAlign;
    LARGE_INTEGER   m_QpcFrequency;

    // Packets (AllocateRtPackets to FreeRtPackets).
    PVOID           m_Packets[AV_MAX_PACKET_COUNT];
    ULONG           m_PacketCount;
    ULONG           m_PacketSize;
    ULONG           m_FramesPerPacket;
    ULONG           m_FirstPacketOffset;

    // FIFO, allocated with the packets: frames [m_FifoRead, m_FifoRead +
    // m_FifoFrames) modulo m_FifoCapacity.
    PUCHAR          m_Fifo;
    ULONG           m_FifoCapacity;
    ULONG           m_FifoRead;
    ULONG           m_FifoFrames;

    WDFTIMER        m_Timer;
    ULONGLONG       m_TimerDueHns;
    ACX_STREAM_STATE m_State;

    // Clock request (SetClock) and state.
    UINT32          m_ClockMode;
    UINT32          m_TargetUs;
    UINT32          m_PeriodUs;
    ULONG           m_TargetFrames;
    BOOLEAN         m_Paced;          // Run: EXCHANGE is the clock
    BOOLEAN         m_Primed;         // paced: the FIFO reached the target
    BOOLEAN         m_ReadySignalled; // the ready event was set for this priming
    BOOLEAN         m_WatchdogFired;  // reported by the next valid EXCHANGE for this generation
    ULONGLONG       m_LastExchangeHns;
    // While the FIFO needs data, the current packet's fallback deadline.
    // A completion waits for a fresh write or this deadline after ACX delivery.
    ULONGLONG       m_RefillDueHns;
    BOOLEAN         m_WaitingForWrite;

    UINT32          m_Generation;

    // Packets, numbered from Prepare. m_CurrentPacket is the next packet to
    // complete; bit k of m_Committed: packet m_CurrentPacket + k has been
    // written by the client (packet 0 counts as written at Prepare).
    volatile LONG   m_CurrentPacket;
    ULONG           m_Committed;
    BOOLEAN         m_RenderPacketSeen;
    BOOLEAN         m_Eos;
    BOOLEAN         m_EosDone;        // the end-of-stream packet is in the FIFO
    ULONG           m_EosPacket;
    ULONG           m_EosFrames;
    ULONGLONG       m_LastCompleteHns;
    ULONGLONG       m_LastCompleteQpc;
    ULONGLONG       m_CompleteQpc[kStampRing];  // by packet % kStampRing
    // Nothing completes before this: a packet after the last Run.
    ULONGLONG       m_RunGuardHns;

    // Nominal-rate schedule (free-run and priming), from the last rebase:
    // packet m_SchedPacket + k may complete once k packets of time passed;
    // free-run consumes HnsToFrames(now - m_SchedHns) frames in all.
    ULONGLONG       m_SchedHns;
    ULONG           m_SchedPacket;
    ULONGLONG       m_FreeConsumed;

    // Frames since Prepare.
    ULONGLONG       m_CompletedFrames;
    ULONGLONG       m_ConsumedFrames;

    // Position: (m_ReportedFrames, m_ReportedQpc) is the last pair
    // reported, both monotonic and always published together: the paced
    // pair EXCHANGE published, or the position as of a read; free-run
    // interpolates from (m_FreePosFrames, m_FreePosHns).
    ULONGLONG       m_ReportedFrames;
    ULONGLONG       m_ReportedQpc;
    ULONGLONG       m_FreePosFrames;
    ULONGLONG       m_FreePosHns;

    // Ordered notification.
    ULONG           m_NotifiedPacket;
    BOOLEAN         m_NotifyInProgress;
    BOOLEAN         m_Notifying;
    EX_RUNDOWN_REF  m_NotifyRef;
};
