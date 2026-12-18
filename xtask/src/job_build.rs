//! Build directory owned by one job. Reports live beside it and survive cleanup.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Tells a job build directory from any other.
const MARKER: &str = ".job-build-directory";

pub(crate) struct BuildDirectory {
    path: PathBuf,
    _lock: File,
}

impl BuildDirectory {
    pub(crate) fn new(path: PathBuf) -> Result<Self, String> {
        let lock_path = path.with_extension("run-lock");
        let parent = path.parent().ok_or("the build directory has no parent")?;
        fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|error| format!("{}: {error}", lock_path.display()))?;
        lock.lock()
            .map_err(|error| format!("{}: {error}", lock_path.display()))?;
        if path.is_symlink() || (path.exists() && !path.join(MARKER).is_file()) {
            return Err(format!("{} is not a job build directory", path.display()));
        }
        let dir = Self { path, _lock: lock };
        dir.remove()?;
        let aside = dir.aside();
        fs::create_dir(&aside)
            .and_then(|()| fs::write(aside.join(MARKER), []))
            .and_then(|()| fs::rename(&aside, &dir.path))
            .map_err(|error| format!("{}: {error}", dir.path.display()))?;
        Ok(dir)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Where the directory is made and taken apart, so it never stands at its own path without its marker.
    fn aside(&self) -> PathBuf {
        self.path.with_extension("partial")
    }

    /// Removes the directory and what an interrupted job left of one.
    fn remove(&self) -> Result<(), String> {
        let aside = self.aside();
        remove_all(&aside)?;
        match fs::rename(&self.path, &aside) {
            Ok(()) => remove_all(&aside),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("{}: {error}", self.path.display())),
        }
    }
}

fn remove_all(path: &Path) -> Result<(), String> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

impl Drop for BuildDirectory {
    fn drop(&mut self) {
        if let Err(error) = self.remove() {
            eprintln!("temporary build cleanup failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_starts_after_an_interrupted_cleanup_and_spares_a_foreign_directory() {
        let root = std::env::temp_dir().join(format!("job-build-{}", std::process::id()));
        let path = root.join("build");
        fs::create_dir_all(root.join("build.partial/half")).unwrap();
        let job = BuildDirectory::new(path.clone()).unwrap();
        assert!(path.join(MARKER).is_file());
        assert!(!root.join("build.partial").exists());
        drop(job);
        assert!(!path.exists());

        fs::create_dir(&path).unwrap();
        fs::write(path.join("mine"), []).unwrap();
        assert!(BuildDirectory::new(path.clone()).is_err());
        assert!(path.join("mine").is_file());
        fs::remove_dir_all(root).unwrap();
    }
}
