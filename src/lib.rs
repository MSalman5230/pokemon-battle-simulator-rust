//! Headless battle primitives for the Gen 9 Champions port.
//! The core has no dependency on Showdown or Poke-RL at runtime.

pub mod battle;
pub mod choice;
pub mod dex;
pub mod generation;
pub(crate) mod hash;
pub mod input;
pub mod mechanics;
pub mod order;
pub mod rng;
pub mod series;
pub mod validation;

pub mod adapter;
