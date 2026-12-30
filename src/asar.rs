use serde_json::Value;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::error::{Result, UpdaterError};
use crate::models::PNG_MAGIC;

fn find_asar_file<'a>(
    files_map: &'a serde_json::Map<String, Value>,
    target_name: &str,
    prefix: PathBuf,
) -> Option<(&'a serde_json::Map<String, Value>, PathBuf)> {
    if let Some(Value::Object(direct)) = files_map.get(target_name)
        && !direct.contains_key("files")
    {
        return Some((direct, prefix.join(target_name)));
    }
    for (name, entry) in files_map {
        if let Value::Object(obj) = entry
            && let Some(Value::Object(nested)) = obj.get("files")
            && let Some(found) = find_asar_file(nested, target_name, prefix.join(name))
        {
            return Some(found);
        }
    }
    None
}

fn read_asar_file(asar_path: &Path, target_name: &str) -> Result<Vec<u8>> {
    if !asar_path.is_file() {
        return Err(UpdaterError::new(format!(
            "Hub ASAR archive not found: {}",
            asar_path.display()
        )));
    }

    let file_size = asar_path.metadata()?.len();
    if file_size < 16 {
        return Err(UpdaterError::new(format!(
            "Corrupt or truncated ASAR archive: {}",
            asar_path.display()
        )));
    }

    let mut fh = File::open(asar_path)?;
    let mut prefix = [0u8; 16];
    fh.read_exact(&mut prefix)?;

    let header_size = u32::from_le_bytes(prefix[4..8].try_into().unwrap()) as u64;
    let json_size = u32::from_le_bytes(prefix[12..16].try_into().unwrap()) as u64;
    let payload_base = 8 + header_size;

    if header_size < 8 || 16 + json_size > file_size || payload_base > file_size {
        return Err(UpdaterError::new(format!(
            "Invalid ASAR header sizes in {}",
            asar_path.display()
        )));
    }

    let mut raw_header = vec![0u8; json_size as usize];
    fh.read_exact(&mut raw_header)?;
    let header: Value = serde_json::from_slice(&raw_header).map_err(|e| {
        UpdaterError::new(format!(
            "Malformed ASAR header JSON in {}: {e}",
            asar_path.display()
        ))
    })?;

    let files_map = header
        .as_object()
        .and_then(|o| o.get("files"))
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            UpdaterError::new(format!(
                "ASAR header missing 'files' map in {}",
                asar_path.display()
            ))
        })?;

    let (entry, rel_path) = find_asar_file(files_map, target_name, PathBuf::new()).ok_or_else(|| {
        UpdaterError::new(format!(
            "{target_name} not found inside {}",
            asar_path.display()
        ))
    })?;

    if entry
        .get("unpacked")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        let unpacked_name = format!(
            "{}.unpacked",
            asar_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("app.asar")
        );
        let unpacked_path = asar_path.with_file_name(unpacked_name).join(rel_path);
        if !unpacked_path.is_file() {
            return Err(UpdaterError::new(format!(
                "Unpacked {target_name} not found at {}",
                unpacked_path.display()
            )));
        }
        Ok(std::fs::read(unpacked_path)?)
    } else {
        let raw_size = entry
            .get("size")
            .and_then(|v| v.as_u64())
            .filter(|&s| s > 0)
            .ok_or_else(|| {
                UpdaterError::new(format!(
                    "Invalid ASAR entry size for {target_name} in {}",
                    asar_path.display()
                ))
            })?;
        let offset = match entry.get("offset") {
            Some(Value::String(s)) => s.parse::<u64>().map_err(|_| {
                UpdaterError::new(format!(
                    "Invalid ASAR offset for {target_name} in {}",
                    asar_path.display()
                ))
            })?,
            Some(Value::Number(n)) => n.as_u64().ok_or_else(|| {
                UpdaterError::new(format!(
                    "Invalid ASAR offset for {target_name} in {}",
                    asar_path.display()
                ))
            })?,
            _ => {
                return Err(UpdaterError::new(format!(
                    "Missing ASAR offset for {target_name} in {}",
                    asar_path.display()
                )))
            }
        };

        if payload_base
            .checked_add(offset)
            .and_then(|v| v.checked_add(raw_size))
            .is_none_or(|end| end > file_size)
        {
            return Err(UpdaterError::new(format!(
                "ASAR {target_name} slice out of bounds in {}",
                asar_path.display()
            )));
        }

        fh.seek(SeekFrom::Start(payload_base + offset))?;
        let mut buf = vec![0u8; raw_size as usize];
        fh.read_exact(&mut buf)?;
        Ok(buf)
    }
}

pub fn extract_hub_icon_from_asar(asar_path: &Path) -> Result<Vec<u8>> {
    let icon_bytes = read_asar_file(asar_path, "icon.png")?;
    if !icon_bytes.starts_with(PNG_MAGIC) {
        return Err(UpdaterError::new(format!(
            "Extracted Hub icon from {} is not a valid PNG",
            asar_path.display()
        )));
    }
    Ok(icon_bytes)
}

pub fn extract_hub_version_from_asar(asar_path: &Path) -> Result<String> {
    let pkg_bytes = read_asar_file(asar_path, "package.json")?;
    let pkg: Value = serde_json::from_slice(&pkg_bytes)?;
    pkg.get("version")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| UpdaterError::new("package.json inside app.asar missing version"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    fn build_asar(files_json: serde_json::Value, payload: &[u8]) -> Vec<u8> {
        let header_bytes = serde_json::to_vec(&files_json).unwrap();
        let json_len = header_bytes.len() as u32;
        let aligned_json = (json_len + 3) & !3;
        let header_size = aligned_json + 8;

        let mut out = Vec::new();
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&header_size.to_le_bytes());
        out.extend_from_slice(&(aligned_json + 4).to_le_bytes());
        out.extend_from_slice(&json_len.to_le_bytes());
        out.extend_from_slice(&header_bytes);
        out.resize(16 + aligned_json as usize, 0);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn extracts_nested_icon_from_asar() {
        let dir = tempdir().unwrap();
        let asar_path = dir.path().join("app.asar");
        let mut png = PNG_MAGIC.to_vec();
        png.extend_from_slice(b"FAKEPNGDATA");

        let header = serde_json::json!({
            "files": {
                "assets": {
                    "files": {
                        "icon.png": {
                            "size": png.len(),
                            "offset": "0"
                        }
                    }
                }
            }
        });
        let raw = build_asar(header, &png);
        let mut f = File::create(&asar_path).unwrap();
        f.write_all(&raw).unwrap();

        let extracted = extract_hub_icon_from_asar(&asar_path).unwrap();
        assert_eq!(extracted, png);
    }
}
