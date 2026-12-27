//! What the Player and the live preview need to talk to a browser on the same
//! machine: a small HTTP server, packets of images, and the parts that both pages
//! have in common.
//!
//! The server has no login. It is reachable from this machine only, and other
//! web pages in the same browser are kept out, see [`Server`].

mod access;
mod packet;
mod page;
mod request;
mod response;
mod server;

pub use packet::{MAX_PARTS, PacketTooLarge, packet};
pub use page::{HTML, Page, SCRIPT, STYLE, SVG, file, shared_file};
pub use request::{Method, Query, Request};
pub use response::{Piece, Response};
#[cfg(unix)]
pub use server::RunningServer;
pub use server::Server;
