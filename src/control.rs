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
        if let Err(error) = socket.connect(&path) {
            if is_stale_socket_error(&error) {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        match socket.send(b"t") {
            Ok(_) => return,
            Err(error) if is_stale_socket_error(&error) => {
                let _ = std::fs::remove_file(&path);
            }
            Err(_) => {}
        }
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

    pub(crate) fn receive(&self) -> Option<bool> {
        let mut buffer = [0u8; 32];
        let mut toggled = false;

        loop {
            match self.socket.recv_from(&mut buffer) {
                Ok((size, _)) if size > 0 && buffer[..size].contains(&b't') => {
                    toggled = true;
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Some(toggled),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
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
    paths.sort_by_key(|path| {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let pid = stem
            .split('-')
            .next()
            .and_then(|p| p.parse::<u32>().ok())
            .unwrap_or(u32::MAX);
        (pid, path.clone())
    });
    paths
}

fn is_stale_socket_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::NotFound
    )
}

fn sweep(directory: &Path) {
    for path in sockets(directory) {
        let Ok(socket) = UnixDatagram::unbound() else {
            continue;
        };
        if let Err(error) = socket.connect(&path) {
            if is_stale_socket_error(&error) {
                let _ = std::fs::remove_file(&path);
            }
        } else if let Err(error) = socket.send(b"?")
            && is_stale_socket_error(&error)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_stale_errors_remove_sockets() {
        assert!(is_stale_socket_error(&std::io::Error::from(
            ErrorKind::ConnectionRefused
        )));
        assert!(is_stale_socket_error(&std::io::Error::from(
            ErrorKind::NotFound
        )));
        assert!(!is_stale_socket_error(&std::io::Error::from(
            ErrorKind::WouldBlock
        )));
        assert!(!is_stale_socket_error(&std::io::Error::from(
            ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn sockets_sort_numerically_by_pid() {
        let dir = std::env::temp_dir().join(format!("clip-vault-sort-test-{}", nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("10000-a.sock"), b"").unwrap();
        std::fs::write(dir.join("9999-a.sock"), b"").unwrap();
        let sorted = sockets(&dir);
        let names: Vec<_> = sorted
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
            .collect();
        assert_eq!(names, vec!["9999-a.sock", "10000-a.sock"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
