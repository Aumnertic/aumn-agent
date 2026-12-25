use crate::code_intel::patch::cascade_matcher::CascadeMatcher;
use crate::code_intel::patch::types::{
    AppliedFileReceipt, CascadeConfig, FileEditKind, FilePatchSpec, MatchResolution,
    PatchFailureReason,
};
use crate::code_intel::patch::unified_diff::generate_unified_diff;
use crate::code_intel::types::FileOutline;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferEncodingMeta {
    pub has_utf8_bom: bool,
    pub use_crlf: bool,
    pub has_trailing_newline: bool,
}

impl BufferEncodingMeta {
    pub fn inspect(raw: &str) -> (Self, Vec<String>) {
        let has_utf8_bom = raw.starts_with('\u{feff}');
        let body = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        if body.is_empty() {
            return (
                Self {
                    has_utf8_bom,
                    use_crlf: false,
                    has_trailing_newline: true,
                },
                Vec::new(),
            );
        }

        let crlf_count = body.matches("\r\n").count();
        let lf_total = body.matches('\n').count();
        let use_crlf = crlf_count > 0 && crlf_count * 2 >= lf_total;
        let has_trailing_newline = body.ends_with('\n');

        let trimmed_eof = if has_trailing_newline {
            body.strip_suffix("\r\n")
                .or_else(|| body.strip_suffix('\n'))
                .unwrap_or(body)
        } else {
            body
        };

        let lines: Vec<String> = trimmed_eof
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
            .collect();

        (
            Self {
                has_utf8_bom,
                use_crlf,
                has_trailing_newline,
            },
            lines,
        )
    }

    pub fn serialize(self, lines: &[String]) -> String {
        let mut out = String::new();
        if self.has_utf8_bom {
            out.push('\u{feff}');
        }
        if lines.is_empty() {
            return out;
        }
        let sep = if self.use_crlf { "\r\n" } else { "\n" };
        out.push_str(&lines.join(sep));
        if self.has_trailing_newline {
            out.push_str(sep);
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct AppliedBuffer {
    pub new_content: Option<String>,
    pub receipt: AppliedFileReceipt,
}

/// Applies multi-hunk [`FilePatchSpec`] edits to an in-memory buffer with conflict detection.
#[derive(Debug, Clone, Default)]
pub struct BufferPatchApplier {
    matcher: CascadeMatcher,
}

impl BufferPatchApplier {
    pub fn new(config: CascadeConfig) -> Self {
        Self {
            matcher: CascadeMatcher::new(config),
        }
    }

    pub fn apply_to_buffer(
        &self,
        spec: &FilePatchSpec,
        existing_content: Option<&str>,
    ) -> Result<AppliedBuffer, PatchFailureReason> {
        let before_sha256 = existing_content.map(FileOutline::compute_sha256);

        match &spec.kind {
            FileEditKind::Create => {
                if existing_content.is_some() {
                    return Err(PatchFailureReason::TargetFileAlreadyExists {
                        path: spec.file_path.clone(),
                    });
                }
                let mut created_lines = Vec::new();
                for block in &spec.blocks {
                    created_lines.extend(block.replace_lines.iter().cloned());
                }
                let meta = BufferEncodingMeta {
                    has_utf8_bom: false,
                    use_crlf: false,
                    has_trailing_newline: true,
                };
                let new_text = meta.serialize(&created_lines);
                let after_sha256 = Some(FileOutline::compute_sha256(&new_text));
                let diff = generate_unified_diff(&spec.file_path, &spec.file_path, "", &new_text, 3);
                let lines_added = created_lines.len();
                Ok(AppliedBuffer {
                    new_content: Some(new_text),
                    receipt: AppliedFileReceipt {
                        file_path: spec.file_path.clone(),
                        kind: FileEditKind::Create,
                        before_sha256: None,
                        after_sha256,
                        resolutions: Vec::new(),
                        unified_diff_preview: diff,
                        lines_added,
                        lines_removed: 0,
                    },
                })
            }

            FileEditKind::Delete => {
                let Some(old_text) = existing_content else {
                    return Err(PatchFailureReason::TargetFileNotFound {
                        path: spec.file_path.clone(),
                    });
                };
                let (_, old_lines) = BufferEncodingMeta::inspect(old_text);
                let diff =
                    generate_unified_diff(&spec.file_path, &spec.file_path, old_text, "", 3);
                Ok(AppliedBuffer {
                    new_content: None,
                    receipt: AppliedFileReceipt {
                        file_path: spec.file_path.clone(),
                        kind: FileEditKind::Delete,
                        before_sha256,
                        after_sha256: None,
                        resolutions: Vec::new(),
                        unified_diff_preview: diff,
                        lines_added: 0,
                        lines_removed: old_lines.len(),
                    },
                })
            }

            FileEditKind::Modify | FileEditKind::Rename { .. } => {
                let Some(old_text) = existing_content else {
                    return Err(PatchFailureReason::TargetFileNotFound {
                        path: spec.file_path.clone(),
                    });
                };
                let (meta, mut lines) = BufferEncodingMeta::inspect(old_text);

                // Resolve all blocks against the immutable pre-image buffer first so line hints stay accurate.
                let mut resolutions: Vec<MatchResolution> = Vec::with_capacity(spec.blocks.len());
                for (b_idx, block) in spec.blocks.iter().enumerate() {
                    let res = self.matcher.resolve_block(&spec.file_path, b_idx, &lines, block)?;
                    resolutions.push(res);
                }

                // Sort resolved spans and verify non-overlap.
                let mut order: Vec<usize> = (0..resolutions.len()).collect();
                order.sort_by_key(|&idx| {
                    (resolutions[idx].start_line_0, resolutions[idx].end_line_0, idx)
                });

                for pair in order.windows(2) {
                    let a = &resolutions[pair[0]];
                    let b = &resolutions[pair[1]];
                    let overlaps = if a.start_line_0 == a.end_line_0 || b.start_line_0 == b.end_line_0
                    {
                        a.start_line_0 > b.start_line_0
                    } else {
                        b.start_line_0 < a.end_line_0
                    };
                    if overlaps {
                        return Err(PatchFailureReason::OverlappingHunks {
                            path: spec.file_path.clone(),
                            first_range_1: a.one_indexed_range(),
                            second_range_1: b.one_indexed_range(),
                        });
                    }
                }

                // Apply splices from bottom to top so earlier line indices remain untouched.
                let mut lines_added = 0usize;
                let mut lines_removed = 0usize;
                for &idx in order.iter().rev() {
                    let res = &resolutions[idx];
                    lines_removed += res.end_line_0.saturating_sub(res.start_line_0);
                    lines_added += res.projected_replacement.len();
                    lines.splice(
                        res.start_line_0..res.end_line_0,
                        res.projected_replacement.iter().cloned(),
                    );
                }

                let new_text = meta.serialize(&lines);
                let after_sha256 = Some(FileOutline::compute_sha256(&new_text));
                let new_path = match &spec.kind {
                    FileEditKind::Rename { to_path } => to_path.as_str(),
                    _ => spec.file_path.as_str(),
                };
                let diff =
                    generate_unified_diff(&spec.file_path, new_path, old_text, &new_text, 3);

                Ok(AppliedBuffer {
                    new_content: Some(new_text),
                    receipt: AppliedFileReceipt {
                        file_path: spec.file_path.clone(),
                        kind: spec.kind.clone(),
                        before_sha256,
                        after_sha256,
                        resolutions,
                        unified_diff_preview: diff,
                        lines_added,
                        lines_removed,
                    },
                })
            }
        }
    }
}
