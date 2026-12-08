/*
    Audivane DSP virtual audio driver: render circuit.

    Copyright (c) Microsoft Corporation. All rights reserved.
    Copyright (c) 2026 Triet.

    Derived from the ACX samples' render circuit (Common/RenderCircuit.cpp,
    Common/CircuitHelper.cpp). Licensed under the Microsoft Public License
    (MS-PL), see LICENSE in windows/driver/.

    Changes from the sample: one render circuit per Audivane endpoint, the
    format list built from rates and sample types with float32 48 kHz as
    default, a detecting jack that follows the daemon, and state reported
    through the control device.

    THIS CODE AND INFORMATION IS PROVIDED "AS IS" WITHOUT WARRANTY OF ANY
    KIND, EITHER EXPRESSED OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
    IMPLIED WARRANTIES OF MERCHANTABILITY AND/OR FITNESS FOR A PARTICULAR
    PURPOSE.
*/

#include "stream.h"

namespace {

enum : ULONG {
    HostPin = 0,
    BridgePin = 1,
    PinCount = 2,
};

enum : ULONG {
    VolumeIndex = 0,
    MuteIndex = 1,
    ElementCount = 2,
};

// Stereo only in v1. 48 kHz first: float32 48 kHz is the default format.
const ULONG kRates[] = { 48000, 44100, 88200, 96000, 176400, 192000, 352800, 384000 };

struct SampleKind {
    bool   IsFloat;
    USHORT ContainerBits;
    USHORT ValidBits;
};

const SampleKind kKinds[] = {
    { true,  32, 32 },  // IEEE float32
    { false, 16, 16 },  // PCM16
    { false, 24, 24 },  // PCM24 packed
    { false, 32, 24 },  // PCM24 in 32
    { false, 32, 32 },  // PCM32
};

KSDATAFORMAT_WAVEFORMATEXTENSIBLE MakeFormat(_In_ ULONG Rate, _In_ const SampleKind& Kind)
{
    KSDATAFORMAT_WAVEFORMATEXTENSIBLE f;
    RtlZeroMemory(&f, sizeof(f));

    const GUID subtype = Kind.IsFloat ? KSDATAFORMAT_SUBTYPE_IEEE_FLOAT : KSDATAFORMAT_SUBTYPE_PCM;
    const USHORT channels = 2;
    const USHORT blockAlign = (USHORT)(channels * Kind.ContainerBits / 8);

    f.DataFormat.FormatSize = sizeof(KSDATAFORMAT_WAVEFORMATEXTENSIBLE);
    f.DataFormat.MajorFormat = KSDATAFORMAT_TYPE_AUDIO;
    f.DataFormat.SubFormat = subtype;
    f.DataFormat.Specifier = KSDATAFORMAT_SPECIFIER_WAVEFORMATEX;

    f.WaveFormatExt.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE;
    f.WaveFormatExt.Format.nChannels = channels;
    f.WaveFormatExt.Format.nSamplesPerSec = Rate;
    f.WaveFormatExt.Format.nBlockAlign = blockAlign;
    f.WaveFormatExt.Format.nAvgBytesPerSec = Rate * blockAlign;
    f.WaveFormatExt.Format.wBitsPerSample = Kind.ContainerBits;
    f.WaveFormatExt.Format.cbSize = sizeof(WAVEFORMATEXTENSIBLE) - sizeof(WAVEFORMATEX);
    f.WaveFormatExt.Samples.wValidBitsPerSample = Kind.ValidBits;
    f.WaveFormatExt.dwChannelMask = KSAUDIO_SPEAKER_STEREO;
    f.WaveFormatExt.SubFormat = subtype;
    return f;
}

NTSTATUS AddFormats(_In_ WDFDEVICE Device, _In_ ACXCIRCUIT Circuit, _In_ ACXPIN HostPin)
{
    ACXDATAFORMATLIST list = AcxPinGetRawDataFormatList(HostPin);
    if (list == nullptr) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    ACXDATAFORMAT defaultFormat = nullptr;
    for (ULONG r = 0; r < ARRAYSIZE(kRates); ++r) {
        for (ULONG k = 0; k < ARRAYSIZE(kKinds); ++k) {
            KSDATAFORMAT_WAVEFORMATEXTENSIBLE wfx = MakeFormat(kRates[r], kKinds[k]);

            ACX_DATAFORMAT_CONFIG cfg;
            ACX_DATAFORMAT_CONFIG_INIT_KS(&cfg, &wfx);
            WDF_OBJECT_ATTRIBUTES attributes;
            WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
            attributes.ParentObject = Circuit;

            ACXDATAFORMAT format = nullptr;
            AV_RETURN_IF_FAILED(AcxDataFormatCreate(Device, &attributes, &cfg, &format));
            AV_RETURN_IF_FAILED(AcxDataFormatListAddDataFormat(list, format));
            if (r == 0 && k == 0) {
                defaultFormat = format;
            }
        }
    }
    AV_RETURN_IF_FAILED(AcxDataFormatListAssignDefaultDataFormat(list, defaultFormat));
    return STATUS_SUCCESS;
}

//
// Volume and mute: the driver only stores the values (Windows applies no
// software volume on an endpoint with a hardware volume node; the daemon
// reads the level through IAudioEndpointVolume).
//
NTSTATUS NTAPI EvtVolumeAssign(_In_ ACXVOLUME Volume, _In_ ULONG Channel, _In_ LONG Level,
                               _In_ ACX_VOLUME_CURVE_TYPE CurveType, _In_ ULONGLONG CurveDuration)
{
    UNREFERENCED_PARAMETER(CurveType);
    UNREFERENCED_PARAMETER(CurveDuration);

    AV_ELEMENT_CONTEXT* ctx = AvGetElementContext(Volume);
    if (Channel == AV_ALL_CHANNELS) {
        for (ULONG i = 0; i < AV_MAX_CHANNELS; ++i) {
            ctx->Level[i] = Level;
        }
    } else if (Channel < AV_MAX_CHANNELS) {
        ctx->Level[Channel] = Level;
    } else {
        return STATUS_INVALID_PARAMETER;
    }
    AvEndpointVolume(ctx->Endpoint, ctx->Level[0]);
    return STATUS_SUCCESS;
}

NTSTATUS NTAPI EvtVolumeRetrieve(_In_ ACXVOLUME Volume, _In_ ULONG Channel, _Out_ LONG* Level)
{
    AV_ELEMENT_CONTEXT* ctx = AvGetElementContext(Volume);
    if (Channel == AV_ALL_CHANNELS) {
        *Level = ctx->Level[0];
    } else if (Channel < AV_MAX_CHANNELS) {
        *Level = ctx->Level[Channel];
    } else {
        *Level = 0;
        return STATUS_INVALID_PARAMETER;
    }
    return STATUS_SUCCESS;
}

NTSTATUS NTAPI EvtMuteAssign(_In_ ACXMUTE Mute, _In_ ULONG Channel, _In_ ULONG State)
{
    AV_ELEMENT_CONTEXT* ctx = AvGetElementContext(Mute);
    if (Channel == AV_ALL_CHANNELS) {
        for (ULONG i = 0; i < AV_MAX_CHANNELS; ++i) {
            ctx->Level[i] = (LONG)State;
        }
    } else if (Channel < AV_MAX_CHANNELS) {
        ctx->Level[Channel] = (LONG)State;
    } else {
        return STATUS_INVALID_PARAMETER;
    }
    AvEndpointMute(ctx->Endpoint, (UINT32)ctx->Level[0]);
    return STATUS_SUCCESS;
}

NTSTATUS NTAPI EvtMuteRetrieve(_In_ ACXMUTE Mute, _In_ ULONG Channel, _Out_ ULONG* State)
{
    AV_ELEMENT_CONTEXT* ctx = AvGetElementContext(Mute);
    if (Channel == AV_ALL_CHANNELS) {
        *State = (ULONG)ctx->Level[0];
    } else if (Channel < AV_MAX_CHANNELS) {
        *State = (ULONG)ctx->Level[Channel];
    } else {
        *State = 0;
        return STATUS_INVALID_PARAMETER;
    }
    return STATUS_SUCCESS;
}

NTSTATUS NTAPI EvtPinSetDataFormat(_In_ ACXPIN Pin, _In_ ACXDATAFORMAT DataFormat)
{
    UNREFERENCED_PARAMETER(Pin);
    UNREFERENCED_PARAMETER(DataFormat);
    // The device format follows the stream; nothing to program.
    return STATUS_NOT_SUPPORTED;
}

//
// Stream callbacks: forward to the stream engine.
//
AvStream* StreamOf(_In_ ACXSTREAM Stream)
{
    return AvGetStreamContext(Stream)->Stream;
}

NTSTATUS NTAPI EvtStreamPrepareHardware(_In_ ACXSTREAM Stream) { return StreamOf(Stream)->PrepareHardware(); }
NTSTATUS NTAPI EvtStreamReleaseHardware(_In_ ACXSTREAM Stream) { return StreamOf(Stream)->ReleaseHardware(); }
NTSTATUS NTAPI EvtStreamRun(_In_ ACXSTREAM Stream) { return StreamOf(Stream)->Run(); }
NTSTATUS NTAPI EvtStreamPause(_In_ ACXSTREAM Stream) { return StreamOf(Stream)->Pause(); }

NTSTATUS NTAPI EvtStreamGetHwLatency(_In_ ACXSTREAM Stream, _Out_ ULONG* FifoSize, _Out_ ULONG* Delay)
{
    return StreamOf(Stream)->GetHwLatency(FifoSize, Delay);
}

NTSTATUS NTAPI EvtStreamAllocateRtPackets(_In_ ACXSTREAM Stream, _In_ ULONG PacketCount,
                                          _In_ ULONG PacketSize, _Out_ PACX_RTPACKET* Packets)
{
    return StreamOf(Stream)->AllocateRtPackets(PacketCount, PacketSize, Packets);
}

VOID NTAPI EvtStreamFreeRtPackets(_In_ ACXSTREAM Stream, _In_ PACX_RTPACKET Packets, _In_ ULONG PacketCount)
{
    StreamOf(Stream)->FreeRtPackets(Packets, PacketCount);
}

NTSTATUS NTAPI EvtStreamSetRenderPacket(_In_ ACXSTREAM Stream, _In_ ULONG Packet, _In_ ULONG Flags,
                                        _In_ ULONG EosPacketLength)
{
    return StreamOf(Stream)->SetRenderPacket(Packet, Flags, EosPacketLength);
}

NTSTATUS NTAPI EvtStreamGetCurrentPacket(_In_ ACXSTREAM Stream, _Out_ PULONG CurrentPacket)
{
    return StreamOf(Stream)->GetCurrentPacket(CurrentPacket);
}

NTSTATUS NTAPI EvtStreamGetPresentationPosition(_In_ ACXSTREAM Stream, _Out_ PULONGLONG PositionInBlocks,
                                                _Out_ PULONGLONG QpcPosition)
{
    return StreamOf(Stream)->GetPresentationPosition(PositionInBlocks, QpcPosition);
}

// Stream cleanup (the client closed its handle, after Pause and
// ReleaseHardware): unpublish the engine and wait for EXCHANGE and for
// notifiers. ACX documents cleanup, not destroy, for stream teardown.
VOID EvtStreamCleanup(_In_ WDFOBJECT Object)
{
    AV_STREAM_CONTEXT* ctx = AvGetStreamContext((ACXSTREAM)Object);
    AvStream* stream = ctx->Stream;
    if (stream == nullptr) {
        return;
    }
    if (!AvEndpointStreamDeleted(stream->Endpoint(), stream)) {
        // Above PASSIVE_LEVEL: an EXCHANGE may still hold the engine, so
        // leak it rather than free it under a holder.
        ctx->Leak = TRUE;
        return;
    }
    stream->WaitForNotifiers();
}

// Destroy: only the nonblocking free.
VOID EvtStreamDestroy(_In_ WDFOBJECT Object)
{
    AV_STREAM_CONTEXT* ctx = AvGetStreamContext((ACXSTREAM)Object);
    AvStream* stream = ctx->Stream;
    ctx->Stream = nullptr;
    if (!ctx->Leak) {
        delete stream;
    }
}

NTSTATUS NTAPI EvtCircuitCreateStream(_In_ WDFDEVICE Device, _In_ ACXCIRCUIT Circuit, _In_ ACXPIN Pin,
                                      _In_ PACXSTREAM_INIT StreamInit, _In_ ACXDATAFORMAT StreamFormat,
                                      _In_ const GUID* SignalProcessingMode, _In_ ACXOBJECTBAG VarArguments)
{
    UNREFERENCED_PARAMETER(Pin);
    UNREFERENCED_PARAMETER(SignalProcessingMode);
    UNREFERENCED_PARAMETER(VarArguments);

    const ULONG endpoint = AvGetCircuitContext(Circuit)->Endpoint;

    // Stream creation runs in the opener's thread: shared mode is
    // audiodg.exe, exclusive mode is the player itself.
    const UINT32 openerPid = (UINT32)(ULONG_PTR)PsGetCurrentProcessId();

    ACX_STREAM_CALLBACKS streamCallbacks;
    ACX_STREAM_CALLBACKS_INIT(&streamCallbacks);
    streamCallbacks.EvtAcxStreamPrepareHardware = EvtStreamPrepareHardware;
    streamCallbacks.EvtAcxStreamReleaseHardware = EvtStreamReleaseHardware;
    streamCallbacks.EvtAcxStreamRun = EvtStreamRun;
    streamCallbacks.EvtAcxStreamPause = EvtStreamPause;
    AV_RETURN_IF_FAILED(AcxStreamInitAssignAcxStreamCallbacks(StreamInit, &streamCallbacks));

    ACX_RT_STREAM_CALLBACKS rtCallbacks;
    ACX_RT_STREAM_CALLBACKS_INIT(&rtCallbacks);
    rtCallbacks.EvtAcxStreamGetHwLatency = EvtStreamGetHwLatency;
    rtCallbacks.EvtAcxStreamAllocateRtPackets = EvtStreamAllocateRtPackets;
    rtCallbacks.EvtAcxStreamFreeRtPackets = EvtStreamFreeRtPackets;
    rtCallbacks.EvtAcxStreamSetRenderPacket = EvtStreamSetRenderPacket;
    rtCallbacks.EvtAcxStreamGetCurrentPacket = EvtStreamGetCurrentPacket;
    rtCallbacks.EvtAcxStreamGetPresentationPosition = EvtStreamGetPresentationPosition;
    AV_RETURN_IF_FAILED(AcxStreamInitAssignAcxRtStreamCallbacks(StreamInit, &rtCallbacks));

    // Event-driven (pull) clients get a notification per completed packet.
    AcxStreamInitSetAcxRtStreamSupportsNotifications(StreamInit);

    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, AV_STREAM_CONTEXT);
    attributes.EvtCleanupCallback = EvtStreamCleanup;
    attributes.EvtDestroyCallback = EvtStreamDestroy;

    ACXSTREAM stream = nullptr;
    AV_RETURN_IF_FAILED(AcxRtStreamCreate(Device, Circuit, &attributes, &StreamInit, &stream));

    AvStream* engine = new (POOL_FLAG_NON_PAGED, AV_POOL_TAG) AvStream(stream, StreamFormat, endpoint);
    if (engine == nullptr) {
        // ACX deletes the stream when this callback fails; cleanup and
        // destroy find no engine attached.
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    AvGetStreamContext(stream)->Stream = engine;

    AvEndpointStreamCreated(endpoint, engine, StreamFormat, openerPid);
    return STATUS_SUCCESS;
}

NTSTATUS PopulateRenderCircuit(_In_ WDFDEVICE Device, _In_ ACXCIRCUIT circuit,
                               _In_ ULONG Endpoint, _Out_ ACXJACK* Jack)
{
    AV_CIRCUIT_CONTEXT* circuitCtx = AvGetCircuitContext(circuit);
    circuitCtx->Endpoint = Endpoint;

    //
    // Volume and mute elements.
    //
    {
        ACXELEMENT elements[ElementCount] = {};
        WDF_OBJECT_ATTRIBUTES attributes;

        ACX_VOLUME_CALLBACKS volumeCallbacks;
        ACX_VOLUME_CALLBACKS_INIT(&volumeCallbacks);
        volumeCallbacks.EvtAcxRampedVolumeAssignLevel = EvtVolumeAssign;
        volumeCallbacks.EvtAcxVolumeRetrieveLevel = EvtVolumeRetrieve;

        ACX_VOLUME_CONFIG volumeCfg;
        ACX_VOLUME_CONFIG_INIT(&volumeCfg);
        volumeCfg.ChannelsCount = AV_MAX_CHANNELS;
        volumeCfg.Minimum = AV_VOLUME_MIN;
        volumeCfg.Maximum = AV_VOLUME_MAX;
        volumeCfg.SteppingDelta = AV_VOLUME_STEP;
        volumeCfg.Name = &KSAUDFNAME_VOLUME_CONTROL;
        volumeCfg.Callbacks = &volumeCallbacks;

        WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, AV_ELEMENT_CONTEXT);
        attributes.ParentObject = circuit;
        AV_RETURN_IF_FAILED(AcxVolumeCreate(circuit, &attributes, &volumeCfg, (ACXVOLUME*)&elements[VolumeIndex]));
        AvGetElementContext(elements[VolumeIndex])->Endpoint = Endpoint;

        ACX_MUTE_CALLBACKS muteCallbacks;
        ACX_MUTE_CALLBACKS_INIT(&muteCallbacks);
        muteCallbacks.EvtAcxMuteAssignState = EvtMuteAssign;
        muteCallbacks.EvtAcxMuteRetrieveState = EvtMuteRetrieve;

        ACX_MUTE_CONFIG muteCfg;
        ACX_MUTE_CONFIG_INIT(&muteCfg);
        muteCfg.ChannelsCount = AV_MAX_CHANNELS;
        muteCfg.Name = &KSAUDFNAME_WAVE_MUTE;
        muteCfg.Callbacks = &muteCallbacks;

        WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, AV_ELEMENT_CONTEXT);
        attributes.ParentObject = circuit;
        AV_RETURN_IF_FAILED(AcxMuteCreate(circuit, &attributes, &muteCfg, (ACXMUTE*)&elements[MuteIndex]));
        AvGetElementContext(elements[MuteIndex])->Endpoint = Endpoint;

        circuitCtx->VolumeElement = (ACXVOLUME)elements[VolumeIndex];
        circuitCtx->MuteElement = (ACXMUTE)elements[MuteIndex];
        AV_RETURN_IF_FAILED(AcxCircuitAddElements(circuit, elements, ARRAYSIZE(elements)));
    }

    //
    // Pins: host (streaming sink) and bridge (the "speaker").
    //
    ACXPIN pins[PinCount] = {};
    {
        WDF_OBJECT_ATTRIBUTES attributes;
        ACX_PIN_CALLBACKS pinCallbacks;
        ACX_PIN_CALLBACKS_INIT(&pinCallbacks);
        pinCallbacks.EvtAcxPinSetDataFormat = EvtPinSetDataFormat;

        ACX_PIN_CONFIG pinCfg;
        ACX_PIN_CONFIG_INIT(&pinCfg);
        pinCfg.Type = AcxPinTypeSink;
        pinCfg.Communication = AcxPinCommunicationSink;
        pinCfg.Category = &KSCATEGORY_AUDIO;
        pinCfg.PinCallbacks = &pinCallbacks;
        pinCfg.MaxStreams = 1;  // audiodg in shared mode, or one exclusive client

        WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
        attributes.ParentObject = circuit;
        AV_RETURN_IF_FAILED(AcxPinCreate(circuit, &attributes, &pinCfg, &pins[HostPin]));

        ACX_PIN_CONFIG_INIT(&pinCfg);
        pinCfg.Type = AcxPinTypeSource;
        pinCfg.Communication = AcxPinCommunicationNone;
        pinCfg.Category = &KSNODETYPE_SPEAKER;

        WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
        attributes.ParentObject = circuit;
        AV_RETURN_IF_FAILED(AcxPinCreate(circuit, &attributes, &pinCfg, &pins[BridgePin]));
    }

    //
    // Jack with presence detection: plugged in while the daemon is attached
    // and for a grace period after it detaches.
    //
    ACXJACK jack = nullptr;
    {
        ACX_JACK_CALLBACKS jackCallbacks;
        ACX_JACK_CALLBACKS_INIT(&jackCallbacks);
        jackCallbacks.EvtAcxJackRetrievePresenceState = AvEvtJackRetrievePresence;

        ACX_JACK_CONFIG jackCfg;
        ACX_JACK_CONFIG_INIT(&jackCfg);
        jackCfg.Flags = AcxJackConfigJackDetection;
        jackCfg.Callbacks = &jackCallbacks;
        jackCfg.Description.ChannelMapping = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT;
        jackCfg.Description.Color = 0;
        jackCfg.Description.ConnectionType = AcxConnTypeOtherDigital;
        jackCfg.Description.GeoLocation = AcxGeoLocNotApplicable;
        jackCfg.Description.GenLocation = AcxGenLocOther;
        jackCfg.Description.PortConnection = AcxPortConnJack;

        WDF_OBJECT_ATTRIBUTES attributes;
        WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, AV_JACK_CONTEXT);
        attributes.ParentObject = pins[BridgePin];

        AV_RETURN_IF_FAILED(AcxJackCreate(pins[BridgePin], &attributes, &jackCfg, &jack));
        AvGetJackContext(jack)->Endpoint = Endpoint;
        AV_RETURN_IF_FAILED(AcxPinAddJacks(pins[BridgePin], &jack, 1));
    }

    AV_RETURN_IF_FAILED(AddFormats(Device, circuit, pins[HostPin]));
    AV_RETURN_IF_FAILED(AcxCircuitAddPins(circuit, pins, PinCount));

    *Jack = jack;
    return STATUS_SUCCESS;
}

} // namespace

NTSTATUS AvCreateRenderCircuit(
    _In_ WDFDEVICE Device,
    _In_ ULONG Endpoint,
    _In_ const GUID* ComponentGuid,
    _In_ const UNICODE_STRING* CircuitName,
    _Out_ ACXCIRCUIT* Circuit,
    _Out_ ACXJACK* Jack)
{
    *Circuit = nullptr;
    *Jack = nullptr;
    if (Endpoint >= AV_ENDPOINT_COUNT) {
        return STATUS_INVALID_PARAMETER;
    }

    //
    // Circuit.
    //
    ACXCIRCUIT circuit = nullptr;
    {
        PACXCIRCUIT_INIT init = AcxCircuitInitAllocate(Device);
        if (init == nullptr) {
            return STATUS_INSUFFICIENT_RESOURCES;
        }

        AcxCircuitInitSetComponentId(init, ComponentGuid);
        NTSTATUS status = AcxCircuitInitAssignName(init, CircuitName);
        if (NT_SUCCESS(status)) {
            AcxCircuitInitSetCircuitType(init, AcxCircuitTypeRender);
            status = AcxCircuitInitAssignAcxCreateStreamCallback(init, EvtCircuitCreateStream);
        }
        if (NT_SUCCESS(status)) {
            WDF_OBJECT_ATTRIBUTES attributes;
            WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, AV_CIRCUIT_CONTEXT);
            status = AcxCircuitCreate(Device, &attributes, &init, &circuit);
        }
        if (!NT_SUCCESS(status)) {
            // AcxCircuitCreate frees init on success only.
            if (init != nullptr) {
                AcxCircuitInitFree(init);
            }
            AV_LOG_ERROR("circuit create failed: 0x%08X", status);
            return status;
        }
    }

    NTSTATUS status = PopulateRenderCircuit(Device, circuit, Endpoint, Jack);
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(circuit);
        return status;
    }

    *Circuit = circuit;
    return STATUS_SUCCESS;
}
