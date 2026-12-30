use flate2::read::GzDecoder;
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use tar::Archive;

use crate::error::{Result, UpdaterError};

fn first_top_dir(extract_dir: &Path) -> Result<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(extract_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.into_iter().next().ok_or_else(|| {
        UpdaterError::new("Archive did not contain a top-level directory".to_string())
    })
}

#[cfg_attr(windows, allow(dead_code))]
pub fn extract_tar_gz(archive_path: &Path, extract_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(extract_dir)?;
    let file = File::open(archive_path)?;
    let gz = GzDecoder::new(file);
    let mut archive = Archive::new(gz);
    archive.set_preserve_permissions(true);

    for entry_res in archive.entries()? {
        let mut entry = entry_res?;
        let rel_path = entry.path()?.into_owned();
        if rel_path.is_absolute()
            || rel_path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            return Err(UpdaterError::new(format!(
                "Unsafe path in tarball: {}",
                rel_path.display()
            )));
        }
        entry.unpack_in(extract_dir)?;
    }

    first_top_dir(extract_dir)
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn extract_zip(archive_path: &Path, extract_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(extract_dir)?;
    let file = File::open(archive_path)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| UpdaterError::new(format!("Failed to open zip archive: {e}")))?;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| UpdaterError::new(format!("Failed reading zip entry: {e}")))?;
        let Some(rel_path) = entry.enclosed_name() else {
            return Err(UpdaterError::new(format!(
                "Unsafe path in zip archive: {}",
                String::from_utf8_lossy(entry.name_raw())
            )));
        };
        let dest = extract_dir.join(rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&dest)?;
        } else {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = File::create(&dest)?;
            std::io::copy(&mut entry, &mut out)?;
        }
    }

    first_top_dir(extract_dir).or_else(|_| Ok(extract_dir.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tempfile::tempdir;

    #[test]
    fn extracts_valid_tar_gz() {
        let dir = tempdir().unwrap();
        let tar_path = dir.path().join("pkg.tar.gz");
        {
            let f = File::create(&tar_path).unwrap();
            let enc = GzEncoder::new(f, Compression::fast());
            let mut builder = tar::Builder::new(enc);

            let data = b"hello";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "Antigravity/antigravity", &data[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }

        let out_dir = dir.path().join("out");
        let top = extract_tar_gz(&tar_path, &out_dir).unwrap();
        assert_eq!(top, out_dir.join("Antigravity"));
        assert_eq!(fs::read(top.join("antigravity")).unwrap(), b"hello");
    }

    #[test]
    fn extracts_valid_zip() {
        use std::io::Write;
        let dir = tempdir().unwrap();
        let zip_path = dir.path().join("pkg.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("Antigravity/Antigravity.exe", opts).unwrap();
            zw.write_all(b"MZ").unwrap();
            zw.finish().unwrap();
        }
        let out_dir = dir.path().join("out");
        let top = extract_zip(&zip_path, &out_dir).unwrap();
        assert_eq!(top, out_dir.join("Antigravity"));
        assert_eq!(fs::read(top.join("Antigravity.exe")).unwrap(), b"MZ");
    }
}
