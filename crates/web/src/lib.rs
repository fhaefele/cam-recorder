//! What the Player and the live preview need to talk to a browser on the same
//! machine: a small HTTP server and packets of images.
//!
//! The server has no login. It is reachable from this machine only, and other
//! web pages in the same browser are kept out, see [`Server`].

mod access;
mod packet;
mod request;
mod response;
mod server;

pub use packet::{MAX_PARTS, PacketTooLarge, packet};
pub use request::{Method, Query, Request};
pub use response::{Piece, Response};
pub use server::{RunningServer, Server};
