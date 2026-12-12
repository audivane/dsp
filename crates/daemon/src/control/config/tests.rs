//! Tests for the config modules.

mod design;
mod store;
mod validation;

use audivane_dsp_core::upsampling::design::{FilterDesign, Length, Shape, StoredDesign, catalogue};
use audivane_protocol::ipc::EngineConfig;
use audivane_protocol::{RateTarget, UpsamplerConfig};

pub(crate) fn capture_warnings<T>(run: impl FnOnce() -> T) -> (T, Vec<String>) {
    use std::cell::RefCell;
    use std::sync::Once;

    struct Logger;
    static LOGGER: Logger = Logger;
    static INIT: Once = Once::new();
    thread_local! {
        static WARNINGS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    impl log::Log for Logger {
        fn enabled(&self, meta: &log::Metadata<'_>) -> bool {
            meta.level() == log::Level::Warn
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                WARNINGS.with_borrow_mut(|warnings| {
                    if let Some(warnings) = warnings {
                        warnings.push(record.args().to_string());
                    }
                });
            }
        }

        fn flush(&self) {}
    }

    INIT.call_once(|| {
        log::set_logger(&LOGGER).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
    });
    WARNINGS.set(Some(Vec::new()));
    let value = run();
    (value, WARNINGS.take().unwrap())
}

fn valid() -> EngineConfig {
    EngineConfig {
        device: "hw:0,0".into(),
        ..EngineConfig::default()
    }
}

/// An equiripple design of 1,279 taps over 0.9..1.0: too short at x16,
/// too deep at x4 and x2, fine at x8.
/// 1,279 fixed equiripple taps: too short at x16, builds at x8.
pub(crate) fn equiripple_1279(target: RateTarget) -> UpsamplerConfig {
    use audivane_protocol::design::{ArithmeticPath, OptimalMethod, Phase};
    let mut d = catalogue::recommended();
    if let FilterDesign::Kernel(k) = &mut d {
        k.shape = Shape::Optimal {
            method: OptimalMethod::Equiripple,
            length: Length::Fixed(1279),
            passband_end: 0.9,
            stopband_start: 1.0,
        };
        k.phase = Phase::Linear;
        k.numerics.path = ArithmeticPath::Fir;
    }
    UpsamplerConfig {
        target,
        preset: None,
        design: Some(StoredDesign::new(d)),
    }
}
