//! The PoS2 CUDA plotter, `dg_xch_plotter_cuda`, when a release build carries it.
//!
//! The helper needs its own toolchain, so it is compiled first and handed to this crate's
//! build through `DGX_BUNDLED_PLOTTER_CUDA`. A build without that variable carries nothing and
//! [`bundled`] returns `None`.
use std::io::{Error, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

include!(concat!(env!("OUT_DIR"), "/bundled_cuda.rs"));

/// File name of the launcher. Builds for other GPU architectures sit beside it.
#[cfg(not(windows))]
pub const LAUNCHER: &str = "dg_xch_plotter_cuda";
/// File name of the launcher. Builds for other GPU architectures sit beside it.
#[cfg(windows)]
pub const LAUNCHER: &str = "dg_xch_plotter_cuda.exe";

/// Whether this build carries the helper.
#[must_use]
pub fn is_bundled() -> bool {
    FILES.iter().any(|(name, _)| *name == LAUNCHER)
}

/// Unpacks the bundled helper into the user's cache directory and returns the launcher's path.
/// The files are written once and checked against the bundled bytes on first use in a process.
pub fn bundled() -> Result<Option<PathBuf>, Error> {
    static UNPACKED: OnceLock<Result<Option<PathBuf>, String>> = OnceLock::new();
    UNPACKED
        .get_or_init(|| {
            if !is_bundled() {
                return Ok(None);
            }
            let directory = cache_root()
                .ok_or("cannot find a cache directory for the bundled CUDA helper")?
                .join("dgx")
                .join(format!("cuda-helper-{BUNDLE_ID:016x}"));
            unpack(&directory, FILES).map_err(|error| {
                format!(
                    "cannot unpack the bundled CUDA helper into {}: {error}",
                    directory.display()
                )
            })?;
            Ok(Some(directory.join(LAUNCHER)))
        })
        .clone()
        .map_err(Error::other)
}

fn cache_root() -> Option<PathBuf> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    if cfg!(windows) {
        absolute("LOCALAPPDATA")
    } else {
        absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|home| home.join(".cache")))
    }
}

fn unpack(directory: &Path, files: &[(&str, &[u8])]) -> Result<(), Error> {
    std::fs::create_dir_all(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Only the owner may replace what will be executed.
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
    }
    for (name, bytes) in files {
        let path = directory.join(name);
        if std::fs::read(&path).is_ok_and(|existing| existing == *bytes) {
            continue;
        }
        let mut file = tempfile::Builder::new()
            .prefix(".unpack-")
            .tempfile_in(directory)?;
        file.write_all(bytes)?;
        file.flush()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
        file.persist(&path).map_err(|error| error.error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpack_writes_missing_files_and_repairs_changed_ones() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("helpers");
        let files: &[(&str, &[u8])] = &[
            (LAUNCHER, b"launcher"),
            ("dg_xch_plotter_cuda-sm_120", b"other"),
        ];
        unpack(&directory, files).unwrap();
        assert_eq!(
            std::fs::read(directory.join(LAUNCHER)).unwrap(),
            b"launcher"
        );
        std::fs::write(directory.join(LAUNCHER), b"tampered").unwrap();
        unpack(&directory, files).unwrap();
        assert_eq!(
            std::fs::read(directory.join(LAUNCHER)).unwrap(),
            b"launcher"
        );
        assert_eq!(
            std::fs::read(directory.join("dg_xch_plotter_cuda-sm_120")).unwrap(),
            b"other"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&directory), 0o700);
            assert_eq!(mode(&directory.join(LAUNCHER)), 0o700);
        }
    }

    #[test]
    fn a_build_without_helpers_reports_none() {
        if !is_bundled() {
            assert!(bundled().unwrap().is_none());
        }
    }
}
