//! What `cam-recorder` and `cam-recorder-viewer` have in common on the command
//! line.
//!
//! - [`parse`] reads the arguments. It answers requests for help and wrong
//!   arguments itself, for people and for programs.
//! - [`SharedCommand`] holds the commands that both programs have.
//! - [`console`] prints the result of a command and gives its exit code.
//! - [`refuse_too_large_files`] turns the signal for a file that is too large into an error.
//!
//! Nothing here needs cameras, the camera SDK or a certain operating system.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod arguments;
mod completion;
pub mod console;
mod file_limit;
mod inspect;
mod maintenance;
mod shared;

pub use arguments::{Color, ColorArgument, parse, path};
pub use file_limit::refuse_too_large_files;
pub use maintenance::update;
pub use shared::SharedCommand;
