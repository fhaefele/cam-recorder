//! Optional software timings for the two processes sharing the image pool.
//! Normal builds have no clock reads, environment lookup or socket. Even in
//! a measurement build, never do discovery or wait for a reader during cleanup.

#[cfg(cam_recorder_timing)]
mod trace {
    use std::{
        env,
        io::Write,
        os::{
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixDatagram},
        },
        sync::OnceLock,
    };

    static OUTPUT: OnceLock<UnixDatagram> = OnceLock::new();

    pub(super) fn init() {
        let Some(name) = env::var_os("CAM_RECORDER_TIMING").filter(|s| !s.is_empty()) else {
            return;
        };
        let Ok(address) = SocketAddr::from_abstract_name(name.as_encoded_bytes()) else {
            return;
        };
        let Ok(output) = UnixDatagram::unbound() else {
            return;
        };
        if output.set_nonblocking(true).is_ok() && output.connect_addr(&address).is_ok() {
            let _ = OUTPUT.set(output);
        }
    }

    pub(super) fn now() -> u64 {
        use rustix::time::{ClockId, clock_gettime};
        let now = clock_gettime(ClockId::Monotonic);
        now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
    }

    pub(super) fn report(
        start: u64,
        phase: &'static str,
        channel: Option<u32>,
        success: Option<bool>,
    ) {
        let Some(output) = OUTPUT.get() else {
            return;
        };
        let end = now();
        // Fixed labels only. No path, serial, user data or error text. Losing
        // a measurement is preferable to delaying a stop or changing its result.
        let mut bytes = [0; 128];
        let mut line = &mut bytes[..];
        let status = match success {
            Some(true) => "ok",
            Some(false) => "error",
            None => "-",
        };
        let result = match channel {
            Some(id) => writeln!(line, "{start}\t{end}\t{phase}\t{id}\t{status}"),
            None => writeln!(line, "{start}\t{end}\t{phase}\t-\t{status}"),
        };
        if result.is_ok() {
            let remaining = line.len();
            let _ = output.send(&bytes[..bytes.len() - remaining]);
        }
    }
}

/// Call during initialization, before the pool or the cameras are opened.
#[inline]
pub fn init() {
    #[cfg(cam_recorder_timing)]
    trace::init();
}

pub struct Phase {
    #[cfg(cam_recorder_timing)]
    start: u64,
}

impl Phase {
    #[inline]
    pub fn start() -> Self {
        Self {
            #[cfg(cam_recorder_timing)]
            start: trace::now(),
        }
    }

    #[inline]
    pub fn end(self, phase: &'static str, channel: Option<u32>, success: Option<bool>) {
        #[cfg(cam_recorder_timing)]
        trace::report(self.start, phase, channel, success);
        #[cfg(not(cam_recorder_timing))]
        let _ = (phase, channel, success);
    }
}

/// Time a single fallible operation. Keep its result, including the original error.
#[inline]
pub fn measure<T, E>(
    phase: &'static str,
    channel: Option<u32>,
    call: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let timing = Phase::start();
    let result = call();
    timing.end(phase, channel, Some(result.is_ok()));
    result
}
