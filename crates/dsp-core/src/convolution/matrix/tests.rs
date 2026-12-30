use super::*;

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    ((*seed >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0
}

fn noise(n: usize, seed: u64) -> Vec<f64> {
    let mut s = seed;
    (0..n).map(|_| lcg(&mut s)).collect()
}

/// Full linear convolution, direct.
fn convolve(a: &[f64], b: &[f64]) -> Vec<f64> {
    let mut y = vec![0.0; a.len() + b.len() - 1];
    for (i, &x) in a.iter().enumerate() {
        for (k, &h) in b.iter().enumerate() {
            y[i + k] += x * h;
        }
    }
    y
}

fn add_into(acc: &mut Vec<f64>, x: &[f64]) {
    if acc.len() < x.len() {
        acc.resize(x.len(), 0.0);
    }
    for (a, &v) in acc.iter_mut().zip(x) {
        *a += v;
    }
}

/// Run `stage` over `inputs` in uneven blocks (at most `max_block`).
fn run(stage: &mut dyn Stage, inputs: &[Vec<f64>], max_block: usize) -> Vec<Vec<f64>> {
    let n = inputs[0].len();
    let mut out: Vec<Vec<f64>> = inputs.to_vec();
    let mut pos = 0;
    let mut k = 0;
    while pos < n {
        let len = [max_block, 1, 37, max_block / 2, 0][k % 5].min(n - pos);
        k += 1;
        let mut chans: Vec<&mut [f64]> = out.iter_mut().map(|c| &mut c[pos..pos + len]).collect();
        stage.process(&mut chans);
        pos += len;
    }
    out
}

fn assert_close(a: &[f64], b: &[f64], tol: f64, what: &str) {
    assert_eq!(a.len(), b.len(), "{what}: lengths");
    let err = a
        .iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f64::max);
    assert!(err < tol, "{what}: max error {err:e}");
}

fn tap(input: usize, output: usize, ir: &[f64], gain_db: f64) -> MatrixTap<'_> {
    MatrixTap {
        input,
        output,
        ir,
        gain_db,
    }
}

#[test]
fn diagonal_matrix_is_bit_identical_to_a_stereo_ir() {
    let l = noise(3000, 1);
    let r = noise(2500, 2);
    let stereo = vec![l.clone(), r.clone()];
    let per_channel = combine_conv(
        &[ConvItem::Channels {
            irs: &stereo,
            gain_db: -2.0,
        }],
        2,
    )
    .unwrap();
    let matrix = combine_conv(
        &[ConvItem::Matrix {
            taps: vec![
                MatrixTap {
                    input: 0,
                    output: 0,
                    ir: &l,
                    gain_db: 0.0,
                },
                MatrixTap {
                    input: 1,
                    output: 1,
                    ir: &r,
                    gain_db: 0.0,
                },
            ],
            gain_db: -2.0,
        }],
        2,
    )
    .unwrap();
    assert_eq!(per_channel, matrix);
    assert!(matches!(matrix, ConvIrs::Channels(_)));
    // In series with another item too.
    let mono = vec![noise(400, 3)];
    let a = combine_conv(
        &[
            ConvItem::Channels {
                irs: &stereo,
                gain_db: 0.0,
            },
            ConvItem::Channels {
                irs: &mono,
                gain_db: 1.0,
            },
        ],
        2,
    )
    .unwrap();
    let b = combine_conv(
        &[
            ConvItem::Matrix {
                taps: vec![
                    MatrixTap {
                        input: 1,
                        output: 1,
                        ir: &r,
                        gain_db: 0.0,
                    },
                    MatrixTap {
                        input: 0,
                        output: 0,
                        ir: &l,
                        gain_db: 0.0,
                    },
                ],
                gain_db: 0.0,
            },
            ConvItem::Channels {
                irs: &mono,
                gain_db: 1.0,
            },
        ],
        2,
    )
    .unwrap();
    assert_eq!(a, b);
}

#[test]
fn sum_to_one_output_and_full_matrix_match_direct_reference() {
    let max_block = 256;
    let x = [noise(20_000, 10), noise(20_000, 11)];
    let f: Vec<Vec<f64>> = (0..4)
        .map(|k| noise(1500 + 700 * k, 20 + k as u64))
        .collect();

    // 2 -> 1: out 0 = F00*L + F01*R, out 1 silent.
    let taps = vec![
        MatrixTap {
            input: 0,
            output: 0,
            ir: &f[0],
            gain_db: 0.0,
        },
        MatrixTap {
            input: 1,
            output: 0,
            ir: &f[1],
            gain_db: -6.0,
        },
    ];
    let ConvIrs::Matrix(m) = combine_conv(&[ConvItem::Matrix { taps, gain_db: 0.0 }], 2).unwrap()
    else {
        panic!("a cross term makes a matrix");
    };
    let mut conv = MatrixConvolver::new(&m, max_block);
    let y = run(&mut conv, &x, max_block);
    let lat = conv.latency_frames();
    let g = db_to_lin(-6.0);
    let mut want = convolve(&x[0], &f[0]);
    let r: Vec<f64> = convolve(&x[1], &f[1]).iter().map(|v| v * g).collect();
    add_into(&mut want, &r);
    assert_close(&y[0][lat..], &want[..x[0].len() - lat], 1e-9, "2->1 output");
    assert!(y[1].iter().all(|&v| v == 0.0), "the absent row is silent");

    // Full 2x2 with cross terms.
    let taps: Vec<MatrixTap> = (0..4)
        .map(|k| MatrixTap {
            input: k % 2,
            output: k / 2,
            ir: &f[k],
            gain_db: 0.0,
        })
        .collect();
    let ConvIrs::Matrix(m) = combine_conv(&[ConvItem::Matrix { taps, gain_db: 3.0 }], 2).unwrap()
    else {
        panic!("a full matrix");
    };
    let mut conv = MatrixConvolver::new(&m, max_block);
    let y = run(&mut conv, &x, max_block);
    let g = db_to_lin(3.0);
    for j in 0..2 {
        let mut want = convolve(&x[0], &f[2 * j]);
        add_into(&mut want, &convolve(&x[1], &f[2 * j + 1]));
        let want: Vec<f64> = want.iter().map(|v| v * g).collect();
        assert_close(
            &y[j][lat..],
            &want[..x[0].len() - lat],
            1e-9,
            &format!("2x2 output {j}"),
        );
    }
}

#[test]
fn two_matrix_items_in_series_equal_their_product() {
    let a: Vec<Vec<f64>> = (0..4).map(|k| noise(200 + 50 * k, 40 + k as u64)).collect();
    let b: Vec<Vec<f64>> = (0..3).map(|k| noise(300 + 90 * k, 50 + k as u64)).collect();
    let first = ConvItem::Matrix {
        taps: vec![
            tap(0, 0, &a[0], 0.0),
            tap(1, 0, &a[1], -3.0),
            tap(0, 1, &a[2], 0.0),
            tap(1, 1, &a[3], 1.0),
        ],
        gain_db: -1.0,
    };
    // Second: out 0 = B0*m0 + B1*m1, out 1 = B2*m1.
    let second = ConvItem::Matrix {
        taps: vec![
            tap(0, 0, &b[0], 0.0),
            tap(1, 0, &b[1], 0.0),
            tap(1, 1, &b[2], 2.0),
        ],
        gain_db: 0.5,
    };
    let ConvIrs::Matrix(p) = combine_conv(&[first, second], 2).unwrap() else {
        panic!("cross terms");
    };
    let lin = db_to_lin;
    let g = lin(-1.0) * lin(0.5);
    let a_e = |o: usize, i: usize, gain: f64| -> Vec<f64> {
        a[o * 2 + i].iter().map(|v| v * lin(gain)).collect()
    };
    // a entries indexed as [out*2+in]: a[0]=0->0, a[1]=1->0, a[2]=0->1, a[3]=1->1.
    let a00 = a_e(0, 0, 0.0);
    let a01 = a_e(0, 1, -3.0);
    let a10 = a_e(1, 0, 0.0);
    let a11 = a_e(1, 1, 1.0);
    let b11: Vec<f64> = b[2].iter().map(|v| v * lin(2.0)).collect();
    let scale = |v: Vec<f64>| -> Vec<f64> { v.iter().map(|x| x * g).collect() };
    let mut p00 = convolve(&b[0], &a00);
    add_into(&mut p00, &convolve(&b[1], &a10));
    let mut p01 = convolve(&b[0], &a01);
    add_into(&mut p01, &convolve(&b[1], &a11));
    let p10 = convolve(&b11, &a10);
    let p11 = convolve(&b11, &a11);
    for ((o, i), want) in [
        ((0, 0), scale(p00)),
        ((0, 1), scale(p01)),
        ((1, 0), scale(p10)),
        ((1, 1), scale(p11)),
    ] {
        let got = p.get(o, i).expect("present");
        assert_close(got, &want, 1e-12, &format!("entry {i}->{o}"));
    }

    // A per-channel item in series is the diagonal matrix of its IRs.
    let stereo = vec![noise(100, 60), noise(120, 61)];
    let ConvIrs::Matrix(q) = combine_conv(
        &[
            ConvItem::Channels {
                irs: &stereo,
                gain_db: 0.0,
            },
            ConvItem::Matrix {
                taps: vec![tap(1, 0, &b[1], 0.0)],
                gain_db: 0.0,
            },
        ],
        2,
    )
    .unwrap() else {
        panic!("cross term");
    };
    assert_eq!(q.entries().count(), 1);
    assert_close(
        q.get(0, 1).unwrap(),
        &convolve(&b[1], &stereo[1]),
        1e-12,
        "diag then cross",
    );
}
