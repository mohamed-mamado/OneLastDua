//! Files that can hold secrets or personal data (`config.toml`, the database,
//! the lock file) are kept readable by their owner only.
//!
//! Some folders ignore file permissions, for example a Windows drive mounted in
//! WSL (`/mnt/c`): setting them "succeeds" but changes nothing. So after setting
//! them, the result is checked, and the person running the app is warned.

use std::fs::OpenOptions;
use std::path::Path;

use crate::log;

/// Read and write for the owner, nothing for anyone else.
#[cfg(unix)]
const OWNER_ONLY: u32 = 0o600;

/// Options for creating a file that only its owner can read.
#[cfg(unix)]
pub fn open_options() -> OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;

    let mut options = OpenOptions::new();
    options.mode(OWNER_ONLY);
    options
}

/// Options for creating a file that only its owner can read. On Windows, files
/// in the user's own folders are already private to that user.
#[cfg(not(unix))]
pub fn open_options() -> OpenOptions {
    OpenOptions::new()
}

/// Makes `path` readable by its owner only, and warns if the folder does not
/// allow that. On Windows, files in the user's own folders are already private.
pub fn protect(path: &Path) -> std::io::Result<()> {
    if !make_private(path)? {
        log::warn(&format!(
            "{} can be read by other accounts on this computer: its folder ignores file \
             permissions (for example a Windows drive in WSL). Move OneLastDua to a folder \
             of your own, such as your Linux home folder.",
            file_name(path)
        ));
    }
    Ok(())
}

/// Returns whether the file really is private afterwards.
#[cfg(unix)]
fn make_private(path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;

    const GROUP_AND_OTHERS: u32 = 0o077;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(OWNER_ONLY))?;
    let mode = std::fs::metadata(path)?.permissions().mode();
    Ok(mode & GROUP_AND_OTHERS == 0)
}

#[cfg(not(unix))]
fn make_private(_path: &Path) -> std::io::Result<bool> {
    Ok(true)
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_shared_file_is_made_private() {
        let path =
            std::env::temp_dir().join(format!("onelastdua-test-private-{}", std::process::id()));
        std::fs::write(&path, "x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        protect(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, OWNER_ONLY);
        std::fs::remove_file(&path).unwrap();
    }
}
