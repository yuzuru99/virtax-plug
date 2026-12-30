//! What is kept of a device between two programs that are it: which queues
//! ran, the tickets left open, the device's time, and its own state.

use anyhow::Context;

const MAGIC: [u8; 4] = *b"vxdv";
const VERSION: u16 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    /// The queues that ran, by their number.
    pub running: Vec<u16>,
    /// The tickets open, in the order they were taken.
    pub open: Vec<u32>,
    /// The device's time, in nanoseconds.
    pub now: u64,
    /// When the device is to be woken, in its time.
    pub wake: Option<u64>,
    pub device: Vec<u8>,
}

impl State {
    pub fn write(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(40 + 4 * self.open.len() + self.device.len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&(self.running.len() as u16).to_le_bytes());
        for queue in &self.running {
            out.extend_from_slice(&queue.to_le_bytes());
        }
        out.extend_from_slice(&(self.open.len() as u32).to_le_bytes());
        for ticket in &self.open {
            out.extend_from_slice(&ticket.to_le_bytes());
        }
        out.extend_from_slice(&self.now.to_le_bytes());
        out.extend_from_slice(&self.wake.unwrap_or(u64::MAX).to_le_bytes());
        out.extend_from_slice(&(self.device.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.device);
        out
    }

    pub fn read(bytes: &[u8]) -> anyhow::Result<Self> {
        let mut left = Left(bytes);
        anyhow::ensure!(
            left.take::<4>()? == MAGIC,
            "this is no state of a device made with virtax-device"
        );
        let version = u16::from_le_bytes(left.take()?);
        anyhow::ensure!(
            version == VERSION,
            "the state is of version {version}, and this device reads version {VERSION}"
        );
        let running = (0..u16::from_le_bytes(left.take()?))
            .map(|_| Ok(u16::from_le_bytes(left.take()?)))
            .collect::<anyhow::Result<_>>()?;
        let open = (0..u32::from_le_bytes(left.take()?))
            .map(|_| Ok(u32::from_le_bytes(left.take()?)))
            .collect::<anyhow::Result<_>>()?;
        let now = u64::from_le_bytes(left.take()?);
        let wake = Some(u64::from_le_bytes(left.take()?)).filter(|wake| *wake != u64::MAX);
        let size = usize::try_from(u32::from_le_bytes(left.take()?))?;
        anyhow::ensure!(left.0.len() == size, "the state is cut short or too long");
        Ok(Self {
            running,
            open,
            now,
            wake,
            device: left.0.to_vec(),
        })
    }
}

struct Left<'a>(&'a [u8]);

impl Left<'_> {
    fn take<const N: usize>(&mut self) -> anyhow::Result<[u8; N]> {
        let (taken, left) = self
            .0
            .split_first_chunk::<N>()
            .context("the state is cut short")?;
        self.0 = left;
        Ok(*taken)
    }
}

#[cfg(test)]
mod tests {
    use super::State;

    fn state() -> State {
        State {
            running: vec![0, 2],
            open: vec![7, 0x2_0003],
            now: 5,
            wake: Some(9),
            device: b"own".to_vec(),
        }
    }

    #[test]
    fn a_state_reads_back_as_it_was_written() {
        for state in [state(), State::default()] {
            assert_eq!(State::read(&state.write()).expect("read"), state);
        }
    }

    #[test]
    fn a_state_cut_anywhere_is_refused() {
        let whole = state().write();
        for end in 0..whole.len() {
            assert!(State::read(&whole[..end]).is_err(), "cut at {end}");
        }
        let mut longer = whole;
        longer.push(0);
        assert!(State::read(&longer).is_err());
    }
}
