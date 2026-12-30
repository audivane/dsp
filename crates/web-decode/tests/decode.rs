use std::io::Cursor;

use audivane_web_decode::{AudioInfo, DecodeError, Decoder, Format, open};

const RATE: u32 = 48_000;
const FRAMES: usize = 4800;
const CHANNELS: u16 = 2;

const FLAC16: &[u8] = include_bytes!("fixtures/lossless16.flac");
const FLAC24: &[u8] = include_bytes!("fixtures/lossless24.flac");
const ALAC16: &[u8] = include_bytes!("fixtures/lossless16.m4a");
const ALAC24: &[u8] = include_bytes!("fixtures/lossless24.m4a");
const MP3: &[u8] = include_bytes!("fixtures/gapless.mp3");
const AAC: &[u8] = include_bytes!("fixtures/gapless.m4a");
const VORBIS: &[u8] = include_bytes!("fixtures/gapless.ogg");

fn xorshift_sequence(mut state: u32, count: usize) -> Vec<u32> {
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        out.push(state);
    }
    out
}

/// Same deterministic PCM the checked-in fixtures were encoded from.
fn pcm16(seed: u32, frames: usize, channels: usize) -> Vec<i16> {
    xorshift_sequence(seed, frames * channels)
        .into_iter()
        .map(|value| (value >> 16) as u16 as i16)
        .collect()
}

fn pcm24(seed: u32, frames: usize, channels: usize) -> Vec<i32> {
    xorshift_sequence(seed, frames * channels)
        .into_iter()
        .map(|value| {
            let mut sample = (value >> 8) as i32;
            if sample & 0x80_0000 != 0 {
                sample -= 0x100_0000;
            }
            sample
        })
        .collect()
}

fn pcm16_fixture() -> Vec<i16> {
    pcm16(0x1234_5678, FRAMES, CHANNELS as usize)
}

fn pcm24_fixture() -> Vec<i32> {
    pcm24(0x9e37_79b9, FRAMES, CHANNELS as usize)
}

fn expected16(samples: &[i16]) -> Vec<f32> {
    samples
        .iter()
        .map(|&sample| sample as f32 / 32_768.0)
        .collect()
}

fn expected24(samples: &[i32]) -> Vec<f32> {
    samples
        .iter()
        .map(|&sample| sample as f32 / 8_388_608.0)
        .collect()
}

fn pack_i16_le(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

fn pack_i16_be(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        out.extend_from_slice(&sample.to_be_bytes());
    }
    out
}

fn pack_i24_le(samples: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 3);
    for &sample in samples {
        let bytes = sample.to_le_bytes();
        out.extend_from_slice(&bytes[0..3]);
    }
    out
}

fn pack_i24_be(samples: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 3);
    for &sample in samples {
        let bytes = sample.to_be_bytes();
        out.extend_from_slice(&bytes[1..4]);
    }
    out
}

fn push_chunk(out: &mut Vec<u8>, id: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(id);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    if body.len() % 2 == 1 {
        out.push(0);
    }
}

fn wav(bits: u16, channels: u16, frames: u32, pcm: &[u8]) -> Vec<u8> {
    let bytes_per_sample = u32::from(bits / 8);
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&1u16.to_le_bytes()); // PCM
    fmt.extend_from_slice(&channels.to_le_bytes());
    fmt.extend_from_slice(&RATE.to_le_bytes());
    fmt.extend_from_slice(&(RATE * u32::from(channels) * bytes_per_sample).to_le_bytes());
    fmt.extend_from_slice(&(channels * bytes_per_sample as u16).to_le_bytes());
    fmt.extend_from_slice(&bits.to_le_bytes());

    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");
    push_chunk(&mut body, b"fmt ", &fmt);
    // push_chunk writes little-endian sizes, which is also right for RIFF.
    push_chunk(&mut body, b"data", pcm);
    let _ = frames;

    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn push_be_chunk(out: &mut Vec<u8>, id: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(id);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(body);
    if body.len() % 2 == 1 {
        out.push(0);
    }
}

fn aiff(bits: u16, channels: u16, frames: u32, pcm: &[u8]) -> Vec<u8> {
    let mut comm = Vec::new();
    comm.extend_from_slice(&channels.to_be_bytes());
    comm.extend_from_slice(&frames.to_be_bytes());
    comm.extend_from_slice(&bits.to_be_bytes());
    // 80-bit extended 48000.0 Hz.
    comm.extend_from_slice(&[0x40, 0x0e, 0xbb, 0x80, 0, 0, 0, 0, 0, 0]);

    let mut ssnd = Vec::new();
    ssnd.extend_from_slice(&0u32.to_be_bytes());
    ssnd.extend_from_slice(&0u32.to_be_bytes());
    ssnd.extend_from_slice(pcm);

    let mut body = Vec::new();
    body.extend_from_slice(b"AIFF");
    push_be_chunk(&mut body, b"COMM", &comm);
    push_be_chunk(&mut body, b"SSND", &ssnd);

    let mut out = Vec::new();
    out.extend_from_slice(b"FORM");
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

fn decode_all(data: &[u8], hint: Option<&str>, block_frames: usize) -> (AudioInfo, Vec<f32>) {
    let mut decoder = open(Cursor::new(data.to_vec()), hint).expect("open should succeed");
    let info = decoder.info().clone();
    let channels = info.channels as usize;
    assert!(block_frames > 0);
    let mut block = vec![0.0f32; block_frames * channels];
    let mut all = Vec::new();
    let mut frames = 0u64;
    loop {
        let count = decoder.decode(&mut block).expect("decode should succeed");
        if count == 0 {
            break;
        }
        all.extend_from_slice(&block[..count * channels]);
        frames += count as u64;
    }
    assert_eq!(Some(frames), info.frame_count);
    assert_eq!(frames, decoder.position());
    (info, all)
}

fn decode_from(decoder: &mut Decoder, blocks: &[usize]) -> Vec<f32> {
    let channels = decoder.channels() as usize;
    let mut out = Vec::new();
    let mut index = 0usize;
    let mut block = vec![0.0f32; blocks[0] * channels];
    loop {
        let want = blocks[index.min(blocks.len() - 1)];
        block.resize(want * channels, 0.0);
        let count = decoder.decode(&mut block).expect("decode should succeed");
        if count == 0 {
            break;
        }
        out.extend_from_slice(&block[..count * channels]);
        index += 1;
    }
    out
}

#[test]
fn gapless_lengths_and_trimming() {
    for (name, data, format) in [
        ("mp3", MP3, Format::Mp3),
        ("aac", AAC, Format::Aac),
        ("vorbis", VORBIS, Format::Vorbis),
    ] {
        for block_frames in [1usize, 13, 1024] {
            let (info, decoded) = decode_all(data, None, block_frames);
            assert_eq!(info.format, format, "{name}");
            assert_eq!(info.frame_count, Some(FRAMES as u64), "{name}");
            assert_eq!(decoded.len(), FRAMES * CHANNELS as usize, "{name}");
            assert!(
                (info.duration_seconds.expect("declared duration") - 0.1).abs() < 1e-12,
                "{name}"
            );
            assert!(decoded.iter().any(|&sample| sample != 0.0), "{name}");
        }
    }
}

#[test]
fn lossless_seek_is_sample_accurate() {
    let samples16 = pcm16_fixture();
    let samples24 = pcm24_fixture();
    let wav16 = wav(16, CHANNELS, FRAMES as u32, &pack_i16_le(&samples16));
    let wav24 = wav(24, CHANNELS, FRAMES as u32, &pack_i24_le(&samples24));
    let aiff16 = aiff(16, CHANNELS, FRAMES as u32, &pack_i16_be(&samples16));
    let aiff24 = aiff(24, CHANNELS, FRAMES as u32, &pack_i24_be(&samples24));

    let cases: [(&[u8], Option<&str>, Vec<f32>); 8] = [
        (&wav16, Some("wav"), expected16(&samples16)),
        (&wav24, Some("wav"), expected24(&samples24)),
        (&aiff16, Some("aiff"), expected16(&samples16)),
        (&aiff24, Some("aiff"), expected24(&samples24)),
        (FLAC16, Some("flac"), expected16(&samples16)),
        (FLAC24, Some("flac"), expected24(&samples24)),
        (ALAC16, Some("m4a"), expected16(&samples16)),
        (ALAC24, Some("m4a"), expected24(&samples24)),
    ];

    for (data, hint, expected) in cases {
        let channels = CHANNELS as usize;
        for target in [0u64, 1, 100, 704, 1024, 4096, 4799, 4800] {
            let mut decoder = open(Cursor::new(data.to_vec()), hint).unwrap();
            // Decode a little first so seeks run from a mid-stream state too.
            let mut warm = vec![0.0f32; 37 * channels];
            let count = decoder.decode(&mut warm).unwrap();
            assert!(count > 0);
            decoder.seek(target).unwrap();
            assert_eq!(decoder.position(), target);
            let tail = decode_from(&mut decoder, &[23]);
            let start = target as usize * channels;
            assert_eq!(tail, &expected[start..], "seek to {target} mismatch");
            assert_eq!(decoder.position(), FRAMES as u64);
            // Seeking to end then back to start works.
            decoder.seek(FRAMES as u64).unwrap();
            decoder.seek(0).unwrap();
            let head = decode_from(&mut decoder, &[64]);
            assert_eq!(head, expected);
        }
    }
}

#[test]
fn invalid_requests_and_rejected_inputs() {
    assert!(open(Cursor::new(Vec::<u8>::new()), None).is_err());
    assert!(
        open(
            Cursor::new(b"definitely not an audio file".to_vec()),
            Some("wav")
        )
        .is_err()
    );

    let mut decoder = open(Cursor::new(FLAC16.to_vec()), Some("flac")).unwrap();
    let mut bad = [0.0f32; 3];
    assert!(matches!(
        decoder.decode(&mut bad),
        Err(DecodeError::InvalidInput(_))
    ));
    assert!(matches!(
        decoder.seek(FRAMES as u64 + 1),
        Err(DecodeError::Seek(_))
    ));
    decoder.seek(FRAMES as u64).unwrap();
    let mut block = [0.0f32; 8];
    assert_eq!(decoder.decode(&mut block).unwrap(), 0);

    // Default Output of 0 frames is valid and is EOF.
    let mut decoder = open(Cursor::new(FLAC16.to_vec()), Some("flac")).unwrap();
    assert_eq!(decoder.decode(&mut []).unwrap(), 0);
    assert_eq!(
        open(Cursor::new(FLAC16.to_vec()), Some("flac"))
            .unwrap()
            .format(),
        Format::Flac
    );
}

fn exercise_malformed(data: &[u8]) {
    let Ok(mut decoder) = open(Cursor::new(data.to_vec()), None) else {
        return;
    };
    let info = decoder.info().clone();
    let channels = info.channels as usize;
    if channels == 0 || channels > 512 {
        return;
    }
    let mut block = vec![0.0f32; 32 * channels];
    let mut calls = 0usize;
    loop {
        calls += 1;
        if calls > 5000 {
            break;
        }
        match decoder.decode(&mut block) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let frame_count = decoder.frame_count().unwrap_or(0);
    let _ = decoder.seek(0);
    let _ = decoder.seek(frame_count / 2);
    let _ = decoder.decode(&mut block);
    let _ = decoder.seek(frame_count.saturating_add(3));
    let _ = decoder.seek(0);
}

#[test]
fn malformed_truncations_and_corruptions_never_panic() {
    let fixtures = [
        FLAC16,
        FLAC24,
        ALAC16,
        ALAC24,
        MP3,
        AAC,
        VORBIS,
        OPUS_FILES[0].1,
        OPUS_FILES[1].1,
        OPUS_FILES[2].1,
    ];
    for data in fixtures {
        let mut lengths = Vec::new();
        for len in 0..data.len().min(96) {
            lengths.push(len);
        }
        for step in 1..=48 {
            lengths.push(data.len() * step / 48);
        }
        lengths.push(data.len().saturating_sub(1));
        lengths.sort_unstable();
        lengths.dedup();
        for len in lengths {
            exercise_malformed(&data[..len]);
        }

        let mut state = 0x1234_5678u32;
        for _ in 0..64 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let mut mutated = data.to_vec();
            if mutated.is_empty() {
                continue;
            }
            let offset = (state as usize) % mutated.len();
            let flips = 1 + ((state >> 16) as usize % 4);
            mutated[offset] ^= 0x5a_u8.wrapping_add(flips as u8);
            exercise_malformed(&mutated);
        }
        // Corrupt structural header fields directly.
        for offset in [0usize, 1, 4, 8, 12, 16, 20, 32] {
            if offset < data.len() {
                let mut mutated = data.to_vec();
                mutated[offset] ^= 0xff;
                exercise_malformed(&mutated);
            }
        }
    }
}

// FFmpeg libopus, anoisesrc=seed=42:r=48000:d=1.513:a=0.4, 64 kb/s.
// Remuxed without re-encoding. opus-start.f32 is the first 256 samples
// of FFmpeg's f32le decode. 76 packets - 312 pre-skip - 24 padding.
const OPUS_FILES: [(&str, &[u8]); 3] = [
    ("opus", include_bytes!("fixtures/gapless.opus")),
    ("webm", include_bytes!("fixtures/gapless.webm")),
    ("m4a", include_bytes!("fixtures/opus.m4a")),
];
