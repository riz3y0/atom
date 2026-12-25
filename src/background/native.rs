//! Host one interactive Atom on a private PTY. The host drains output even
//! without a viewer. Reattaching requests a fresh frame, never a log replay.
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt},
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
type Result<T> = io::Result<T>;
fn directory() -> Result<PathBuf> {
    let dir = crate::config::data_dir().join("live");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let m = fs::symlink_metadata(&dir)?;
    // SAFETY: geteuid has no preconditions.
    if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "expected a private session directory owned by you",
        ));
    }
    Ok(dir)
}
pub(super) fn run(op: &str, name: &str) -> Result<()> {
    let dir = directory()?;
    let path = dir.join(format!("{name}.sock"));
    if op == "__host" {
        let result = host(&path);
        if let Err(e) = &result {
            println!("{e}")
        }
        return result;
    }
    if op == "attach" {
        return attach(UnixStream::connect(path)?);
    }
    if name == "list" {
        let mut names = vec![];
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|s| s == "sock")
                && let Ok(f) = File::open(path.with_extension("lock"))
                && matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock))
            {
                names.push(path.file_stem().unwrap().to_string_lossy().into_owned());
            }
        }
        names.sort();
        if names.is_empty() {
            println!("No running sessions")
        }
        for n in names {
            println!("{n}")
        }
        return Ok(());
    }
    if crate::config::try_load().map_err(io::Error::other)?.is_none() {
        return Err(io::Error::other(
            "configure a provider first with atom login",
        ));
    }
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["__host", name])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe setsid runs before exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut host = cmd.spawn()?;
    let mut line = String::new();
    BufReader::new(host.stdout.take().unwrap()).read_line(&mut line)?;
    if line.trim() != "ready" {
        return Err(io::Error::other(format!(
            "could not start session · {}",
            line.trim()
        )));
    }
    println!("atom attach {name}  ·  Ctrl+B then d detaches");
    Ok(())
}

fn pty() -> Result<(File, File)> {
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: 32,
        ws_col: 110,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: both descriptors and the size are valid for the call. Each
    // successful descriptor is transferred exactly once to an owning File.
    unsafe {
        if libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
        let pair = (File::from_raw_fd(master), File::from_raw_fd(slave));
        for fd in [master, slave] {
            if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(pair)
    }
}
fn ready(fds: [RawFd; 3]) -> Result<[bool; 3]> {
    let mut set = fds.map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    // SAFETY: set contains exactly three initialized pollfd structures.
    if unsafe { libc::poll(set.as_mut_ptr(), 3, 200) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok([false; 3]);
        }
        return Err(e);
    }
    Ok(set.map(|p| p.revents != 0))
}
struct SocketGuard(PathBuf);
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
fn host(path: &Path) -> Result<()> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.try_lock()
        .map_err(|_| io::Error::other("session already running"))?;
    if path.exists() {
        fs::remove_file(path)?
    }
    let listener = UnixListener::bind(path)?;
    let _socket = SocketGuard(path.to_owned());
    let (mut master, slave) = pty()?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.stdin(slave.try_clone()?)
        .stdout(slave.try_clone()?)
        .stderr(slave);
    // SAFETY: establish the controlling terminal on the child's redirected stdin.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    drop(cmd);
    println!("ready");
    let mut viewer: Option<UnixStream> = None;
    let mut buf = [0; 16384];
    while child.try_wait()?.is_none() {
        let [input, output, join] = ready([
            viewer.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            master.as_raw_fd(),
            listener.as_raw_fd(),
        ])?;
        if input
            && let Some(s) = viewer.as_mut()
            && receive(s, &mut master, &mut buf).is_err()
        {
            viewer = None
        }
        if output {
            let Ok(n) = master.read(&mut buf) else { break };
            if n == 0 {
                break;
            }
            if let Some(s) = viewer.as_mut()
                && s.write_all(&buf[..n]).is_err()
            {
                viewer = None
            }
        }
        if join {
            let (mut s, _) = listener.accept()?;
            s.set_write_timeout(Some(Duration::from_secs(2)))?;
            s.set_read_timeout(Some(Duration::from_secs(2)))?;
            if viewer.is_none() && s.write_all(b"Y").is_ok() {
                viewer = Some(s)
            }
        }
    }
    drop(master);
    child.wait()?;
    Ok(())
}
// A zero length announces the next terminal size. Other frames carry raw input.
fn receive(s: &mut UnixStream, master: &mut File, buf: &mut [u8]) -> Result<()> {
    let mut header = [0; 2];
    s.read_exact(&mut header)?;
    let n = u16::from_be_bytes(header) as usize;
    if n != 0 {
        let bytes = buf
            .get_mut(..n)
            .ok_or_else(|| io::Error::other("oversize input"))?;
        s.read_exact(bytes)?;
        return master.write_all(bytes);
    }
    let mut size = [0; 4];
    s.read_exact(&mut size)?;
    let ws = libc::winsize {
        ws_col: u16::from_be_bytes([size[0], size[1]]),
        ws_row: u16::from_be_bytes([size[2], size[3]]),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: master is live and ws is valid for both synchronous ioctls.
    unsafe {
        let blank = libc::winsize {
            ws_row: ws.ws_row.saturating_add(1),
            ..ws
        };
        libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &blank);
        if libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn attach(mut stream: UnixStream) -> Result<()> {
    let mut ack = [0];
    stream
        .read_exact(&mut ack)
        .map_err(|_| io::Error::other("session already attached or closed"))?;
    if ack != *b"Y" {
        return Err(io::Error::other("invalid session"));
    }
    crate::tui::enter().map_err(io::Error::other)?;
    struct Terminal;
    impl Drop for Terminal {
        fn drop(&mut self) {
            crate::tui::leave()
        }
    }
    let _terminal = Terminal;
    let mut last = None;
    let mut buf = [0; 16384];
    let mut prefix = false;
    loop {
        let (w, h) = crossterm::terminal::size()?;
        if last != Some((w, h)) {
            last = Some((w, h));
            stream.write_all(&[0, 0, (w >> 8) as u8, w as u8, (h >> 8) as u8, h as u8])?;
        }
        let [input, output, _] = ready([0, stream.as_raw_fd(), -1])?;
        if output {
            let n = stream.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let mut out = io::stdout().lock();
            out.write_all(&buf[..n])?;
            out.flush()?;
        }
        if input {
            // Read the descriptor directly so poll sees all pending bytes.
            // SAFETY: fd 0 is borrowed, buf has at least 8192 writable bytes.
            let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), 8192) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let n = n as usize;
            if n == 0 {
                break;
            }
            let mut bytes = Vec::new();
            for &c in &buf[..n] {
                if prefix {
                    prefix = false;
                    if c == b'd' {
                        return Ok(());
                    }
                    bytes.push(2);
                    if c == 2 {
                        continue;
                    }
                }
                if c == 2 { prefix = true } else { bytes.push(c) }
            }
            if !bytes.is_empty() {
                stream.write_all(&(bytes.len() as u16).to_be_bytes())?;
                stream.write_all(&bytes)?;
            }
        }
    }
    Ok(())
}
