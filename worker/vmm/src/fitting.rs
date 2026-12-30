use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use virtax_host_module::MemoryName;
use virtax_machine::{
    BlockName, By, HostFile, Machine, NetName, NoTap, ServedName, ServerName, WrongFittings,
};

use crate::assets::{Assets, SeenName};
use crate::proto;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TapName(String);

impl TapName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for TapName {
    fn from(name: String) -> Self {
        Self(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Largest(u16);

impl Largest {
    pub const USUAL: Self = Self(1500);
    const LEAST: u16 = 68;

    pub fn bytes(self) -> u16 {
        self.0
    }
}

impl TryFrom<u32> for Largest {
    type Error = Unreadable;

    fn try_from(bytes: u32) -> Result<Self, Unreadable> {
        u16::try_from(bytes)
            .ok()
            .filter(|bytes| *bytes >= Self::LEAST)
            .map(Self)
            .ok_or(Unreadable::Largest(bytes))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tap {
    pub tap: TapName,
    pub largest: Largest,
}

/// What the vmm runs for a device a program of the worker's serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub served: ServedName,
    pub by: ServerName,
    /// The virtio device it is, by its number in the specification.
    pub device: u16,
    pub command: Vec<String>,
    pub queues: Option<u16>,
    pub queue_size: Option<u16>,
    pub stateless: bool,
    /// Where the program waits while its machine restarts itself.
    pub stays: Stays,
}

/// A device program between two runs of its machine: one that restarts itself
/// finds its devices as a host's own are after a reboot, never switched off.
/// The program is taken from here at the next start, or ends with this.
#[derive(Clone, Default)]
pub struct Stays(Arc<Mutex<Option<Box<dyn std::any::Any + Send>>>>);

impl Stays {
    pub fn keep(&self, program: Box<dyn std::any::Any + Send>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(program);
    }

    pub fn take(&self) -> Option<Box<dyn std::any::Any + Send>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl std::fmt::Debug for Stays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Stays")
    }
}

/// Two servers are the same whatever waits in either.
impl PartialEq for Stays {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Stays {}

impl TryFrom<proto::Server> for Server {
    type Error = Unreadable;

    fn try_from(server: proto::Server) -> Result<Self, Unreadable> {
        let of = |value: u32| {
            u16::try_from(value)
                .ok()
                .filter(|value| *value > 0)
                .ok_or_else(|| Unreadable::Server {
                    by: server.by.clone(),
                    value,
                })
        };
        Ok(Self {
            device: of(server.device)?,
            queues: server.queues.map(of).transpose()?,
            queue_size: server.queue_size.map(of).transpose()?,
            served: server.served.into(),
            by: server.by.clone().into(),
            command: server.command,
            stateless: server.stateless,
            stays: Stays::default(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Boot {
    Kernel {
        kernel: HostFile,
        command_line: String,
        initramfs: Option<HostFile>,
    },
    Firmware {
        firmware: HostFile,
    },
}

impl Boot {
    fn by(&self) -> By {
        match self {
            Self::Kernel { .. } => By::Kernel,
            Self::Firmware { .. } => By::Firmware,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fittings {
    pub boot: Boot,
    pub taps: BTreeMap<NetName, Tap>,
    pub memory: Option<MemoryName>,
    pub files: BTreeMap<BlockName, HostFile>,
    pub state: Option<Saved>,
    pub seen: Option<SeenFile>,
    pub assets: Option<Assets>,
    /// arm64: the machine's interrupt controller, gic-v3 unless said.
    pub interrupt_controller: InterruptController,
    pub servers: BTreeMap<ServedName, Server>,
}

pub use crate::proto::saved::InterruptController;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenFile {
    pub assets: SeenName,
    pub file: PathBuf,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Saved(pub Vec<u8>);

impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Saved({} bytes)", self.0.len())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Unreadable {
    #[error("the fittings say nothing of what the machine starts from")]
    NoBoot,
    #[error("the assets name no directory")]
    NoAssets,
    #[error(transparent)]
    Memory(#[from] virtax_host_module::BadName),
    #[error(transparent)]
    Seen(#[from] crate::assets::seen::NotAName),
    #[error("a net carries packets of 68 to 65535 bytes, not {0}")]
    Largest(u32),
    #[error("the device program {by} has a number out of range: {value}")]
    Server { by: String, value: u32 },
}

impl TryFrom<proto::Fittings> for Fittings {
    type Error = Unreadable;

    fn try_from(fittings: proto::Fittings) -> Result<Self, Unreadable> {
        let interrupt_controller = fittings.interrupt_controller();
        let boot = match fittings.boot.ok_or(Unreadable::NoBoot)? {
            proto::fittings::Boot::Kernel(kernel) => Boot::Kernel {
                kernel: kernel.kernel.into(),
                command_line: kernel.command_line,
                initramfs: kernel.initramfs.map(HostFile::from),
            },
            proto::fittings::Boot::Firmware(firmware) => Boot::Firmware {
                firmware: firmware.firmware.into(),
            },
        };
        Ok(Self {
            boot,
            taps: fittings
                .taps
                .into_iter()
                .map(|tap| {
                    let largest = tap.largest.map_or(Ok(Largest::USUAL), Largest::try_from)?;
                    Ok((
                        NetName::from(tap.net),
                        Tap {
                            tap: TapName(tap.tap),
                            largest,
                        },
                    ))
                })
                .collect::<Result<_, Unreadable>>()?,
            memory: fittings.memory.map(MemoryName::try_from).transpose()?,
            files: fittings
                .files
                .into_iter()
                .map(|file| (BlockName::from(file.block), HostFile::from(file.file)))
                .collect(),
            state: fittings.state.map(|state| Saved(state.bytes)),
            seen: fittings
                .seen
                .map(|seen| -> Result<_, Unreadable> {
                    Ok(SeenFile {
                        assets: seen.assets.parse()?,
                        file: PathBuf::from(seen.file),
                    })
                })
                .transpose()?,
            assets: fittings
                .assets
                .map(|assets| {
                    if assets.from.is_empty() {
                        return Err(Unreadable::NoAssets);
                    }
                    Ok(Assets {
                        from: assets.from.into_iter().map(PathBuf::from).collect(),
                    })
                })
                .transpose()?,
            interrupt_controller,
            servers: fittings
                .servers
                .into_iter()
                .map(|server| {
                    let server = Server::try_from(server)?;
                    Ok((server.served.clone(), server))
                })
                .collect::<Result<_, Unreadable>>()?,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Mismatch {
    #[error(transparent)]
    NoTap(NoTap),
    #[error(transparent)]
    WrongFittings(WrongFittings),
    #[error("the machine's device {served} is served by {by}, and the vmm is handed nothing to run for it")]
    NoServer { served: ServedName, by: ServerName },
}

impl Fittings {
    pub fn suit(&self, machine: &Machine) -> Result<(), Mismatch> {
        if let Some(net) = machine
            .nets
            .iter()
            .find(|net| !self.taps.contains_key(&net.name))
        {
            return Err(Mismatch::NoTap(NoTap {
                net: net.name.clone(),
            }));
        }
        if let Some(served) = machine.served.iter().find(|served| {
            self.servers
                .get(&served.name)
                .is_none_or(|server| server.by != served.by)
        }) {
            return Err(Mismatch::NoServer {
                served: served.name.clone(),
                by: served.by.clone(),
            });
        }
        if self.boot.by() != machine.boot.by {
            return Err(Mismatch::WrongFittings(WrongFittings));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tap(largest: Option<u32>) -> proto::Fittings {
        proto::Fittings {
            boot: Some(proto::fittings::Boot::Kernel(proto::KernelBoot {
                kernel: "/kernel".into(),
                command_line: String::new(),
                initramfs: None,
            })),
            taps: vec![proto::Tap {
                net: "eth0".into(),
                tap: "tap0".into(),
                largest,
            }],
            ..Default::default()
        }
    }

    fn largest(fittings: proto::Fittings) -> Result<Largest, Unreadable> {
        Fittings::try_from(fittings).map(|fittings| fittings.taps[&NetName::from("eth0")].largest)
    }

    #[test]
    fn a_net_carries_1500_bytes_unless_told() {
        assert_eq!(largest(tap(None)).ok(), Some(Largest::USUAL));
        assert_eq!(
            largest(tap(Some(9000))).ok().map(Largest::bytes),
            Some(9000)
        );
    }

    #[test]
    fn a_largest_packet_out_of_range_is_refused() {
        for bytes in [0, 67, 65536] {
            assert!(
                matches!(largest(tap(Some(bytes))), Err(Unreadable::Largest(got)) if got == bytes)
            );
        }
    }
}
