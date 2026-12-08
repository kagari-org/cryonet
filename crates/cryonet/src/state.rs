use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use cryonet_uapi::NodeId;
use tracing::info;

pub(crate) fn resolve_node_id(
    explicit: Option<NodeId>,
    persist_id: bool,
    persist_id_file: Option<PathBuf>,
    ctl_path: &Path,
) -> Result<NodeId> {
    match (explicit, persist_id) {
        (Some(id), false) => Ok(id),
        (Some(_), true) => bail!("--id and --persist-id cannot be used together"),
        (None, false) => Ok(rand::random()),
        (None, true) => {
            let path = persist_id_file.unwrap_or_else(|| default_id_path(ctl_path));
            load_or_create_id(&path)
        }
    }
}

fn default_id_path(ctl_path: &Path) -> PathBuf {
    ctl_path.with_file_name("id")
}

/// Loads the persisted node ID, creating it when the file is missing or empty.
///
/// The ID file may be shared by the two daemons of an A/B run. It is locked
/// exclusively while it is read or created so that concurrent starts converge
/// on one value: the winner publishes a fully written file with `rename`, and
/// a process that opened the replaced inode re-reads the path after acquiring
/// the lock.
fn load_or_create_id(path: &Path) -> Result<NodeId> {
    let file = open_id_file(path)?;
    // Holding the file until this function returns keeps the lock held.
    lock_exclusive(&file).with_context(|| format!("failed to lock {}", path.display()))?;

    // Another process may have replaced the file while this one waited for
    // the lock, so read through the path again instead of the locked handle.
    match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => {
            let id = parse_id(text.trim()).with_context(|| {
                format!(
                    "failed to parse the node ID in {} (expected decimal or 0x-prefixed hex); remove the file to generate a new one",
                    path.display()
                )
            })?;
            info!("Using node ID 0x{id:X} from {}", path.display());
            Ok(id)
        }
        Ok(_) => create_id(path),
        Err(err) => {
            Err(err).with_context(|| format!("failed to read the node ID from {}", path.display()))
        }
    }
}

fn open_id_file(path: &Path) -> Result<File> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("failed to open the node ID file {}", path.display()))
}

fn lock_exclusive(file: &File) -> std::io::Result<()> {
    loop {
        match file.lock() {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn create_id(path: &Path) -> Result<NodeId> {
    let id: NodeId = rand::random();
    write_id(path, id)?;
    info!(
        "Generated node ID 0x{id:X} and saved it to {}",
        path.display()
    );
    Ok(id)
}

fn parse_id(text: &str) -> Result<NodeId> {
    let text = text.trim();
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        if hex.is_empty() {
            bail!("the node ID is empty");
        }
        Ok(NodeId::from_str_radix(hex, 16)?)
    } else {
        Ok(text.parse::<NodeId>()?)
    }
}

fn write_id(path: &Path, id: NodeId) -> Result<()> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let _ = fs::remove_file(&tmp);

    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        writeln!(file, "0x{id:016x}")?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("failed to write the node ID to {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> tempfile::TempDir {
        let base = std::env::temp_dir();
        fs::create_dir_all(&base).unwrap();
        tempfile::tempdir_in(base).unwrap()
    }

    #[test]
    fn parses_hex_and_decimal_ids() {
        assert_eq!(parse_id("0x1a").unwrap(), 26);
        assert_eq!(parse_id("0X1A").unwrap(), 26);
        assert_eq!(parse_id("26").unwrap(), 26);
        assert_eq!(parse_id(" 0x00ff \n").unwrap(), 255);
        assert!(parse_id("").is_err());
        assert!(parse_id("0x").is_err());
        assert!(parse_id("nope").is_err());
        assert!(parse_id("0x10000000000000000").is_err());
    }

    #[test]
    fn default_path_is_next_to_the_control_socket() {
        assert_eq!(
            default_id_path(Path::new("/run/cryonet/cryonet.ctl")),
            PathBuf::from("/run/cryonet/id")
        );
        assert_eq!(
            default_id_path(Path::new("cryonet.ctl")),
            PathBuf::from("id")
        );
    }

    #[test]
    fn id_is_created_once_and_reused() {
        let dir = tempdir();
        let path = dir.path().join("id");
        let id = load_or_create_id(&path).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), format!("0x{id:016x}\n"));
        assert_eq!(load_or_create_id(&path).unwrap(), id);
    }

    #[test]
    fn concurrent_loads_converge_on_one_id() {
        use std::sync::{Arc, Barrier};

        // An A/B run starts both daemons against the same ID file; use more
        // threads to stress the same path.
        const THREADS: usize = 8;
        for empty in [false, true] {
            for _ in 0..16 {
                let dir = tempdir();
                let path = Arc::new(dir.path().join("id"));
                if empty {
                    fs::write(path.as_path(), "\n").unwrap();
                }

                let barrier = Arc::new(Barrier::new(THREADS));
                let handles: Vec<_> = (0..THREADS)
                    .map(|_| {
                        let path = Arc::clone(&path);
                        let barrier = Arc::clone(&barrier);
                        std::thread::spawn(move || {
                            barrier.wait();
                            load_or_create_id(path.as_path())
                        })
                    })
                    .collect();

                let ids: Vec<NodeId> = handles
                    .into_iter()
                    .map(|handle| handle.join().unwrap().unwrap())
                    .collect();
                assert!(
                    ids.iter().all(|id| *id == ids[0]),
                    "concurrent starts returned different IDs: {ids:?}"
                );
                assert_eq!(
                    parse_id(fs::read_to_string(path.as_path()).unwrap().trim()).unwrap(),
                    ids[0]
                );
            }
        }
    }

    #[test]
    fn empty_id_file_is_replaced() {
        let dir = tempdir();
        let path = dir.path().join("id");
        fs::write(&path, " \n").unwrap();

        let id = load_or_create_id(&path).unwrap();
        assert_eq!(load_or_create_id(&path).unwrap(), id);
    }

    #[test]
    fn corrupt_id_file_is_an_error() {
        let dir = tempdir();
        let path = dir.path().join("id");
        fs::write(&path, "not a number").unwrap();

        assert!(load_or_create_id(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "not a number");
    }

    #[test]
    fn explicit_id_does_not_touch_the_state_file() {
        let dir = tempdir();
        let path = dir.path().join("id");
        let ctl_path = dir.path().join("cryonet.ctl");

        assert_eq!(resolve_node_id(Some(7), false, None, &ctl_path).unwrap(), 7);
        assert!(!path.exists());
        assert!(resolve_node_id(Some(7), true, None, &ctl_path).is_err());
    }

    #[test]
    fn id_file_is_ignored_when_persistence_is_disabled() {
        let dir = tempdir();
        let path = dir.path().join("custom-id");
        let ctl_path = dir.path().join("cryonet.ctl");

        let _ = resolve_node_id(None, false, Some(path.clone()), &ctl_path).unwrap();
        assert!(!path.exists());

        assert_eq!(
            resolve_node_id(Some(7), false, Some(path.clone()), &ctl_path).unwrap(),
            7
        );
        assert!(!path.exists());
    }

    #[test]
    fn explicit_id_file_is_used_when_persistence_is_enabled() {
        let dir = tempdir();
        let path = dir.path().join("custom-id");
        let ctl_path = dir.path().join("cryonet.ctl");

        let id = resolve_node_id(None, true, Some(path.clone()), &ctl_path).unwrap();
        assert!(path.exists());
        assert_eq!(
            resolve_node_id(None, true, Some(path), &ctl_path).unwrap(),
            id
        );
    }
}
