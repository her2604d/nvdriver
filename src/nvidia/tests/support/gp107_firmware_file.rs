extern crate std;

use std::{env, fs, path::Path, process::Command, vec::Vec};

pub fn read(relative: &Path) -> Vec<u8> {
    let release = Command::new("uname")
        .arg("-r")
        .output()
        .expect("read running kernel release");
    assert!(release.status.success(), "uname -r failed");
    let release = std::str::from_utf8(&release.stdout)
        .expect("kernel release is not UTF-8")
        .trim();
    if let Some(root) = env::var_os("NV_RS_FIRMWARE_ROOT") {
        // An explicit fixture root can contain either format independently of the host.
        return read_from(Path::new(&root), release, relative, None);
    }
    let config = running_kernel_config(release).unwrap_or_default();
    read_from(Path::new("/lib/firmware"), release, relative, Some(&config))
}

fn running_kernel_config(release: &str) -> Option<std::string::String> {
    for path in [
        std::format!("/boot/config-{release}"),
        std::format!("/lib/modules/{release}/build/.config"),
    ] {
        if let Ok(config) = fs::read_to_string(path) {
            return Some(config);
        }
    }
    let config = Command::new("gzip")
        .args(["-dc", "--", "/proc/config.gz"])
        .output()
        .ok()?;
    if !config.status.success() {
        return None;
    }
    std::string::String::from_utf8(config.stdout).ok()
}

fn read_from(root: &Path, release: &str, relative: &Path, kernel_config: Option<&str>) -> Vec<u8> {
    let directories = [
        root.join("updates").join(release),
        root.join("updates"),
        root.join(release),
        root.to_path_buf(),
    ];
    // Linux searches all firmware directories for the raw name before
    // retrying the search with compressed-name suffixes.
    let has = |line| kernel_config.is_some_and(|config| config.lines().any(|entry| entry == line));
    let zstd = kernel_config.is_none() || has("CONFIG_FW_LOADER_COMPRESS_ZSTD=y");
    // Older kernels used the generic compression switch for XZ.
    let xz = kernel_config.is_none()
        || ((has("CONFIG_FW_LOADER_COMPRESS_XZ=y") || has("CONFIG_FW_LOADER_COMPRESS=y"))
            && !has("# CONFIG_FW_LOADER_COMPRESS_XZ is not set"));
    for (enabled, extension, decoder) in [
        (true, None, None),
        (zstd, Some("bin.zst"), Some("zstd")),
        (xz, Some("bin.xz"), Some("xz")),
    ] {
        if !enabled {
            continue;
        }
        for directory in &directories {
            let path = directory.join(relative);
            let path = match extension {
                Some(extension) => path.with_extension(extension),
                None => path,
            };
            if let Some(bytes) = try_read(&path, decoder) {
                return bytes;
            }
        }
    }
    panic!(
        "missing firmware {} under {} (including kernel-release and updates directories and eligible compressed copies)",
        relative.display(),
        root.display()
    );
}

fn try_read(path: &Path, decoder: Option<&str>) -> Option<Vec<u8>> {
    if !path.is_file() {
        return None;
    }
    let Some(command) = decoder else {
        return Some(
            fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display())),
        );
    };
    let resolved = path
        .canonicalize()
        .unwrap_or_else(|error| panic!("resolve {}: {error}", path.display()));
    let output = Command::new(command)
        .args(["-dc", "--"])
        .arg(resolved)
        .output()
        .unwrap_or_else(|error| panic!("decode {}: {error}", path.display()));
    assert!(output.status.success(), "decode {}", path.display());
    Some(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn raw_firmware_precedes_compressed_overrides() {
        let root = env::temp_dir().join(std::format!(
            "gp107-firmware-search-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
        ));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let relative = Path::new("gr/fecs_bl.bin");
        let override_dir = root.join("updates/test-release/gr");
        std::fs::create_dir_all(&override_dir).unwrap();
        std::fs::create_dir_all(root.join("gr")).unwrap();
        // No decoder should be invoked while a raw firmware file exists.
        std::fs::write(override_dir.join("fecs_bl.bin.zst"), b"not selected").unwrap();
        std::fs::write(root.join(relative), b"raw").unwrap();
        let config = Some("CONFIG_FW_LOADER_COMPRESS_ZSTD=y\n");
        assert_eq!(read_from(&root, "test-release", relative, config), b"raw");
        std::fs::write(override_dir.join("fecs_bl.bin"), b"override").unwrap();
        assert_eq!(
            read_from(&root, "test-release", relative, config),
            b"override"
        );
    }
}
