use cam_recorder_images::ImageShape;

/// How long the process that takes the images may be held up. With 10 buffers at
/// 200 Hz, a pause of 60 ms lost images.
const COVERED_S: f64 = 0.150;
const FEWEST: usize = 10;
/// More than this is never taken for one camera, unless the fewest need it.
const MOST_BYTES: usize = 256 << 20;

/// More than any camera that this program is for delivers as one image. It keeps a
/// wrong setting from asking for more memory than there is.
pub const MOST_IMAGE_BYTES: usize = 32 << 20;

/// Images that the driver keeps for a camera until the camera process takes them.
///
/// The cameras are started with this number, and the memory for a session is
/// estimated with it.
pub fn driver_buffers(shape: ImageShape, frame_rate_hz: f64) -> u32 {
    // A number that is too large or none ends at the limits.
    let covering = (frame_rate_hz * COVERED_S).ceil() as usize;
    let fitting = MOST_BYTES / shape.bytes().max(1);
    covering.min(fitting).max(FEWEST) as u32
}

#[cfg(test)]
mod tests {
    use cam_recorder_model::{
        PixelFormat::{self, Mono8, Mono12},
        ReadoutRegion,
    };

    use super::*;

    #[test]
    fn the_buffers_cover_a_pause_within_the_memory_for_a_camera() {
        let buffers = |width, height, format: PixelFormat, frame_rate_hz| {
            let region = ReadoutRegion::new(0, 0, width, height).unwrap();
            driver_buffers(ImageShape::new(region, format).unwrap(), frame_rate_hz)
        };
        assert_eq!(buffers(2448, 2048, Mono8, 210.0), 32);
        assert_eq!(buffers(2048, 1536, Mono12, 200.0), 30);
        assert_eq!(buffers(2448, 2048, Mono8, 20.0), 10);
        assert_eq!(buffers(512, 64, Mono8, 2000.0), 300);
        // 256 MiB hold 26 of these images, and only 2 of the last ones.
        assert_eq!(buffers(2448, 2048, Mono12, 210.0), 26);
        assert_eq!(buffers(8192, 8192, Mono12, 210.0), 10);
    }
}
