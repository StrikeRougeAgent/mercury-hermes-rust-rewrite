//! Session-owned snapshots of files explicitly attached in the desktop composer.
//! History stores references. Provider requests read only validated local blobs.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub const MAX_ATTACHMENTS: usize = 8;
pub const MAX_ATTACHMENT_BYTES: u64 = 4 * 1024 * 1024;
// Including one extra byte lets the read detect growth after the metadata check.
const ATTACHMENT_READ_LIMIT: u64 = MAX_ATTACHMENT_BYTES + 1;
const MAX_TEXT: usize = 128 * 1024;
pub const MAX_ATTACHMENT_TOTAL_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Attachment {
    pub name: String,
    digest: String,
    pub media_type: String,
    bytes: usize,
}

fn hash(data: &[u8]) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for byte in digest(&SHA256, data).as_ref() {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

fn media_type(data: &[u8]) -> Result<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok("image/png");
    }
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return Ok("image/jpeg");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Ok("image/gif");
    }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        return Ok("image/webp");
    }
    ensure!(
        !data.contains(&0) && std::str::from_utf8(data).is_ok(),
        "Choose a UTF-8 text file, PNG, JPEG, GIF or WebP image"
    );
    ensure!(
        data.len() <= MAX_TEXT,
        "Text attachments must be 128 KiB or smaller"
    );
    Ok("text/plain")
}
pub(crate) fn tool_type(data: &[u8]) -> Result<&'static str> {
    if data.starts_with(b"%PDF-") { return Ok("application/pdf"); }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WAVE") { return Ok("audio/wav"); }
    if data.starts_with(b"ID3") || (data.first() == Some(&0xff) && data.get(1).is_some_and(|b| b & 0xe0 == 0xe0 && b & 6 != 0)) {
        return Ok("audio/mpeg");
    }
    media_type(data)
}

fn blob_dir(session: &Path) -> Result<PathBuf> {
    let path = session.join("attachments");
    if let Err(error) = fs::create_dir(&path) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error.into());
        }
    }
    ensure!(
        fs::symlink_metadata(&path)?.file_type().is_dir(),
        "Invalid attachment directory"
    );
    Ok(path)
}

impl Attachment {
    pub(crate) fn byte_len(&self) -> usize { self.bytes }

    /// Retained request size: about four bytes per text token, or a fixed image allowance.
    pub fn estimated_tokens(&self) -> usize {
        if self.media_type == "text/plain" { self.bytes.div_ceil(4) } else { crate::context::IMAGE_TOKENS }
    }

    pub fn capture(session: &Path, selected: &Path) -> Result<Self> {
        ensure!(fs::metadata(selected)?.is_file(), "Select a regular file");
        let file = fs::File::open(selected).context("Could not read the selected file")?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= MAX_ATTACHMENT_BYTES,
            "Attachments must be regular files of 4 MiB or smaller"
        );
        let name = selected
            .file_name()
            .and_then(|value| value.to_str())
            .context("The filename must be valid UTF-8")?
            .to_owned();
        ensure!(
            !name.chars().any(char::is_control) && name.len() <= 1024,
            "Unsupported filename"
        );
        let data = read_attachment_bytes(file)?;
        ensure!(
            data.len() as u64 <= MAX_ATTACHMENT_BYTES,
            "Attachment grew past 4 MiB while reading"
        );
        Self::capture_bytes(session, name, &data)
    }

    pub fn capture_data_url(session: &Path, name: String, url: &str) -> Result<Self> {
        let (header, encoded) = url.split_once(',').context("Invalid data URL")?;
        ensure!(header.starts_with("data:") && header.ends_with(";base64"), "Expected a base64 data URL");
        ensure!(encoded.len() <= 4 * (MAX_ATTACHMENT_BYTES as usize).div_ceil(3), "File exceeds the attachment limit");
        let data = STANDARD.decode(encoded).context("Invalid attachment encoding")?;
        Self::capture_bytes(session, name, &data)
    }

    pub fn validate_bytes(name: &str, data: &[u8]) -> Result<&'static str> {
        ensure!(data.len() <= MAX_ATTACHMENT_BYTES as usize, "Attachments must be 4 MiB or smaller");
        ensure!(!name.is_empty() && name.len() <= 1024 && !name.chars().any(char::is_control), "Unsupported filename");
        media_type(data)
    }

    /// Read a source attachment with a bounded read and validate its filename and media.
    pub fn read_validated(name: &str, file: impl Read) -> Result<Vec<u8>> {
        let data = read_attachment_bytes(file)?;
        Self::validate_bytes(name, &data)?;
        Ok(data)
    }

    pub fn capture_bytes(session: &Path, name: String, data: &[u8]) -> Result<Self> {
        let media_type = Self::validate_bytes(&name, data)?.to_owned();
        Self::store(session, name, media_type, data)
    }

    pub(crate) fn capture_tool_media(session: &Path, mime: &str, data: &[u8]) -> Result<Self> {
        ensure!(data.len() <= MAX_ATTACHMENT_BYTES as usize && !data.is_empty(), "Invalid tool attachment size");
        ensure!(tool_type(data)? == mime, "Tool attachment does not match its media type");
        let extension = match mime {
            "application/pdf" => "pdf", "audio/mpeg" => "mp3", "audio/wav" => "wav",
            "image/png" => "png", "image/jpeg" => "jpg", "image/gif" => "gif", "image/webp" => "webp",
            _ => bail!("Unsupported tool media type"),
        };
        Self::store(session, format!("tool-result.{extension}"), mime.into(), data)
    }

    fn store(session: &Path, name: String, media_type: String, data: &[u8]) -> Result<Self> {
        let key = hash(data);
        let dir = blob_dir(session)?;
        let mut file = NamedTempFile::new_in(&dir)?;
        file.write_all(data)?;
        file.as_file().sync_all()?;
        let path = dir.join(&key);
        match file.persist_noclobber(&path) {
            Ok(_) => {}
            // The same content is already saved, unless that copy has changed on disk: then the
            // fresh copy replaces it, so attaching the original file again repairs it.
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                if !intact(&path, &key) { e.file.persist(&path).map_err(|e| e.error)?; }
            }
            Err(e) => return Err(e.error.into()),
        }
        Ok(Self {
            name,
            digest: key,
            media_type,
            bytes: data.len(),
        })
    }

    pub fn data(&self, session: &Path) -> Result<Vec<u8>> {
        self.read_verified(session, media_type)
    }

    /// The verified bytes of a tool result this turn stored, for delivery to a client.
    pub fn tool_media(&self, session: &Path) -> Result<Vec<u8>> {
        self.tool_data(session)
    }

    pub(crate) fn tool_data(&self, session: &Path) -> Result<Vec<u8>> {
        self.read_verified(session, tool_type)
    }

    fn read_verified(&self, session: &Path, identify: fn(&[u8]) -> Result<&'static str>) -> Result<Vec<u8>> {
        ensure!(
            self.digest.len() == 64 && self.digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid attachment reference"
        );
        let path = blob_dir(session)?.join(&self.digest);
        let meta = fs::symlink_metadata(&path).context("An attached file snapshot is missing")?;
        ensure!(
            meta.file_type().is_file()
                && meta.len() <= MAX_ATTACHMENT_BYTES
                && meta.len() == self.bytes as u64,
            "Invalid attachment snapshot"
        );
        let data = read_attachment_bytes(fs::File::open(&path)?)?;
        ensure!(
            hash(&data) == self.digest && identify(&data)? == self.media_type,
            "The saved attachment has changed"
        );
        Ok(data)
    }
    pub fn snapshot_path(&self, session: &Path) -> Result<PathBuf> {
        self.validate_snapshot(session)?;
        Ok(blob_dir(session)?.join(&self.digest))
    }

    pub fn validate_snapshot(&self, session: &Path) -> Result<()> {
        ensure!(!self.name.is_empty() && self.name.len() <= 1024 && !self.name.chars().any(char::is_control), "Invalid attachment name");
        self.data(session).map(|_| ())
    }
    pub fn validate_set(files: &[Self]) -> Result<()> {
        Self::validate_group(files.iter())
    }

    pub fn validate_group<'a>(files: impl Iterator<Item = &'a Self>) -> Result<()> {
        let mut total = 0usize;
        for (index, file) in files.enumerate() {
            ensure!(index < MAX_ATTACHMENTS, "Attach up to eight files per message");
            total = total.checked_add(file.bytes).context("Invalid attachment sizes")?;
            ensure!(total <= MAX_ATTACHMENT_TOTAL_BYTES, "Combined attachments must be 8 MiB or smaller");
        }
        Ok(())
    }
    pub(crate) fn user_content(session: &Path, prompt: &str, files: &[Self]) -> Result<Value> {
        if files.is_empty() {
            return Ok(json!(prompt));
        }
        Self::validate_set(files)?;
        let mut content = Vec::new();
        if !prompt.is_empty() {
            content.push(json!({"type":"text","text":prompt}));
        }
        for file in files {
            let data = file.data(session)?;
            if file.media_type == "text/plain" {
                let label = serde_json::to_string(&file.name)?;
                let source = std::str::from_utf8(&data)?;
                content
                    .push(json!({"type":"text","text":format!("Attached file {label}\n{source}")}));
            } else {
                content.push(json!({"type":"image_url","image_url":{"url":format!("data:{};base64,{}", file.media_type, STANDARD.encode(data))}}));
            }
        }
        Ok(Value::Array(content))
    }
}

fn read_attachment_bytes(file: impl Read) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    file.take(ATTACHMENT_READ_LIMIT).read_to_end(&mut data)?;
    Ok(data)
}

/// Whether a saved snapshot is a regular file holding exactly the content its name is the hash of.
fn intact(path: &Path, key: &str) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else { return false };
    meta.file_type().is_file() && meta.len() <= MAX_ATTACHMENT_BYTES
        && fs::File::open(path).and_then(read_attachment_bytes).is_ok_and(|data| hash(&data) == key)
}

pub(crate) fn anthropic_user_content(content: &Value) -> Result<Vec<Value>> {
    if let Some(text) = content.as_str() {
        return Ok(vec![json!({"type":"text","text":text})]);
    }
    content.as_array().context("Invalid user content")?.iter().map(|p| match p["type"].as_str() {
        Some("text") => Ok(p.clone()),
        Some("image_url") => {
            let (media,data)=p["image_url"]["url"].as_str().and_then(|s|s.strip_prefix("data:")).and_then(|s|s.split_once(";base64,")).context("Invalid image attachment")?;
            Ok(json!({"type":"image","source":{"type":"base64","media_type":media,"data":data}}))
        }
        _=>bail!("Unsupported attachment content"),
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshots_ignore_later_changes_and_reject_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("example.txt");
        fs::write(&original, "captured").unwrap();
        let a = Attachment::capture(dir.path(), &original).unwrap();
        fs::write(&original, "replacement").unwrap();
        let content =
            Attachment::user_content(dir.path(), "Read", std::slice::from_ref(&a)).unwrap();
        assert_eq!(
            content[1]["text"],
            "Attached file \"example.txt\"\ncaptured"
        );
        fs::write(dir.path().join("attachments").join(&a.digest), "modified").unwrap();
        assert!(a.data(dir.path()).is_err());
    }
    #[test]
    fn image_is_sent_in_the_selected_providers_wire_format() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("image");
        fs::write(&file, b"\x89PNG\r\n\x1a\nfixture").unwrap();
        let attachment = Attachment::capture(dir.path(), &file).unwrap();
        let value = Attachment::user_content(dir.path(), "describe", &[attachment]).unwrap();
        assert!(
            value[1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        let blocks = anthropic_user_content(&value).unwrap();
        assert_eq!(blocks[1]["source"]["media_type"], "image/png");
    }

    #[test]
    fn attaching_the_original_again_repairs_a_changed_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let attach = || Attachment::capture_bytes(dir.path(), "notes.txt".into(), b"notes").unwrap();
        let path = attach().snapshot_path(dir.path()).unwrap();
        fs::write(&path, b"other").unwrap();
        assert_eq!(attach().data(dir.path()).unwrap(), b"notes", "the fresh copy replaced the changed one");
    }

    #[test]
    fn a_snapshot_at_the_file_limit_is_intact() {
        let dir = tempfile::tempdir().unwrap();
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.resize(MAX_ATTACHMENT_BYTES as usize, 0);
        let source = dir.path().join("large.png");
        fs::write(&source, &data).unwrap();
        let attachment = Attachment::capture(dir.path(), &source).unwrap();
        assert_eq!(attachment.data(dir.path()).unwrap(), data);
        let path = attachment.snapshot_path(dir.path()).unwrap();
        assert!(intact(&path, &attachment.digest));
    }

    #[test]
    fn attachment_reads_keep_one_byte_beyond_the_file_limit() {
        let source = std::io::repeat(b'x').take(MAX_ATTACHMENT_BYTES + 2);
        assert_eq!(read_attachment_bytes(source).unwrap().len() as u64, MAX_ATTACHMENT_BYTES + 1);
    }

    #[test]
    fn validated_attachment_reads_reject_growth_past_the_limit() {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.resize(MAX_ATTACHMENT_BYTES as usize, 0);
        assert_eq!(Attachment::read_validated("large.png", data.as_slice()).unwrap(), data);
        data.push(0);
        let error = Attachment::read_validated("large.png", data.as_slice()).unwrap_err();
        assert_eq!(error.to_string(), "Attachments must be 4 MiB or smaller");
    }

    #[test]
    fn attachment_groups_enforce_both_size_and_file_count() {
        let dir = tempfile::tempdir().unwrap();
        let small = Attachment::capture_bytes(dir.path(), "notes.txt".into(), b"notes").unwrap();
        let large = Attachment { bytes: MAX_ATTACHMENT_BYTES as usize, ..small.clone() };

        assert!(Attachment::validate_set(&[large.clone(), large.clone()]).is_ok());
        assert!(Attachment::validate_set(&[large.clone(), large, small.clone()]).is_err());
        assert!(Attachment::validate_set(&vec![small.clone(); MAX_ATTACHMENTS]).is_ok());
        assert!(Attachment::validate_set(&vec![small; MAX_ATTACHMENTS + 1]).is_err());
    }

    #[test]
    fn a_tool_media_attachment_returns_its_verified_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let png: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R'];
        let attachment = Attachment::capture_tool_media(dir.path(), "image/png", png).unwrap();
        assert_eq!(attachment.name, "tool-result.png");
        assert_eq!(attachment.tool_media(dir.path()).unwrap(), png);
        // A blob that no longer matches its digest is refused, not returned.
        let blob = std::fs::read_dir(dir.path().join("attachments")).unwrap()
            .next().unwrap().unwrap().path();
        std::fs::write(&blob, b"tampered").unwrap();
        assert!(attachment.tool_media(dir.path()).is_err());
    }
}
