use serde::{Deserialize, Serialize};

/// Nanoseconds of the host's monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HostNanos(pub u64);

/// Nanoseconds of the clock that stamps frames in a camera or frame grabber.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeviceNanos(pub u64);

/// Stores a time that has not happened yet as `0`, as the log format does.
pub(crate) mod zero_is_none {
    use super::HostNanos;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        time: &Option<HostNanos>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        time.unwrap_or(HostNanos(0)).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<HostNanos>, D::Error> {
        let time = HostNanos::deserialize(deserializer)?;
        Ok((time.0 != 0).then_some(time))
    }
}

/// Stores a duration as seconds.
pub(crate) mod seconds {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
        duration.as_secs_f64().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
        Duration::try_from_secs_f64(f64::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}
