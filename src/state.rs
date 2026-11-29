//! bento's record of each box, under `$BENTO_HOME/boxes/<name>/`: `box.json`
//! (its address, its cells' names, the host's DNS at its last boot), `spec`
//! (what its sandbox was made with) and `disk.img`, its data disk. The box itself never sees this dir.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::config::{Config, Loopback};
use crate::instance::Instance;
use crate::names;
use crate::util;

pub const RECORD: &str = "box.json";
pub const DISK: &str = "disk.img";
/// The spec its msb sandbox was made with (boxes::spec_of).
pub const SPEC: &str = "spec";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoxState {
    pub name: String,
    /// The msb sandbox name (the instance prefix at create time), so `rm`
    /// and `ls` work even when the config doesn't parse.
    pub msb_name: String,
    pub ip: Ipv4Addr,
    /// Its cells' names, sorted: written at `cell create` and `cell rm`. What
    /// `cell ls` lists while it is stopped (a running box is asked).
    #[serde(default)]
    pub cells: Vec<String>,
    /// The host's DNS servers as msb handed them to the box at its last boot
    /// (util::host_dns).
    #[serde(default)]
    pub host_dns: Option<String>,
}

impl BoxState {
    pub fn disk(&self, instance: &Instance) -> PathBuf {
        instance.box_dir(&self.name).join(DISK)
    }
}

pub fn record_path(instance: &Instance, name: &str) -> PathBuf {
    instance.box_dir(name).join(RECORD)
}

/// The record of a box; None when there is no such box. The record is the
/// box: `create` writes it first, `rm` removes it last.
pub fn load(instance: &Instance, name: &str) -> Result<Option<BoxState>> {
    let path = record_path(instance, name);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let state: BoxState =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(state))
}

pub fn save(instance: &Instance, state: &BoxState) -> Result<()> {
    let json = serde_json::to_vec_pretty(state)?;
    util::write_atomic(&record_path(instance, &state.name), &json)
}

/// Names of every box with a record dir, sorted. Dirs that aren't box names
/// are ignored.
pub fn names(instance: &Instance) -> Result<Vec<String>> {
    let dir = instance.boxes_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str() {
            if names::check_box(name).is_ok() && entry.path().is_dir() {
                out.push(name.to_string());
            }
        }
    }
    out.sort();
    Ok(out)
}

/// The lowest free address in the range; None when it's full.
pub fn pick_ip(range: &Loopback, used: &BTreeSet<Ipv4Addr>) -> Option<Ipv4Addr> {
    range.hosts().find(|ip| !used.contains(ip))
}

/// The address of a new box `name`: its pin (`boxes.<name>.ip`), unless a
/// box holds it; else the lowest one no box holds and none is pinned to.
/// `held`: each box's address (holders).
pub fn new_ip(
    config: &Config,
    name: &str,
    held: &BTreeMap<Ipv4Addr, String>,
) -> std::result::Result<Ipv4Addr, String> {
    if let Some(pin) = config.pin(name) {
        return match held.get(&pin) {
            Some(other) => Err(format!(
                "boxes.{name}.ip {pin}: box '{other}' has that address"
            )),
            None => Ok(pin),
        };
    }
    let mut used: BTreeSet<Ipv4Addr> = held.keys().copied().collect();
    used.extend(config.boxes.iter().filter_map(|(_, b)| b.ip));
    pick_ip(&config.instance.loopback, &used)
        .ok_or_else(|| "no free address left in instance.loopback".to_string())
}

/// Each address this instance's boxes hold, with the box's name.
pub fn holders(instance: &Instance) -> Result<BTreeMap<Ipv4Addr, String>> {
    let mut held = BTreeMap::new();
    for name in names(instance)? {
        if let Some(s) = load(instance, &name)? {
            held.insert(s.ip, name);
        }
    }
    Ok(held)
}

/// An flock, held until dropped. One process takes each lock at most once.
pub struct Lock {
    _file: File,
}

fn lock_file(instance: &Instance, name: &str) -> Result<File> {
    let dir = instance.locks_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("{name}.lock"));
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))
}

impl Lock {
    /// A box's lifecycle lock: create, start, stop, restart and rm hold it;
    /// exec and enter hold it while they make sure the box runs.
    pub fn box_lock(instance: &Instance, name: &str) -> Result<Lock> {
        Self::take(instance, &format!("box-{name}"))
    }

    /// The instance lock: name and address allocation.
    pub fn instance(instance: &Instance) -> Result<Lock> {
        Self::take(instance, "instance")
    }

    fn take(instance: &Instance, name: &str) -> Result<Lock> {
        let file = lock_file(instance, name)?;
        file.lock().with_context(|| format!("locking {name}"))?;
        Ok(Lock { _file: file })
    }
}

pub fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

pub fn remove_dir(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A scratch instance under the system temp dir; removed on drop.
    pub struct Scratch(pub Instance);

    impl Scratch {
        pub fn new(tag: &str) -> Scratch {
            let root = std::env::temp_dir().join(format!(
                "bento-test-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let home = root.join("home");
            std::fs::create_dir_all(&home).unwrap();
            Scratch(
                Instance::resolve(Some(root.join("bh").as_os_str()), Some(home.as_os_str()))
                    .unwrap(),
            )
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.root.parent().unwrap());
        }
    }

    fn record(name: &str, ip: Ipv4Addr) -> BoxState {
        BoxState {
            name: name.into(),
            msb_name: format!("t-{name}"),
            ip,
            cells: vec!["c".into()],
            host_dns: None,
        }
    }

    #[test]
    fn records_round_trip_and_list() {
        let s = Scratch::new("records");
        let i = &s.0;
        assert_eq!(load(i, "a").unwrap(), None);
        let a = record("a", Ipv4Addr::new(127, 77, 0, 1));
        save(i, &a).unwrap();
        save(i, &record("b", Ipv4Addr::new(127, 77, 0, 3))).unwrap();
        std::fs::create_dir_all(i.boxes_dir().join("Not_A_Box")).unwrap();
        assert_eq!(load(i, "a").unwrap(), Some(a));
        assert_eq!(names(i).unwrap(), ["a", "b"]);
        let held = holders(i).unwrap();
        assert_eq!(held[&Ipv4Addr::new(127, 77, 0, 3)], "b");
        let config = Config::default();
        assert_eq!(
            new_ip(&config, "c", &held),
            Ok(Ipv4Addr::new(127, 77, 0, 2))
        );
    }

    #[test]
    fn pinned_addresses() {
        let ip = |n| Ipv4Addr::new(127, 77, 0, n);
        let inst = crate::instance::Instance::resolve(None, Some("/h".as_ref())).unwrap();
        let config = crate::config::parse(
            Some("boxes: {stews: {ip: 127.77.0.2}, other: {ip: 127.77.0.3}, plain: {}}"),
            &inst,
        )
        .unwrap();
        let held = BTreeMap::from([(ip(1), "a".to_string())]);
        // a pinned box gets its pin; the others never get a pin
        assert_eq!(new_ip(&config, "stews", &held), Ok(ip(2)));
        assert_eq!(new_ip(&config, "plain", &held), Ok(ip(4)));
        assert_eq!(new_ip(&config, "c", &BTreeMap::new()), Ok(ip(1)));
        // a pin another box holds is refused, naming it
        let held = BTreeMap::from([(ip(2), "a".to_string())]);
        let e = new_ip(&config, "stews", &held).unwrap_err();
        assert!(e.contains("box 'a' has that address"), "{e}");
        // a full range, but for the pins
        let small = crate::config::parse(
            Some("instance: {loopback: 127.78.0.0/30}\nboxes: {p: {ip: 127.78.0.2}}"),
            &inst,
        )
        .unwrap();
        let held = BTreeMap::from([(Ipv4Addr::new(127, 78, 0, 1), "a".to_string())]);
        assert!(new_ip(&small, "x", &held).is_err());
        assert_eq!(new_ip(&small, "p", &held), Ok(Ipv4Addr::new(127, 78, 0, 2)));
    }

    #[test]
    fn a_full_range_has_no_address() {
        let range = Loopback::parse("127.78.0.0/30").unwrap();
        let used: BTreeSet<_> = range.hosts().collect();
        assert_eq!(pick_ip(&range, &used), None);
    }

}
