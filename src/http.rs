use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use url::Url;

use crate::error::{Result, UpdaterError};
use crate::models::{DOWNLOAD_CHUNK_SIZE, VERSION};

pub fn require_https(raw: &str) -> Result<Url> {
    let parsed = Url::parse(raw)
        .map_err(|e| UpdaterError::new(format!("Invalid URL {raw:?}: {e}")))?;
    if parsed.scheme() != "https" || !parsed.has_host() {
        return Err(UpdaterError::new(format!("Refusing non-HTTPS URL: {raw}")));
    }
    Ok(parsed)
}

pub fn quote_url_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.contains(' ') {
        return Ok(trimmed.replace(' ', "%20"));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|e| UpdaterError::new(format!("Invalid URL {raw:?}: {e}")))?;
    Ok(parsed.into())
}

fn make_agent(timeout_secs: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .build();
    let config = ureq::config::Config::builder()
        .tls_config(tls)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .http_status_as_error(false)
        .build();
    ureq::Agent::new_with_config(config)
}

pub fn open_https_stream(
    raw_url: &str,
    timeout_secs: u64,
    accept: Option<&str>,
) -> Result<(ureq::http::Response<ureq::Body>, String)> {
    let agent = make_agent(timeout_secs);
    let user_agent = format!("antigravity-update/{VERSION}");
    let mut current = require_https(raw_url)?.to_string();

    for _hop in 0..10 {
        let mut req = agent.get(&current).header("User-Agent", &user_agent);
        if let Some(acc) = accept {
            req = req.header("Accept", acc);
        }

        let resp = req.call().map_err(|e| {
            UpdaterError::new(format!("Network error fetching {current}: {e}"))
        })?;

        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    UpdaterError::new(format!("HTTP {status} redirect without Location from {current}"))
                })?;
            let base = Url::parse(&current).map_err(|e| UpdaterError::new(e.to_string()))?;
            let next = base
                .join(loc)
                .map_err(|e| UpdaterError::new(format!("Invalid redirect URL {loc:?}: {e}")))?;
            let next_str = next.as_str().to_string();
            require_https(&next_str)?;
            current = next_str;
            continue;
        }

        if !(200..300).contains(&status) {
            return Err(UpdaterError::new(format!("HTTP {status} fetching {current}")));
        }

        return Ok((resp, current));
    }

    Err(UpdaterError::new(format!("Too many redirects fetching {raw_url}")))
}

pub fn probe_url_reachable(raw_url: &str, timeout_secs: u64) -> Result<u16> {
    let agent = make_agent(timeout_secs);
    let user_agent = format!("antigravity-update/{VERSION}");
    let url = require_https(raw_url)?.to_string();

    for (idx, method_head) in [true, false].into_iter().enumerate() {
        let resp = if method_head {
            agent
                .head(&url)
                .header("User-Agent", &user_agent)
                .call()
        } else {
            agent
                .get(&url)
                .header("User-Agent", &user_agent)
                .header("Range", "bytes=0-0")
                .call()
        }
        .map_err(|e| UpdaterError::new(format!("Network error probing {url}: {e}")))?;

        let status = resp.status().as_u16();
        if status == 405 && idx == 0 {
            continue;
        }
        if status == 200 || status == 206 {
            return Ok(status);
        }
        return Err(UpdaterError::new(format!("HTTP {status} probing {url}")));
    }
    unreachable!()
}

pub fn http_get_text(raw_url: &str, timeout_secs: u64, accept: Option<&str>) -> Result<String> {
    let (mut resp, final_url) = open_https_stream(raw_url, timeout_secs, accept)?;
    resp.body_mut()
        .read_to_string()
        .map_err(|e| UpdaterError::new(format!("Failed reading response from {final_url}: {e}")))
}

pub fn http_get_json<T: serde::de::DeserializeOwned>(raw_url: &str) -> Result<T> {
    let text = http_get_text(raw_url, 30, Some("application/json"))?;
    serde_json::from_str(&text)
        .map_err(|e| UpdaterError::new(format!("Malformed JSON response from {raw_url}: {e}")))
}

pub fn download_and_verify<F>(
    raw_url: &str,
    dest_path: &Path,
    expected_sha256: Option<&str>,
    require_content_length: bool,
    cancel: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<String>
where
    F: FnMut(u64, Option<u64>),
{
    let (mut resp, final_url) = open_https_stream(raw_url, 600, None)?;

    let expected_length: Option<u64> = match resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
    {
        Some(raw_cl) => {
            let parsed = raw_cl.trim().parse::<u64>().map_err(|_| {
                UpdaterError::new(format!(
                    "Invalid Content-Length header ({raw_cl:?}) from {final_url}"
                ))
            })?;
            if parsed == 0 {
                return Err(UpdaterError::new(format!(
                    "Invalid Content-Length header (0) from {final_url}"
                )));
            }
            Some(parsed)
        }
        None if require_content_length => {
            return Err(UpdaterError::new(format!(
                "Missing Content-Length header from {final_url}"
            )));
        }
        None => None,
    };

    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let file = File::create(dest_path)?;
    let mut writer = BufWriter::with_capacity(DOWNLOAD_CHUNK_SIZE, file);
    let mut reader = resp.body_mut().as_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; DOWNLOAD_CHUNK_SIZE];
    let mut downloaded: u64 = 0;

    on_progress(0, expected_length);

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            drop(writer);
            let _ = std::fs::remove_file(dest_path);
            return Err(UpdaterError::Cancelled);
        }

        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        downloaded += n as u64;
        on_progress(downloaded, expected_length);
    }

    writer.flush()?;

    if let Some(expected) = expected_length
        && downloaded != expected
    {
        return Err(UpdaterError::new(format!(
            "Truncated download from {final_url}: got {downloaded} bytes, expected {expected}"
        )));
    }

    let digest = hex::encode(hasher.finalize());
    if let Some(exp) = expected_sha256 {
        let exp_lower = exp.trim().to_ascii_lowercase();
        if !constant_time_eq(digest.as_bytes(), exp_lower.as_bytes()) {
            return Err(UpdaterError::new(format!(
                "SHA-256 mismatch for {final_url}: expected {exp_lower}, got {digest}"
            )));
        }
    }

    Ok(digest)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_https() {
        assert!(require_https("http://example.com/a").is_err());
        assert!(require_https("file:///etc/passwd").is_err());
        assert!(require_https("https://example.com/a").is_ok());
    }
}
