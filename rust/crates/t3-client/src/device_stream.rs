//! The live mirror of a device: still frames, the input socket and the bounds around them.
pub mod frame;
pub mod hub_api;
mod run;

pub use run::{
    DecodeFailure, DeviceInput, DeviceStream, DuoState, HardwareButton, InputSender, InputState,
    MAX_TEXT_BYTES, StreamEnd, StreamState, TouchPhase, cut_text, input_channel,
};
