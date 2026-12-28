use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::Path;

use bifrostlink_noise::{KEY_LEN, PublicKey};
use thiserror::Error;

pub const KEY_FILE_LEN: usize = KEY_LEN * 2;

#[derive(Debug, Error)]
pub enum SecretError {
    #[error("cannot open key file {path}: {source}")]
    Open {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("key file {path} must be a regular file")]
    NotRegularFile { path: String },
    #[error("key file {path} has insecure permissions {mode:#05o}; expected 0600 or stricter")]
    InsecurePermissions { path: String, mode: u32 },
    #[error("key file {path} must be exactly {KEY_FILE_LEN} bytes (got {actual})")]
    InvalidLength { path: String, actual: usize },
}

pub fn read_noise_key_file(path: &Path) -> Result<([u8; KEY_LEN], PublicKey), SecretError> {
    let display = path.display().to_string();
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc_o_nofollow());
    }
    let mut file = opts.open(path).map_err(|source| SecretError::Open {
        path: display.clone(),
        source,
    })?;
    check_metadata(&file, &display)?;

    let mut buf = Vec::with_capacity(KEY_FILE_LEN + 1);
    file.by_ref()
        .take((KEY_FILE_LEN + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|source| SecretError::Open {
            path: display.clone(),
            source,
        })?;
    if buf.len() != KEY_FILE_LEN {
        let actual = buf.len();
        buf.fill(0);
        return Err(SecretError::InvalidLength {
            path: display,
            actual,
        });
    }
    let mut client_secret = [0u8; KEY_LEN];
    let mut server_public = [0u8; KEY_LEN];
    client_secret.copy_from_slice(&buf[..KEY_LEN]);
    server_public.copy_from_slice(&buf[KEY_LEN..]);
    buf.fill(0);
    Ok((client_secret, server_public))
}

#[cfg(unix)]
fn check_metadata(file: &File, display: &str) -> Result<(), SecretError> {
    use std::os::unix::fs::PermissionsExt;

    let meta = file.metadata().map_err(|source| SecretError::Open {
        path: display.to_owned(),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(SecretError::NotRegularFile {
            path: display.to_owned(),
        });
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(SecretError::InsecurePermissions {
            path: display.to_owned(),
            mode,
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_metadata(file: &File, display: &str) -> Result<(), SecretError> {
    let meta = file.metadata().map_err(|source| SecretError::Open {
        path: display.to_owned(),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(SecretError::NotRegularFile {
            path: display.to_owned(),
        });
    }
    Ok(())
}

#[cfg(all(unix, target_os = "linux"))]
fn libc_o_nofollow() -> i32 {
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    {
        0o100000
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm")))]
    {
        0o400000
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn libc_o_nofollow() -> i32 {
    0x0100
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn reads_0600_key_file_preserving_trailing_newline_byte() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("key");
        let mut raw = [0x42u8; KEY_FILE_LEN];
        raw[KEY_FILE_LEN - 1] = b'\n';
        fs::write(&path, raw).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let (secret, server_pub) = read_noise_key_file(&path).unwrap();
        assert_eq!(secret, [0x42u8; 32]);
        assert_eq!(server_pub[31], b'\n');
    }

    #[cfg(unix)]
    #[test]
    fn rejects_group_or_world_readable_key_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("key");
        fs::write(&path, [1u8; KEY_FILE_LEN]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        let err = read_noise_key_file(&path).unwrap_err();
        assert!(matches!(
            err,
            SecretError::InsecurePermissions { mode: 0o640, .. }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_key_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("real");
        let link = dir.path().join("link");
        fs::write(&target, [1u8; KEY_FILE_LEN]).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &link).unwrap();

        let err = read_noise_key_file(&link).unwrap_err();
        assert!(matches!(err, SecretError::Open { .. }));
    }

    #[test]
    fn rejects_wrong_length_key_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("short");
        fs::write(&path, [1u8; 32]).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let err = read_noise_key_file(&path).unwrap_err();
        assert!(matches!(err, SecretError::InvalidLength { actual: 32, .. }));
    }
}
