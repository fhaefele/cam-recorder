use std::{fmt, str::FromStr};

/// One of the four camera positions of a session.
///
/// A session may leave positions out, so `camera1` and `camera4` can form a
/// group. The name stays with its camera in every file and message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CameraName {
    Camera1,
    Camera2,
    Camera3,
    Camera4,
}

impl CameraName {
    pub const ALL: [Self; 4] = [Self::Camera1, Self::Camera2, Self::Camera3, Self::Camera4];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Camera1 => "camera1",
            Self::Camera2 => "camera2",
            Self::Camera3 => "camera3",
            Self::Camera4 => "camera4",
        }
    }
}

impl fmt::Display for CameraName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownCameraName(pub String);

impl fmt::Display for UnknownCameraName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown camera name {:?}, expected camera1, camera2, camera3 or camera4",
            self.0
        )
    }
}

impl std::error::Error for UnknownCameraName {}

impl FromStr for CameraName {
    type Err = UnknownCameraName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|camera| camera.as_str() == name)
            .ok_or_else(|| UnknownCameraName(name.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_four_positions_have_names() {
        for camera in CameraName::ALL {
            assert_eq!(camera.to_string().parse(), Ok(camera));
        }
        for name in ["camera", "camera0", "camera5", "Camera1", "camera01"] {
            assert_eq!(
                name.parse::<CameraName>(),
                Err(UnknownCameraName(name.to_owned()))
            );
        }
    }
}
