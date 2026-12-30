//! Start writing dirty pages while more chunks are being compressed.
//! This is only a head start. Verification and the final sync are unchanged.

use std::{
    fs::OpenOptions,
    io,
    os::fd::AsRawFd,
    panic::resume_unwind,
    path::Path,
    sync::mpsc::{self, SyncSender, TrySendError},
    thread::{self, ScopedJoinHandle},
};

use crate::{
    Failure,
    probe::{Probe, Step},
};

/// Small or very compressible recordings need neither a descriptor nor a thread.
const MIN_IMAGE_BYTES: usize = 16 << 20;

pub(super) fn during<T>(
    path: &Path,
    probe: &dyn Probe,
    write: impl FnOnce(&mut dyn FnMut(usize) -> io::Result<()>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    run(
        || {
            // Reopen the staged inode via its descriptor path. A duplicate
            // would share the file description used for the final sync.
            let file = OpenOptions::new().write(true).open(path)?;
            Ok(move || {
                probe.reached(Step::Writeback)?;
                // SAFETY: the closure owns the open descriptor throughout.
                // Request writeback through EOF without either wait flag.
                let status = unsafe {
                    libc::sync_file_range(file.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE)
                };
                if status == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            })
        },
        write,
    )
}

// A missing kernel feature, a policy restriction or too few resources
// disables the hint for this segment. Storage errors still fail the write.
fn unavailable(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::ENOSYS
                | libc::EOPNOTSUPP
                | libc::EINVAL
                | libc::EPERM
                | libc::EACCES
                | libc::EMFILE
                | libc::ENFILE
                | libc::ENOMEM
                | libc::EAGAIN
                | libc::EINTR
        )
    )
}

type Worker<'a> = (SyncSender<()>, ScopedJoinHandle<'a, io::Result<()>>);

fn finish(worker: Option<Worker<'_>>) -> io::Result<()> {
    let Some((send, handle)) = worker else {
        return Ok(());
    };
    drop(send);
    handle.join().unwrap_or_else(|panic| resume_unwind(panic))
}

fn run<T, F: FnMut() -> io::Result<()> + Send>(
    open: impl FnOnce() -> io::Result<F>,
    write: impl FnOnce(&mut dyn FnMut(usize) -> io::Result<()>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    thread::scope(|scope| {
        // Even if writing panics, the sole sender drops before the scope joins.
        let mut worker: Option<Worker<'_>> = None;
        let mut open = Some(open);
        let written = write(&mut |bytes| {
            if bytes >= MIN_IMAGE_BYTES
                && let Some(open) = open.take()
            {
                let mut request = match open() {
                    Ok(request) => request,
                    Err(error) if unavailable(&error) => return Ok(()),
                    Err(error) => return Err(error),
                };
                let (send, receive) = mpsc::sync_channel(1);
                let started = thread::Builder::new()
                    .name("writeback".into())
                    .spawn_scoped(scope, move || {
                        for () in receive {
                            match request() {
                                Ok(()) => {}
                                Err(error) if unavailable(&error) => break,
                                Err(error) => return Err(error),
                            }
                        }
                        Ok(())
                    });
                // A failed spawn leaves the normal synchronous path intact.
                worker = started.ok().map(|handle| (send, handle));
            }
            // A full queue already has a request that will cover this flush.
            if let Some((send, _)) = &worker
                && let Err(TrySendError::Disconnected(())) = send.try_send(())
            {
                return finish(worker.take());
            }
            Ok(())
        });
        match (written, finish(worker)) {
            (result, Ok(())) => result,
            (Ok(_), Err(error)) => Err(error.into()),
            (Err(write), Err(error)) => Err(format!("{write} (writeback: {error})").into()),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{panic::catch_unwind, time::Duration};

    #[test]
    fn small_files_do_not_open_another_descriptor() {
        run(
            || -> io::Result<fn() -> io::Result<()>> { panic!("opened a small recording") },
            |flush| {
                flush(MIN_IMAGE_BYTES - 1)?;
                Ok(())
            },
        )
        .unwrap();
    }

    #[test]
    fn a_busy_worker_keeps_one_request_and_finishes_it_before_returning() {
        let (began, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let mut count = 0;
        let calls = &mut count;
        let timeout = Duration::from_secs(10);
        run(
            || {
                Ok(move || {
                    *calls += 1;
                    if *calls == 1 {
                        began.send(()).unwrap();
                        wait.recv_timeout(timeout).unwrap();
                    }
                    Ok(())
                })
            },
            |flush| {
                flush(MIN_IMAGE_BYTES)?;
                started.recv_timeout(timeout).unwrap();
                for extra in 1..=64 {
                    flush(MIN_IMAGE_BYTES + extra)?;
                }
                release.send(()).unwrap();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn a_missing_hint_does_not_hide_disk_errors() {
        for (code, optional) in [
            (libc::EOPNOTSUPP, true),
            (libc::EIO, false),
            (libc::ENOSPC, false),
        ] {
            let result = run(
                || Ok(move || Err(io::Error::from_raw_os_error(code))),
                |flush| {
                    flush(MIN_IMAGE_BYTES)?;
                    Ok(())
                },
            );
            if optional {
                result.unwrap();
            } else {
                let error = result.unwrap_err().downcast::<io::Error>().unwrap();
                assert_eq!(error.raw_os_error(), Some(code));
            }
        }
        let no_file = || -> io::Result<fn() -> io::Result<()>> {
            Err(io::Error::from_raw_os_error(libc::EMFILE))
        };
        run(no_file, |flush| {
            flush(MIN_IMAGE_BYTES)?;
            flush(MIN_IMAGE_BYTES * 2)?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_writer_error_keeps_the_worker_error_too() {
        let error = run::<(), _>(
            || Ok(|| Err(io::Error::other("dirty pages"))),
            |flush| {
                flush(MIN_IMAGE_BYTES)?;
                Err("chunk failed".into())
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("dirty pages") && error.contains("chunk failed"),
            "{error}"
        );
    }

    #[test]
    fn unwinding_the_writer_still_releases_and_joins_the_worker() {
        let (finished, read) = mpsc::channel();
        let panic = catch_unwind(|| {
            run::<(), _>(
                || {
                    Ok(move || {
                        finished.send(()).unwrap();
                        Ok(())
                    })
                },
                |flush| {
                    flush(MIN_IMAGE_BYTES)?;
                    panic!("writer stopped");
                },
            )
        });
        assert!(panic.is_err());
        read.try_recv().unwrap();
    }
}
