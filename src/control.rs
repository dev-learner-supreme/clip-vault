use std::io::ErrorKind;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const TOGGLE: &str = "--toggle";
const DIRECTORY: &str = "clip-vault-control";

fn directory() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|dir| PathBuf::from(dir).join(DIRECTORY))
}

/// Send a toggle request to the first running applet instance and exit.
pub fn toggle() {
    let Some(directory) = directory() else {
        return;
    };

    for path in sockets(&directory) {
        let Ok(socket) = UnixDatagram::unbound() else {
            continue;
        };
        if socket.connect(&path).is_err() {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if socket.send(b"t").is_ok() {
            return;
        }
        let _ = std::fs::remove_file(&path);
    }
}

pub struct Listener {
    path: PathBuf,
    socket: UnixDatagram,
}

impl Listener {
    pub fn open() -> Option<Self> {
        Self::open_in(&directory()?)
    }

    fn open_in(directory: &Path) -> Option<Self> {
        if let Err(error) = std::fs::create_dir_all(directory) {
            eprintln!("clip-vault: could not create control directory: {error}");
            return None;
        }
        let _ = std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700));
        sweep(directory);

        for _ in 0..8 {
            let path = directory.join(format!("{}-{:x}.sock", std::process::id(), nanos()));
            match UnixDatagram::bind(&path) {
                Ok(socket) => {
                    let _ = socket.set_nonblocking(true);
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                    return Some(Self { path, socket });
                }
                Err(error) if error.kind() == ErrorKind::AddrInUse => {}
                Err(error) => {
                    eprintln!("clip-vault: could not open control socket: {error}");
                    return None;
                }
            }
        }

        None
    }

    pub(crate) fn receive(&self) -> bool {
        let mut buffer = [0u8; 32];
        let mut toggled = false;

        loop {
            match self.socket.recv_from(&mut buffer) {
                Ok((size, _)) if size > 0 && buffer[..size].contains(&b't') => {
                    toggled = true;
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => return toggled,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return toggled,
            }
        }
    }
}

impl AsFd for Listener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn sockets(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "sock")
        })
        .collect();
    paths.sort();
    paths
}

fn sweep(directory: &Path) {
    for path in sockets(directory) {
        let Ok(socket) = UnixDatagram::unbound() else {
            continue;
        };
        if socket.connect(&path).is_err() {
            let _ = std::fs::remove_file(&path);
        } else if let Err(error) = socket.send(b"?")
            && matches!(
                error.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::NotFound
            )
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos())
}
