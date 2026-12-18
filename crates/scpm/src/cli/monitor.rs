//! Terminal presentation for daemon snapshots.
use scpm_api::daemon::{collect_snapshot, render_table};
use std::io::{self, IsTerminal, Write};

/// Runs `scpm daemon top`: one snapshot when `--once` or non-TTY, else a live terminal view.
pub(super) fn run(interval_secs: f64, once: bool) -> io::Result<()> {
    let interactive = !once && cfg!(unix) && io::stdin().is_terminal() && io::stdout().is_terminal();
    if !interactive {
        let snap = collect_snapshot();
        let mut out = io::stdout().lock();
        out.write_all(render_table(&snap).as_bytes())?;
        return out.flush();
    }
    #[cfg(unix)]
    {
        // A float-to-integer cast saturates at the poll limit for very long intervals.
        run_live(((interval_secs * 1000.0) as i32).max(50))
    }
    #[cfg(not(unix))]
    {
        let _ = interval_secs;
        Ok(())
    }
}

#[cfg(unix)]
struct RawModeGuard {
    fd: i32,
    original: libc::termios,
}

#[cfg(unix)]
impl RawModeGuard {
    fn enter() -> Option<Self> {
        use std::os::fd::AsRawFd;
        let fd = io::stdin().as_raw_fd();
        // SAFETY: zeroed termios is initialized immediately by tcgetattr for a TTY fd.
        unsafe {
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut orig) != 0 {
                return None;
            }
            let mut raw = orig;
            // Clear IXON so Ctrl-S cannot freeze terminal writes, and clear ISIG alongside
            // ICANON | ECHO so Ctrl-C delivers 0x03 rather than SIGINT and Drop restores termios.
            raw.c_iflag &= !libc::IXON;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            raw.c_cc[libc::VMIN] = 0;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(RawModeGuard { fd, original: orig })
        }
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        // SAFETY: `self.original` was populated by tcgetattr on `self.fd`.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
        }
    }
}

#[cfg(unix)]
fn run_live(timeout_ms: i32) -> io::Result<()> {
    use std::io::Read;
    use std::os::fd::AsRawFd;

    let _raw = RawModeGuard::enter();
    let stdin = io::stdin();
    let fd = stdin.as_raw_fd();
    loop {
        let snap = collect_snapshot();
        {
            let mut out = io::stdout().lock();
            out.write_all(b"\x1b[2J\x1b[H")?;
            out.write_all(render_table(&snap).as_bytes())?;
            writeln!(out, "\nPress q or Ctrl-C to quit")?;
            out.flush()?;
        }
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: `pfd` points to one valid pollfd struct.
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready > 0 && (pfd.revents & libc::POLLIN) != 0 {
            let mut buf = [0u8; 16];
            match io::stdin().read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if buf[..n].iter().any(|&b| matches!(b, b'q' | b'Q' | 0x1b | 0x03)) {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}
