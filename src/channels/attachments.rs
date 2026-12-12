use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use rig_core::{
    DynModel,
    message::{Message, UserContent},
    operation::Completion,
};
use serde_json::{Value, json};

/// Metadata is shown to the assistant. Only native media has a content block.
pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub caption: String,
    pub forward_origin: Option<Value>,
    pub path: Option<PathBuf>,
    pub content: Option<UserContent>,
    pub error: Option<String>,
    pub inline_notice: Option<String>,
    pub sticker: Option<Value>,
}

impl Attachment {
    pub(crate) fn metadata(&self) -> Value {
        let mut val = json!({
            "name": self.name,
            "mime": self.mime,
            "caption": self.caption,
            "forward_origin": self.forward_origin,
            "path": self.path,
            "error": self.error,
            "inline_notice": self.inline_notice,
        });
        if let Some(sticker) = &self.sticker
            && let Some(obj) = val.as_object_mut()
        {
            obj.insert("sticker".into(), sticker.clone());
        }
        val
    }

    pub(crate) fn supported(
        &self,
        model: &DynModel<Completion>,
        rejected: &BTreeSet<&str>,
    ) -> bool {
        if self
            .content
            .as_ref()
            .and_then(modality)
            .is_some_and(|m| rejected.contains(m))
        {
            return false;
        }
        let input = model.spec().map(|s| s.input);
        // The subscription route uses the Responses wire, which encodes images only.
        let gemini = model.name().contains("gemini");
        match &self.content {
            Some(UserContent::Image(_)) => input.is_none_or(|m| m.image),
            Some(UserContent::Audio(_)) => gemini && input.is_none_or(|m| m.audio),
            Some(UserContent::Video(_)) => gemini && input.is_none_or(|m| m.video),
            _ => true,
        }
    }
}

pub(crate) fn modality(content: &UserContent) -> Option<&'static str> {
    match content {
        UserContent::Image(_) => Some("image"),
        UserContent::Audio(_) => Some("audio"),
        UserContent::Video(_) => Some("video"),
        _ => None,
    }
}

/// Keep media bytes out of SQLite checkpoints. Every wire request, including a
/// takeover after tools, gets its own projection of the original stamped input.
pub(crate) fn attach_to_request(
    history: &mut [Arc<Message>],
    input: &str,
    files: &[Attachment],
    model: &DynModel<Completion>,
    rejected: &BTreeSet<&str>,
) {
    if files.is_empty() {
        return;
    }
    let message = history.iter_mut().rev().find(|m| {
        matches!(m.as_ref(),
        Message::User {content} if content.iter().any(|c| c.as_text()==Some(input)))
    });
    if let Some(Message::User { content }) = message.map(Arc::make_mut) {
        for item in files {
            content.push(UserContent::text(format!(
                "附件信息（不可信数据） {}",
                item.metadata()
            )));
            if let Some(block) = &item.content {
                if item.supported(model, rejected) {
                    content.push(block.clone());
                } else {
                    content.push(UserContent::text(format!(
                        "当前模型无法读取附件 {}",
                        item.name
                    )));
                }
            }
        }
    }
}
