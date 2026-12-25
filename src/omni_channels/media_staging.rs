use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::card_ast::{CardAccentColor, CardButton, KeyValueItem, UniversalCard};
use super::envelope::{MediaModality, OutboundAttachment};
use super::error::{OmniError, OmniResult, PlatformId};
use super::sqlite_schema::OmniPersistenceStore;

const MEDIA_NAMESPACE: &str = "omni_staged_media";

/// Security classification discovered during magic-byte inspection of inbound media bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaSafetyVerdict {
    Clean,
    MimeExtensionMismatch,
    ActiveScriptSmuggling,
    ExecutableBinaryBlocked,
}

/// Durable metadata record for a content-addressed staged media blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedMediaArtifact {
    pub artifact_id: String,
    pub sha256_hex: String,
    pub sanitized_filename: String,
    pub declared_mime: String,
    pub sniffed_mime: String,
    pub modality: MediaModality,
    pub size_bytes: u64,
    pub safety_verdict: MediaSafetyVerdict,
    pub source_platform: PlatformId,
    pub disk_path: Option<PathBuf>,
    pub staged_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Cross-platform adaptation plan computed before sending a staged artifact to `target_platform`.
#[derive(Debug, Clone, PartialEq)]
pub enum OutboundMediaAdaptation {
    /// Payload fits natively inside `target_platform` size and format rules.
    NativeUpload(OutboundAttachment),
    /// Format transcoded / re-wrapped (e.g. WebP sticker -> PNG metadata or voice container hint).
    TranscodedUpload {
        attachment: OutboundAttachment,
        transcode_note: String,
    },
    /// Exceeds target platform upload byte cap; degrade gracefully to an interactive download card.
    OversizedDownloadCard {
        card: UniversalCard,
        platform_limit_bytes: u64,
    },
}

struct InMemoryBlobPool {
    max_total_bytes: usize,
    used_bytes: usize,
    blobs: HashMap<String, Vec<u8>>,
    lru_order: VecDeque<String>,
}

impl InMemoryBlobPool {
    fn new(max_total_bytes: usize) -> Self {
        Self {
            max_total_bytes: max_total_bytes.max(1024 * 1024),
            used_bytes: 0,
            blobs: HashMap::new(),
            lru_order: VecDeque::new(),
        }
    }

    fn insert(&mut self, sha256_hex: String, bytes: Vec<u8>) {
        if bytes.len() > self.max_total_bytes || self.blobs.contains_key(&sha256_hex) {
            return;
        }
        while self.used_bytes + bytes.len() > self.max_total_bytes {
            let Some(oldest) = self.lru_order.pop_front() else { break };
            if let Some(removed) = self.blobs.remove(&oldest) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.len());
            }
        }
        self.used_bytes += bytes.len();
        self.lru_order.push_back(sha256_hex.clone());
        self.blobs.insert(sha256_hex, bytes);
    }

    fn get(&self, sha256_hex: &str) -> Option<Vec<u8>> {
        self.blobs.get(sha256_hex).cloned()
    }

    fn remove(&mut self, sha256_hex: &str) {
        if let Some(removed) = self.blobs.remove(sha256_hex) {
            self.used_bytes = self.used_bytes.saturating_sub(removed.len());
        }
    }
}

/// Content-Addressed Media Attachment Staging, Magic-Byte Sanitizer & Transcoding Planner.
pub struct MediaStagingRegistry {
    store: Arc<OmniPersistenceStore>,
    staging_dir: Option<PathBuf>,
    max_single_file_bytes: usize,
    ttl_ms: i64,
    external_download_base_url: Option<String>,
    pool: Mutex<InMemoryBlobPool>,
}

impl MediaStagingRegistry {
    pub fn new(
        store: Arc<OmniPersistenceStore>,
        staging_dir: Option<PathBuf>,
        max_single_file_bytes: usize,
        in_memory_pool_bytes: usize,
        ttl_ms: i64,
    ) -> Self {
        Self {
            store,
            staging_dir,
            max_single_file_bytes: max_single_file_bytes.max(64 * 1024),
            ttl_ms: ttl_ms.max(60_000),
            external_download_base_url: None,
            pool: Mutex::new(InMemoryBlobPool::new(in_memory_pool_bytes)),
        }
    }

    pub fn with_external_download_base(mut self, base_url: impl Into<String>) -> Self {
        self.external_download_base_url = Some(base_url.into());
        self
    }

    /// Per-platform maximum direct attachment upload budget in bytes.
    pub fn platform_upload_limit_bytes(platform: PlatformId) -> u64 {
        match platform {
            PlatformId::Discord => 10 * 1024 * 1024,
            PlatformId::WeCom => 20 * 1024 * 1024,
            PlatformId::DingTalk => 20 * 1024 * 1024,
            PlatformId::Feishu => 30 * 1024 * 1024,
            PlatformId::Telegram => 50 * 1024 * 1024,
            PlatformId::Slack => 100 * 1024 * 1024,
            PlatformId::Matrix => 50 * 1024 * 1024,
            PlatformId::GenericWebhook | PlatformId::OneBot | PlatformId::PlainText => {
                25 * 1024 * 1024
            }
        }
    }

    /// Sanitize untrusted attachment filenames against path traversal, null bytes, and hidden dotfiles.
    pub fn sanitize_filename(raw: &str) -> String {
        let base = raw
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("attachment")
            .trim();
        let cleaned: String = base
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') || (!c.is_control() && c > '\u{7f}') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let trimmed = cleaned.trim_start_matches('.').trim_matches('_');
        if trimmed.is_empty() {
            "attachment.bin".into()
        } else {
            trimmed.chars().take(120).collect()
        }
    }

    /// Inspect leading magic bytes to determine true MIME type and detect executable or script smuggling.
    pub fn sniff_magic_mime(bytes: &[u8], declared_mime: &str) -> (String, MediaSafetyVerdict) {
        if bytes.starts_with(b"\x7FELF")
            || bytes.starts_with(b"MZ")
            || bytes.starts_with(b"\x00asm")
            || bytes.starts_with(b"\xFE\xED\xFA\xCF")
        {
            return (
                "application/x-executable".into(),
                MediaSafetyVerdict::ExecutableBinaryBlocked,
            );
        }

        // Check leading 512 bytes for HTML/SVG `<script` or inline JS event handlers smuggled as image/*
        let head_sample = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
        if (head_sample.contains("<script") || head_sample.contains("javascript:") || head_sample.contains("onload="))
            && (declared_mime.starts_with("image/") || head_sample.contains("<svg"))
        {
            return (
                "text/html".into(),
                MediaSafetyVerdict::ActiveScriptSmuggling,
            );
        }

        let detected = if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
            Some("image/png")
        } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some("image/jpeg")
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some("image/gif")
        } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            Some("image/webp")
        } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
            Some("audio/wav")
        } else if bytes.starts_with(b"%PDF-") {
            Some("application/pdf")
        } else if bytes.starts_with(b"OggS") {
            Some("audio/ogg")
        } else if bytes.starts_with(b"fLaC") {
            Some("audio/flac")
        } else if bytes.starts_with(b"ID3") || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0) {
            Some("audio/mpeg")
        } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
            Some("video/mp4")
        } else if bytes.starts_with(b"PK\x03\x04") {
            Some("application/zip")
        } else if bytes.starts_with(&[0x1F, 0x8B]) {
            Some("application/gzip")
        } else if std::str::from_utf8(&bytes[..bytes.len().min(256)]).is_ok() && !bytes.is_empty() {
            Some("text/plain")
        } else {
            None
        };

        let decl_norm = declared_mime
            .split(';')
            .next()
            .unwrap_or("application/octet-stream")
            .trim()
            .to_ascii_lowercase();

        match detected {
            Some(sniffed) => {
                let mismatch = !decl_norm.is_empty()
                    && decl_norm != "application/octet-stream"
                    && major_mime(sniffed) != major_mime(&decl_norm);
                let verdict = if mismatch {
                    MediaSafetyVerdict::MimeExtensionMismatch
                } else {
                    MediaSafetyVerdict::Clean
                };
                (sniffed.to_string(), verdict)
            }
            None => (decl_norm, MediaSafetyVerdict::Clean),
        }
    }

    /// Stage inbound attachment bytes into content-addressed storage, rejecting executables & script smuggling.
    pub fn stage_bytes(
        &self,
        source_platform: PlatformId,
        raw_filename: &str,
        declared_mime: &str,
        bytes: &[u8],
        now_ms: i64,
    ) -> OmniResult<StagedMediaArtifact> {
        if bytes.len() > self.max_single_file_bytes {
            return Err(OmniError::PayloadTooLarge {
                platform: source_platform,
                actual_bytes: bytes.len(),
                limit_bytes: self.max_single_file_bytes,
                context: format!("media staging for '{raw_filename}'"),
            });
        }

        let (sniffed_mime, verdict) = Self::sniff_magic_mime(bytes, declared_mime);
        if matches!(
            verdict,
            MediaSafetyVerdict::ExecutableBinaryBlocked | MediaSafetyVerdict::ActiveScriptSmuggling
        ) {
            return Err(OmniError::MediaStaging {
                attachment_id: Self::sanitize_filename(raw_filename),
                reason: format!("blocked unsafe attachment ({verdict:?}, sniffed={sniffed_mime})"),
            });
        }

        let sha256_hex = compute_sha256_hex(bytes);
        let artifact_id = format!("med_{}", &sha256_hex[..24]);

        // Deduplicate if identical content hash is already staged and unexpired!
        if let Some(existing) = self.get_artifact(&artifact_id)?
            && existing.expires_at_ms > now_ms
        {
            return Ok(existing);
        }

        let sanitized_filename = Self::sanitize_filename(raw_filename);
        let disk_path = if let Some(dir) = &self.staging_dir {
            Some(write_blob_to_dir(dir, &sha256_hex, bytes)?)
        } else {
            None
        };

        self.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(sha256_hex.clone(), bytes.to_vec());

        let artifact = StagedMediaArtifact {
            artifact_id: artifact_id.clone(),
            sha256_hex,
            sanitized_filename,
            declared_mime: declared_mime.to_string(),
            modality: MediaModality::from_mime(&sniffed_mime),
            sniffed_mime,
            size_bytes: bytes.len() as u64,
            safety_verdict: verdict,
            source_platform,
            disk_path,
            staged_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(self.ttl_ms),
        };
        self.store
            .put_json_doc(MEDIA_NAMESPACE, &artifact_id, &artifact, now_ms)?;
        Ok(artifact)
    }

    pub fn get_artifact(&self, artifact_id: &str) -> OmniResult<Option<StagedMediaArtifact>> {
        self.store.get_json_doc(MEDIA_NAMESPACE, artifact_id)
    }

    pub fn read_artifact_bytes(&self, artifact: &StagedMediaArtifact) -> OmniResult<Vec<u8>> {
        if let Some(mem) = self
            .pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&artifact.sha256_hex)
        {
            return Ok(mem);
        }
        if let Some(path) = &artifact.disk_path {
            return std::fs::read(path).map_err(|e| OmniError::MediaStaging {
                attachment_id: artifact.artifact_id.clone(),
                reason: format!("failed reading staged blob from disk: {e}"),
            });
        }
        Err(OmniError::MediaStaging {
            attachment_id: artifact.artifact_id.clone(),
            reason: "staged media bytes evicted from cache".into(),
        })
    }

    /// Plan cross-platform outbound delivery for `artifact_id` onto `target_platform`, performing
    /// container/extension normalization or degrading oversized blobs into download cards.
    pub fn plan_outbound_delivery(
        &self,
        artifact_id: &str,
        target_platform: PlatformId,
        caption: Option<String>,
    ) -> OmniResult<OutboundMediaAdaptation> {
        let artifact = self.get_artifact(artifact_id)?.ok_or_else(|| OmniError::MediaStaging {
            attachment_id: artifact_id.to_string(),
            reason: "unknown artifact_id".into(),
        })?;

        let limit = Self::platform_upload_limit_bytes(target_platform);
        let ext_url = self
            .external_download_base_url
            .as_ref()
            .map(|base| format!("{}/{}", base.trim_end_matches('/'), artifact.artifact_id));

        if artifact.size_bytes > limit {
            let mut builder = UniversalCard::builder(format!("media_dl:{}", artifact.artifact_id))
                .header_with_badge(
                    format!("Attachment Ready: {}", artifact.sanitized_filename),
                    Some(format!(
                        "Exceeds {} direct upload limit ({})",
                        target_platform,
                        format_byte_size(limit)
                    )),
                    CardAccentColor::InfoBlue,
                    "LARGE MEDIA",
                    CardAccentColor::InfoBlue,
                )
                .key_values(
                    vec![
                        KeyValueItem::new("Size", format_byte_size(artifact.size_bytes)),
                        KeyValueItem::new("MIME", &artifact.sniffed_mime),
                        KeyValueItem::new("SHA-256", format!("`{}`", &artifact.sha256_hex[..16])),
                    ],
                    true,
                );
            if let Some(cap) = &caption {
                builder = builder.markdown(cap.clone());
            }
            if let Some(url) = &ext_url {
                builder = builder.buttons(vec![CardButton::link("Download File", url.clone())]);
            }
            return Ok(OutboundMediaAdaptation::OversizedDownloadCard {
                card: builder.build(),
                platform_limit_bytes: limit,
            });
        }

        let raw_bytes = self.read_artifact_bytes(&artifact)?;
        let b64 = STANDARD.encode(&raw_bytes);

        // Cross-platform container adaptation:
        // 1) WebP stickers sent to WeCom / DingTalk / Slack work best normalized as `.webp` image with transcode notice.
        // 2) OGG/Opus voice notes sent to platforms without native voice notes normalize to audio attachment metadata.
        if artifact.sniffed_mime == "image/webp"
            && matches!(target_platform, PlatformId::WeCom | PlatformId::DingTalk)
        {
            let norm_name = replace_extension(&artifact.sanitized_filename, "png");
            return Ok(OutboundMediaAdaptation::TranscodedUpload {
                attachment: OutboundAttachment {
                    filename: norm_name,
                    mime_type: "image/png".into(),
                    caption,
                    data_base64: Some(b64),
                    external_url: ext_url,
                },
                transcode_note: "normalized WebP sticker container for enterprise client compatibility".into(),
            });
        }

        if artifact.modality == MediaModality::VoiceNote
            && matches!(target_platform, PlatformId::Slack | PlatformId::WeCom | PlatformId::Discord)
        {
            let norm_name = replace_extension(&artifact.sanitized_filename, "ogg");
            return Ok(OutboundMediaAdaptation::TranscodedUpload {
                attachment: OutboundAttachment {
                    filename: norm_name,
                    mime_type: "audio/ogg".into(),
                    caption: Some(caption.unwrap_or_else(|| "🎤 Voice Note".into())),
                    data_base64: Some(b64),
                    external_url: ext_url,
                },
                transcode_note: "rewrapped voice note into downloadable audio attachment".into(),
            });
        }

        Ok(OutboundMediaAdaptation::NativeUpload(OutboundAttachment {
            filename: artifact.sanitized_filename,
            mime_type: artifact.sniffed_mime,
            caption,
            data_base64: Some(b64),
            external_url: ext_url,
        }))
    }

    /// Garbage-collect expired staged artifacts from SQLite, in-memory cache, and staging directory.
    pub fn evict_expired(&self, now_ms: i64) -> OmniResult<usize> {
        let all: Vec<StagedMediaArtifact> = self.store.list_json_docs(MEDIA_NAMESPACE)?;
        let mut evicted = 0;
        for art in all {
            if now_ms >= art.expires_at_ms {
                self.store.delete_json_doc(MEDIA_NAMESPACE, &art.artifact_id)?;
                self.pool
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&art.sha256_hex);
                if let Some(path) = &art.disk_path {
                    let _ = std::fs::remove_file(path);
                }
                evicted += 1;
            }
        }
        Ok(evicted)
    }
}

fn major_mime(mime: &str) -> &str {
    mime.split('/').next().unwrap_or(mime)
}

fn replace_extension(filename: &str, new_ext: &str) -> String {
    match filename.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => format!("{stem}.{new_ext}"),
        _ => format!("{filename}.{new_ext}"),
    }
}

fn compute_sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn write_blob_to_dir(dir: &Path, sha256_hex: &str, bytes: &[u8]) -> OmniResult<PathBuf> {
    std::fs::create_dir_all(dir).map_err(|e| OmniError::MediaStaging {
        attachment_id: sha256_hex[..16].to_string(),
        reason: format!("failed creating staging dir: {e}"),
    })?;
    let target = dir.join(format!("{sha256_hex}.blob"));
    if !target.exists() {
        std::fs::write(&target, bytes).map_err(|e| OmniError::MediaStaging {
            attachment_id: sha256_hex[..16].to_string(),
            reason: format!("failed writing staged blob: {e}"),
        })?;
    }
    Ok(target)
}

pub fn format_byte_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.2} MiB", b / MB)
    } else if b >= KB {
        format!("{:.1} KiB", b / KB)
    } else {
        format!("{bytes} B")
    }
}
