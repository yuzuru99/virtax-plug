//! The programs of this host that serve a device of a machine: each one a
//! file, `NAME.toml`, which says what the device is and how the program is
//! run, in the directory of the host's own or in that of the release's. A
//! machine names a program; the cluster places it, and moves it, only where
//! the worker has the program.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Context;
use serde::Deserialize;
use virtax_vmm as vmm;

/// Where a host's own device programs are listed, unless the worker is told.
pub const PLACE: &str = "/etc/virtax/devices";

/// Where those a release brings are listed, beside what else it brings for
/// machines: the installer lays a release's files there whole. A host's own
/// program of the same name goes before one of these.
pub const BROUGHT: &str = "/usr/share/virtax/guest/devices";

/// A virtio device by its number in the specification, or by the name it is
/// known by.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum Which {
    Number(u16),
    Name(String),
}

/// The devices of the virtio specification a program can be said to be by
/// name.
const NAMED: &[(&str, u16)] = &[
    ("net", 1),
    ("block", 2),
    ("console", 3),
    ("rng", 4),
    ("scsi", 8),
    ("9p", 9),
    ("gpu", 16),
    ("input", 18),
    ("crypto", 20),
    ("sound", 25),
    ("fs", 26),
    ("i2c", 34),
    ("can", 36),
    ("gpio", 41),
];

impl Which {
    fn number(&self) -> anyhow::Result<u16> {
        match self {
            Self::Number(number) => Ok(*number),
            Self::Name(name) => NAMED
                .iter()
                .find(|(named, _)| named == name)
                .map(|(_, number)| *number)
                .with_context(|| {
                    let known: Vec<&str> = NAMED.iter().map(|(name, _)| *name).collect();
                    format!(
                        "{name} is no virtio device known by name: say one of {}, or its number",
                        known.join(", ")
                    )
                }),
        }
    }
}

/// A device program as its file says it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Listed {
    device: Which,
    command: Vec<String>,
    #[serde(default)]
    queues: Option<u16>,
    #[serde(default)]
    queue_size: Option<u16>,
    #[serde(default)]
    stateless: bool,
}

/// The directories of a host's device programs, the first to be asked first.
/// They are read each time they are asked, so that a program put there is had
/// without the worker being started again.
#[derive(Debug, Clone)]
pub struct Programs {
    places: Vec<PathBuf>,
    /// The files last found wrong and why, so that each is said once.
    said: Arc<Mutex<BTreeMap<PathBuf, String>>>,
}

impl From<PathBuf> for Programs {
    fn from(place: PathBuf) -> Self {
        Self::from(vec![place])
    }
}

impl From<Vec<PathBuf>> for Programs {
    fn from(places: Vec<PathBuf>) -> Self {
        Self {
            places,
            said: Arc::default(),
        }
    }
}

impl Default for Programs {
    fn default() -> Self {
        Self::from(vec![PathBuf::from(PLACE), PathBuf::from(BROUGHT)])
    }
}

impl Programs {
    fn listed(&self) -> BTreeMap<String, (u16, Listed)> {
        let files = self
            .places
            .iter()
            .filter_map(|place| std::fs::read_dir(place).ok())
            .flatten();
        let mut wrong = BTreeMap::new();
        let mut listed = BTreeMap::new();
        for path in files.filter_map(|file| file.ok().map(|file| file.path())) {
            let Some(name) = name_of(&path) else {
                continue;
            };
            match read(&path) {
                Ok(program) => {
                    listed.entry(name).or_insert(program);
                }
                Err(error) => {
                    wrong.insert(path, format!("{error:#}"));
                }
            }
        }
        let mut said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        for (path, why) in &wrong {
            if said.get(path) != Some(why) {
                tracing::warn!(path = %path.display(), "a device program is not had: {why}");
            }
        }
        *said = wrong;
        listed
    }

    /// The names of the programs this host has, as the worker tells the
    /// cluster.
    pub fn names(&self) -> Vec<String> {
        self.listed().into_keys().collect()
    }

    /// What a vmm runs for the machine's device `served`, served by `by`.
    pub fn server(&self, served: &str, by: &str) -> anyhow::Result<vmm::Server> {
        let (device, program) = self.listed().remove(by).with_context(|| {
            let places: Vec<String> = self
                .places
                .iter()
                .map(|place| place.display().to_string())
                .collect();
            format!(
                "this worker has no device program {by}: there is no {by}.toml it can read in {}",
                places.join(" or ")
            )
        })?;
        Ok(vmm::Server {
            served: served.to_owned(),
            by: by.to_owned(),
            device: u32::from(device),
            command: program.command,
            queues: program.queues.map(u32::from),
            queue_size: program.queue_size.map(u32::from),
            stateless: program.stateless,
        })
    }
}

fn name_of(path: &Path) -> Option<String> {
    (path.extension()? == "toml").then_some(())?;
    Some(path.file_stem()?.to_str()?.to_owned())
}

fn read(path: &Path) -> anyhow::Result<(u16, Listed)> {
    let text = std::fs::read_to_string(path)?;
    let listed: Listed = toml::from_str(&text)?;
    let device = listed.device.number()?;
    let program = listed
        .command
        .first()
        .context("its command names no program")?;
    anyhow::ensure!(
        Path::new(program).is_absolute(),
        "its command starts with {program}, and a program is named by its whole path"
    );
    let has = |what: &str| listed.command.iter().any(|word| word.contains(what));
    anyhow::ensure!(
        has("{fd}") != has("{socket}"),
        "its command says where the vmm's session is by one of {{fd}} and {{socket}}"
    );
    Ok((device, listed))
}

#[cfg(test)]
mod tests {
    use super::Programs;

    fn with(files: &[(&str, &str)]) -> (tempfile::TempDir, Programs) {
        let place = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(place.path().join(name), text).unwrap();
        }
        let programs = Programs::from(place.path().to_owned());
        (place, programs)
    }

    #[test]
    fn a_host_has_each_program_its_directory_lists_and_can_read() {
        let (_place, programs) = with(&[
            (
                "screen.toml",
                "device = \"gpu\"\ncommand = [\"/usr/bin/screen\", \"--fd\", \"{fd}\"]\n",
            ),
            (
                "files.toml",
                "device = 26\nqueues = 2\ncommand = [\"/usr/bin/virtiofsd\", \"--socket-path={socket}\"]\n",
            ),
            ("notes.txt", "nothing of ours"),
            (
                "two.toml",
                "device = \"gpu\"\ncommand = [\"/a\", \"{fd}\", \"{socket}\"]\n",
            ),
            (
                "near.toml",
                "device = \"gpu\"\ncommand = [\"screen\", \"{fd}\"]\n",
            ),
            (
                "odd.toml",
                "device = \"hat\"\ncommand = [\"/a\", \"{fd}\"]\n",
            ),
            ("typed.toml", "device = 4\ncomand = [\"/a\", \"{fd}\"]\n"),
        ]);
        assert_eq!(programs.names(), ["files", "screen"]);
        let files = programs.server("shared", "files").unwrap();
        assert_eq!(
            (files.device, files.queues, files.served.as_str()),
            (26, Some(2), "shared")
        );
        assert_eq!(programs.server("screen", "screen").unwrap().device, 16);
        assert!(
            programs
                .server("hat", "odd")
                .unwrap_err()
                .to_string()
                .contains("no device program odd")
        );
    }

    #[test]
    fn a_hosts_own_program_goes_before_the_releases_of_the_same_name() {
        let listing = |number: u16| format!("device = {number}\ncommand = [\"/a\", \"{{fd}}\"]\n");
        let place = tempfile::tempdir().unwrap();
        let [own, brought] = ["own", "brought"].map(|name| place.path().join(name));
        let programs = Programs::from(vec![own.clone(), brought.clone()]);
        std::fs::create_dir(&brought).unwrap();
        std::fs::write(brought.join("odd.toml"), listing(2)).unwrap();
        std::fs::write(brought.join("even.toml"), listing(2)).unwrap();
        assert_eq!(programs.names(), ["even", "odd"], "it has none of its own");
        std::fs::create_dir(&own).unwrap();
        std::fs::write(own.join("odd.toml"), listing(16)).unwrap();
        assert_eq!(programs.names(), ["even", "odd"]);
        assert_eq!(programs.server("disk", "odd").unwrap().device, 16);
        assert_eq!(programs.server("disk", "even").unwrap().device, 2);
    }

    #[test]
    fn a_host_with_no_directory_has_no_program() {
        let programs = Programs::from(std::path::PathBuf::from("/nowhere/at/all"));
        assert!(programs.names().is_empty());
    }

    #[test]
    fn a_program_listed_later_is_had_at_once() {
        let (place, programs) = with(&[]);
        assert!(programs.names().is_empty());
        std::fs::write(
            place.path().join("dice.toml"),
            "device = \"rng\"\nstateless = true\ncommand = [\"/bin/dice\", \"{fd}\"]\n",
        )
        .unwrap();
        assert_eq!(programs.names(), ["dice"]);
        assert!(programs.server("dice", "dice").unwrap().stateless);
    }
}
