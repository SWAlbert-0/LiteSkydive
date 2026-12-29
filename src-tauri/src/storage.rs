use std::fs;
use std::path::{Path, PathBuf};

/// Returns the LiteSkydive data directory (`%APPDATA%/LiteSkydive` on Windows).
pub fn data_dir() -> Result<PathBuf, String> {
    let base = directories::BaseDirs::new()
        .ok_or_else(|| "无法定位用户数据目录".to_string())?;
    let dir = base.config_dir().join("LiteSkydive");
    if !dir.exists() {
        fs::create_dir_all(&dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
    }
    Ok(dir)
}

/// Atomically writes bytes to `path` via a sibling temporary file to prevent corruption.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建父目录失败: {e}"))?;
    }
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("data"),
        uuid::Uuid::new_v4()
    );
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, bytes).map_err(|e| format!("写入临时文件失败: {e}"))?;

    // On Windows, fs::rename fails if target exists in some cases; remove-then-rename or replace safely.
    if path.exists() {
        if let Err(_rename_err) = fs::rename(&tmp_path, path) {
            let backup_path = path.with_extension("bak");
            let _ = fs::remove_file(&backup_path);
            let _ = fs::rename(path, &backup_path);
            if let Err(e) = fs::rename(&tmp_path, path) {
                let _ = fs::rename(&backup_path, path);
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("替换目标文件失败: {e}"));
            }
            let _ = fs::remove_file(&backup_path);
        }
    } else if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("提交目标文件失败: {e}"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_creates_and_overwrites() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test_atomic_{}", uuid::Uuid::new_v4()));
        let file = dir.join("sample.json");
        write_atomic(&file, b"{\"v\":1}").expect("initial write");
        assert_eq!(fs::read_to_string(&file).unwrap(), "{\"v\":1}");
        write_atomic(&file, b"{\"v\":2}").expect("overwrite");
        assert_eq!(fs::read_to_string(&file).unwrap(), "{\"v\":2}");
        let _ = fs::remove_dir_all(&dir);
    }
}
