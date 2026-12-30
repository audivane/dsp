//! The tunable cascade's design math against independent references
//! (scipy 1.18.1 values computed once and pasted), its gates, and the
//! presets' rows building the presets bit for bit.

use super::*;
use crate::upsampling::design::{self, BuildContext};
use audivane_protocol::{OutputConfig, RateRatio};

/// scipy 1.18.1 `ellipap(n, rp, rs)`: (n, rp, rs, selectivity k, poles of the upper half plane sorted by imaginary part, zeros' imaginary parts ascending).
#[allow(clippy::type_complexity)]
const ELLIPAP: &[(usize, f64, f64, f64, &[(f64, f64)], &[f64])] = &[
    (
        2,
        0.01,
        61.0,
        0.013082490990558318,
        &[(-2.2267694753380707, 2.3383338211054725)],
        &[108.0974033283351],
    ),
    (
        5,
        0.05,
        81.0,
        0.29395950592079406,
        &[
            (-0.6386362310702991, 0.0),
            (-0.4984079820224134, 0.7111620539105638),
            (-0.17983099837237151, 1.1149192639988648),
        ],
        &[3.569307546456272, 5.703387586317848],
    ),
    (
        16,
        0.01,
        101.0,
        0.9432330170542718,
        &[
            (-0.3829693309977316, 0.17936392536592868),
            (-0.31177455558387623, 0.4951404759817641),
            (-0.2157336027344573, 0.718429186685729),
            (-0.13390617594664256, 0.8554077515051007),
            (-0.07748468319139726, 0.9332859452931516),
            (-0.042225580534971295, 0.9756204510461486),
            (-0.020584671755235047, 0.9973041419674712),
            (-0.006125986469143302, 1.0064132992385166),
        ],
        &[
            1.061660437864766,
            1.0744207104769743,
            1.1055601817861294,
            1.1697423910515756,
            1.3017004618592192,
            1.5943901420559619,
            2.3894827037492017,
            6.752154573569497,
        ],
    ),
    (
        32,
        0.1,
        141.0,
        0.9975707999079667,
        &[
            (-0.20754037676044929, 0.1315257600484246),
            (-0.18225540892412515, 0.3767328343286396),
            (-0.14288404736207988, 0.5774440588258825),
            (-0.10256781163331494, 0.7254918603636377),
            (-0.06915773703911365, 0.8268781837683007),
            (-0.04471929878327058, 0.8929930699214105),
            (-0.02814943108859767, 0.9347996738786545),
            (-0.01742220865525462, 0.9607393435679684),
            (-0.010669357773493688, 0.9766485000749466),
            (-0.006488899245350105, 0.9863350693853961),
            (-0.003925103978579018, 0.9922027734624518),
            (-0.002358543691438015, 0.9957390525083301),
            (-0.0013982509116353108, 0.9978517670347685),
            (-0.0007998845077845294, 0.9990874092592603),
            (-0.00040940154731743236, 0.9997670216726847),
            (-0.00012555534743749125, 1.000067627037592),
        ],
        &[
            1.0024743631070705,
            1.0028037303604063,
            1.0035490615913996,
            1.00490666042416,
            1.0072353095499587,
            1.0111540985795713,
            1.0177154028694135,
            1.0287110039283316,
            1.0472280467436736,
            1.078708539911045,
            1.1331250194943892,
            1.2299633054613521,
            1.4115667966313599,
            1.7882045153834283,
            2.762956837492789,
            7.9545818375313475,
        ],
    ),
    (
        32,
        0.001,
        61.0,
        0.9999712282050838,
        &[
            (-0.6589054090075723, 0.2822161234024779),
            (-0.44255722819609555, 0.691082723641722),
            (-0.23681870910516242, 0.8770347133198594),
            (-0.11527796235303366, 0.9495644381689796),
            (-0.05407978049942748, 0.9783644624582603),
            (-0.02499223250043116, 0.9904350680478864),
            (-0.011475991216271913, 0.9957050681940269),
            (-0.005254667831872441, 0.9980599019690752),
            (-0.002402954548252896, 0.9991244950997462),
            (-0.001098209129862373, 0.9996084749719737),
            (-0.0005017198945294091, 0.9998290616509259),
            (-0.00022906029989314076, 0.9999296957345741),
            (-0.00010429948237946707, 0.9999755768307912),
            (-4.689362559929263e-05, 0.9999963807076374),
            (-1.9773230050073594e-05, 1.000005552908323),
            (-5.42347042297318e-06, 1.0000090193724611),
        ],
        &[
            1.0000298906668739,
            1.000039904746697,
            1.0000664012400398,
            1.0001264960048186,
            1.000259014397991,
            1.0005496024891416,
            1.0011862109626184,
            1.002581290359245,
            1.0056420418005694,
            1.0123749910288733,
            1.0272727734207285,
            1.0606675019182388,
            1.137754421863403,
            1.328428966329135,
            1.8933575441866768,
            5.170680502912655,
        ],
    ),
];
/// scipy `cheb2ap(n, rs)` (stopband edge 1): (n, rs, poles of the upper half plane sorted by imaginary part, zeros' imaginary parts ascending).
#[allow(clippy::type_complexity)]
const CHEB2AP: &[(usize, f64, &[(f64, f64)], &[f64])] = &[
    (
        2,
        61.0,
        &[(-0.029840519598341806, 0.029867126851581646)],
        &[std::f64::consts::SQRT_2],
    ),
    (
        7,
        81.0,
        &[
            (-0.5069924781873597, 0.0),
            (-0.4357011443196421, 0.23524861541888153),
            (-0.273182427244872, 0.38407084904308203),
            (-0.09066558418932401, 0.4453678677126619),
        ],
        &[1.025716863272554, 1.2790480076899327, 2.3047648709624866],
    ),
    (
        32,
        141.0,
        &[
            (-1.7889678071320378, 0.18136701124034044),
            (-1.6685747767420254, 0.5107743222460084),
            (-1.4685459377564534, 0.7591183914623675),
            (-0.020837355758970146, 0.8753072892626877),
            (-0.06323840510428153, 0.8797742283177922),
            (-0.10786829969673854, 0.8886803255891894),
            (-0.15638297723559716, 0.901942914318723),
            (-1.2407671185240732, 0.9161665075144115),
            (-0.2107067754338151, 0.919362018481187),
            (-0.27316417110507246, 0.9405038218706168),
            (-0.34662726333592914, 0.9644956031073317),
            (-0.43466031822642326, 0.98967423892071),
            (-1.0226648399592626, 0.9981572770856115),
            (-0.5415985604418265, 1.012998818035976),
            (-0.8318792223405386, 1.0289568376612959),
            (-0.6723972067660451, 1.029110658766842),
        ],
        &[
            1.0012059964703925,
            1.0109419197950873,
            1.030894619845249,
            1.0620851821795683,
            1.106207792068889,
            1.1658699364122678,
            1.2450082460713296,
            1.3496166829100114,
            1.4890725420045972,
            1.678699290831054,
            1.9451364757239216,
            2.3388798668657698,
            2.9683292326283324,
            4.1155620199068235,
            6.815216836937438,
            20.380016247096112,
        ],
    ),
];
/// scipy digital designs, `sosfreqz` magnitudes: (elliptic?, n, rp, rs, pass fraction of the input Nyquist, [(w, |H|)]). Elliptic: `ellip(n, rp, rs, p / 2)`; inverse Chebyshev: `cheby2(n, rs, ws)` with `ws` where the loss at the pass edge is `rp`.
#[allow(clippy::type_complexity)]
const DIGITAL: &[(bool, usize, f64, f64, f64, &[(f64, f64)])] = &[
    (
        true,
        2,
        0.01,
        61.0,
        0.9,
        &[
            (0.1, 0.998865087748852),
            (0.7, 0.9995360043581923),
            (1.2, 0.9999075500582535),
            (std::f64::consts::FRAC_PI_2, 0.9965210869070756),
            (2.0, 0.9651010316876009),
            (2.6, 0.5154426849143258),
            (3.0, 0.037354694967608314),
            (1.413716694115407, 0.9988493699365051),
        ],
    ),
    (
        true,
        5,
        0.05,
        81.0,
        0.8,
        &[
            (0.1, 0.9993675068566098),
            (0.7, 0.9983792765687735),
            (1.2, 0.9998099402293519),
            (std::f64::consts::FRAC_PI_2, 0.22953011835786183),
            (2.0, 0.010066269779367086),
            (2.6, 4.906507770252074e-05),
            (3.0, 6.764267220918724e-05),
            (1.2566370614359172, 0.9942600739529555),
        ],
    ),
    (
        true,
        16,
        0.01,
        101.0,
        0.8,
        &[
            (0.1, 0.9993091154108218),
            (0.7, 0.9994764749585251),
            (1.2, 0.9989618123332265),
            (std::f64::consts::FRAC_PI_2, 7.882011580362564e-06),
            (2.0, 5.309960953233717e-06),
            (2.6, 4.907755961409266e-06),
            (3.0, 7.631922249624534e-06),
            (1.2566370614359172, 0.9988493699364869),
        ],
    ),
    (
        true,
        32,
        0.1,
        141.0,
        0.98,
        &[
            (0.1, 0.9925992519539301),
            (0.7, 0.9995447090901651),
            (1.2, 0.9998750705849742),
            (std::f64::consts::FRAC_PI_2, 5.5762221360500803e-08),
            (2.0, 8.327400661119591e-08),
            (2.6, 8.548786611990333e-08),
            (3.0, 5.845378838980503e-08),
            (1.5393804002589986, 0.9885530946574909),
        ],
    ),
    (
        true,
        32,
        0.001,
        61.0,
        0.5,
        &[
            (0.1, 0.9999635936493644),
            (0.7, 0.999999226113399),
            (1.2, 0.000706500009538019),
            (std::f64::consts::FRAC_PI_2, 0.0008234322523992324),
            (2.0, 0.0005140096835194254),
            (2.6, 0.0005354525246094853),
            (3.0, 0.0008666213026481701),
            (std::f64::consts::FRAC_PI_4, 0.9998848773837664),
        ],
    ),
    (
        false,
        2,
        0.01,
        61.0,
        0.9,
        &[
            (0.1, 0.9999999864174396),
            (0.7, 0.9999615459729552),
            (1.2, 0.9995258238436845),
            (std::f64::consts::FRAC_PI_2, 0.9978407864570112),
            (2.0, 0.9874922878593774),
            (2.6, 0.7601951439768859),
            (3.0, 0.07530128544601093),
            (1.413716694115407, 0.9988493699365051),
        ],
    ),
    (
        false,
        7,
        0.05,
        81.0,
        0.8,
        &[
            (0.1, 1.0000000000000002),
            (0.7, 0.9999997240970676),
            (1.2, 0.9976334926523219),
            (std::f64::consts::FRAC_PI_2, 0.6293472919504906),
            (2.0, 0.0169602961055302),
            (2.6, 8.681975327831684e-05),
            (3.0, 7.830652720607179e-05),
            (1.2566370614359172, 0.9942600739529561),
        ],
    ),
    (
        false,
        32,
        0.1,
        141.0,
        0.98,
        &[
            (0.1, 0.9999999999999991),
            (0.7, 1.0000000000000007),
            (1.2, 0.9999999999999981),
            (std::f64::consts::FRAC_PI_2, 0.6672740221908338),
            (2.0, 3.348886946985387e-08),
            (2.6, 5.5965569883722693e-08),
            (3.0, 7.60345264448232e-08),
            (1.5393804002589986, 0.9885530946569309),
        ],
    ),
    (
        false,
        31,
        0.001,
        120.0,
        0.6,
        &[
            (0.1, 1.0000000000000004),
            (0.7, 1.0000000000000002),
            (1.2, 7.93856009430223e-07),
            (std::f64::consts::FRAC_PI_2, 9.621397871785792e-07),
            (2.0, 1.962667285697704e-07),
            (2.6, 8.680980658928278e-07),
            (3.0, 9.71268566444543e-07),
            (0.9424777960769379, 0.9998848773724655),
        ],
    ),
];

fn close(a: f64, b: f64, rel: f64, what: &str) {
    assert!(
        (a - b).abs() <= rel * a.abs().max(b.abs()).max(1e-300),
        "{what}: {a} vs {b}"
    );
}

/// Upper-half-plane points sorted by imaginary part.
fn upper(v: &[C]) -> Vec<C> {
    let mut u: Vec<C> = v.iter().copied().filter(|c| c.im >= 0.0).collect();
    u.sort_by(|a, b| a.im.total_cmp(&b.im).then(a.re.total_cmp(&b.re)));
    u
}

#[test]
fn elliptic_prototype_matches_scipy() {
    for &(n, rp, rs, sel, poles, zeros) in ELLIPAP {
        let a = iir::elliptic(n, 1.0, rp, rs).unwrap();
        close(1.0 / a.stop, sel, 1e-12, &format!("n={n} selectivity"));
        let p = upper(&a.poles);
        assert_eq!(p.len(), poles.len(), "n={n}");
        for (got, &(re, im)) in p.iter().zip(poles) {
            close(got.re, re, 1e-9, &format!("n={n} pole re"));
            if im != 0.0 {
                close(got.im, im, 1e-11, &format!("n={n} pole im"));
            }
        }
        let z = upper(&a.zeros);
        assert_eq!(z.len(), zeros.len(), "n={n}");
        for (got, &im) in z.iter().zip(zeros) {
            assert!(got.re.abs() < 1e-12 * im, "n={n}: zero off the axis");
            close(got.im, im, 1e-11, &format!("n={n} zero"));
        }
    }
}

#[test]
fn inverse_chebyshev_prototype_matches_scipy() {
    for &(n, rs, poles, zeros) in CHEB2AP {
        // Normalized to its stopband edge, the prototype is scipy's
        // whatever the passband edge and loss.
        let a = iir::inverse_chebyshev(n, 0.37, 0.02, rs).unwrap();
        let p = upper(&a.poles.iter().map(|p| p / a.stop).collect::<Vec<_>>());
        assert_eq!(p.len(), poles.len(), "n={n}");
        for (got, &(re, im)) in p.iter().zip(poles) {
            close(got.re, re, 1e-11, &format!("n={n} pole re"));
            if im != 0.0 {
                close(got.im, im, 1e-11, &format!("n={n} pole im"));
            }
        }
        let z = upper(&a.zeros.iter().map(|z| z / a.stop).collect::<Vec<_>>());
        for (got, &im) in z.iter().zip(zeros) {
            close(got.im, im, 1e-12, &format!("n={n} zero"));
        }
    }
}

#[test]
fn digital_responses_match_scipy() {
    for &(elliptic, n, rp, rs, p, points) in DIGITAL {
        let family = if elliptic {
            iir::Family::Elliptic
        } else {
            iir::Family::InverseChebyshev
        };
        let d = iir::design(family, n, PI * p / 2.0, rp, rs, PI).unwrap();
        // scipy keeps an even elliptic's passband peak at 0 dB; these
        // designs put its DC there instead.
        let lift = if elliptic && n % 2 == 0 {
            10f64.powf(rp / 20.0)
        } else {
            1.0
        };
        for &(w, mag) in points {
            let got = iir::response(&d.sections, w).norm();
            // Deep stopband values carry the sections' rounding.
            let tol = if mag < 1e-4 { 1e-6 } else { 1e-10 };
            close(
                got,
                mag * lift,
                tol,
                &format!("elliptic={elliptic} n={n} w={w}"),
            );
        }
        // Low Q first, each section at unit DC, the whole at unit DC.
        let radii: Vec<f64> = d.sections.iter().map(iir::Section::pole_radius).collect();
        assert!(radii.windows(2).all(|r| r[0] <= r[1]), "{radii:?}");
        for s in &d.sections {
            let dc = (s.b[0] + s.b[1] + s.b[2]) / (1.0 + s.a[0] + s.a[1]);
            close(dc, 1.0, 1e-13, "section DC");
        }
        assert_eq!(StageFilter::Sections(d.sections).order(), n);
    }
}

fn cx(source_rate: u32, ratio: u32) -> BuildContext {
    BuildContext {
        source_rate,
        ratio: RateRatio::integer(ratio),
        channels: 2,
        max_block: 512,
        pipelines: 1,
        output: OutputConfig::default(),
        workspace: budget::DESIGN_WORKSPACE_FLOOR,
    }
}

fn list(stages: Vec<TunableStage>) -> FilterDesign {
    FilterDesign::TunableCascade(TunableCascade { stages })
}

fn elliptic(order: u32, passband_end: f64, ripple_db: f64, stop_db: f64) -> TunableStage {
    TunableStage::Elliptic {
        order,
        passband_end,
        passband_end_hz: None,
        ripple_db,
        stop_db,
    }
}

fn kaiser(phase: TunablePhase, passband_end: f64, stop_db: f64) -> TunableStage {
    TunableStage::Kaiser {
        phase,
        passband_end,
        passband_end_hz: None,
        stop_db,
    }
}

/// Mixed lists the runtime tests play: Kaiser and sections; sections and
/// both fixed tables; a fixed FIR first; sections only.
fn runtime_lists() -> Vec<(&'static str, FilterDesign, u32, u32)> {
    let fixed = |stage| TunableStage::Fixed { stage };
    vec![
        (
            "kaiser and sections",
            list(vec![
                elliptic(14, 0.9, 0.01, 110.0),
                TunableStage::InverseChebyshev {
                    order: 12,
                    passband_end: 0.5,
                    passband_end_hz: Some(20_000.0),
                    ripple_db: 0.01,
                    stop_db: 110.0,
                },
                kaiser(TunablePhase::Minimum, 0.5, 100.0),
            ]),
            44_100,
            8,
        ),
        (
            "sections and tables",
            list(vec![
                elliptic(16, 0.8, 0.01, 100.0),
                fixed(CascadeStage::Elliptic),
                fixed(CascadeStage::InverseChebyshev),
            ]),
            48_000,
            8,
        ),
        (
            "fixed fir first",
            list(vec![fixed(CascadeStage::Fir), elliptic(8, 0.5, 0.01, 80.0)]),
            48_000,
            4,
        ),
        (
            "sections only",
            list(vec![elliptic(12, 0.8, 0.01, 100.0); 2]),
            44_100,
            4,
        ),
    ]
}

fn runtime_cx(fs: u32, ratio: u32, channels: usize, max_block: usize) -> BuildContext {
    BuildContext {
        channels,
        max_block,
        ..cx(fs, ratio)
    }
}

/// `d` prepared and built in `c` with `headroom_db`.
fn built(
    d: &FilterDesign,
    c: &BuildContext,
    headroom_db: f64,
) -> Box<dyn crate::upsampling::presets::UpsamplerRuntime> {
    let p = design::prepare(d, c).unwrap();
    design::build(&p, c, headroom_db).unwrap().unwrap()
}

/// Run `rt` over the planar `x` in calls of `sizes` (cycled).
fn play(
    rt: &mut dyn crate::upsampling::presets::UpsamplerRuntime,
    x: &[Vec<f64>],
    sizes: &[usize],
) -> Vec<Vec<f64>> {
    let r = rt.ratio().up as usize;
    let total = x[0].len();
    let mut out = vec![vec![0.0; total * r]; x.len()];
    let (mut pos, mut k) = (0, 0);
    while pos < total {
        let n = sizes[k % sizes.len()].min(total - pos);
        k += 1;
        let ins: Vec<&[f64]> = x.iter().map(|c| &c[pos..pos + n]).collect();
        let mut outs: Vec<&mut [f64]> = out
            .iter_mut()
            .map(|c| &mut c[pos * r..(pos + n) * r])
            .collect();
        rt.process(&ins, &mut outs);
        pos += n;
    }
    out
}

/// The runtime's impulse response is the design's clocked impulse after the
/// FIR stages' buffering, peaks at the reported delay and is quiet past the
/// reported span; the headroom scales the output once.
#[test]
fn mixed_lists_play_their_designed_response() {
    for (name, d, fs, ratio) in runtime_lists() {
        let FilterDesign::TunableCascade(t) = &d else {
            unreachable!()
        };
        let r = designed(t, fs).unwrap();
        let mut x = vec![1.0];
        for (i, s) in r.stages.iter().enumerate() {
            x = s.filter.run(&x, QUIET_FRAMES << (i + 1)).unwrap();
        }
        let c = runtime_cx(fs, ratio, 1, 512);
        let mut rt = built(&d, &c, 0.0);
        assert_eq!(rt.latency_out_frames(), r.delay, "{name}");
        let ratio = ratio as usize;
        let frames = (r.span + 4096).div_ceil(ratio);
        let mut imp = vec![0.0; frames];
        imp[0] = 1.0;
        let y = play(rt.as_mut(), &[imp.clone()], &[512, 77, 1]).remove(0);
        assert!(y[..r.buffering].iter().all(|&v| v == 0.0), "{name}");
        let peak = y.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert_eq!(
            y.iter().position(|v| v.abs() == peak),
            Some(r.delay),
            "{name}"
        );
        // Sections run the design's arithmetic (the design drops each
        // stage's tail under 2^-64 of its peak); the FIR stages' block
        // convolutions and the tables' fixed order round differently.
        let has = |f: fn(&StageFilter) -> bool| r.stages.iter().any(|s| f(&s.filter));
        let tol = if has(|f| matches!(f, StageFilter::Direct { .. })) {
            AGREE_ABS_DIRECT
        } else if has(|f| matches!(f, StageFilter::Fir(_))) {
            1e-13
        } else {
            peak * QUIET_LEVEL
        };
        let err = y[r.buffering..]
            .iter()
            .enumerate()
            .map(|(k, &v)| (v - x.get(k).copied().unwrap_or(0.0)).abs())
            .fold(0.0f64, f64::max);
        assert!(err <= tol, "{name}: {err:e}");
        let tail = y[r.span..].iter().fold(0.0f64, |m, v| m.max(v.abs()));
        // Quiet past the span, within the agreement (a FIR stage's block
        // rounding, about -350 dB, rings on through a later recursion).
        assert!(tail <= peak * QUIET_LEVEL + tol, "{name}: {tail:e}");
        eprintln!("{name}: error {err:e}, tail {tail:e}");

        let g = crate::math::db::db_to_lin(-1.5);
        let mut h = built(&d, &c, 1.5);
        let yh = play(h.as_mut(), &[imp], &[512, 77, 1]).remove(0);
        assert!(
            yh.iter()
                .zip(&y)
                .all(|(a, b)| a.to_bits() == (b * g).to_bits()),
            "{name}: headroom"
        );
    }
}

/// Any call sizes give the block's output bit for bit; a reset returns to
/// the state after construction (silence in, silence out); the channel
/// parts the workers run are bit for bit their channels, paired or not.
#[test]
fn the_runtime_is_split_reset_and_worker_invariant() {
    let mut seed = 0x5eed_u64;
    let mut noise = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((seed >> 11) as f64 / (1u64 << 53) as f64) - 0.5
    };
    let x: Vec<Vec<f64>> = (0..3)
        .map(|_| {
            let mut v: Vec<f64> = (0..2000).map(|_| noise()).collect();
            v.resize(2600, 0.0);
            v
        })
        .collect();
    let odd = [0, 1, 7, 300, 37, 2, 299, 0, 128];
    for (name, d, fs, ratio) in runtime_lists() {
        let c = runtime_cx(fs, ratio, 2, 300);
        let mut a = built(&d, &c, 0.0);
        let mut b = built(&d, &c, 0.0);
        let ya = play(a.as_mut(), &x[..2], &[300]);
        let yb = play(b.as_mut(), &x[..2], &odd);
        assert!(ya == yb, "{name}: block splits");
        b.reset();
        assert!(play(b.as_mut(), &x[..2], &[300]) == ya, "{name}: reset");
        b.reset();
        let silence = vec![vec![0.0; 900]; 2];
        let out = play(b.as_mut(), &silence, &odd);
        assert!(out.iter().flatten().all(|&v| v == 0.0), "{name}: silence");

        // Three channels inline (one pair, one alone) against the parts.
        let c3 = runtime_cx(fs, ratio, 3, 300);
        let mut whole = built(&d, &c3, 0.0);
        let mut parts = built(&d, &c3, 0.0).split_channels().unwrap();
        let y = play(whole.as_mut(), &x, &odd);
        for (ch, part) in parts.iter_mut().enumerate() {
            let yc = play(part.as_mut(), &x[ch..=ch], &odd);
            assert!(yc[0] == y[ch], "{name}: channel {ch} on a worker");
        }
    }
}
