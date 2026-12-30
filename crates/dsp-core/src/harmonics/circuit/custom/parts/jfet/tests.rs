use super::*;

#[test]
fn trial_rollback_and_jacobian() {
    let m = ModelId::JfetN.build();
    for integ in [Integrator::Trapezoidal, Integrator::BackwardEuler] {
        let ctx = StepCtx {
            h: 1. / 192000.,
            integ,
        };
        let mut s = [0.; 4];
        m.commit(ctx, &[4., -0.2], &[], &mut s);
        let saved = s;
        for v in [
            [-0.2, 0.4],
            [6., -0.5],
            [1., 0.7],
            [8., -3.],
            [-2., -1.5],
            [36., 0.1],
        ] {
            let (mut i, mut d, mut o) = ([0.; 2], [0.; 2], [0.; 2]);
            m.eval(ctx, &v, &s, &mut i, &mut d, &mut o);
            for col in 0..2 {
                let eval = |delta| {
                    let mut x = v;
                    x[col] += delta;
                    let mut y = [0.; 2];
                    m.eval_currents(ctx, &x, &s, &mut y);
                    y
                };
                let (a, b) = (eval(1e-6), eval(-1e-6));
                for row in 0..2 {
                    let expected = if col == row { d[row] } else { o[row] };
                    assert!(((a[row] - b[row]) / 2e-6 - expected).abs() < 1e-9);
                }
            }
        }
        assert_eq!(saved, s);
    }
}
