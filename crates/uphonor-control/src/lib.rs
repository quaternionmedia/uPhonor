//! Controller maps: MIDI from a control surface → [`Action`]s, engine [`Event`]s → feedback.
#![no_std]

mod freewheeling;
mod generic;
mod launchpad;
pub mod wire;

pub use freewheeling::Freewheeling;
pub use generic::Generic;
pub use launchpad::{Launchpad, Model};
