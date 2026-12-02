//! The live mirror of a device: still frames, the input socket and the bounds around them.
pub mod frame;
pub mod hub_api;
mod run;

pub use run::{
    DeviceInput, DeviceStream, DuoState, HardwareButton, InputSender, InputState, StreamEnd,
    StreamState, TouchPhase, input_channel,
};
