use std::fs::File;
use std::io::Read;
use std::ops::{Deref, DerefMut};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};

pub fn write_exe(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A process that writes its output to files. On macOS a pipe made while
/// another thread starts a process can be inherited by that one too, so its
/// end comes only when both are gone. A file can be read once this one is.
pub struct Started {
    child: Child,
    output: [File; 2],
}

impl Deref for Started {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.child
    }
}

impl DerefMut for Started {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Started {
    /// Both outputs, as far as they are written: call it after the exit.
    pub fn read(mut self) -> [Vec<u8>; 2] {
        let mut text = [Vec::new(), Vec::new()];
        for (file, text) in self.output.iter_mut().zip(&mut text) {
            file.read_to_end(text).unwrap();
        }
        text
    }
}

/// Start `command` with its output in files of its own in `dir`. They have no
/// name by the time it starts, so a test that lists `dir` does not see them.
pub fn start(command: &mut Command, dir: &Path) -> Started {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let file = || {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("ao-out-{}-{n}", std::process::id()));
        let write = File::create_new(&path).unwrap();
        // Opened again, to be read from its start and not from where it ends.
        let read = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        (write, read)
    };
    let ((out, stdout), (err, stderr)) = (file(), file());
    let child = command.stdout(out).stderr(err).spawn();
    Started {
        child: child.unwrap_or_else(|e| panic!("start {command:?}: {e}")),
        output: [stdout, stderr],
    }
}
