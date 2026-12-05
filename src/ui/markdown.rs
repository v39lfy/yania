//! Cross-platform Markdown rich-text IR.
//!
//! `pulldown-cmark` is parsed into a small platform-neutral document model. The macOS layer
//! converts it to `NSAttributedString` and the Windows layer converts it to RTF; both renderers
//! consume exactly the same IR so preview behaviour cannot drift between platforms.
//!
//! Raw HTML is deliberately discarded (never rendered) and links using dangerous schemes are
//! downgraded to plain text. This is a security boundary: note content is untrusted input.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// Structured Markdown document used by both native preview implementations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MarkdownDoc {
    pub blocks: Vec<MarkdownBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    Heading {
        level: u8,
        content: Vec<Inline>,
    },
    Paragraph(Vec<Inline>),
    CodeBlock {
        language: Option<String>,
        text: String,
    },
    BlockQuote(Vec<MarkdownBlock>),
    ListItem {
        ordered: bool,
        number: Option<u64>,
        depth: usize,
        content: Vec<Inline>,
    },
    HorizontalRule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inline {
    Text(String),
    Bold(Vec<Inline>),
    Italic(Vec<Inline>),
    InlineCode(String),
    Link { text: Vec<Inline>, url: String },
}

/// Safe link schemes accepted by the preview. Relative links and fragments are allowed.
pub fn is_safe_url(url: &str) -> bool {
    let cleaned: String = url
        .trim()
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        return false;
    }
    if let Some((scheme, _)) = cleaned.split_once(':') {
        // A scheme must start with a letter; otherwise `notes:1` is a relative path on some
        // filesystems, but treating it as a scheme is the safest interpretation.
        if scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return matches!(scheme, "http" | "https" | "mailto");
        }
    }
    // Relative path or fragment.
    true
}

/// Parse Markdown into the platform-neutral IR.
pub fn parse_markdown(markdown: &str) -> MarkdownDoc {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_HEADING_ATTRIBUTES);

    let mut builder = DocBuilder::default();
    for event in Parser::new_ext(markdown, options) {
        builder.handle(event);
    }
    builder.finish()
}

#[derive(Debug)]
enum FrameKind {
    Root,
    Bold,
    Italic,
    Link(String),
    Image,
}

#[derive(Debug)]
struct InlineFrame {
    kind: FrameKind,
    children: Vec<Inline>,
}

#[derive(Debug, Clone)]
struct ListCtx {
    ordered: bool,
    next: u64,
}

#[derive(Debug)]
struct ItemCtx {
    ordered: bool,
    number: Option<u64>,
    depth: usize,
    inlines: Vec<Inline>,
}

#[derive(Debug)]
struct DocBuilder {
    containers: Vec<Vec<MarkdownBlock>>,
    inline: Vec<InlineFrame>,
    heading: Option<u8>,
    code: Option<(Option<String>, String)>,
    item: Option<ItemCtx>,
    lists: Vec<ListCtx>,
}

impl DocBuilder {
    fn new() -> Self {
        Self {
            containers: vec![Vec::new()],
            inline: vec![InlineFrame {
                kind: FrameKind::Root,
                children: Vec::new(),
            }],
            heading: None,
            code: None,
            item: None,
            lists: Vec::new(),
        }
    }

    fn handle(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.push_text(&text),
            Event::Code(code) => self.push_inline(Inline::InlineCode(code.into_string())),
            Event::SoftBreak => self.push_text(" "),
            Event::HardBreak => self.push_text("\n"),
            Event::Rule => self.push_block(MarkdownBlock::HorizontalRule),
            // Raw HTML and footnotes are intentionally not represented in the preview IR.
            Event::Html(_) | Event::InlineHtml(_) | Event::FootnoteReference(_) => {}
            Event::InlineMath(text) | Event::DisplayMath(text) => {
                self.push_inline(Inline::InlineCode(text.into_string()));
            }
            Event::TaskListMarker(checked) => {
                self.push_text(if checked { "☑ " } else { "☐ " });
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { level, .. } => {
                self.heading = Some(heading_level(level));
            }
            Tag::BlockQuote(_) => self.containers.push(Vec::new()),
            Tag::CodeBlock(kind) => {
                let language = match kind {
                    CodeBlockKind::Fenced(lang) if !lang.trim().is_empty() => {
                        Some(lang.trim().to_string())
                    }
                    _ => None,
                };
                self.code = Some((language, String::new()));
            }
            Tag::List(start) => self.lists.push(ListCtx {
                ordered: start.is_some(),
                next: start.unwrap_or(1),
            }),
            Tag::Item => {
                let (ordered, number) = match self.lists.last_mut() {
                    Some(list) if list.ordered => {
                        let n = list.next;
                        list.next = list.next.saturating_add(1);
                        (true, Some(n))
                    }
                    Some(_) => (false, None),
                    None => (false, None),
                };
                self.item = Some(ItemCtx {
                    ordered,
                    number,
                    depth: self.lists.len().saturating_sub(1),
                    inlines: Vec::new(),
                });
            }
            Tag::Strong => self.push_frame(FrameKind::Bold),
            Tag::Emphasis => self.push_frame(FrameKind::Italic),
            Tag::Link { dest_url, .. } => self.push_frame(FrameKind::Link(dest_url.into_string())),
            Tag::Image { .. } => self.push_frame(FrameKind::Image),
            // Tables, footnotes and other extensions collapse gracefully to their text content.
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                let content = self.take_inline_root();
                if let Some(item) = self.item.as_mut() {
                    append_inline(&mut item.inlines, content);
                } else if !content.is_empty() {
                    self.push_block(MarkdownBlock::Paragraph(content));
                }
            }
            TagEnd::Heading(_) => {
                if let Some(level) = self.heading.take() {
                    let content = self.take_inline_root();
                    self.push_block(MarkdownBlock::Heading { level, content });
                }
            }
            TagEnd::BlockQuote(_) => {
                if self.containers.len() > 1 {
                    let inner = self.containers.pop().unwrap_or_default();
                    self.push_block(MarkdownBlock::BlockQuote(inner));
                }
            }
            TagEnd::CodeBlock => {
                if let Some((language, text)) = self.code.take() {
                    self.push_block(MarkdownBlock::CodeBlock {
                        language,
                        text: text.trim_end_matches('\n').to_string(),
                    });
                }
            }
            TagEnd::List(_) => {
                self.lists.pop();
            }
            TagEnd::Item => {
                if let Some(item) = self.item.take() {
                    self.push_block(MarkdownBlock::ListItem {
                        ordered: item.ordered,
                        number: item.number,
                        depth: item.depth,
                        content: item.inlines,
                    });
                }
            }
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Link | TagEnd::Image => {
                self.pop_frame();
            }
            _ => {}
        }
    }

    fn push_frame(&mut self, kind: FrameKind) {
        self.inline.push(InlineFrame {
            kind,
            children: Vec::new(),
        });
    }

    fn pop_frame(&mut self) {
        if self.inline.len() <= 1 {
            return;
        }
        let frame = self.inline.pop().expect("inline root remains");
        let wrapped = match frame.kind {
            FrameKind::Bold => Inline::Bold(frame.children),
            FrameKind::Italic => Inline::Italic(frame.children),
            FrameKind::Link(url) => {
                if is_safe_url(&url) {
                    Inline::Link {
                        text: frame.children,
                        url,
                    }
                } else if frame.children.len() == 1 {
                    frame
                        .children
                        .into_iter()
                        .next()
                        .unwrap_or(Inline::Text(String::new()))
                } else {
                    Inline::Text(plain_inlines(&frame.children))
                }
            }
            FrameKind::Image => Inline::Text(plain_inlines(&frame.children)),
            FrameKind::Root => return,
        };
        self.push_inline(wrapped);
    }

    fn take_inline_root(&mut self) -> Vec<Inline> {
        if self.inline.len() > 1 {
            // Unbalanced emphasis at EOF: keep the content rather than dropping it.
            let mut merged = Vec::new();
            while self.inline.len() > 1 {
                let frame = self.inline.pop().unwrap();
                append_inline(&mut merged, frame.children);
            }
            if !merged.is_empty() {
                append_inline(&mut self.inline[0].children, merged);
            }
        }
        std::mem::take(&mut self.inline[0].children)
    }

    fn push_inline(&mut self, inline: Inline) {
        if let Some((_, text_buf)) = &mut self.code {
            text_buf.push_str(&inline_plain_text(&inline));
            return;
        }
        if let Some(frame) = self.inline.last_mut() {
            frame.children.push(inline);
        }
    }

    fn push_text(&mut self, text: &str) {
        self.push_inline(Inline::Text(text.to_string()));
    }

    fn push_block(&mut self, block: MarkdownBlock) {
        if self.containers.is_empty() {
            self.containers.push(Vec::new());
        }
        if let Some(container) = self.containers.last_mut() {
            container.push(block);
        }
    }

    fn finish(mut self) -> MarkdownDoc {
        // Flush an unterminated paragraph/code block rather than losing text.
        if let Some((_, text)) = self.code.take() {
            self.push_block(MarkdownBlock::CodeBlock {
                language: None,
                text,
            });
        }
        while self.containers.len() > 1 {
            let inner = self.containers.pop().unwrap_or_default();
            self.push_block(MarkdownBlock::BlockQuote(inner));
        }
        MarkdownDoc {
            blocks: self.containers.pop().unwrap_or_default(),
        }
    }
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn append_inline(target: &mut Vec<Inline>, source: Vec<Inline>) {
    for inline in source {
        match inline {
            Inline::Text(text) if text.is_empty() => {}
            other => target.push(other),
        }
    }
}

/// Plain text without any styling, used for table cells and unsafe links.
pub fn plain_inlines(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        out.push_str(&inline_plain_text(inline));
    }
    out
}

fn inline_plain_text(inline: &Inline) -> String {
    match inline {
        Inline::Text(text) | Inline::InlineCode(text) => text.clone(),
        Inline::Bold(children) | Inline::Italic(children) => plain_inlines(children),
        Inline::Link { text, url } => {
            if text.is_empty() {
                url.clone()
            } else {
                plain_inlines(text)
            }
        }
    }
}

/// Plain text for the whole document (search snippets, clipboard fallbacks and tests).
pub fn plain_text(doc: &MarkdownDoc) -> String {
    fn render(out: &mut String, blocks: &[MarkdownBlock]) {
        for block in blocks {
            match block {
                MarkdownBlock::Heading { content, .. }
                | MarkdownBlock::Paragraph(content)
                | MarkdownBlock::ListItem { content, .. } => {
                    out.push_str(&plain_inlines(content));
                    out.push('\n');
                }
                MarkdownBlock::CodeBlock { text, .. } => {
                    out.push_str(text);
                    out.push('\n');
                }
                MarkdownBlock::BlockQuote(inner) => render(out, inner),
                MarkdownBlock::HorizontalRule => out.push_str("---\n"),
            }
        }
    }
    let mut out = String::new();
    render(&mut out, &doc.blocks);
    out
}

// ---------------------------------------------------------------------------
// RTF rendering (also validated on macOS in unit tests)
// ---------------------------------------------------------------------------

/// Render the IR to RTF 1.x for the Windows `RICHEDIT50W` preview control.
pub fn render_rtf(doc: &MarkdownDoc) -> String {
    let mut out = String::from("{\\rtf1\\ansi\\deff0{\\fonttbl{\\f0 Segoe UI;}{\\f1 Consolas;}}");
    out.push_str("{\\colortbl;\\red32\\green32\\blue32;\\red245\\green245\\blue245;\\red0\\green90\\blue200;}");
    render_blocks(&mut out, &doc.blocks, 0);
    out.push('}');
    out
}

fn render_blocks(out: &mut String, blocks: &[MarkdownBlock], quote_depth: usize) {
    for block in blocks {
        match block {
            MarkdownBlock::Heading { level, content } => {
                let size = match level {
                    1 => 64,
                    2 => 52,
                    3 => 44,
                    4 => 38,
                    5 => 33,
                    _ => 30,
                };
                out.push_str("\\pard\\sa120\\b\\fs");
                out.push_str(&size.to_string());
                render_inlines(out, content);
                out.push_str("\\b0\\fs24\\par\n");
            }
            MarkdownBlock::Paragraph(content) => {
                out.push_str("\\pard\\sa80\\fs24");
                render_inlines(out, content);
                out.push_str("\\par\n");
            }
            MarkdownBlock::CodeBlock { text, .. } => {
                out.push_str("\\pard\\sa80\\cb2\\f1\\fs20 ");
                out.push_str(&escape_rtf(text));
                out.push_str("\\f0\\cb0\\fs24\\par\n");
            }
            MarkdownBlock::BlockQuote(inner) => {
                out.push_str("\\pard\\li720\\ri360\\i ");
                // Render nested blocks in italic quote context; block renderers reset paragraph
                // attributes, so use a dedicated simplified path for common quote content.
                for nested in inner {
                    match nested {
                        MarkdownBlock::Paragraph(content)
                        | MarkdownBlock::ListItem { content, .. } => {
                            render_inlines(out, content);
                            out.push_str("\\par\n");
                        }
                        MarkdownBlock::Heading { level, content } => {
                            let size = match level {
                                1 => 52,
                                2 => 44,
                                3 => 38,
                                _ => 32,
                            };
                            out.push_str("\\b\\fs");
                            out.push_str(&size.to_string());
                            render_inlines(out, content);
                            out.push_str("\\b0\\fs24 \\par\n");
                        }
                        MarkdownBlock::CodeBlock { text, .. } => {
                            out.push_str("\\f1\\fs20 ");
                            out.push_str(&escape_rtf(text));
                            out.push_str("\\f0\\fs24 \\par\n");
                        }
                        MarkdownBlock::BlockQuote(more) => {
                            render_blocks(out, more, quote_depth + 1);
                        }
                        MarkdownBlock::HorizontalRule => {
                            out.push_str("\\emdash\\emdash\\emdash\\par\n")
                        }
                    }
                }
                out.push_str("\\i0\\li0\\ri0\\par\n");
            }
            MarkdownBlock::ListItem {
                ordered,
                number,
                depth,
                content,
            } => {
                let indent = 360 * (*depth as i32 + 1);
                out.push_str("\\pard\\li");
                out.push_str(&indent.to_string());
                out.push_str("\\sa40\\fs24");
                if *ordered {
                    out.push_str(&format!("{}. ", number.unwrap_or(1)));
                } else {
                    out.push_str("\\bullet  ");
                }
                render_inlines(out, content);
                out.push_str("\\par\n");
            }
            MarkdownBlock::HorizontalRule => {
                out.push_str("\\pard\\qc\\emdash\\emdash\\emdash\\par\n");
            }
        }
    }
}

fn render_inlines(out: &mut String, inlines: &[Inline]) {
    for inline in inlines {
        match inline {
            Inline::Text(text) => out.push_str(&escape_rtf(text)),
            Inline::Bold(children) => {
                out.push_str("\\b ");
                render_inlines(out, children);
                out.push_str("\\b0 ");
            }
            Inline::Italic(children) => {
                out.push_str("\\i ");
                render_inlines(out, children);
                out.push_str("\\i0 ");
            }
            Inline::InlineCode(code) => {
                out.push_str("\\f1 ");
                out.push_str(&escape_rtf(code));
                out.push_str("\\f0 ");
            }
            Inline::Link { text, url } => {
                if !is_safe_url(url) {
                    out.push_str(&escape_rtf(&plain_inlines(text)));
                } else {
                    out.push_str("\\ul\\cf3 ");
                    render_inlines(out, text);
                    out.push_str("\\ul0\\cf0 ");
                    if !text.is_empty() && plain_inlines(text) != *url {
                        out.push_str(" (");
                        out.push_str(&escape_rtf(url));
                        out.push(')');
                    }
                }
            }
        }
    }
}

fn escape_rtf(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '\n' => out.push_str("\\line "),
            '\r' => {}
            '\t' => out.push_str("\\tab "),
            c if (' '..='~').contains(&c) => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{}?", *unit as i32));
                }
            }
        }
    }
    out
}

impl Default for DocBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_paragraphs_and_inline_styles() {
        let doc = parse_markdown(
            "# Title\n\nHello **bold** and *italic* with `code` and [link](https://example.com).\n",
        );
        assert!(matches!(
            doc.blocks.first(),
            Some(MarkdownBlock::Heading { level: 1, .. })
        ));
        let paragraph = doc
            .blocks
            .iter()
            .find_map(|b| match b {
                MarkdownBlock::Paragraph(inlines) => Some(inlines),
                _ => None,
            })
            .expect("paragraph");
        assert!(paragraph.iter().any(|i| matches!(i, Inline::Bold(_))));
        assert!(paragraph.iter().any(|i| matches!(i, Inline::Italic(_))));
        assert!(paragraph.iter().any(|i| matches!(i, Inline::InlineCode(_))));
        assert!(
            paragraph
                .iter()
                .any(|i| matches!(i, Inline::Link { url, .. } if url == "https://example.com"))
        );
    }

    #[test]
    fn parses_lists_quotes_code_and_rules() {
        let doc = parse_markdown(
            "> quoted **text**\n\n- one\n- two\n\n1. first\n2. second\n\n```rust\nfn main() {}\n```\n\n---\n",
        );
        assert!(
            doc.blocks
                .iter()
                .any(|b| matches!(b, MarkdownBlock::BlockQuote(_)))
        );
        let items: Vec<_> = doc
            .blocks
            .iter()
            .filter_map(|b| match b {
                MarkdownBlock::ListItem {
                    ordered,
                    number,
                    depth,
                    ..
                } => Some((*ordered, *number, *depth)),
                _ => None,
            })
            .collect();
        assert!(items.contains(&(false, None, 0)));
        assert!(items.contains(&(true, Some(1), 0)));
        assert!(doc.blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::CodeBlock { language: Some(lang), text } if lang == "rust" && text.contains("fn main")
        )));
        assert!(
            doc.blocks
                .iter()
                .any(|b| matches!(b, MarkdownBlock::HorizontalRule))
        );
    }

    #[test]
    fn raw_html_is_dropped_and_dangerous_links_are_downgraded() {
        let doc = parse_markdown(
            "<script>alert('x')</script>\n\n[click](javascript:alert(1)) [ok](https://safe.example)\n",
        );
        let text = plain_text(&doc);
        assert!(!text.contains("script"));
        assert!(!text.contains("alert"));
        assert!(text.contains("click"));
        let rtfs = render_rtf(&doc);
        assert!(!rtfs.to_ascii_lowercase().contains("javascript"));
        let links: Vec<_> = doc
            .blocks
            .iter()
            .flat_map(|b| match b {
                MarkdownBlock::Paragraph(items) => items.iter().collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .filter_map(|i| match i {
                Inline::Link { url, .. } => Some(url.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(links, vec!["https://safe.example".to_string()]);
    }

    #[test]
    fn safe_url_rules() {
        for ok in [
            "https://example.com",
            "http://127.0.0.1/x",
            "mailto:a@example.com",
            "relative/path.md",
            "./x.md",
            "#fragment",
        ] {
            assert!(is_safe_url(ok), "{ok}");
        }
        for bad in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "java\nscript:alert(1)",
            "vbscript:msgbox(1)",
            "data:text/html,<script>x</script>",
        ] {
            assert!(!is_safe_url(bad), "{bad}");
        }
    }

    #[test]
    fn rtf_escapes_unicode_and_control_characters() {
        let doc = parse_markdown("# 标题\n\nbrace { and } backslash \\\\ and **粗体**\n");
        let rtf = render_rtf(&doc);
        assert!(rtf.starts_with("{\\rtf1"));
        assert!(rtf.ends_with('}'));
        assert!(
            rtf.contains("\\u26631?"),
            "missing unicode escape for 标: {rtf}"
        );
        assert!(rtf.contains("\\\\"), "backslash should be escaped");
        assert!(rtf.contains("\\{"), "brace should be escaped");
        assert!(rtf.contains("\\b "));
        assert!(rtf.contains("\\par"));
        // RTF must be balanced after escaping.
        let opens = rtf.chars().filter(|c| *c == '{').count();
        let closes = rtf.chars().filter(|c| *c == '}').count();
        assert_eq!(opens, closes);
    }
}
