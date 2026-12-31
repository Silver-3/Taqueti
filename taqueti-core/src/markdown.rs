//! Markdown for outgoing messages.
//!
//! The composer's text becomes two fields on `m.room.message`: `body`
//! (the text as typed) and `formatted_body` (its HTML rendering, with
//! format `org.matrix.custom.html`) — what element-web's composer sends
//! when markdown is on. The conversion is comrak's CommonMark output;
//! raw HTML and dangerous links in the input never reach the output
//! (comrak's safe defaults), and literal `<…>` text is escaped rather
//! than dropped.

use serde::Serialize;

/// The format string Matrix clients expect on `formatted_body`.
pub const MATRIX_HTML_FORMAT: &str = "org.matrix.custom.html";

/// What an outgoing message carries: the plain text plus, when it
/// contains markup, its HTML rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageContent {
    /// The message text as typed — every client's fallback.
    pub body: String,
    /// The HTML rendering, with [`MATRIX_HTML_FORMAT`]; `None` when the
    /// text renders identically to plain escaped text, so the HTML
    /// would be noise.
    pub formatted_body: Option<String>,
    pub format: Option<&'static str>,
}

impl MessageContent {
    /// Build the message fields from composer text.
    pub fn from_markdown(text: &str) -> Self {
        let mut options = comrak::Options::default();
        // Safe output: raw HTML is escaped, dangerous link schemes lose
        // their URL. Soft breaks stay soft, as in element's renderer.
        options.render.escape = true;
        let html = comrak::markdown_to_html(text, &options);
        let html = trim_block_wrapper(&html);

        // Markup is what the rendering changes about the text: when the
        // HTML is just the escaped input, the message is plain.
        let has_markup = html != escape_plain(text);
        Self {
            body: text.to_string(),
            formatted_body: has_markup.then_some(html),
            format: has_markup.then_some(MATRIX_HTML_FORMAT),
        }
    }
}

/// Unwrap the outermost `<p>` comrak wraps output in, so
/// `formatted_body` reads as the message body rather than a document.
fn trim_block_wrapper(html: &str) -> String {
    let trimmed = html.trim();
    if let Some(inner) = trimmed.strip_prefix("<p>")
        && let Some(inner) = inner.strip_suffix("</p>")
    {
        return inner.to_string();
    }
    html.to_string()
}

/// The text with only the characters comrak escapes in plain output.
fn escape_plain(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bold_and_italic_get_formatted_body() {
        let content = MessageContent::from_markdown("**bold** and *italic*");
        assert_eq!(content.body, "**bold** and *italic*");
        assert_eq!(
            content.formatted_body.as_deref(),
            Some("<strong>bold</strong> and <em>italic</em>")
        );
        assert_eq!(content.format, Some(MATRIX_HTML_FORMAT));
    }

    #[test]
    fn plain_text_has_no_formatted_body() {
        let content = MessageContent::from_markdown("hello there");
        assert_eq!(content.body, "hello there");
        assert_eq!(content.formatted_body, None);
        assert_eq!(content.format, None);
    }

    #[test]
    fn raw_html_text_counts_as_plain() {
        // `<i>x</i>` renders as literal text, identical to the escaped
        // body — no HTML needed, and no HTML ever reaches the wire.
        let content = MessageContent::from_markdown("<i>x</i>");
        assert_eq!(content.formatted_body, None);
        assert_eq!(content.body, "<i>x</i>");
    }

    #[test]
    fn dangerous_links_lose_their_url() {
        let content = MessageContent::from_markdown("[click](javascript:alert(1))");
        let formatted = content.formatted_body.expect("link markup counts");
        assert!(!formatted.contains("javascript:"), "{formatted}");
    }

    #[test]
    fn links_survive() {
        let content = MessageContent::from_markdown("[docs](https://example.org)");
        let formatted = content.formatted_body.expect("link markup counts");
        assert!(formatted.contains("https://example.org"), "{formatted}");
    }

    #[test]
    fn code_and_lists_render() {
        let content = MessageContent::from_markdown("use `cargo build`\n\n- one\n- two");
        let formatted = content.formatted_body.expect("markup counts");
        assert!(
            formatted.contains("<code>cargo build</code>"),
            "{formatted}"
        );
        assert!(formatted.contains("<ul>"), "{formatted}");
    }

    #[test]
    fn ampersands_in_plain_text_stay_plain() {
        let content = MessageContent::from_markdown("T&L");
        assert_eq!(content.formatted_body, None);
    }
}
