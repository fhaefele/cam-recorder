//! The camera program for Basler cameras on an imaWorx CXP-12 Quad frame grabber.
//!
//! The recorder starts it, see [`cam_recorder_camera_process`]. It is the only
//! program that uses the vendor's Framegrabber SDK, and only if it was built with
//! the feature `sdk`. Otherwise it refuses to open cameras.

mod cameras;
mod configuration;
mod discovery;
mod driver;
mod error;
#[cfg(test)]
mod fake;
mod gpio_bank;
mod grabber;
#[cfg(test)]
mod sdk_version;
#[cfg(test)]
mod tests;
mod version;

fn main() {
    // This neither needs the recorder nor touches the board.
    if std::env::args().skip(1).eq(["--version"]) {
        cam_recorder_camera_process::answer(&version::text());
    }
    cam_recorder_camera_process::run(driver::Driver::new(grabber::InstalledBoard))
}
