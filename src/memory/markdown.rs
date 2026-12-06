#[derive(Default)]
pub(super) struct HeadingScanner {
    fence: Option<(u8, usize)>,
}

impl HeadingScanner {
    pub(super) fn heading<'a>(&mut self, line: &'a str) -> Option<(usize, &'a str)> {
        let unindented = line.trim_start_matches(' ');
        if line.len() - unindented.len() > 3 || unindented.starts_with('\t') {
            return None;
        }
        let bytes = unindented.as_bytes();
        if let Some(&marker @ (b'`' | b'~')) = bytes.first() {
            let count = bytes.iter().take_while(|&&byte| byte == marker).count();
            let remainder = unindented[count..].trim();
            if let Some((open, length)) = self.fence {
                if marker == open && count >= length && remainder.is_empty() {
                    self.fence = None;
                }
                return None;
            }
            if count >= 3 && !(marker == b'`' && remainder.contains('`')) {
                self.fence = Some((marker, count));
                return None;
            }
        }
        if self.fence.is_some() {
            return None;
        }
        let level = bytes.iter().take_while(|&&byte| byte == b'#').count();
        if !(1..=2).contains(&level) || !bytes.get(level).is_some_and(u8::is_ascii_whitespace) {
            return None;
        }
        let title = unindented[level..].trim();
        let without_hashes = title.trim_end_matches('#');
        let title = if without_hashes.ends_with(char::is_whitespace) {
            without_hashes.trim_end()
        } else {
            title
        };
        Some((level, title))
    }

    pub(super) fn in_fence(&self) -> bool {
        self.fence.is_some()
    }
}

pub(super) fn section_range(doc: &str, heading: &str) -> Option<std::ops::Range<usize>> {
    let mut scanner = HeadingScanner::default();
    let mut start = None;
    let mut offset = 0;
    for line in doc.split_inclusive('\n') {
        if let Some((level, title)) = scanner.heading(line) {
            if let Some(start) = start {
                return Some(start..offset);
            }
            if level == 2 && title == heading {
                start = Some(offset);
            }
        }
        offset += line.len();
    }
    start.map(|start| start..doc.len())
}

pub(super) fn section_body<'a>(doc: &'a str, heading: &str) -> Option<&'a str> {
    let range = section_range(doc, heading)?;
    let slice = &doc[range];
    let after_heading = slice.split_once('\n').map_or("", |(_, rest)| rest).trim();
    Some(after_heading)
}

pub(super) fn append_block(doc: &mut String, block: &str) {
    if !doc.is_empty() {
        if !doc.ends_with('\n') {
            doc.push('\n');
        }
        if !doc.ends_with("\n\n") {
            doc.push('\n');
        }
    }
    doc.push_str(block);
    if !doc.ends_with('\n') {
        doc.push('\n');
    }
}
