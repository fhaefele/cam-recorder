//! Shows live images of the cameras in a browser while recording.

mod board;
mod handover;
mod image_thread;
mod limits;
mod page;
mod picture;
mod preview;
mod routes;
mod status;

#[cfg(test)]
#[path = "../examples/simulation/mod.rs"]
mod simulation;

pub use handover::Feed;
pub use preview::{Preview, Started};
pub use status::{Ending, Outcome, Reporter, Status, Warning};
