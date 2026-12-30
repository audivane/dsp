use audivane_dsp_core::chain::{AbChain, Chain, Side};

/// Keep both references running while the other side is heard. Hard cuts
/// let us check every output sample, including the first one after a flip.
pub fn check_flips(mut pair: AbChain, mut a: Chain, mut b: Chain, latency: usize) {
    assert_eq!(pair.latency_out_frames(), latency);
    let blocks = [257, 13, 191, 1, 239, 77, 123];
    let frames = blocks.iter().sum::<usize>() * 8;
    // Stay on the 24-bit PCM grid so dry bypass and the pair's final
    // quantizer agree exactly even close to a zero crossing.
    let input: Vec<_> = (0..2 * frames)
        .map(|i| {
            let t = i as f64;
            let x = 0.1 * (t * 0.0173).sin() + 0.04 * (t * 1.21).cos();
            (x * 8_388_608.).round() as f32 / 8_388_608.
        })
        .collect();

    let render = |chain: &mut Chain| {
        let pad = 2 * (latency - chain.latency_out_frames());
        let mut out = vec![0; input.len() + pad];
        for (src, dst) in input.chunks(2 * 211).zip(out[pad..].chunks_mut(2 * 211)) {
            chain.process_f32(src, dst);
        }
        assert!(!chain.codec_fault());
        assert!(out.iter().any(|&v| v != 0));
        out
    };
    let left = render(&mut a);
    let right = render(&mut b);
    assert_ne!(left[..input.len()], right[..input.len()]);

    let mut pos = 0;
    let mut out = [0; 2 * 257];
    for (i, n) in blocks
        .into_iter()
        .cycle()
        .take(8 * blocks.len())
        .enumerate()
    {
        let (side, reference) = if i % 6 < 3 {
            (Side::A, &left)
        } else {
            (Side::B, &right)
        };
        if i % 3 == 0 {
            pair.select(side, 0);
        }
        let end = pos + 2 * n;
        pair.process_f32(&input[pos..end], &mut out[..2 * n]);
        assert_eq!(&out[..2 * n], &reference[pos..end], "block {i}");
        pos = end;
    }
}
