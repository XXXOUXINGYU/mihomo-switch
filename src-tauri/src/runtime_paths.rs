use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{anyhow, Context, Result};
use regex::Regex;
use tauri::{path::BaseDirectory, Manager, Runtime};
use uuid::Uuid;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

pub const APP_DIR_NAME: &str = ".mihomo_switch";
#[cfg(test)]
pub const LEGACY_APP_DIR_NAME: &str = "MihomoSwitch";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn runtime_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("MIHOMO_MANAGER_HOME") {
        return PathBuf::from(custom);
    }

    if let Some(home) = dirs::home_dir() {
        return home.join(APP_DIR_NAME);
    }

    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("runtime")
}

pub fn default_mihomo_path() -> PathBuf {
    runtime_dir().join("mihomo.exe")
}

pub fn ensure_runtime_dir() -> Result<PathBuf> {
    let dir = runtime_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("create runtime dir: {}", dir.display()))?;

    Ok(dir)
}

pub fn settings_path() -> Result<PathBuf> {
    Ok(ensure_runtime_dir()?.join("settings.json"))
}

pub fn pool_config_path() -> Result<PathBuf> {
    Ok(ensure_runtime_dir()?.join("pool_config.yaml"))
}

pub fn latency_config_path() -> Result<PathBuf> {
    Ok(ensure_runtime_dir()?.join("latency_test.yaml"))
}

pub fn resolve_mihomo_path(configured_path: &str) -> PathBuf {
    let trimmed = configured_path.trim();
    if trimmed.is_empty() {
        default_mihomo_path()
    } else {
        PathBuf::from(trimmed)
    }
}

fn parse_mihomo_version_text(text: &str) -> Option<String> {
    let regex = Regex::new(r"\bv(\d+\.\d+\.\d+)\b").ok()?;
    regex
        .captures(text)
        .and_then(|captures| captures.get(1))
        .map(|version| version.as_str().to_string())
}

pub(crate) fn parse_release_version(tag: &str) -> Option<String> {
    let trimmed = tag.trim().trim_start_matches('v');
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(format!("{major}.{minor}.{patch}"))
}

pub(crate) fn version_tuple(version: &str) -> Option<(u64, u64, u64)> {
    let trimmed = version.trim().trim_start_matches('v');
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub(crate) fn run_mihomo_version(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let mut command = Command::new(path);
    command.arg("-v");
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let output = command.output().ok()?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    parse_mihomo_version_text(&text)
}

pub fn install_bundled_mihomo<R: Runtime>(app: &tauri::AppHandle<R>) -> Result<Option<PathBuf>> {
    let target = default_mihomo_path();
    let source = app
        .path()
        .resolve("mihomo.exe", BaseDirectory::Resource)
        .context("resolve bundled mihomo resource")?;
    if !source.exists() {
        return Ok(None);
    }

    if target.exists() {
        if files_identical(&source, &target)? {
            return Ok(None);
        }
        // A user may have updated the installed core past the version bundled
        // with this app build. Only ever move the installed core forward.
        let source_version = run_mihomo_version(&source).and_then(|v| version_tuple(&v));
        let target_version = run_mihomo_version(&target).and_then(|v| version_tuple(&v));
        let should_replace = match (source_version, target_version) {
            (Some(source_version), Some(target_version)) => source_version > target_version,
            (Some(_), None) => true,
            _ => false,
        };
        if !should_replace {
            return Ok(None);
        }
    }

    sync_bundled_mihomo(&source, &target)
}

fn files_identical(left: &Path, right: &Path) -> Result<bool> {
    let left_meta = fs::metadata(left)
        .with_context(|| format!("read bundled mihomo metadata: {}", left.display()))?;
    let right_meta = match fs::metadata(right) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("read installed mihomo metadata: {}", right.display())
            })
        }
    };
    if left_meta.len() != right_meta.len() {
        return Ok(false);
    }

    let mut left_file =
        fs::File::open(left).with_context(|| format!("open bundled mihomo: {}", left.display()))?;
    let mut right_file = fs::File::open(right)
        .with_context(|| format!("open installed mihomo: {}", right.display()))?;
    let mut left_buf = [0u8; 64 * 1024];
    let mut right_buf = [0u8; 64 * 1024];
    loop {
        let left_read = left_file.read(&mut left_buf).context("read bundled mihomo")?;
        let right_read = right_file.read(&mut right_buf).context("read installed mihomo")?;
        if left_read != right_read || left_buf[..left_read] != right_buf[..right_read] {
            return Ok(false);
        }
        if left_read == 0 {
            return Ok(true);
        }
    }
}

/// Keep `~/.mihomo_switch/mihomo.exe` in sync with the bundled resource.
///
/// Returns `Ok(Some(path))` when the installed core was created or replaced,
/// and `Ok(None)` when the installed file already matches the bundle.
fn sync_bundled_mihomo(source: &Path, target: &Path) -> Result<Option<PathBuf>> {
    if files_identical(source, target)? {
        return Ok(None);
    }

    let backup = binary_backup_path(target);
    replace_binary_with_backup(source, target, &backup)?;
    Ok(Some(target.to_path_buf()))
}

pub(crate) fn binary_backup_path(target: &Path) -> PathBuf {
    let file_name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mihomo.exe".to_string());
    target.with_file_name(format!("{file_name}.bak"))
}

/// Copy `source` next to `target`, move any existing `target` to `backup`,
/// and atomically replace `target`. The old file is restored on failure.
pub(crate) fn replace_binary_with_backup(
    source: &Path,
    target: &Path,
    backup: &Path,
) -> Result<()> {
    let parent = target
        .parent()
        .context("installed mihomo target has no parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create runtime dir: {}", parent.display()))?;

    let file_name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mihomo.exe".to_string());
    let temp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
    let had_target = target.exists();

    let result = (|| -> Result<()> {
        fs::copy(source, &temp_path).with_context(|| {
            format!(
                "copy new mihomo binary: {} -> {}",
                source.display(),
                temp_path.display()
            )
        })?;
        if had_target {
            let _ = fs::remove_file(backup);
            fs::rename(target, backup)
                .with_context(|| format!("backup installed mihomo: {}", target.display()))?;
        }
        if let Err(error) = fs::rename(&temp_path, target) {
            let _ = fs::remove_file(&temp_path);
            if had_target {
                let _ = fs::rename(backup, target);
            }
            return Err(error)
                .with_context(|| format!("replace installed mihomo: {}", target.display()));
        }
        Ok(())
    })();

    if let Err(error) = result {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}

pub(crate) fn restore_binary_backup(target: &Path, backup: &Path) -> Result<()> {
    if !backup.is_file() {
        return Err(anyhow!("backup file is missing: {}", backup.display()));
    }
    fs::copy(backup, target).with_context(|| {
        format!(
            "restore installed mihomo from backup: {} -> {}",
            backup.display(),
            target.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
pub fn legacy_runtime_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|local_data| local_data.join(LEGACY_APP_DIR_NAME))
}

#[cfg(test)]
pub fn legacy_runtime_settings_path() -> Option<PathBuf> {
    legacy_runtime_dir().map(|dir| dir.join("settings.json"))
}

#[cfg(test)]
pub fn test_env_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("mihomo-switch-{name}-{}", Uuid::new_v4()))
    }

    #[test]
    fn sync_bundled_mihomo_installs_when_target_is_missing() {
        let dir = temp_dir("bundle-missing");
        fs::create_dir_all(&dir).expect("create temp dir");
        let source = dir.join("bundled.exe");
        let target = dir.join("mihomo.exe");
        fs::write(&source, b"new-core").expect("write source");

        let result = sync_bundled_mihomo(&source, &target).expect("sync binary");
        assert_eq!(result, Some(target.clone()));
        assert_eq!(fs::read(&target).expect("read target"), b"new-core");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_bundled_mihomo_keeps_matching_install() {
        let dir = temp_dir("bundle-same");
        fs::create_dir_all(&dir).expect("create temp dir");
        let source = dir.join("bundled.exe");
        let target = dir.join("mihomo.exe");
        fs::write(&source, b"same-core").expect("write source");
        fs::write(&target, b"same-core").expect("write target");

        let result = sync_bundled_mihomo(&source, &target).expect("sync binary");
        assert!(result.is_none());
        assert!(!dir.join("mihomo.exe.bak").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_bundled_mihomo_replaces_changed_core_and_keeps_backup() {
        let dir = temp_dir("bundle-changed");
        fs::create_dir_all(&dir).expect("create temp dir");
        let source = dir.join("bundled.exe");
        let target = dir.join("mihomo.exe");
        fs::write(&source, b"new-core").expect("write source");
        fs::write(&target, b"old-core").expect("write target");

        let result = sync_bundled_mihomo(&source, &target).expect("sync binary");
        assert_eq!(result, Some(target.clone()));
        assert_eq!(fs::read(&target).expect("read target"), b"new-core");
        assert_eq!(
            fs::read(dir.join("mihomo.exe.bak")).expect("read backup"),
            b"old-core"
        );
        let leftovers = fs::read_dir(&dir)
            .expect("list temp dir")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
            .count();
        assert_eq!(leftovers, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_mihomo_version_output_and_release_tags() {
        assert_eq!(
            parse_mihomo_version_text(
                "Mihomo Meta v1.19.24 windows amd64 with go1.26.2 Mon Apr 20 01:48:47 UTC 2026"
            ),
            Some("1.19.24".to_string())
        );
        assert_eq!(parse_release_version("v1.19.35"), Some("1.19.35".to_string()));
        assert_eq!(parse_release_version("1.19.35"), Some("1.19.35".to_string()));
        assert_eq!(parse_release_version("v1.19"), None);
        assert_eq!(version_tuple("v1.19.35"), Some((1, 19, 35)));
        assert_eq!(version_tuple("1.19"), None);
    }
}
