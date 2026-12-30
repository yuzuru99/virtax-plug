//! What the device programs share: a socket each is told things at while it
//! runs, and a small way to write a state and read it back.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};

use anyhow::Context;
use virtax_device::Waker;

/// Where the device programs of this host listen, by program.
pub const PLACE: &str = "/run/virtax/devices";

/// The socket of the device `device` of the machine `machine`, served by
/// `program`.
pub fn socket(program: &str, machine: &str, device: &str) -> PathBuf {
    Path::new(PLACE)
        .join(program)
        .join(format!("{machine}.{device}.sock"))
}

/// A line said to a device, and where its answer goes.
pub struct Said {
    pub line: String,
    answer: Sender<String>,
}

impl Said {
    pub fn answer(self, answer: impl Into<String>) {
        let _ = self.answer.send(answer.into());
    }
}

/// A socket taken away with the device that listens at it.
pub struct Listening(PathBuf);

impl Drop for Listening {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Listens at `path`, owner only, and gives each connection to `each` on a
/// thread of its own.
pub fn listen(
    path: &Path,
    each: impl Fn(UnixStream) + Clone + Send + 'static,
) -> anyhow::Result<Listening> {
    use std::os::unix::fs::PermissionsExt;
    let place = path.parent().context("the socket has a directory")?;
    std::fs::create_dir_all(place)?;
    let _ = std::fs::remove_file(path);
    let listener =
        UnixListener::bind(path).with_context(|| format!("cannot listen at {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let each = each.clone();
            std::thread::spawn(move || each(stream));
        }
    });
    Ok(Listening(path.to_owned()))
}

/// Listens at `path` for lines, each answered with one: what is said is
/// received by the device when `waker` wakes it.
pub fn told(path: &Path, waker: Waker) -> anyhow::Result<(Listening, Receiver<Said>)> {
    let (saying, said) = channel();
    let listening = listen(path, move |stream| {
        let _ = converse(&stream, &saying, &waker);
    })?;
    Ok((listening, said))
}

fn converse(stream: &UnixStream, saying: &Sender<Said>, waker: &Waker) -> anyhow::Result<()> {
    for line in BufReader::new(stream).lines() {
        let (answer, answered) = channel();
        saying.send(Said {
            line: line?,
            answer,
        })?;
        waker.wake();
        writeln!(&mut &*stream, "{}", answered.recv()?)?;
    }
    Ok(())
}

/// Says `line` to the device that listens at `path`, and gives its answer.
pub fn tell(path: &Path, line: &str) -> anyhow::Result<String> {
    let mut stream = UnixStream::connect(path)
        .with_context(|| format!("no device listens at {}", path.display()))?;
    writeln!(stream, "{line}")?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer)?;
    Ok(answer.trim_end().to_owned())
}

/// A state being written.
#[derive(Default)]
pub struct Out(pub Vec<u8>);

impl Out {
    pub fn u32(&mut self, value: u32) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn u64(&mut self, value: u64) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.u32(u32::try_from(bytes.len()).unwrap_or(u32::MAX));
        self.0.extend_from_slice(bytes);
        self
    }
}

/// A state being read back.
pub struct In<'a>(pub &'a [u8]);

impl<'a> In<'a> {
    fn take<const N: usize>(&mut self) -> anyhow::Result<[u8; N]> {
        let (taken, left) = self
            .0
            .split_first_chunk::<N>()
            .context("the state is cut short")?;
        self.0 = left;
        Ok(*taken)
    }

    pub fn u32(&mut self) -> anyhow::Result<u32> {
        Ok(u32::from_le_bytes(self.take()?))
    }

    pub fn u64(&mut self) -> anyhow::Result<u64> {
        Ok(u64::from_le_bytes(self.take()?))
    }

    pub fn bytes(&mut self) -> anyhow::Result<&'a [u8]> {
        let size = self.u32()? as usize;
        let (taken, left) = self
            .0
            .split_at_checked(size)
            .context("the state is cut short")?;
        self.0 = left;
        Ok(taken)
    }

    /// Nothing is left of the state.
    pub fn done(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.0.is_empty(),
            "the state has {} bytes more than it says",
            self.0.len()
        );
        Ok(())
    }
}
