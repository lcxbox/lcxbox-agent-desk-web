//! Poll a PTY without allowing a surviving descendant to block result delivery.
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub(crate) fn duplicate(fd: Option<RawFd>) -> std::io::Result<OwnedFd> {
    let fd = fd.ok_or_else(|| std::io::Error::other("PTY has no native descriptor"))?;
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(copy) })
    }
}

pub(crate) fn readable(fd: &impl AsRawFd) -> std::io::Result<bool> {
    poll_readable(fd.as_raw_fd(), 50)
}

/// Read what the PTY has ready as one frame. The first read blocks (the
/// caller polled readiness); after it produced bytes, reads continue while
/// more is readable at once and `buffer` has room, so a burst of small writes
/// becomes one frame instead of one per write. No read waits for further
/// output. A first read that produced nothing returns as is (end or error);
/// once bytes were read, a later end, error or empty poll ends the frame and
/// the next call sees it again.
pub(crate) fn read_coalesced(
    reader: &mut dyn std::io::Read,
    fd: RawFd,
    buffer: &mut [u8],
) -> std::io::Result<usize> {
    coalesce(reader, || poll_readable(fd, 0).unwrap_or(false), buffer)
}

fn coalesce(
    reader: &mut dyn std::io::Read,
    mut ready: impl FnMut() -> bool,
    buffer: &mut [u8],
) -> std::io::Result<usize> {
    let mut filled = reader.read(buffer)?;
    if filled == 0 {
        return Ok(0);
    }
    while filled < buffer.len() && ready() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) | Err(_) => break,
            Ok(count) => filled += count,
        }
    }
    Ok(filled)
}

fn poll_readable(fd: RawFd, timeout_ms: libc::c_int) -> std::io::Result<bool> {
    let mut descriptor = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let result = unsafe { libc::poll(&mut descriptor, 1, timeout_ms) };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(error);
    }
    if descriptor.revents & libc::POLLNVAL != 0 {
        return Err(std::io::Error::from_raw_os_error(libc::EBADF));
    }
    Ok(result > 0)
}

#[cfg(test)]
mod tests {
    use super::coalesce;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io::{Error, ErrorKind, Read};
    use std::rc::Rc;

    type Steps = Rc<RefCell<VecDeque<std::io::Result<Vec<u8>>>>>;

    /// Each read returns the next scripted step; the source is ready while a
    /// step remains, as a PTY with buffered output would be.
    struct Script(Steps);

    impl Read for Script {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let mut steps = self.0.borrow_mut();
            match steps.pop_front() {
                None => Ok(0),
                Some(Err(error)) => Err(error),
                Some(Ok(mut data)) => {
                    let count = data.len().min(buffer.len());
                    buffer[..count].copy_from_slice(&data[..count]);
                    if count < data.len() {
                        steps.push_front(Ok(data.split_off(count)));
                    }
                    Ok(count)
                }
            }
        }
    }

    fn script(steps: Vec<std::io::Result<Vec<u8>>>) -> Steps {
        Rc::new(RefCell::new(steps.into()))
    }

    fn frame(steps: &Steps, size: usize) -> std::io::Result<Vec<u8>> {
        let mut buffer = vec![0u8; size];
        let count = coalesce(
            &mut Script(Rc::clone(steps)),
            || !steps.borrow().is_empty(),
            &mut buffer,
        )?;
        buffer.truncate(count);
        Ok(buffer)
    }

    #[test]
    fn small_writes_that_are_ready_become_one_frame() {
        let lines = (0..300)
            .map(|index| format!("line{index}\n").into_bytes())
            .collect::<Vec<_>>();
        let expected = lines.concat();
        let steps = script(lines.into_iter().map(Ok).collect());
        assert_eq!(frame(&steps, 64 * 1024).unwrap(), expected);
        assert_eq!(frame(&steps, 64 * 1024).unwrap(), b"");
    }

    #[test]
    fn a_full_frame_leaves_the_rest_for_the_next_one() {
        let steps = script(vec![Ok(vec![b'a'; 40]), Ok(vec![b'b'; 40])]);
        assert_eq!(
            frame(&steps, 64).unwrap(),
            [vec![b'a'; 40], vec![b'b'; 24]].concat()
        );
        assert_eq!(frame(&steps, 64).unwrap(), vec![b'b'; 16]);
    }

    #[test]
    fn bytes_read_before_an_end_or_error_are_delivered_first() {
        for end in [
            Ok(Vec::new()),
            Err(Error::from_raw_os_error(libc::EIO)),
            Err(Error::from(ErrorKind::Interrupted)),
            Err(Error::from(ErrorKind::WouldBlock)),
        ] {
            let kind = end.as_ref().err().map(Error::kind);
            let steps = script(vec![Ok(b"tail".to_vec()), end]);
            assert_eq!(frame(&steps, 64).unwrap(), b"tail", "{kind:?}");
        }
        let steps = script(vec![Err(Error::from_raw_os_error(libc::EIO))]);
        assert_eq!(
            frame(&steps, 64).unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
    }

    #[test]
    fn a_lone_prompt_is_delivered_without_waiting_for_more() {
        let steps = script(vec![Ok(b"Password: ".to_vec())]);
        assert_eq!(frame(&steps, 64).unwrap(), b"Password: ");
    }

    #[test]
    fn an_always_ready_source_stops_at_a_full_frame() {
        struct Endless;
        impl Read for Endless {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = buffer.len().min(7);
                buffer[..count].fill(b'x');
                Ok(count)
            }
        }
        let mut buffer = vec![0u8; 1000];
        assert_eq!(coalesce(&mut Endless, || true, &mut buffer).unwrap(), 1000);
    }
}
