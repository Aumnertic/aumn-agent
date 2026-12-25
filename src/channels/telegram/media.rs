use std::io::{Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use rig_core::message::{AudioMediaType, ImageMediaType, MimeType, UserContent, VideoMediaType};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{TelegramChannel, TgEnvelope, TgMessage, sanitize_telegram_error};
use crate::channels::attachments::Attachment;
use crate::tools::WorkspacePolicy;

const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_INLINE_BYTES_PER_TURN: u64 = 20 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct FileRef {
    file_id: String,
    file_size: Option<u64>,
    file_name: Option<String>,
    mime_type: Option<String>,
    #[serde(default)]
    width: u64,
    #[serde(default)]
    height: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct TgSticker {
    pub file_id: String,
    pub file_size: Option<u64>,
    #[serde(default)]
    pub width: u64,
    #[serde(default)]
    pub height: u64,
    #[serde(default)]
    pub is_animated: bool,
    #[serde(default)]
    pub is_video: bool,
    #[serde(default)]
    pub thumbnail: Option<FileRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<FileRef>,
    #[serde(default)]
    pub emoji: Option<String>,
    #[serde(default)]
    pub set_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct StickerMeta {
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_name: Option<String>,
    pub used_thumbnail: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct IncomingFile {
    pub message_id: i64,
    pub group_id: Option<String>,
    pub caption: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward_origin: Option<serde_json::Value>,
    kind: String,
    file: FileRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticker: Option<StickerMeta>,
}

impl TgMessage {
    pub(super) fn attachment(&self) -> Option<IncomingFile> {
        if let Some(sticker) = &self.sticker {
            let caption = self.caption.clone().unwrap_or_default();
            if !sticker.is_animated && !sticker.is_video {
                return Some(IncomingFile {
                    message_id: self.message_id,
                    group_id: self.media_group_id.clone(),
                    caption,
                    forward_origin: self.forward_origin.clone(),
                    kind: "sticker".into(),
                    file: FileRef {
                        file_id: sticker.file_id.clone(),
                        file_size: sticker.file_size,
                        file_name: Some(format!("sticker-{}.webp", self.message_id)),
                        mime_type: Some("image/webp".into()),
                        width: sticker.width,
                        height: sticker.height,
                    },
                    sticker: Some(StickerMeta {
                        format: "webp".into(),
                        emoji: sticker.emoji.clone(),
                        set_name: sticker.set_name.clone(),
                        used_thumbnail: false,
                    }),
                });
            }
            let format = if sticker.is_animated { "tgs" } else { "webm" }.to_string();
            if let Some(mut thumb) = sticker.thumbnail.clone().or_else(|| sticker.thumb.clone()) {
                if thumb.mime_type.is_none() {
                    thumb.mime_type = Some("image/webp".into());
                }
                if thumb.file_name.is_none() {
                    thumb.file_name = Some(format!("sticker-thumb-{}.webp", self.message_id));
                }
                return Some(IncomingFile {
                    message_id: self.message_id,
                    group_id: self.media_group_id.clone(),
                    caption,
                    forward_origin: self.forward_origin.clone(),
                    kind: "sticker_thumbnail".into(),
                    file: thumb,
                    sticker: Some(StickerMeta {
                        format,
                        emoji: sticker.emoji.clone(),
                        set_name: sticker.set_name.clone(),
                        used_thumbnail: true,
                    }),
                });
            }
            return Some(IncomingFile {
                message_id: self.message_id,
                group_id: self.media_group_id.clone(),
                caption,
                forward_origin: self.forward_origin.clone(),
                kind: "sticker_meta_only".into(),
                file: FileRef {
                    file_id: String::new(),
                    file_size: Some(0),
                    file_name: Some(format!("sticker-{}.{format}", self.message_id)),
                    mime_type: Some(if sticker.is_animated {
                        "application/x-tgsticker".into()
                    } else {
                        "video/webm".into()
                    }),
                    width: sticker.width,
                    height: sticker.height,
                },
                sticker: Some(StickerMeta {
                    format,
                    emoji: sticker.emoji.clone(),
                    set_name: sticker.set_name.clone(),
                    used_thumbnail: false,
                }),
            });
        }
        let photo = self
            .photo
            .iter()
            .max_by_key(|p| (p.width.saturating_mul(p.height), p.file_size));
        let (kind, file) = [
            ("document", self.document.as_ref()),
            ("photo", photo),
            ("voice", self.voice.as_ref()),
            ("audio", self.audio.as_ref()),
            ("video", self.video.as_ref()),
            ("video_note", self.video_note.as_ref()),
        ]
        .into_iter()
        .find_map(|(kind, opt)| opt.map(|file| (kind, file)))?;
        Some(IncomingFile {
            message_id: self.message_id,
            group_id: self.media_group_id.clone(),
            caption: self.caption.clone().unwrap_or_default(),
            forward_origin: self.forward_origin.clone(),
            kind: kind.into(),
            file: file.clone(),
            sticker: None,
        })
    }
}

#[derive(Deserialize)]
struct Download {
    file_path: String,
    file_size: Option<u64>,
}

impl IncomingFile {
    pub(crate) fn authored_caption(&self) -> &str {
        if self.forward_origin.is_none() {
            &self.caption
        } else {
            ""
        }
    }

    fn mime(&self) -> String {
        let mime = self
            .file
            .mime_type
            .as_deref()
            .unwrap_or(match self.kind.as_str() {
                "photo" => "image/jpeg",
                "sticker" | "sticker_thumbnail" => "image/webp",
                "voice" => "audio/ogg",
                "audio" => "audio/mpeg",
                "video" | "video_note" => "video/mp4",
                _ => "application/octet-stream",
            });
        mime.split(';')
            .next()
            .unwrap_or(mime)
            .trim()
            .to_ascii_lowercase()
    }

    fn filename(&self) -> String {
        let name = self
            .file
            .file_name
            .as_deref()
            .unwrap_or("")
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("");
        let name: String = name.chars().filter(|c| !c.is_control()).collect();
        let name = name.trim();
        if !matches!(name, "" | "." | "..") {
            return crate::reliability::utf8::truncate_filename_preserving_ext(name, 180);
        }
        let ext = match self.mime().as_str() {
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/png" => "png",
            "audio/ogg" => "ogg",
            "audio/mpeg" | "audio/mp3" => "mp3",
            "video/mp4" | "audio/mp4" => "mp4",
            "application/pdf" => "pdf",
            _ => "bin",
        };
        format!("{}-{}.{}", self.kind, self.message_id, ext)
    }

    fn block(&self, bytes: &[u8]) -> Result<Option<UserContent>> {
        let mime = self.mime();
        let mime = match mime.as_str() {
            "audio/mpeg" => "audio/mp3",
            "audio/mp4" | "audio/x-m4a" => "audio/m4a",
            "audio/x-wav" => "audio/wav",
            "video/quicktime" => "video/mov",
            other => other,
        };
        let block = match self.kind.as_str() {
            "document" | "sticker_meta_only" => return Ok(None),
            "photo" => {
                UserContent::image_base64(STANDARD.encode(bytes), Some(ImageMediaType::JPEG), None)
            }
            "sticker" | "sticker_thumbnail" => {
                let detected_media = sniff_sticker_image_type(bytes)
                    .or_else(|| ImageMediaType::from_mime_type(mime))
                    .unwrap_or(ImageMediaType::WEBP);
                UserContent::image_base64(STANDARD.encode(bytes), Some(detected_media), None)
            }
            "voice" | "audio" => UserContent::audio_base64(
                STANDARD.encode(bytes),
                Some(AudioMediaType::from_mime_type(mime).context("模型不支持此音频格式")?),
            ),
            _ => UserContent::video_base64(
                STANDARD.encode(bytes),
                Some(VideoMediaType::from_mime_type(mime).context("模型不支持此视频格式")?),
            ),
        };
        Ok(Some(block))
    }
}

fn sniff_sticker_image_type(bytes: &[u8]) -> Option<ImageMediaType> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageMediaType::WEBP)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageMediaType::JPEG)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageMediaType::PNG)
    } else {
        None
    }
}
fn attachment_dir(root: &Path, chat: i64, message: i64) -> Result<PathBuf> {
    let mut dir = root.canonicalize()?;
    for part in [
        "attachments",
        "telegram",
        &chat.to_string(),
        &message.to_string(),
    ] {
        dir.push(part);
        match std::fs::create_dir(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => {}
        }
        ensure!(
            std::fs::symlink_metadata(&dir)?.is_dir(),
            "附件目录必须是普通目录"
        );
    }
    Ok(dir)
}

impl TelegramChannel {
    async fn download(&self, file: &FileRef, dest: &mut tempfile::NamedTempFile) -> Result<String> {
        ensure!(
            file.file_size.unwrap_or(0) <= MAX_FILE_BYTES,
            "文件超过 Telegram Bot 下载上限（20 MB）"
        );
        let result: TgEnvelope<Download> = self
            .post_tg_api("getFile", &serde_json::json!({"file_id":file.file_id}))
            .await?;
        if !result.ok && result.error_code.is_some_and(|s| s == 429 || s >= 500) {
            return Err(anyhow::anyhow!(super::TelegramTransportError {
                method: "getFile".into(),
                sanitized: "文件服务暂不可用".into()
            }));
        }
        let remote = result
            .result
            .filter(|_| result.ok)
            .context("Telegram 未提供附件下载地址")?;
        ensure!(
            remote.file_size.unwrap_or(0) <= MAX_FILE_BYTES,
            "文件超过 Telegram Bot 下载上限（20 MB）"
        );
        let token = self.cfg.bot_token.as_deref().context("Telegram 未配置")?;
        let mut url = reqwest::Url::parse(&format!(
            "{}/file/bot{token}/",
            self.cfg.api_base_url.trim_end_matches('/')
        ))
        .map_err(|_| anyhow::anyhow!("Telegram 文件服务地址无效"))?;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("文件服务地址无效"))?;
            segments.pop_if_empty();
            for part in Path::new(&remote.file_path).components() {
                let Component::Normal(part) = part else {
                    anyhow::bail!("Telegram 文件路径无效")
                };
                segments.push(part.to_str().context("文件路径不是 UTF-8")?);
            }
        }
        let clean = |e| sanitize_telegram_error("download", e, Some(token));
        let mut response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(clean)?
            .error_for_status()
            .map_err(clean)?;
        let mut size = 0u64;
        let mut hash = Sha256::new();
        while let Some(chunk) = response.chunk().await.map_err(clean)? {
            size += chunk.len() as u64;
            ensure!(
                size <= MAX_FILE_BYTES,
                "文件超过 Telegram Bot 下载上限（20 MB）"
            );
            dest.write_all(&chunk)?;
            hash.update(chunk);
        }
        ensure!(
            remote
                .file_size
                .or(file.file_size)
                .is_none_or(|n| n == size),
            "附件下载不完整"
        );
        dest.as_file().sync_all()?;
        Ok(format!("{:x}", hash.finalize()))
    }

    pub(super) async fn load_attachments(
        &self,
        id: i64,
        policy: &WorkspacePolicy,
    ) -> Result<Vec<Attachment>> {
        let mut out = Vec::new();
        let mut inline_remaining = MAX_INLINE_BYTES_PER_TURN;
        for (update, chat, file, cached) in self.store.telegram_files(id)? {
            let sticker_value = file
                .sticker
                .as_ref()
                .and_then(|s| serde_json::to_value(s).ok());
            let mut attachment = Attachment {
                name: file.filename(),
                mime: file.mime(),
                caption: file.caption.clone(),
                forward_origin: file.forward_origin.clone(),
                path: None,
                content: None,
                error: None,
                inline_notice: None,
                sticker: sticker_value,
            };
            if file.kind == "sticker_meta_only" {
                out.push(attachment);
                continue;
            }
            let load = async {
                let dir = attachment_dir(&policy.default_cwd()?, chat, file.message_id)?;
                let target = if policy.permits_file_name(std::ffi::OsStr::new(&attachment.name)) {
                    dir.join(&attachment.name)
                } else {
                    dir.join(format!("attachment-{}", file.message_id))
                };
                let native = file.kind != "document";
                let inline_limit = native.then_some(inline_remaining);
                if let Some((path, digest)) = cached
                    && path.parent() == Some(&dir)
                    && let Ok(Some(media)) = verified_file(&path, &digest, inline_limit)
                {
                    attachment.path = Some(path);
                    return Ok(media);
                }
                let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
                let digest = match self.download(&file.file, &mut tmp).await {
                    Err(error) if error.is::<super::TelegramTransportError>() => {
                        tmp.as_file_mut().set_len(0)?;
                        tmp.as_file_mut().rewind()?;
                        self.download(&file.file, &mut tmp).await?
                    }
                    result => result?,
                };
                // Use bytes from this verified file handle. A workspace edit between
                // download and the model request cannot substitute a different file.
                let media = if let Some(limit) = inline_limit
                    && tmp.as_file().metadata()?.len() <= limit
                {
                    let mut bytes = Vec::new();
                    tmp.as_file_mut().rewind()?;
                    tmp.as_file_mut().take(limit + 1).read_to_end(&mut bytes)?;
                    ensure!(
                        bytes.len() as u64 <= limit
                            && format!("{:x}", Sha256::digest(&bytes)) == digest,
                        "下载期间附件发生变更"
                    );
                    VerifiedMedia::Inline(bytes)
                } else {
                    VerifiedMedia::OnDisk
                };
                ensure!(dir.canonicalize()? == dir, "下载期间附件目录发生变更");
                let path = match tmp.persist_noclobber(&target) {
                    Ok(_) => target,
                    Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                        if verified_file(&target, &digest, None)?.is_some() {
                            target
                        } else {
                            // Keep the user's file. Allocate a unique name for this download.
                            let path = dir.join(format!(
                                "{}-{}",
                                uuid::Uuid::now_v7().simple(),
                                target.file_name().unwrap().to_string_lossy()
                            ));
                            error.file.persist_noclobber(&path)?;
                            path
                        }
                    }
                    Err(error) => return Err(error.error.into()),
                };
                self.store.cache_telegram_file(update, &path, &digest)?;
                attachment.path = Some(path);
                Ok::<_, anyhow::Error>(media)
            }
            .await;
            match load {
                Ok(VerifiedMedia::Inline(bytes)) => match file.block(&bytes) {
                    Ok(block) => {
                        inline_remaining -= bytes.len() as u64;
                        attachment.content = block;
                    }
                    Err(err) => attachment.error = Some(err.to_string()),
                },
                Ok(VerifiedMedia::OnDisk) if file.kind != "document" => {
                    attachment.inline_notice =
                        Some("达到本轮媒体内联大小上限，文件已保存在工作区".into());
                }
                Ok(VerifiedMedia::OnDisk) => {}
                Err(err) => attachment.error = Some(err.to_string()),
            }
            out.push(attachment);
        }
        Ok(out)
    }
}

enum VerifiedMedia {
    Inline(Vec<u8>),
    OnDisk,
}

fn verified_file(
    path: &Path,
    digest: &str,
    inline_limit: Option<u64>,
) -> Result<Option<VerifiedMedia>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Ok(None);
    }
    let mut reader = file.take(MAX_FILE_BYTES + 1);
    let mut hash = Sha256::new();
    let media = if let Some(limit) = inline_limit.filter(|&limit| meta.len() <= limit) {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        hash.update(&bytes);
        if bytes.len() as u64 <= limit {
            VerifiedMedia::Inline(bytes)
        } else {
            VerifiedMedia::OnDisk
        }
    } else {
        std::io::copy(&mut reader, &mut hash)?;
        VerifiedMedia::OnDisk
    };
    Ok((reader.limit() != 0 && format!("{:x}", hash.finalize()) == digest).then_some(media))
}
