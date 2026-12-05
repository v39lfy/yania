//! Native editing and rich-text preview controls.

use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{
    NSBackgroundColorAttributeName, NSColor, NSFont, NSFontAttributeName, NSFontManager,
    NSFontTraitMask, NSForegroundColorAttributeName, NSScrollView, NSTextView,
    NSUnderlineStyleAttributeName,
};
use objc2_foundation::{
    MainThreadMarker, NSAttributedStringKey, NSMutableAttributedString, NSNumber, NSRange, NSString,
};

use crate::ui::markdown::{Inline, MarkdownBlock, MarkdownDoc, is_safe_url};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextStyle {
    bold: bool,
    italic: bool,
    code: bool,
    link: bool,
    heading: Option<u8>,
    quote: bool,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            bold: false,
            italic: false,
            code: false,
            link: false,
            heading: None,
            quote: false,
        }
    }
}

pub struct EditorViews {
    pub editor_scroll: Retained<NSScrollView>,
    pub editor: Retained<NSTextView>,
    pub preview_scroll: Retained<NSScrollView>,
    pub preview: Retained<NSTextView>,
}

pub fn build(mtm: MainThreadMarker) -> EditorViews {
    let editor = NSTextView::new(mtm);
    configure_text_view(&editor, true);
    editor.setRichText(false);
    editor.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(14.0, 0.0)));
    editor.setAllowsUndo(true);
    editor.setUsesFindPanel(true);
    editor.setAutomaticQuoteSubstitutionEnabled(false);
    editor.setAutomaticDashSubstitutionEnabled(false);
    editor.setAutomaticTextReplacementEnabled(false);
    let editor_scroll = scroll_for(&editor, mtm);

    let preview = NSTextView::new(mtm);
    configure_text_view(&preview, false);
    preview.setRichText(true);
    preview.setSelectable(true);
    preview.setDrawsBackground(true);
    let preview_scroll = scroll_for(&preview, mtm);

    EditorViews {
        editor_scroll,
        editor,
        preview_scroll,
        preview,
    }
}

fn configure_text_view(view: &NSTextView, editable: bool) {
    view.setEditable(editable);
    view.setTextContainerInset(objc2_foundation::NSSize::new(14.0, 14.0));
    view.setHorizontallyResizable(false);
    view.setVerticallyResizable(true);
    view.setAutoresizingMask(objc2_app_kit::NSAutoresizingMaskOptions::ViewWidthSizable);
    if let Some(container) = unsafe { view.textContainer() } {
        container.setWidthTracksTextView(true);
    }
}

fn scroll_for(view: &NSTextView, mtm: MainThreadMarker) -> Retained<NSScrollView> {
    let scroll = NSScrollView::new(mtm);
    scroll.setHasVerticalScroller(true);
    scroll.setAutohidesScrollers(true);
    scroll.setDrawsBackground(true);
    scroll.setDocumentView(Some(view));
    // Let the text view grow with the scroll view.
    view.setFrameSize(objc2_foundation::NSSize::new(600.0, 600.0));
    scroll
}

/// Parse Markdown and install a semantic, Dark/Light adaptive attributed preview.
pub fn update_preview(preview: &NSTextView, markdown: &str) {
    let doc = crate::ui::markdown::parse_markdown(markdown);
    let attr = render_attributed(&doc);
    if let Some(storage) = unsafe { preview.textStorage() } {
        storage.setAttributedString(&attr);
    }
}

pub fn render_attributed(doc: &MarkdownDoc) -> Retained<objc2_foundation::NSAttributedString> {
    // Build plain text plus UTF-16 style spans; NSRange is UTF-16 based.
    let mut text = String::new();
    let mut spans: Vec<(usize, usize, TextStyle)> = Vec::new();
    render_blocks(&mut text, &mut spans, &doc.blocks, TextStyle::default(), 0);

    let ns = NSString::from_str(&text);
    let out = NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &ns);

    let default_font = NSFont::systemFontOfSize(14.0);
    let default_color = NSColor::labelColor();
    let full = NSRange::new(0, text.encode_utf16().count());
    unsafe {
        add_attr(&out, NSFontAttributeName, &default_font, full);
        add_attr(&out, NSForegroundColorAttributeName, &default_color, full);
    }

    for (location, length, style) in spans {
        if length == 0 {
            continue;
        }
        let range = NSRange::new(location, length);
        let size = match style.heading {
            Some(1) => 28.0,
            Some(2) => 22.0,
            Some(3) => 19.0,
            Some(4) => 17.0,
            Some(5) => 15.5,
            Some(_) => 14.5,
            None => 14.0,
        };
        let base_font = if style.code {
            NSFont::monospacedSystemFontOfSize_weight(13.0, 0.0)
        } else if style.bold || style.heading.is_some() {
            NSFont::boldSystemFontOfSize(size)
        } else {
            NSFont::systemFontOfSize(size)
        };
        let font = if style.italic && !style.code {
            let mtm = MainThreadMarker::new()
                .expect("Markdown preview rendering must run on the main thread");
            NSFontManager::sharedFontManager(mtm)
                .convertFont_toHaveTrait(&base_font, NSFontTraitMask::ItalicFontMask)
        } else {
            base_font
        };
        unsafe {
            add_attr(&out, NSFontAttributeName, &font, range);
            if style.code {
                let bg = NSColor::textBackgroundColor();
                add_attr(&out, NSBackgroundColorAttributeName, &bg, range);
            }
            if style.link {
                let blue = NSColor::systemBlueColor();
                add_attr(&out, NSForegroundColorAttributeName, &blue, range);
                let underline = NSNumber::new_i64(1);
                add_attr(&out, NSUnderlineStyleAttributeName, &underline, range);
            }
            if style.quote {
                let secondary = NSColor::secondaryLabelColor();
                add_attr(&out, NSForegroundColorAttributeName, &secondary, range);
            }
        }
    }
    unsafe { Retained::cast_unchecked(out) }
}

fn render_blocks(
    out: &mut String,
    spans: &mut Vec<(usize, usize, TextStyle)>,
    blocks: &[MarkdownBlock],
    base: TextStyle,
    quote_depth: usize,
) {
    for block in blocks {
        match block {
            MarkdownBlock::Heading { level, content } => {
                let style = TextStyle {
                    bold: true,
                    heading: Some(*level),
                    ..base
                };
                render_inlines(out, spans, content, style);
                push_plain(out, spans, "\n\n", base);
            }
            MarkdownBlock::Paragraph(content) => {
                render_inlines(out, spans, content, base);
                push_plain(out, spans, "\n\n", base);
            }
            MarkdownBlock::CodeBlock { text, .. } => {
                let style = TextStyle { code: true, ..base };
                push_plain(out, spans, text, style);
                push_plain(out, spans, "\n\n", base);
            }
            MarkdownBlock::BlockQuote(inner) => {
                let style = TextStyle {
                    quote: true,
                    italic: true,
                    ..base
                };
                render_blocks(out, spans, inner, style, quote_depth + 1);
            }
            MarkdownBlock::ListItem {
                ordered,
                number,
                depth,
                content,
            } => {
                let indent = "    ".repeat(*depth);
                push_plain(out, spans, &indent, base);
                let marker = if *ordered {
                    format!("{}. ", number.unwrap_or(1))
                } else {
                    "• ".to_string()
                };
                push_plain(out, spans, &marker, base);
                render_inlines(out, spans, content, base);
                push_plain(out, spans, "\n", base);
            }
            MarkdownBlock::HorizontalRule => {
                push_plain(out, spans, "────────\n\n", base);
            }
        }
    }
}

fn render_inlines(
    out: &mut String,
    spans: &mut Vec<(usize, usize, TextStyle)>,
    inlines: &[Inline],
    style: TextStyle,
) {
    for inline in inlines {
        match inline {
            Inline::Text(text) => push_plain(out, spans, text, style),
            Inline::Bold(children) => render_inlines(
                out,
                spans,
                children,
                TextStyle {
                    bold: true,
                    ..style
                },
            ),
            Inline::Italic(children) => render_inlines(
                out,
                spans,
                children,
                TextStyle {
                    italic: true,
                    ..style
                },
            ),
            Inline::InlineCode(code) => push_plain(
                out,
                spans,
                code,
                TextStyle {
                    code: true,
                    ..style
                },
            ),
            Inline::Link { text, url } => {
                if is_safe_url(url) {
                    render_inlines(
                        out,
                        spans,
                        text,
                        TextStyle {
                            link: true,
                            ..style
                        },
                    );
                } else {
                    // Never expose an unsafe URL to AppKit's link machinery.
                    render_inlines(out, spans, text, style);
                }
            }
        }
    }
}

fn push_plain(
    out: &mut String,
    spans: &mut Vec<(usize, usize, TextStyle)>,
    text: &str,
    style: TextStyle,
) {
    if text.is_empty() {
        return;
    }
    let start = out.encode_utf16().count();
    out.push_str(text);
    let len = text.encode_utf16().count();
    if len > 0 {
        spans.push((start, len, style));
    }
}

fn add_attr(
    attr: &NSMutableAttributedString,
    key: &NSAttributedStringKey,
    value: &AnyObject,
    range: NSRange,
) {
    unsafe { attr.addAttribute_value_range(key, value, range) };
}
