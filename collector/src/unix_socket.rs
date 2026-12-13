//! Shared non-blocking AF_UNIX client transport with `SO_PEERCRED` UID verification,
//! single-deadline polling, and bounded WebSocket configuration (shared by Rex and Codex).

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Instant;
use tungstenite::protocol::WebSocketConfig;

/// Poll a single file descriptor for `events` until ready or `deadline` expires.
pub fn poll_fd(fd: RawFd, events: libc::c_short, deadline: Instant) -> io::Result<()> {
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline exceeded"));
        }
        let ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid stack pointer to one pollfd.
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc > 0 {
            return Ok(());
        }
        if rc == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "poll timed out"));
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Verify via `SO_PEERCRED` that the connected Unix socket peer runs under our exact UID.
pub fn verify_peer_uid(fd: RawFd) -> io::Result<()> {
    // SAFETY: zero-initialized `libc::ucred` is valid to pass to `getsockopt(SO_PEERCRED)`.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid stack pointers matching `SO_PEERCRED`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if (len as usize) < std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "short SO_PEERCRED",
        ));
    }
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let expected = unsafe { libc::getuid() };
    if cred.uid != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "peer uid mismatch",
        ));
    }
    Ok(())
}

/// Non-blocking `AF_UNIX` connect governed by a single monotonic `deadline`, verifying `SO_PEERCRED`.
pub fn connect_unix_nonblocking(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid socket path",
        ));
    }
    // SAFETY: zero-initialized sockaddr_un is valid for AF_UNIX.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path too long",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }

    // SAFETY: creating a non-blocking close-on-exec Unix stream socket.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // Wrap immediately so any early return closes `fd` cleanly.
    // SAFETY: `fd` is a newly created valid socket file descriptor owned exclusively here.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };

    let addr_len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    // SAFETY: `addr` and `addr_len` point to our initialized sockaddr_un.
    let rc = unsafe {
        libc::connect(
            stream.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            addr_len,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        let code = err.raw_os_error();
        if code != Some(libc::EINPROGRESS) && code != Some(libc::EAGAIN) {
            return Err(err);
        }
        poll_fd(stream.as_raw_fd(), libc::POLLOUT, deadline)?;
        let mut so_err: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: querying SO_ERROR into stack integer `so_err`.
        let g = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut so_err as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        if g != 0 {
            return Err(io::Error::last_os_error());
        }
        if so_err != 0 {
            return Err(io::Error::from_raw_os_error(so_err));
        }
    }
    verify_peer_uid(stream.as_raw_fd())?;
    Ok(stream)
}

/// Non-blocking `UnixStream` wrapper governed by one monotonic deadline across every read/write.
pub struct DeadlineStream {
    inner: UnixStream,
    deadline: Instant,
}

impl DeadlineStream {
    pub fn new(inner: UnixStream, deadline: Instant) -> Self {
        Self { inner, deadline }
    }

    pub fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = deadline;
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if Instant::now() >= self.deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline exceeded"));
            }
            match self.inner.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_fd(self.inner.as_raw_fd(), libc::POLLIN, self.deadline)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => return r,
            }
        }
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            if Instant::now() >= self.deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline exceeded"));
            }
            match self.inner.write(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_fd(self.inner.as_raw_fd(), libc::POLLOUT, self.deadline)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => return r,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Construct a bounded tungstenite `WebSocketConfig` capping both frame and message sizes.
pub fn ws_config(max_message_bytes: usize) -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(max_message_bytes),
        max_frame_size: Some(max_message_bytes),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::unique_test_dir;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    #[test]
    fn connect_verifies_same_uid_peercred_and_reads_with_deadline() {
        let dir = unique_test_dir("au-unix-peercred");
        let sock = dir.join("ok.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let t = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let _ = conn.write_all(b"pong");
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        let stream =
            connect_unix_nonblocking(&sock, deadline).expect("same-uid connect should succeed");
        verify_peer_uid(stream.as_raw_fd()).expect("SO_PEERCRED should match getuid");
        let mut ds = DeadlineStream::new(stream, deadline);
        let mut buf = [0u8; 4];
        ds.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"pong");
        t.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stalled_peer_honors_single_deadline() {
        let dir = unique_test_dir("au-unix-stall");
        let sock = dir.join("stall.sock");
        let _listener = UnixListener::bind(&sock).unwrap();

        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(45);
        let stream = connect_unix_nonblocking(&sock, deadline).unwrap();
        let mut ds = DeadlineStream::new(stream, deadline);
        let mut buf = [0u8; 16];
        let err = ds.read(&mut buf).unwrap_err();
        let elapsed = t0.elapsed();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            elapsed < Duration::from_millis(150),
            "deadline read took {elapsed:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
