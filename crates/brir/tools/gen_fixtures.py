#!/usr/bin/env python3
"""Generate the tiny synthetic SOFA files the loader's tests use.

They carry a few positions and short impulse responses with distinct,
recognisable samples; nothing here comes from any measurement. Run with
h5py installed (the worktree's target/venv, never system-wide):

    target/venv/bin/python crates/brir/tools/gen_fixtures.py

Outputs to crates/brir/tests/fixtures/.
"""

import os
import numpy as np
import h5py

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.path.normpath(os.path.join(HERE, "..", "tests", "fixtures"))
RATE = 48000


def attr_strings(f, **values):
    """Variable-length string attributes, as SOFA 2 writers store them."""
    for key, value in values.items():
        f.attrs.create(key, value, dtype=h5py.string_dtype())


def pattern(tag, ear, n):
    """A deterministic short IR: distinct per measurement and ear (the ear
    by sign and 5% in level), the two ears within a decibel (a set the
    balance check accepts)."""
    sign = 1.0 if ear == 0 else -1.0
    base = (tag + 1) * 0.02 * (1.0 if ear == 0 else 0.95)
    return np.array([sign * base * (0.5 + n * 0.01) for n in range(n)], dtype=np.float64)


def write_hrir():
    path = os.path.join(OUT, "simple_free_field_hrir.sofa")
    with h5py.File(path, "w") as f:
        attr_strings(
            f,
            Conventions="SOFA",
            Version="2.0",
            SOFAConventions="SimpleFreeFieldHRIR",
            SOFAConventionsVersion="2.0",
            DataType="FIR",
            RoomType="free field",
        )
        positions = np.array(
            [[-60.0, 0.0, 1.4], [-30.0, 0.0, 1.4], [0.0, 0.0, 1.4],
             [30.0, 0.0, 1.4], [60.0, 0.0, 1.4]],
            dtype=np.float64,
        )
        m = positions.shape[0]
        irs = np.zeros((m, 2, 16), dtype=np.float64)
        for i in range(m):
            for ear in range(2):
                irs[i, ear, :] = pattern(i, ear, 16)
        f.create_dataset("Data.IR", data=irs)
        f.create_dataset("Data.SamplingRate", data=np.array([RATE], dtype=np.float64))
        f["Data.SamplingRate"].attrs.create("Units", "hertz")
        f.create_dataset("Data.Delay", data=np.zeros((1, 2), dtype=np.float64))
        sp = f.create_dataset("SourcePosition", data=positions)
        sp.attrs.create("Type", "spherical")
        sp.attrs.create("Units", "degree, degree, metre")
        rp = f.create_dataset(
            "ReceiverPosition",
            data=np.array([[[0.0], [0.08], [0.0]], [[0.0], [-0.08], [0.0]]]),
        )
        rp.attrs.create("Type", "cartesian")
        rp.attrs.create("Units", "metre")
        # netCDF dimension scales, as SOFA files carry (unused by the loader
        # but part of the shape the real files have).
        for name, size in [("M", m), ("R", 2), ("N", 16)]:
            f.create_dataset(name, data=np.zeros(size, dtype=np.float32))
    return path


def write_multispeaker():
    path = os.path.join(OUT, "multi_speaker_brir.sofa")
    with h5py.File(path, "w") as f:
        attr_strings(
            f,
            Conventions="SOFA",
            Version="2.0",
            SOFAConventions="MultiSpeakerBRIR",
            SOFAConventionsVersion="2.0",
            DataType="FIRE",
            RoomType="reverberant",
        )
        m, r, e, n = 2, 2, 2, 8
        irs = np.zeros((m, r, e, n), dtype=np.float64)
        for mi in range(m):
            for ear in range(r):
                for ei in range(e):
                    irs[mi, ear, ei, :] = pattern(mi * 2 + ei, ear, n)
        f.create_dataset("Data.IR", data=irs)
        f.create_dataset("Data.SamplingRate", data=np.array([RATE], dtype=np.float64))
        f["Data.SamplingRate"].attrs.create("Units", "hertz")
        f.create_dataset("Data.Delay", data=np.zeros((1, 2, 2), dtype=np.float64))
        ep = f.create_dataset(
            "EmitterPosition",
            data=np.array(
                [[[1.4 * np.cos(np.deg2rad(30))], [1.4 * np.sin(np.deg2rad(30))], [0.0]],
                 [[1.4 * np.cos(np.deg2rad(-30))], [1.4 * np.sin(np.deg2rad(-30))], [0.0]]]
            ),
        )
        ep.attrs.create("Type", "cartesian")
        ep.attrs.create("Units", "metre")
        lv = f.create_dataset(
            "ListenerView",
            data=np.array([[0.0, 0.0, 0.0], [90.0, 0.0, 0.0]]),
        )
        lv.attrs.create("Type", "spherical")
        lv.attrs.create("Units", "degree, degree, metre")
        rp = f.create_dataset(
            "ReceiverPosition",
            data=np.array([[[0.0], [0.0875], [0.0]], [[0.0], [-0.0875], [0.0]]]),
        )
        rp.attrs.create("Type", "cartesian")
        rp.attrs.create("Units", "metre")
    return path


def write_srir():
    path = os.path.join(OUT, "single_room_srir.sofa")
    with h5py.File(path, "w") as f:
        attr_strings(
            f,
            Conventions="SOFA",
            Version="2.0",
            SOFAConventions="SingleRoomSRIR",
            SOFAConventionsVersion="2.0",
            DataType="FIR",
            RoomType="reverberant",
        )
        m, r, n = 3, 2, 8
        irs = np.zeros((m, r, n), dtype=np.float64)
        for mi in range(m):
            for ri in range(r):
                irs[mi, ri, :] = pattern(mi * 2 + ri, 0, n)
        f.create_dataset("Data.IR", data=irs)
        f.create_dataset("Data.SamplingRate", data=np.array([RATE], dtype=np.float64))
        f["Data.SamplingRate"].attrs.create("Units", "hertz")
        f.create_dataset("Data.Delay", data=np.zeros((1, r), dtype=np.float64))
        sp = f.create_dataset(
            "SourcePosition",
            data=np.array([[-40.0, 0.0, 1.0], [0.0, 0.0, 1.0], [40.0, 0.0, 1.0]]),
        )
        sp.attrs.create("Type", "spherical")
        sp.attrs.create("Units", "degree, degree, metre")
        rp = f.create_dataset(
            "ReceiverPosition",
            data=np.array([[[0.0], [0.08], [0.0]], [[0.0], [-0.08], [0.0]]]),
        )
        rp.attrs.create("Type", "cartesian")
        rp.attrs.create("Units", "metre")
    return path


def write_srir_many_receivers():
    """A SingleRoomSRIR with four receivers: the loader accepts exactly two."""
    path = os.path.join(OUT, "single_room_srir_4receivers.sofa")
    with h5py.File(path, "w") as f:
        attr_strings(
            f,
            Conventions="SOFA",
            Version="2.0",
            SOFAConventions="SingleRoomSRIR",
            SOFAConventionsVersion="2.0",
            DataType="FIR",
            RoomType="reverberant",
        )
        m, r, n = 3, 4, 8
        irs = np.zeros((m, r, n), dtype=np.float64)
        for mi in range(m):
            for ri in range(r):
                irs[mi, ri, :] = pattern(mi * 4 + ri, 0, n)
        f.create_dataset("Data.IR", data=irs)
        f.create_dataset("Data.SamplingRate", data=np.array([RATE], dtype=np.float64))
        f["Data.SamplingRate"].attrs.create("Units", "hertz")
        f.create_dataset("Data.Delay", data=np.zeros((1, r), dtype=np.float64))
        sp = f.create_dataset(
            "SourcePosition",
            data=np.array([[-45.0, 0.0, 1.0], [0.0, 0.0, 1.0], [45.0, 0.0, 1.0]]),
        )
        sp.attrs.create("Type", "spherical")
        sp.attrs.create("Units", "degree, degree, metre")
        rp = f.create_dataset(
            "ReceiverPosition",
            data=np.array(
                [[[0.0], [0.08], [0.0]], [[0.0], [-0.08], [0.0]],
                 [[0.0], [0.6], [0.0]], [[0.0], [-0.6], [0.0]]]
            ),
        )
        rp.attrs.create("Type", "cartesian")
        rp.attrs.create("Units", "metre")
    return path


def main():
    os.makedirs(OUT, exist_ok=True)
    for writer in (write_hrir, write_multispeaker, write_srir, write_srir_many_receivers):
        path = writer()
        print(path, os.path.getsize(path), "bytes")


if __name__ == "__main__":
    main()
