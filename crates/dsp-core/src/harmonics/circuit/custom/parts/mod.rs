//! The device adapters, one module per device group. Each implements
//! [`super::Model`] and has an entry in [`super::registry`].

pub mod bjt;
pub mod diode;
pub mod jfet;
pub mod mosfet;
pub mod pentode;
pub mod triode;
pub mod xfmr;
