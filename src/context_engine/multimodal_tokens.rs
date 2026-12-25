//! Multimodal Image Tile Geometry & Structured Framing Token Estimator.
//!
//! Computes exact provider-specific image tile budgets (OpenAI 85 + 170/tile 512px after 2048/768
//! fit, Anthropic 1568px cap / 750 px-per-token, Gemini 258-base / 768px tiles, DeepSeek 512px
//! blocks) and structured message/tool-schema framing overhead.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::tokenizer::{CalibratedTokenizer, ScriptTokenBreakdown, TokenEstimate, TokenizerFamily};
use super::types::{
    ContentPart, ContextMessage, ImageDetailLevel, ProviderFamily, ToolSchemaSpec,
};

/// Detailed breakdown of multimodal image tiling geometry for diagnostic inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageTileGeometry {
    pub scaled_width: u32,
    pub scaled_height: u32,
    pub tiles_x: usize,
    pub tiles_y: usize,
    pub base_tokens: usize,
    pub tile_tokens: usize,
    pub total_tokens: usize,
}

/// Computes exact image tile geometry and token cost for `(provider, width, height, detail)`.
pub fn compute_image_tile_geometry(
    provider: ProviderFamily,
    width: u32,
    height: u32,
    detail: ImageDetailLevel,
) -> ImageTileGeometry {
    let w = width.max(1) as f64;
    let h = height.max(1) as f64;

    match provider {
        ProviderFamily::OpenAi | ProviderFamily::OpenRouter => {
            if matches!(detail, ImageDetailLevel::Low) {
                return ImageTileGeometry {
                    scaled_width: width.min(512),
                    scaled_height: height.min(512),
                    tiles_x: 1,
                    tiles_y: 1,
                    base_tokens: 85,
                    tile_tokens: 0,
                    total_tokens: 85,
                };
            }
            let mut sw = w;
            let mut sh = h;
            if sw > 2048.0 || sh > 2048.0 {
                let scale = 2048.0 / sw.max(sh);
                sw *= scale;
                sh *= scale;
            }
            let shortest = sw.min(sh);
            if shortest > 768.0 {
                let scale = 768.0 / shortest;
                sw *= scale;
                sh *= scale;
            }
            let tiles_x = ((sw / 512.0).ceil() as usize).max(1);
            let tiles_y = ((sh / 512.0).ceil() as usize).max(1);
            let tile_tokens = 170 * tiles_x * tiles_y;
            ImageTileGeometry {
                scaled_width: sw.round() as u32,
                scaled_height: sh.round() as u32,
                tiles_x,
                tiles_y,
                base_tokens: 85,
                tile_tokens,
                total_tokens: 85 + tile_tokens,
            }
        }
        ProviderFamily::Anthropic => {
            let mut sw = w;
            let mut sh = h;
            let longest = sw.max(sh);
            if longest > 1568.0 {
                let scale = 1568.0 / longest;
                sw *= scale;
                sh *= scale;
            }
            let total = ((sw * sh) / 750.0).ceil().max(32.0) as usize;
            ImageTileGeometry {
                scaled_width: sw.round() as u32,
                scaled_height: sh.round() as u32,
                tiles_x: 1,
                tiles_y: 1,
                base_tokens: 0,
                tile_tokens: total,
                total_tokens: total,
            }
        }
        ProviderFamily::Gemini => {
            if w <= 384.0 && h <= 384.0 {
                ImageTileGeometry {
                    scaled_width: width,
                    scaled_height: height,
                    tiles_x: 1,
                    tiles_y: 1,
                    base_tokens: 258,
                    tile_tokens: 0,
                    total_tokens: 258,
                }
            } else {
                let tiles_x = ((w / 768.0).ceil() as usize).max(1);
                let tiles_y = ((h / 768.0).ceil() as usize).max(1);
                let total = 258 * tiles_x * tiles_y;
                ImageTileGeometry {
                    scaled_width: width,
                    scaled_height: height,
                    tiles_x,
                    tiles_y,
                    base_tokens: 0,
                    tile_tokens: total,
                    total_tokens: total,
                }
            }
        }
        ProviderFamily::DeepSeek | ProviderFamily::LocalLlama => {
            let tiles_x = ((w / 512.0).ceil() as usize).max(1);
            let tiles_y = ((h / 512.0).ceil() as usize).max(1);
            let total = 128 * tiles_x * tiles_y;
            ImageTileGeometry {
                scaled_width: width,
                scaled_height: height,
                tiles_x,
                tiles_y,
                base_tokens: 0,
                tile_tokens: total,
                total_tokens: total,
            }
        }
    }
}

/// Estimates structured [`ContextMessage`] token footprint using `tokenizer`.
pub fn estimate_structured_message(
    tokenizer: &CalibratedTokenizer,
    provider: ProviderFamily,
    model_id: &str,
    message: &ContextMessage,
) -> (usize, usize, ScriptTokenBreakdown) {
    let family = TokenizerFamily::infer(provider, model_id);
    let mut breakdown = ScriptTokenBreakdown {
        framing_and_image_tokens: family.per_message_framing_tokens(),
        ..ScriptTokenBreakdown::default()
    };
    let mut total_bytes = 0_usize;
    let mut total_chars = 0_usize;

    for part in &message.parts {
        match part {
            ContentPart::Text { text } => {
                let est = tokenizer.estimate_text_for_model(family, model_id, text);
                total_bytes += est.utf8_bytes;
                total_chars += est.char_count;
                breakdown.merge_from(&est.breakdown);
            }
            ContentPart::Thinking {
                thinking,
                signature,
            } => {
                let est = tokenizer.estimate_text_for_model(family, model_id, thinking);
                total_bytes += est.utf8_bytes;
                total_chars += est.char_count;
                breakdown.merge_from(&est.breakdown);
                breakdown.framing_and_image_tokens +=
                    4 + signature.as_ref().map_or(0, |s| s.len().div_ceil(4));
            }
            ContentPart::ToolUse {
                call_id,
                tool_name,
                arguments,
            } => {
                let serialized = serde_json::to_string(arguments).unwrap_or_default();
                let combined = format!("{call_id} {tool_name} {serialized}");
                let est = tokenizer.estimate_text_for_model(family, model_id, &combined);
                total_bytes += est.utf8_bytes;
                total_chars += est.char_count;
                breakdown.merge_from(&est.breakdown);
                breakdown.framing_and_image_tokens += 7;
            }
            ContentPart::ToolResult {
                call_id,
                tool_name,
                content,
                offloaded,
                ..
            } => {
                let active_body = if let Some(handle) = offloaded {
                    &handle.preview_text
                } else {
                    content
                };
                let est = tokenizer.estimate_text_for_model(family, model_id, active_body);
                total_bytes += est.utf8_bytes;
                total_chars += est.char_count;
                breakdown.merge_from(&est.breakdown);
                breakdown.framing_and_image_tokens += 6
                    + call_id.len().div_ceil(4)
                    + tool_name.as_ref().map_or(0, |n| n.len().div_ceil(4));
            }
            ContentPart::Image {
                width,
                height,
                detail,
                ..
            } => {
                breakdown.framing_and_image_tokens +=
                    compute_image_tile_geometry(provider, *width, *height, *detail).total_tokens;
            }
            ContentPart::DocumentChunk {
                source_uri,
                title,
                text,
                ..
            } => {
                let combined = format!(
                    "{source_uri} {} {text}",
                    title.as_deref().unwrap_or_default()
                );
                let est = tokenizer.estimate_text_for_model(family, model_id, &combined);
                total_bytes += est.utf8_bytes;
                total_chars += est.char_count;
                breakdown.merge_from(&est.breakdown);
                breakdown.framing_and_image_tokens += 4;
            }
            ContentPart::ArchiveReference {
                archive_id,
                summary,
                touched_files,
                ..
            } => {
                let combined = format!("{archive_id} {} {summary}", touched_files.join(" "));
                let est = tokenizer.estimate_text_for_model(family, model_id, &combined);
                total_bytes += est.utf8_bytes;
                total_chars += est.char_count;
                breakdown.merge_from(&est.breakdown);
                breakdown.framing_and_image_tokens += 8;
            }
        }
    }

    (total_bytes, total_chars, breakdown)
}

/// Estimates structured [`ToolSchemaSpec`] wire footprint including provider tool preamble tokens.
pub fn estimate_structured_tool_schema(
    tokenizer: &CalibratedTokenizer,
    provider: ProviderFamily,
    model_id: &str,
    tool: &ToolSchemaSpec,
) -> TokenEstimate {
    let family = TokenizerFamily::infer(provider, model_id);
    let schema_str = compact_json_for_tokens(&tool.parameters_schema);
    let combined = format!("{} {} {}", tool.name, tool.description, schema_str);
    let mut est = tokenizer.estimate_text_for_model(family, model_id, &combined);
    let wrapper_overhead = match provider {
        ProviderFamily::Anthropic => 14,
        ProviderFamily::OpenAi | ProviderFamily::OpenRouter => 11,
        ProviderFamily::Gemini => 10,
        ProviderFamily::DeepSeek | ProviderFamily::LocalLlama => 9,
    };
    est.breakdown.framing_and_image_tokens += wrapper_overhead;
    tokenizer.finalize_from_breakdown(
        family,
        model_id,
        est.utf8_bytes,
        est.char_count,
        est.breakdown,
    )
}

fn compact_json_for_tokens(schema: &Value) -> String {
    serde_json::to_string(schema).unwrap_or_default()
}
