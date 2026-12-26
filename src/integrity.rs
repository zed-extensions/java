//! SHA-256 checks for downloads whose source publishes a checksum.
//!
//! Zed's `download_file` unpacks while it downloads, so the extension never
//! sees the bytes of a compressed download. A download that must match a
//! checksum is therefore saved as one file, hashed here, and unpacked by
//! [`crate::archive`] only when it matches.

use std::{
    fs::{self, File},
    io::{self, BufReader, Read, Seek},
    path::Path,
};

use sha2::{Digest, Sha256};
use zed_extension_api::{
    self as zed, DownloadedFileType, download_file,
    http_client::{HttpMethod, HttpRequest, fetch},
};

/// Large reads keep the number of WASI calls low for archives of 400 MB.
const READ_BUFFER_SIZE: usize = 1 << 20;
const SHA256_HEX_LEN: usize = 64;

/// The SHA-256 in the checksum file at `checksum_url`, which holds the hash
/// of `file_name` alone. Redirects are not followed, so the hash comes from
/// the host the URL names.
pub fn published_sha256(checksum_url: &str, file_name: &str) -> zed::Result<String> {
    let request = HttpRequest::builder()
        .method(HttpMethod::Get)
        .url(checksum_url)
        .build()?;
    let response = fetch(&request)
        .map_err(|err| format!("Failed to download the checksum of {file_name}: {err}"))?;
    let text = String::from_utf8(response.body)
        .map_err(|_| format!("The checksum at {checksum_url} is not text"))?;
    parse_checksum_file(&text, file_name)
        .map_err(|err| format!("Unexpected checksum at {checksum_url}: {err}"))
}

/// Download `url` to `path` as one file and return it, open at its start,
/// when its SHA-256 is `expected`. Any other file is deleted.
///
/// `path` must be a staging path: the file there is unchecked until this
/// returns, and it stays if Zed quits in between.
pub fn download_verified(url: &str, path: &Path, expected: &str, label: &str) -> zed::Result<File> {
    download_file(
        url,
        &path.to_string_lossy(),
        DownloadedFileType::Uncompressed,
    )
    .map_err(|err| format!("Failed to download {label} from {url}: {err}"))
    .inspect_err(|_| discard(path))?;
    open_verified(path, expected, label)
}

/// Return the file at `path`, open at its start, when its SHA-256 is
/// `expected`, and delete it otherwise. The caller reads from the file that
/// was hashed, so it uses the bytes that were checked, whatever happens to
/// the name in between.
fn open_verified(path: &Path, expected: &str, label: &str) -> zed::Result<File> {
    let verified = open_if_matching(path, expected)
        .map_err(|err| format!("Failed to check {label}: {err}"))
        .and_then(|file| file.ok_or_else(|| mismatch_message(label)));
    verified.inspect_err(|_| discard(path))
}

fn open_if_matching(path: &Path, expected: &str) -> io::Result<Option<File>> {
    let mut file = File::open(path)?;
    if !sha256_hex(&file)?.eq_ignore_ascii_case(expected) {
        return Ok(None);
    }
    file.rewind()?;
    Ok(Some(file))
}

/// Delete a download that must not be used. One that is not there is fine.
fn discard(path: &Path) {
    let _ = fs::remove_file(path);
}

/// SHA-256 of everything left in `reader`, as lowercase hex.
fn sha256_hex(reader: impl Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut reader = BufReader::with_capacity(READ_BUFFER_SIZE, reader);
    io::copy(&mut reader, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// The hash in a checksum file in `sha256sum` format (`<hash> *<file name>`,
/// or the hash alone), as lowercase hex. When the file names a file, it must
/// be `file_name`.
fn parse_checksum_file(text: &str, file_name: &str) -> zed::Result<String> {
    let mut fields = text.split_whitespace();
    let hash = fields
        .next()
        .ok_or("The checksum file is empty")?
        .to_ascii_lowercase();
    if hash.len() != SHA256_HEX_LEN || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("The checksum file does not start with a SHA-256".to_string());
    }
    if let Some(name) = fields.next() {
        let name = name.strip_prefix('*').unwrap_or(name);
        if name != file_name {
            return Err(format!(
                "The checksum file is for {name}, not for {file_name}"
            ));
        }
    }
    if fields.next().is_some() {
        return Err("The checksum file has more than one entry".to_string());
    }
    Ok(hash)
}

/// The error shown when a download does not match its checksum.
fn mismatch_message(label: &str) -> String {
    format!(
        "The downloaded {label} did not match its published checksum, so it was deleted and not \
         used. Restart the language server to download it again. If this keeps happening, \
         please open an issue."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn hash_is_plain_sha256() {
        assert_eq!(sha256_hex(&b"abc"[..]).unwrap(), ABC_SHA256);
    }

    #[test]
    fn a_matching_file_is_returned_at_its_start() {
        let dir = crate::util::test_util::unique_temp_dir("integrity-match");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("abc");
        fs::write(&path, b"abc").unwrap();

        let mut content = String::new();
        let mut file = open_verified(&path, ABC_SHA256, "test file").unwrap();
        file.read_to_string(&mut content).unwrap();
        assert_eq!(content, "abc");
        assert!(open_verified(&path, &ABC_SHA256.to_ascii_uppercase(), "test file").is_ok());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_does_not_match_is_deleted() {
        let dir = crate::util::test_util::unique_temp_dir("integrity-mismatch");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("abc");
        fs::write(&path, b"abd").unwrap();

        let err = open_verified(&path, ABC_SHA256, "test file").unwrap_err();

        assert_eq!(err, mismatch_message("test file"));
        assert!(!path.exists());
        let missing = open_verified(&path, ABC_SHA256, "test file").unwrap_err();
        assert!(
            missing.starts_with("Failed to check test file"),
            "{missing}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn checksum_files_name_the_archive() {
        let hash = "4e6a20b92b6e0c79627fa1a9a1f8f3eed45a40c8abe3fe731240c05faf9dd4dd";
        let name = "intellij-server-271.3588.0-aarch64.sit";
        // As published by JetBrains: binary mode marker, no trailing newline.
        assert_eq!(
            parse_checksum_file(&format!("{hash} *{name}"), name).unwrap(),
            hash
        );
        assert_eq!(
            parse_checksum_file(&format!("{hash}  {name}\n"), name).unwrap(),
            hash
        );
        assert_eq!(
            parse_checksum_file(&hash.to_ascii_uppercase(), name).unwrap(),
            hash
        );

        let other = parse_checksum_file(&format!("{hash} *intellij-server.tar.gz"), name);
        assert!(other.unwrap_err().contains("not for"));
        for text in [
            "",
            "\n",
            "abc *intellij-server-271.3588.0-aarch64.sit",
            "<html>Not found</html>",
            &format!("{hash} *{name}\n{hash} *{name}"),
            &format!("{} *{name}", "g".repeat(64)),
        ] {
            assert!(parse_checksum_file(text, name).is_err(), "{text}");
        }
    }
}
