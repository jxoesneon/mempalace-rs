//! Owner-only secret-file helpers shared by the daemon and remote MCP server.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

fn chmod_private_file(_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(_path, std::fs::Permissions::from_mode(0o600));
    }
}

fn chmod_private_dir(_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(_path, std::fs::Permissions::from_mode(0o700));
    }
}

fn valid_secret(contents: &str) -> Option<String> {
    let token = contents.trim();
    (!token.is_empty()).then(|| token.to_string())
}

fn remove_symlink_or_empty_file(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("inspect secret file {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        // Removing the link itself never writes through it to the victim.
        std::fs::remove_file(path)
            .with_context(|| format!("replace symlinked secret file {}", path.display()))?;
        return Ok(());
    }
    if metadata.is_file() {
        std::fs::remove_file(path)
            .with_context(|| format!("replace invalid secret file {}", path.display()))?;
    }
    Ok(())
}

/// Write a private file without following a pre-existing symlink.
pub fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create secret directory {}", parent.display()))?;
        chmod_private_dir(parent);
    }
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() {
            std::fs::remove_file(path)
                .with_context(|| format!("replace symlinked secret file {}", path.display()))?;
        }
    }
    // Fresh files use create_new so a planted link is never followed. Existing
    // regular files may be rewritten in place after a crash/interrupted write.
    if !path.exists() {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("create secret file {}", path.display()))?;
        file.write_all(contents.as_bytes())
            .with_context(|| format!("write secret file {}", path.display()))?;
    } else {
        std::fs::write(path, contents)
            .with_context(|| format!("write secret file {}", path.display()))?;
    }
    chmod_private_file(path);
    Ok(())
}

/// Read a stable hex bearer token, creating it atomically when missing.
///
/// Concurrent starters settle on the first token successfully created. A file
/// left empty or non-UTF-8 by a crash is replaced; a symlink is never written
/// through. POSIX modes are 0700 for the immediate directory and 0600 for the
/// token file.
pub fn load_or_create_hex_token(path: &Path) -> Result<String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create secret directory {}", parent.display()))?;
        chmod_private_dir(parent);
    }

    for attempt in 0..30 {
        match std::fs::read_to_string(path) {
            Ok(contents) => {
                if let Some(token) = valid_secret(&contents) {
                    return Ok(token);
                }
                // Give a concurrent creator a moment to finish writing before
                // treating an empty file as crash residue.
                if attempt < 5 {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                remove_symlink_or_empty_file(path)?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                remove_symlink_or_empty_file(path)?;
            }
            Err(err) => return Err(err).context("read secret token file"),
        }

        let bytes: [u8; 32] = rand::random();
        let token = hex::encode(bytes);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut file) => {
                file.write_all((token.clone() + "\n").as_bytes())
                    .with_context(|| format!("write secret token file {}", path.display()))?;
                chmod_private_file(path);
                return Ok(token);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                return Err(err).context(format!("create secret token file {}", path.display()))
            }
        }
    }
    Err(anyhow!(
        "could not settle concurrent creation of secret token file {}",
        path.display()
    ))
}

/// Read a previously created token.
pub fn read_token(path: &PathBuf) -> Result<String> {
    let token = std::fs::read_to_string(path)
        .context("read secret token file")?
        .trim()
        .to_string();
    if token.is_empty() {
        anyhow::bail!("secret token file is empty");
    }
    Ok(token)
}
