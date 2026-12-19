//! Argus's own object detection: decoding camera streams to pictures
//! ([`decode`]) and finding people, vehicles and animals in them
//! ([`model`]).

pub mod decode;
pub mod face;
pub mod model;
pub mod pose;
pub mod speaker;
pub mod testing;
pub mod track;
pub mod wakeword;
