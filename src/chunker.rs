use std::ops::Range;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

#[derive(Debug, Clone, Copy)]
pub struct ChunkConfig {
    pub max_chunk_chars: usize,
    pub overlap_chars: usize,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        Self {
            max_chunk_chars: 1200,
            overlap_chars: 150,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownChunk {
    pub chunk_index: i32,
    pub heading_path: String,
    pub content: String,
    pub start_line: i32,
    pub end_line: i32,
    pub chunk_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDocument {
    pub title: Option<String>,
    pub tags: Vec<String>,
    pub chunks: Vec<MarkdownChunk>,
}

/// Build the context-enriched text fed into the embedding model.
pub fn format_embedding_input(rel_path: &str, heading_path: &str, content: &str) -> String {
    format_embedding_input_with_title(rel_path, None, heading_path, content)
}

/// Build the context-enriched text fed into the embedding model, including the Wiki page title.
pub fn format_embedding_input_with_title(
    rel_path: &str,
    title: Option<&str>,
    heading_path: &str,
    content: &str,
) -> String {
    let wiki_path = rel_path
        .strip_suffix(".md")
        .or_else(|| rel_path.strip_suffix(".markdown"))
        .or_else(|| rel_path.strip_suffix(".MD"))
        .or_else(|| rel_path.strip_suffix(".MARKDOWN"))
        .unwrap_or(rel_path);

    let mut header_parts: Vec<&str> = Vec::with_capacity(3);
    if !wiki_path.is_empty() {
        header_parts.push(wiki_path);
    }
    if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
        if !header_parts.contains(&t) {
            header_parts.push(t);
        }
    }
    let hp = heading_path.trim();
    if !hp.is_empty() && !header_parts.contains(&hp) {
        header_parts.push(hp);
    }

    if header_parts.is_empty() {
        content.to_string()
    } else {
        format!("{}\n\n{content}", header_parts.join(" | "))
    }
}

/// Compute stable chunk content fingerprint: `blake3(heading_path + "\0" + content)`.
pub fn compute_chunk_hash(heading_path: &str, content: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(heading_path.as_bytes());
    hasher.update(b"\0");
    hasher.update(content.as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// Parse a Markdown document into frontmatter metadata + heading-aware chunks with accurate 1-based line ranges.
pub fn parse_and_chunk(raw: &str, cfg: ChunkConfig) -> ParsedDocument {
    let line_starts = build_line_starts(raw);
    let (fm_title, fm_tags, body_offset) = extract_frontmatter(raw);
    let body = &raw[body_offset..];

    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(body, options).into_offset_iter();

    let mut heading_stack: Vec<(u8, String)> = Vec::new();
    let mut first_h1: Option<String> = None;

    // Group contiguous non-heading top-level blocks into sections under the active heading_path.
    let mut sections: Vec<Section> = Vec::new();
    let mut current_section: Option<Section> = None;

    let mut depth: usize = 0;
    let mut top_block_start: Option<usize> = None;
    let mut in_heading: Option<(u8, String, Range<usize>)> = None;

    for (event, rel_range) in parser {
        let abs_range = (rel_range.start + body_offset)..(rel_range.end + body_offset);

        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                // Flush previous section when a new heading begins.
                if let Some(sec) = current_section.take() {
                    if !sec.blocks.is_empty() {
                        sections.push(sec);
                    }
                }
                depth += 1;
                in_heading = Some((heading_level_num(level), String::new(), abs_range));
            }
            Event::End(TagEnd::Heading(_)) => {
                depth = depth.saturating_sub(1);
                if let Some((lvl, text, h_range)) = in_heading.take() {
                    let clean_heading = text.trim().to_string();
                    if lvl == 1 && first_h1.is_none() && !clean_heading.is_empty() {
                        first_h1 = Some(clean_heading.clone());
                    }
                    while let Some((top_lvl, _)) = heading_stack.last() {
                        if *top_lvl >= lvl {
                            heading_stack.pop();
                        } else {
                            break;
                        }
                    }
                    if !clean_heading.is_empty() {
                        heading_stack.push((lvl, clean_heading));
                    }
                    let hp = format_heading_path(&heading_stack);
                    current_section = Some(Section {
                        heading_path: hp,
                        blocks: vec![BlockSlice {
                            byte_range: h_range,
                        }],
                    });
                }
            }
            Event::Text(t) | Event::Code(t) => {
                if let Some((_, ref mut buf, _)) = in_heading {
                    buf.push_str(&t);
                } else if depth == 0 && !t.trim().is_empty() {
                    push_block(&mut current_section, &heading_stack, abs_range);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, ref mut buf, _)) = in_heading {
                    buf.push(' ');
                }
            }
            Event::Start(_) => {
                if depth == 0 {
                    top_block_start = Some(abs_range.start);
                }
                depth += 1;
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if let Some(start) = top_block_start.take() {
                        let end = abs_range.end.max(start);
                        push_block(&mut current_section, &heading_stack, start..end);
                    }
                }
            }
            Event::Html(ref h) | Event::InlineHtml(ref h) => {
                if depth == 0 && !h.trim().is_empty() {
                    push_block(&mut current_section, &heading_stack, abs_range);
                }
            }
            Event::Rule => {
                if depth == 0 {
                    push_block(&mut current_section, &heading_stack, abs_range);
                }
            }
            _ => {}
        }
    }

    if let Some(sec) = current_section.take() {
        if !sec.blocks.is_empty() {
            sections.push(sec);
        }
    }

    let max_chars = cfg.max_chunk_chars.max(64);
    let overlap_chars = cfg.overlap_chars.min(max_chars / 2);

    let mut chunks = Vec::new();
    let mut chunk_idx: i32 = 0;

    for sec in sections {
        let mut group_blocks: Vec<&Range<usize>> = Vec::new();
        let mut group_chars: usize = 0;

        for block in &sec.blocks {
            let block_text = raw[block.byte_range.clone()].trim();
            if block_text.is_empty() {
                continue;
            }
            let block_len = block_text.chars().count();

            if !group_blocks.is_empty() && group_chars + block_len + 2 > max_chars {
                emit_group(
                    raw,
                    &line_starts,
                    &sec.heading_path,
                    &group_blocks,
                    max_chars,
                    overlap_chars,
                    &mut chunk_idx,
                    &mut chunks,
                );
                // Keep trailing overlap block(s) if they fit comfortably
                let mut overlap_blocks = Vec::new();
                let mut overlap_len = 0usize;
                if overlap_chars > 0 {
                    for prev in group_blocks.iter().rev() {
                        let prev_len = raw[(*prev).clone()].trim().chars().count();
                        if prev_len > overlap_chars && !overlap_blocks.is_empty() {
                            break;
                        }
                        if overlap_len + prev_len <= overlap_chars {
                            overlap_blocks.push(*prev);
                            overlap_len += prev_len;
                        } else {
                            break;
                        }
                    }
                    overlap_blocks.reverse();
                }
                group_blocks = overlap_blocks;
                group_chars = overlap_len;
            }

            // If a single block itself exceeds max_chars, flush any accumulated blocks first,
            // then split this oversized block carefully (keeping fenced code blocks intact if possible).
            if block_len > max_chars {
                if !group_blocks.is_empty() {
                    emit_group(
                        raw,
                        &line_starts,
                        &sec.heading_path,
                        &group_blocks,
                        max_chars,
                        overlap_chars,
                        &mut chunk_idx,
                        &mut chunks,
                    );
                    group_blocks.clear();
                    group_chars = 0;
                }
                emit_oversized_block(
                    raw,
                    &line_starts,
                    &sec.heading_path,
                    &block.byte_range,
                    max_chars,
                    overlap_chars,
                    &mut chunk_idx,
                    &mut chunks,
                );
            } else {
                group_blocks.push(&block.byte_range);
                group_chars += block_len + 2;
            }
        }

        if !group_blocks.is_empty() {
            emit_group(
                raw,
                &line_starts,
                &sec.heading_path,
                &group_blocks,
                max_chars,
                overlap_chars,
                &mut chunk_idx,
                &mut chunks,
            );
        }
    }

    // Fallback: if the file had non-whitespace text (e.g. only frontmatter or plain text)
    // and produced zero chunks, emit a single chunk for the whole document.
    if chunks.is_empty() && !raw.trim().is_empty() {
        let trimmed = raw.trim();
        let start_byte = raw.find(trimmed).unwrap_or(0);
        let end_byte = start_byte + trimmed.len();
        let start_line = byte_to_line(&line_starts, start_byte);
        let end_line = byte_to_line(&line_starts, end_byte.saturating_sub(1));
        chunks.push(MarkdownChunk {
            chunk_index: 0,
            heading_path: String::new(),
            chunk_hash: compute_chunk_hash("", trimmed),
            content: trimmed.to_string(),
            start_line,
            end_line,
        });
    }

    ParsedDocument {
        title: fm_title.or(first_h1),
        tags: fm_tags,
        chunks,
    }
}

fn push_block(
    current_section: &mut Option<Section>,
    heading_stack: &[(u8, String)],
    byte_range: Range<usize>,
) {
    let sec = current_section.get_or_insert_with(|| Section {
        heading_path: format_heading_path(heading_stack),
        blocks: Vec::new(),
    });
    sec.blocks.push(BlockSlice { byte_range });
}

struct BlockSlice {
    byte_range: Range<usize>,
}

struct Section {
    heading_path: String,
    blocks: Vec<BlockSlice>,
}

#[allow(clippy::too_many_arguments)]
fn emit_group(
    raw: &str,
    line_starts: &[usize],
    heading_path: &str,
    blocks: &[&Range<usize>],
    _max_chars: usize,
    _overlap_chars: usize,
    chunk_idx: &mut i32,
    out: &mut Vec<MarkdownChunk>,
) {
    let Some(first) = blocks.first() else {
        return;
    };
    let Some(last) = blocks.last() else {
        return;
    };
    let start_byte = first.start;
    let end_byte = last.end.max(start_byte);
    let slice = raw[start_byte..end_byte].trim();
    if slice.is_empty() {
        return;
    }

    let start_line = byte_to_line(line_starts, start_byte);
    let end_line = byte_to_line(line_starts, end_byte.saturating_sub(1));
    let chunk_hash = compute_chunk_hash(heading_path, slice);

    out.push(MarkdownChunk {
        chunk_index: *chunk_idx,
        heading_path: heading_path.to_string(),
        content: slice.to_string(),
        start_line,
        end_line,
        chunk_hash,
    });
    *chunk_idx += 1;
}

#[allow(clippy::too_many_arguments)]
fn emit_oversized_block(
    raw: &str,
    line_starts: &[usize],
    heading_path: &str,
    block_range: &Range<usize>,
    max_chars: usize,
    overlap_chars: usize,
    chunk_idx: &mut i32,
    out: &mut Vec<MarkdownChunk>,
) {
    let slice = &raw[block_range.clone()];
    let trimmed = slice.trim();
    if trimmed.is_empty() {
        return;
    }

    // Keep fenced code blocks and markdown tables intact unless extraordinarily huge (> 3x max_chars)
    let is_code_or_table =
        trimmed.starts_with("```") || trimmed.starts_with("~~~") || trimmed.starts_with('|');
    let char_count = trimmed.chars().count();
    if is_code_or_table && char_count <= max_chars * 3 {
        let start_line = byte_to_line(line_starts, block_range.start);
        let end_line = byte_to_line(line_starts, block_range.end.saturating_sub(1));
        out.push(MarkdownChunk {
            chunk_index: *chunk_idx,
            heading_path: heading_path.to_string(),
            chunk_hash: compute_chunk_hash(heading_path, trimmed),
            content: trimmed.to_string(),
            start_line,
            end_line,
        });
        *chunk_idx += 1;
        return;
    }

    // Split by lines with overlap while keeping valid UTF-8 boundaries and accurate line numbers.
    let mut line_ranges: Vec<(usize, usize)> = Vec::new();
    let mut pos = block_range.start;
    for line in slice.split_inclusive('\n') {
        let next = pos + line.len();
        line_ranges.push((pos, next));
        pos = next;
    }
    if pos < block_range.end {
        line_ranges.push((pos, block_range.end));
    }

    let mut i = 0;
    while i < line_ranges.len() {
        let chunk_start = line_ranges[i].0;
        let mut chunk_end = line_ranges[i].1;
        let mut acc_chars = raw[chunk_start..chunk_end].chars().count();
        let mut j = i + 1;

        while j < line_ranges.len() {
            let line_chars = raw[line_ranges[j].0..line_ranges[j].1].chars().count();
            if acc_chars + line_chars > max_chars {
                break;
            }
            chunk_end = line_ranges[j].1;
            acc_chars += line_chars;
            j += 1;
        }

        // Handle a single line longer than max_chars via char-boundary slicing
        if j == i + 1 && acc_chars > max_chars {
            let line_str = &raw[chunk_start..chunk_end];
            let char_indices: Vec<usize> = line_str.char_indices().map(|(idx, _)| idx).collect();
            let total_chars = char_indices.len();
            let step = (max_chars.saturating_sub(overlap_chars)).max(1);
            let mut c = 0;
            while c < total_chars {
                let end_c = (c + max_chars).min(total_chars);
                let b_start = chunk_start + char_indices[c];
                let b_end = if end_c < total_chars {
                    chunk_start + char_indices[end_c]
                } else {
                    chunk_end
                };
                let piece = raw[b_start..b_end].trim();
                if !piece.is_empty() {
                    out.push(MarkdownChunk {
                        chunk_index: *chunk_idx,
                        heading_path: heading_path.to_string(),
                        chunk_hash: compute_chunk_hash(heading_path, piece),
                        content: piece.to_string(),
                        start_line: byte_to_line(line_starts, b_start),
                        end_line: byte_to_line(line_starts, b_end.saturating_sub(1)),
                    });
                    *chunk_idx += 1;
                }
                if end_c == total_chars {
                    break;
                }
                c += step;
            }
            i = j;
            continue;
        }

        let piece = raw[chunk_start..chunk_end].trim();
        if !piece.is_empty() {
            out.push(MarkdownChunk {
                chunk_index: *chunk_idx,
                heading_path: heading_path.to_string(),
                chunk_hash: compute_chunk_hash(heading_path, piece),
                content: piece.to_string(),
                start_line: byte_to_line(line_starts, chunk_start),
                end_line: byte_to_line(line_starts, chunk_end.saturating_sub(1)),
            });
            *chunk_idx += 1;
        }

        if j >= line_ranges.len() {
            break;
        }

        // Backtrack a few lines for overlap
        let mut back_chars = 0usize;
        let mut next_i = j;
        while next_i > i + 1 {
            let prev = next_i - 1;
            let len = raw[line_ranges[prev].0..line_ranges[prev].1]
                .chars()
                .count();
            if back_chars + len > overlap_chars {
                break;
            }
            back_chars += len;
            next_i = prev;
        }
        i = next_i;
    }
}

fn heading_level_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn format_heading_path(stack: &[(u8, String)]) -> String {
    stack
        .iter()
        .map(|(_, title)| title.as_str())
        .collect::<Vec<_>>()
        .join(" > ")
}

fn build_line_starts(s: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (idx, b) in s.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn byte_to_line(line_starts: &[usize], byte_offset: usize) -> i32 {
    match line_starts.binary_search(&byte_offset) {
        Ok(idx) => (idx + 1) as i32,
        Err(idx) => idx.max(1) as i32,
    }
}

/// Extract simple YAML frontmatter (`--- ... ---`) at the beginning of a Markdown file.
/// Returns `(title, tags, body_start_byte_offset)`.
fn extract_frontmatter(raw: &str) -> (Option<String>, Vec<String>, usize) {
    let bytes = raw.as_bytes();
    let start_offset = if raw.starts_with("\u{feff}") { 3 } else { 0 };
    let rest = &raw[start_offset..];

    let first_line_end = if rest.starts_with("---\r\n") {
        5
    } else if rest.starts_with("---\n") {
        4
    } else {
        return (None, Vec::new(), 0);
    };

    let after_open = &rest[first_line_end..];
    let mut cursor = 0usize;
    let mut closing_end: Option<usize> = None;

    for line in after_open.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            closing_end = Some(cursor + line.len());
            break;
        }
        cursor += line.len();
    }

    let Some(fm_end_rel) = closing_end else {
        return (None, Vec::new(), 0);
    };

    let fm_body = &after_open[..cursor];
    let mut title: Option<String> = None;
    let mut tags: Vec<String> = Vec::new();
    let mut in_tags_list = false;

    for line in fm_body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if in_tags_list {
            if let Some(item) = trimmed.strip_prefix("- ") {
                let tag = strip_quotes(item.trim());
                if !tag.is_empty() {
                    tags.push(tag);
                }
                continue;
            } else {
                in_tags_list = false;
            }
        }

        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "title" => {
                    let clean = strip_quotes(val);
                    if !clean.is_empty() {
                        title = Some(clean);
                    }
                }
                "tags" => {
                    if val.is_empty() {
                        in_tags_list = true;
                    } else if val.starts_with('[') && val.ends_with(']') {
                        let inner = &val[1..val.len() - 1];
                        for part in inner.split(',') {
                            let tag = strip_quotes(part.trim());
                            if !tag.is_empty() {
                                tags.push(tag);
                            }
                        }
                    } else {
                        for part in val.split(',') {
                            let tag = strip_quotes(part.trim());
                            if !tag.is_empty() {
                                tags.push(tag);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let total_offset = (start_offset + first_line_end + fm_end_rel).min(bytes.len());
    (title, tags, total_offset)
}

fn strip_quotes(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_and_heading_hierarchy_with_line_numbers() {
        let md = r#"---
title: "Yania Architecture"
tags: [rust, lancedb, mcp]
---
# Overview

Yania is a lightweight local indexer.

## Incremental Engine

Handles atomic saves and renames.

### Chunk Diff

```rust
fn reuse_vectors() -> usize {
    42
}
```
"#;
        let doc = parse_and_chunk(md, ChunkConfig::default());
        assert_eq!(doc.title.as_deref(), Some("Yania Architecture"));
        assert_eq!(doc.tags, vec!["rust", "lancedb", "mcp"]);
        assert_eq!(doc.chunks.len(), 3);

        assert_eq!(doc.chunks[0].heading_path, "Overview");
        assert_eq!(doc.chunks[0].start_line, 5);
        assert!(doc.chunks[0].content.contains("lightweight local indexer"));

        assert_eq!(doc.chunks[1].heading_path, "Overview > Incremental Engine");
        assert!(doc.chunks[1].content.contains("atomic saves"));

        assert_eq!(
            doc.chunks[2].heading_path,
            "Overview > Incremental Engine > Chunk Diff"
        );
        assert!(doc.chunks[2].content.contains("fn reuse_vectors()"));
        assert!(doc.chunks[2].start_line <= doc.chunks[2].end_line);
    }

    #[test]
    fn preserves_fenced_code_block_when_splitting_large_section() {
        let code = format!("```rust\n{}\n```", "let x = 1;\n".repeat(40));
        let md = format!(
            "# Guide\n\n{}\n\n{code}\n\nEnding paragraph.",
            "Intro sentence. ".repeat(30)
        );
        let doc = parse_and_chunk(
            &md,
            ChunkConfig {
                max_chunk_chars: 300,
                overlap_chars: 50,
            },
        );
        assert!(doc.chunks.len() >= 2);
        let code_chunk = doc
            .chunks
            .iter()
            .find(|c| c.content.contains("```rust"))
            .expect("code block chunk should exist");
        assert!(
            code_chunk.content.ends_with("```"),
            "fenced code block should not be split in half"
        );
    }

    #[test]
    fn unchanged_chunk_produces_identical_hash() {
        let md1 = "# A\n\nParagraph 1.\n\n## B\n\nParagraph 2.\n";
        let md2 = "# A\n\nParagraph 1.\n\n## B\n\nParagraph 2 modified.\n";
        let d1 = parse_and_chunk(md1, ChunkConfig::default());
        let d2 = parse_and_chunk(md2, ChunkConfig::default());
        assert_eq!(d1.chunks[0].chunk_hash, d2.chunks[0].chunk_hash);
        assert_ne!(d1.chunks[1].chunk_hash, d2.chunks[1].chunk_hash);
    }
}
