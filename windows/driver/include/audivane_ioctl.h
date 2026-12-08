/*
    Audivane DSP virtual audio driver: control device contract.

    Copyright (c) 2026 Triet. Licensed under the Microsoft Public License
    (MS-PL), see LICENSE in windows/driver/.

    Shared by the kernel driver and user-mode clients. The Rust mirror in
    windows/driver-probe/src/contract.rs must match this file exactly; both
    sides assert sizes and offsets. Bump AUDIVANE_CONTRACT_VERSION on any
    layout or meaning change.

    Every struct starts with { UINT32 Size; UINT32 Version; }. The driver
    rejects a request whose Size is smaller than its struct or larger than
    the input supplied (STATUS_INVALID_PARAMETER), or whose Version differs
    from AUDIVANE_CONTRACT_VERSION (STATUS_REVISION_MISMATCH).

    Client contract:
    - Open \\.\AudivaneDsp (one handle at a time: a second open gets
      ERROR_BUSY). ERROR_FILE_NOT_FOUND: the driver is not loaded or the
      device is disabled; retry later. ERROR_NO_SUCH_DEVICE: the open raced
      a disable or removal; retry.
    - ATTACH. ERROR_NOT_READY (STATUS_DEVICE_NOT_READY): the endpoints are
      not available yet; retry. ERROR_BUSY: this handle is already attached.
    - The driver sets the state event on every change, including a forced
      detach (Flags loses ATTACHED). A client that finds itself detached
      re-sends ATTACH.
    - When the device is disabled or removed, every request sent on the
      handle afterwards fails with ERROR_DEVICE_REMOVED
      (STATUS_DEVICE_REMOVED), checked before any other validation: close
      it and open \\.\AudivaneDsp again. A request already in progress at
      that moment can still fail its own validation or return a snapshot
      without ATTACHED. An open that races the removal can succeed on the
      old device; its first request then fails with ERROR_DEVICE_REMOVED.

    Clock. Each stream has a FIFO between the OS's packets and the daemon.
    The driver completes a packet (tells the OS it may refill it) once it
    has copied the packet into the FIFO, and only while the FIFO holds
    less than the target. Nothing completes within a packet of Run (the
    first packet completes once it has played, as on hardware). A packet
    is copied once the client wrote it (EvtAcxStreamSetRenderPacket;
    packet 0 counts as written at Prepare, and an end-of-stream packet
    holds only its valid frames). One nominal packet time after ACX
    publishes the previous completion (or after room opens in a primed
    FIFO, if later), a packet the client has not written completes
    anyway: copied as it is for a client that never reports its writes
    (timer-driven), as silence for one that does (counted in LatePackets;
    its later write is refused as late). After an end-of-stream packet
    nothing more completes until the client writes again.
    - DAEMON_PACED: at Run the FIFO fills to the target at the nominal
      rate (PRIMING; EXCHANGE consumes nothing and reports FifoFrames),
      then the driver sets the ready event and only EXCHANGE consumes.
      Priming also ends when the end-of-stream packet is in the FIFO
      (DRAINING), so a stream shorter than the target plays out. EXCHANGE
      reports PRIMING and DRAINING after topping up. A short pull that
      ends in DRAINING neither reports nor counts an underrun. The
      ready event only wakes the daemon: it keeps calling EXCHANGE while
      PRIMING (MaxFrames 0 is fine), because the watchdog applies then
      too, and a target longer than the watchdog fills only while it
      does. A running stream switched from free-run to paced waits for
      the first EXCHANGE to take the clock.
    - The paced position is the one EXCHANGE publishes, as a pair with its
      Qpc: an EXCHANGE publishes only when neither its position nor its
      Qpc goes back from the last pair reported (a position read in
      free-run, before the first EXCHANGE or while paused stamps the time
      of the read). Otherwise the last pair holds and the reply says HELD.
      Convert QPC nanoseconds to ticks with QueryPerformanceFrequency.
    - FREE_RUN, or no owner: a driver timer consumes and discards at the
      nominal rate; the position advances at the nominal rate, never past
      the frames completed. EXCHANGE consumes nothing.
    - Watchdog: a paced stream with no EXCHANGE for max(100 ms, 4 packets, 3 owner periods)
      switches to free-run at its current position. The next EXCHANGE for
      the current generation reports WATCHDOG without consuming audio or
      publishing position. A running stream in DAEMON_PACED mode takes the
      clock back and primes again to the target.
    - A paused or stopped stream completes nothing and its position holds;
      EXCHANGE still drains what is left in the FIFO. Prepare (Stop to
      Pause) empties the FIFO and restarts the position at 0. A stream's
      FIFO goes with the stream object.
    Generation names one FIFO lifetime: it changes when a stream is
    created, prepared (Stop to Pause) or deleted, and not on Pause or Run.
    EXCHANGE consumes from an endpoint only when its Generation matches
    at the FIFO operation, and refreshes the watchdog either way.
    MaxFrames is capped by the FIFO level and, for KEEP, by the room left
    in the output buffer: with no room the endpoint consumes nothing. The
    kept frames are bytes in the stream's format (see GET_STATE), each
    endpoint's at DataOffset, 16-byte aligned. The daemon re-reads
    GET_STATE when Sequence or a Generation changes, and forgets its
    cached clock state when it reopens the device.

    Layout: x64, natural alignment, little endian, no packing pragmas.
*/

#pragma once

#define AUDIVANE_CONTRACT_VERSION 4u
#define AUDIVANE_MAX_PERIOD_US 1000000u

// User-mode path of the control device: \\.\AudivaneDsp. The NT device
// name is this prefix plus a per-instance number; only the link is stable.
#define AUDIVANE_CONTROL_DEVICE_NAME   L"\\Device\\AudivaneDsp"
#define AUDIVANE_CONTROL_SYMLINK_NAME  L"\\DosDevices\\Global\\AudivaneDsp"
#define AUDIVANE_CONTROL_USER_PATH     L"\\\\.\\AudivaneDsp"

// Vendor device type (0x8000 and above are free for vendors).
#define AUDIVANE_DEVICE_TYPE 0x8A56u

// Every IOCTL requires read and write access, so the I/O manager checks the
// control device ACL (SDDL) on each call, not only at open.
#define AUDIVANE_IOCTL(function, method) \
    CTL_CODE(AUDIVANE_DEVICE_TYPE, (function), (method), FILE_READ_DATA | FILE_WRITE_DATA)

// In: AUDIVANE_ATTACH_IN. Out: AUDIVANE_ATTACH_OUT.
// Claims ownership for this handle and hands over the state event, and
// reports the jack present. Fails with STATUS_DEVICE_BUSY when this handle
// is already attached and STATUS_DEVICE_NOT_READY while the endpoints are
// unavailable (see the client contract above).
#define IOCTL_AUDIVANE_ATTACH     AUDIVANE_IOCTL(0x801, METHOD_BUFFERED)

// In: AUDIVANE_HEADER. Out: AUDIVANE_STATE. Works with or without ATTACH.
#define IOCTL_AUDIVANE_GET_STATE  AUDIVANE_IOCTL(0x802, METHOD_BUFFERED)

// In: AUDIVANE_SET_CLOCK_IN. No output. Owner only (STATUS_INVALID_DEVICE_STATE,
// ERROR_BAD_COMMAND, from any other handle). Sets each endpoint's clock mode
// and FIFO target, and declares the owner cadence. See "Clock" above.
// A detach resets both endpoints to free-run with the default target.
#define IOCTL_AUDIVANE_SET_CLOCK  AUDIVANE_IOCTL(0x803, METHOD_BUFFERED)

// In: AUDIVANE_EXCHANGE_IN. Out: AUDIVANE_EXCHANGE_OUT followed by the
// kept frames. Owner only. One call per DAC period serves both endpoints;
// it never waits. See "Clock" above.
#define IOCTL_AUDIVANE_EXCHANGE   AUDIVANE_IOCTL(0x804, METHOD_OUT_DIRECT)

#define AUDIVANE_MAX_ENDPOINTS 2u

// Endpoint indices.
#define AUDIVANE_ENDPOINT_DSP    0u
#define AUDIVANE_ENDPOINT_DIRECT 1u

// AUDIVANE_ENDPOINT_STATE.StreamState
#define AUDIVANE_STREAM_NONE  0u   // no stream object
#define AUDIVANE_STREAM_STOP  1u   // created, hardware not prepared
#define AUDIVANE_STREAM_PAUSE 2u   // prepared (ACX acquire/pause)
#define AUDIVANE_STREAM_RUN   3u

// AUDIVANE_CLOCK.Mode, AUDIVANE_ENDPOINT_STATE.ClockMode (the mode the
// owner asked for; AUDIVANE_EP_PACED says which clock runs now).
#define AUDIVANE_CLOCK_FREE_RUN     0u  // driver timer at the nominal rate, audio discarded
#define AUDIVANE_CLOCK_DAEMON_PACED 1u  // EXCHANGE consumes and paces the stream

// FIFO target (AUDIVANE_CLOCK.TargetUs): audio the FIFO holds ahead of the
// daemon's pulls, on top of one packet the driver adds. 0 selects the
// default. The daemon sets at least its largest pull per period
// (s_max x the DAC period) plus a margin.
#define AUDIVANE_DEFAULT_TARGET_US  20000u
#define AUDIVANE_MAX_TARGET_US     500000u

// AUDIVANE_EXCHANGE_ENDPOINT_IN.Flags
#define AUDIVANE_EXCHANGE_KEEP 0x1u  // copy the consumed frames out (else discard them)

// AUDIVANE_EXCHANGE_ENDPOINT_OUT.Flags, AUDIVANE_ENDPOINT_STATE.Flags
#define AUDIVANE_EP_STREAM    0x01u  // a stream object exists
#define AUDIVANE_EP_RUNNING   0x02u  // the stream is in Run
#define AUDIVANE_EP_PACED     0x04u  // EXCHANGE paces the stream now (not the driver timer)
#define AUDIVANE_EP_PRIMING   0x08u  // paced, filling to target: EXCHANGE consumes nothing yet
#define AUDIVANE_EP_STALE     0x10u  // EXCHANGE only: generation mismatch or detached, nothing consumed
#define AUDIVANE_EP_UNDERRUN  0x20u  // EXCHANGE only: fewer frames than asked while running and primed, before the tail
#define AUDIVANE_EP_WATCHDOG  0x40u  // EXCHANGE only: the watchdog interrupted this generation
#define AUDIVANE_EP_EOS       0x80u  // the client marked end of stream and has not written since
#define AUDIVANE_EP_DRAINING  0x100u // the end-of-stream packet is in the FIFO: the rest is the tail (no PRIMING, no UNDERRUN)
#define AUDIVANE_EP_HELD      0x200u // EXCHANGE only: this call's position or Qpc went back; the last pair holds

// AUDIVANE_FORMAT.SampleType
#define AUDIVANE_SAMPLE_UNKNOWN 0u
#define AUDIVANE_SAMPLE_PCM     1u
#define AUDIVANE_SAMPLE_FLOAT   3u

// AUDIVANE_STATE.Flags
#define AUDIVANE_STATE_ATTACHED 0x1u  // some handle is attached (the caller, given one open handle)
#define AUDIVANE_STATE_READY    0x2u  // endpoints available: ATTACH can succeed

typedef struct _AUDIVANE_HEADER {
    UINT32 Size;
    UINT32 Version;
} AUDIVANE_HEADER;

typedef struct _AUDIVANE_ATTACH_IN {
    UINT32 Size;
    UINT32 Version;
    // Auto-reset event the driver sets after every change to AUDIVANE_STATE
    // (stream create or delete, state, format, jack, volume, mute). Needs
    // EVENT_MODIFY_STATE. Required.
    UINT64 StateEvent;
    // Auto-reset event for "FIFO primed" (step 3). Optional: 0 for none.
    UINT64 ReadyEvent;
} AUDIVANE_ATTACH_IN;

typedef struct _AUDIVANE_ATTACH_OUT {
    UINT32 Size;
    UINT32 Version;
    UINT32 EndpointCount;
    UINT32 Reserved;
} AUDIVANE_ATTACH_OUT;

typedef struct _AUDIVANE_FORMAT {
    UINT32 SampleRate;
    UINT16 Channels;
    UINT16 SampleType;     // AUDIVANE_SAMPLE_*
    UINT16 ContainerBits;  // bits per sample slot (16, 24, 32)
    UINT16 ValidBits;
    UINT16 BlockAlign;     // bytes per frame
    UINT16 Reserved;
    UINT32 ChannelMask;
} AUDIVANE_FORMAT;

typedef struct _AUDIVANE_ENDPOINT_STATE {
    UINT32 Generation;       // the FIFO lifetime: bumps on stream create, Prepare and delete
    UINT32 StreamState;      // AUDIVANE_STREAM_*
    UINT32 ClockMode;        // AUDIVANE_CLOCK_*
    UINT32 JackPresent;      // logical jack, same snapshot as Sequence; Windows follows once ACX delivers the jack notification
    UINT32 OpenerPid;        // process that created the stream (audiodg.exe in shared mode)
    UINT32 PacketCount;      // RT packets the OS allocated
    UINT32 PacketSize;       // bytes per packet
    INT32  VolumeLevel;      // 1/65536 dB, channel 0
    UINT32 Mute;             // channel 0
    UINT32 LastRenderFlags;  // Flags from the last EvtAcxStreamSetRenderPacket
    AUDIVANE_FORMAT Format;  // valid while StreamState != NONE
    UINT32 NotifyFailures;     // failed ACX completion notifications, this stream (previously reserved and zero)
    UINT64 PacketsCompleted;   // AcxRtStreamNotifyPacketComplete calls, including failures
    UINT64 RenderPacketCalls;  // EvtAcxStreamSetRenderPacket calls, this stream
    UINT64 RenderPacketLate;   // ... with Packet <= the packet in progress
    UINT64 RenderPacketAhead;  // ... with Packet > the packet in progress + 1
    UINT64 EosCount;           // ... with the end-of-stream flag
    UINT64 TimerGlitches;      // free-run timer passes that ran a packet or more late
    UINT64 PositionFrames;     // presentation position: monotonic from Prepare to Release
    UINT32 Flags;              // AUDIVANE_EP_* (STREAM, RUNNING, PACED, PRIMING, EOS, DRAINING)
    UINT32 TargetFrames;       // FIFO target, endpoint frames (0 before packets are allocated)
    UINT32 FifoFrames;         // frames in the FIFO: readable by EXCHANGE
    UINT32 FifoCapacity;       // frames
    UINT64 FramesConsumed;     // frames taken from the FIFO since Prepare (EXCHANGE and free-run)
    UINT64 Exchanges;          // EXCHANGE calls that reached this stream
    UINT64 Underruns;          // ... that got fewer frames than asked while running and primed
    UINT64 LatePackets;        // packets completed as silence: the client reports writes and missed this one
    UINT64 WatchdogTrips;      // daemon-paced to free-run switches by the watchdog
} AUDIVANE_ENDPOINT_STATE;

typedef struct _AUDIVANE_STATE {
    UINT32 Size;
    UINT32 Version;
    UINT32 Sequence;       // bumps on every change that sets the state event
    UINT32 Flags;          // AUDIVANE_STATE_*
    UINT32 EndpointCount;  // endpoints in use (<= AUDIVANE_MAX_ENDPOINTS)
    UINT32 Reserved;
    AUDIVANE_ENDPOINT_STATE Endpoints[AUDIVANE_MAX_ENDPOINTS];
} AUDIVANE_STATE;

typedef struct _AUDIVANE_CLOCK {
    UINT32 Mode;      // AUDIVANE_CLOCK_*
    UINT32 TargetUs;  // 0: AUDIVANE_DEFAULT_TARGET_US; at most AUDIVANE_MAX_TARGET_US
} AUDIVANE_CLOCK;

typedef struct _AUDIVANE_SET_CLOCK_IN {
    UINT32 Size;
    UINT32 Version;
    // The negotiated or timer cadence, rounded up to microseconds.
    // 0 uses the base watchdog. Maximum 1 second.
    UINT32 PeriodUs;
    UINT32 Reserved;   // 0
    AUDIVANE_CLOCK Endpoints[AUDIVANE_MAX_ENDPOINTS];
} AUDIVANE_SET_CLOCK_IN;

typedef struct _AUDIVANE_EXCHANGE_ENDPOINT_IN {
    UINT32 Generation;     // the stream generation the daemon planned for
    UINT32 Flags;          // AUDIVANE_EXCHANGE_*
    UINT32 MaxFrames;      // frames to consume
    UINT32 Reserved;       // 0
    // Frames consumed by earlier exchanges and not heard yet (the daemon's
    // queue, chain and DAC delay). The published position is
    // FramesConsumed (after this call) - InFlightFrames - the frames this
    // call keeps.
    INT64  InFlightFrames;
} AUDIVANE_EXCHANGE_ENDPOINT_IN;

typedef struct _AUDIVANE_EXCHANGE_IN {
    UINT32 Size;
    UINT32 Version;
    // QueryPerformanceCounter value of the DAC reading this period follows,
    // the time the published position refers to. 0 (or a value in the
    // future or over a second old): the time of the call.
    UINT64 Qpc;
    AUDIVANE_EXCHANGE_ENDPOINT_IN Endpoints[AUDIVANE_MAX_ENDPOINTS];
} AUDIVANE_EXCHANGE_IN;

typedef struct _AUDIVANE_EXCHANGE_ENDPOINT_OUT {
    UINT32 Generation;     // the generation the stream had at the FIFO operation (0: deleted)
    UINT32 Flags;          // AUDIVANE_EP_*
    UINT32 StreamState;    // AUDIVANE_STREAM_*
    UINT32 BlockAlign;     // bytes per frame of the stream's format
    UINT32 Frames;         // frames consumed (and copied out when kept)
    UINT32 DataOffset;     // byte offset of the kept frames in the output buffer
    UINT32 FifoFrames;     // frames left in the FIFO
    UINT32 TargetFrames;   // FIFO target, frames
    UINT64 PositionFrames; // the presentation position after this call
    UINT64 FramesConsumed; // frames taken from the FIFO since Prepare
} AUDIVANE_EXCHANGE_ENDPOINT_OUT;

typedef struct _AUDIVANE_EXCHANGE_OUT {
    UINT32 Size;
    UINT32 Version;
    UINT32 Sequence;       // AUDIVANE_STATE.Sequence: a change means GET_STATE again
    UINT32 Reserved;
    AUDIVANE_EXCHANGE_ENDPOINT_OUT Endpoints[AUDIVANE_MAX_ENDPOINTS];
} AUDIVANE_EXCHANGE_OUT;

#ifdef __cplusplus
static_assert(sizeof(AUDIVANE_HEADER) == 8, "contract layout");
static_assert(sizeof(AUDIVANE_ATTACH_IN) == 24, "contract layout");
static_assert(sizeof(AUDIVANE_ATTACH_OUT) == 16, "contract layout");
static_assert(sizeof(AUDIVANE_FORMAT) == 20, "contract layout");
static_assert(sizeof(AUDIVANE_ENDPOINT_STATE) == 176, "contract layout");
static_assert(FIELD_OFFSET(AUDIVANE_ENDPOINT_STATE, Format) == 40, "contract layout");
static_assert(FIELD_OFFSET(AUDIVANE_ENDPOINT_STATE, PacketsCompleted) == 64, "contract layout");
static_assert(FIELD_OFFSET(AUDIVANE_ENDPOINT_STATE, PositionFrames) == 112, "contract layout");
static_assert(FIELD_OFFSET(AUDIVANE_ENDPOINT_STATE, FramesConsumed) == 136, "contract layout");
static_assert(FIELD_OFFSET(AUDIVANE_ENDPOINT_STATE, WatchdogTrips) == 168, "contract layout");
static_assert(FIELD_OFFSET(AUDIVANE_STATE, Endpoints) == 24, "contract layout");
static_assert(sizeof(AUDIVANE_STATE) == 24 + 2 * 176, "contract layout");
static_assert(sizeof(AUDIVANE_CLOCK) == 8, "contract layout");
static_assert(sizeof(AUDIVANE_SET_CLOCK_IN) == 32, "contract layout");
static_assert(sizeof(AUDIVANE_EXCHANGE_ENDPOINT_IN) == 24, "contract layout");
static_assert(sizeof(AUDIVANE_EXCHANGE_IN) == 64, "contract layout");
static_assert(FIELD_OFFSET(AUDIVANE_EXCHANGE_IN, Endpoints) == 16, "contract layout");
static_assert(sizeof(AUDIVANE_EXCHANGE_ENDPOINT_OUT) == 48, "contract layout");
static_assert(FIELD_OFFSET(AUDIVANE_EXCHANGE_ENDPOINT_OUT, PositionFrames) == 32, "contract layout");
static_assert(sizeof(AUDIVANE_EXCHANGE_OUT) == 112, "contract layout");
static_assert(FIELD_OFFSET(AUDIVANE_EXCHANGE_OUT, Endpoints) == 16, "contract layout");
#endif
