//! A bounded, lockstep process transport of JSON lines or length-prefixed frames.
use super::{Failure, cleanup};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::fd::{AsFd, AsRawFd},
    process::{Child, ChildStdin, ChildStdout},
    time::{Duration, Instant},
};

pub struct Stream {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    wall: Duration,
    max_output: usize,
}

fn nonblocking(fd: &impl AsFd) -> Result<(), Failure> {
    // SAFETY: the pipe is owned and remains open during this call.
    if unsafe { libc::fcntl(fd.as_fd().as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(Failure::Setup);
    }
    Ok(())
}

fn ready(fd: &impl AsFd, events: i16, until: Instant) -> Result<(), Failure> {
    let mut poll = libc::pollfd {
        fd: fd.as_fd().as_raw_fd(),
        events,
        revents: 0,
    };
    loop {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Failure::WallTimeout);
        }
        let millis = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: poll points at one initialized descriptor.
        match unsafe { libc::poll(&mut poll, 1, millis) } {
            n if n > 0 => return Ok(()),
            0 => continue,
            _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => (),
            _ => return Err(Failure::Exit),
        }
    }
}

impl Stream {
    /// Wrap an already-spawned child whose stdin and stdout are piped.
    pub fn from_pipes(
        mut child: Child,
        wall: Duration,
        max_output: usize,
    ) -> Result<Self, Failure> {
        let pipes = (|| {
            let input = child.stdin.take().ok_or(Failure::Setup)?;
            let output = child.stdout.take().ok_or(Failure::Setup)?;
            nonblocking(&input)?;
            nonblocking(&output)?;
            Ok((input, output))
        })();
        let (input, output) = match pipes {
            Ok(pipes) => pipes,
            Err(error) => {
                let pid = child.id() as i32;
                cleanup(&mut child, pid, false);
                return Err(error);
            }
        };
        Ok(Self {
            child,
            input: Some(input),
            output: BufReader::new(output),
            wall,
            max_output,
        })
    }

    /// Read one newline-delimited frame before `timeout` elapses.
    pub fn read_line_within(
        &mut self,
        response: &mut Vec<u8>,
        timeout: Duration,
    ) -> Result<(), Failure> {
        self.read_line(response, Instant::now() + timeout)
    }

    fn read_line(&mut self, response: &mut Vec<u8>, until: Instant) -> Result<(), Failure> {
        response.clear();
        loop {
            let cap = self.max_output + 1 - response.len();
            match (&mut self.output)
                .take(cap as u64)
                .read_until(b'\n', response)
            {
                _ if response.len() > self.max_output => return Err(Failure::OutputLimit),
                Ok(_) if response.ends_with(b"\n") => return Ok(()),
                Ok(_) => return Err(Failure::Exit),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    ready(self.output.get_ref(), libc::POLLIN, until)?;
                }
                Err(_) => return Err(Failure::Exit),
            }
        }
    }

    /// Send one request line and read one response line before `timeout` elapses.
    pub fn exchange_within(
        &mut self,
        line: &[u8],
        response: &mut Vec<u8>,
        timeout: Duration,
    ) -> Result<(), Failure> {
        let until = Instant::now() + timeout;
        self.send(line, until)?;
        self.read_line(response, until)
    }

    /// Send one length-prefixed frame and read the body of one length-prefixed
    /// reply of at most `max_reply` bytes before `timeout` elapses. The length
    /// is a little-endian `u32`.
    pub fn exchange_frame(
        &mut self,
        frame: &[u8],
        reply: &mut Vec<u8>,
        max_reply: usize,
        timeout: Duration,
    ) -> Result<(), Failure> {
        let until = Instant::now() + timeout;
        self.send(frame, until)?;
        let mut len = [0; 4];
        self.read_exact(&mut len, until)?;
        let len = u32::from_le_bytes(len) as usize;
        if len > max_reply {
            return Err(Failure::OutputLimit);
        }
        reply.resize(len, 0);
        self.read_exact(reply, until)
    }

    fn send(&mut self, mut bytes: &[u8], until: Instant) -> Result<(), Failure> {
        let input = self.input.as_mut().ok_or(Failure::Setup)?;
        while !bytes.is_empty() {
            ready(input, libc::POLLOUT, until)?;
            match input.write(bytes) {
                Ok(n) if n > 0 => bytes = &bytes[n..],
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
                _ => return Err(Failure::Exit),
            }
        }
        Ok(())
    }

    fn read_exact(&mut self, mut buffer: &mut [u8], until: Instant) -> Result<(), Failure> {
        while !buffer.is_empty() {
            match self.output.read(buffer) {
                Ok(0) => return Err(Failure::Exit),
                Ok(n) => buffer = &mut buffer[n..],
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    ready(self.output.get_ref(), libc::POLLIN, until)?;
                }
                Err(_) => return Err(Failure::Exit),
            }
        }
        Ok(())
    }

    /// The child's largest resident set so far.
    pub fn peak_rss_kib(&self) -> Option<u64> {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id())).ok()?;
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))?;
        line.trim().strip_suffix(" kB")?.trim().parse().ok()
    }

    pub fn finish(mut self) -> Result<(), Failure> {
        drop(self.input.take());
        let until = Instant::now() + self.wall;
        loop {
            match self.output.fill_buf() {
                Ok([]) => break,
                Ok(_) => return Err(Failure::OutputInvalid),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    ready(self.output.get_ref(), libc::POLLIN, until)?;
                }
                Err(_) => return Err(Failure::Exit),
            }
        }
        while Instant::now() < until {
            if let Some(status) = self.child.try_wait().map_err(|_| Failure::Exit)? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(Failure::Exit)
                };
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(Failure::WallTimeout)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let pid = self.child.id() as i32;
            cleanup(&mut self.child, pid, false);
        }
    }
}
