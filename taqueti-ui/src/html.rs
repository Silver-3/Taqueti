//! The Matrix HTML subset of message bodies: a lenient parser and a
//! renderer into Dioxus elements — never `innerHTML`, so sender-provided
//! markup can't script the app.

use dioxus::prelude::*;

use crate::ipc;

/// Hand a link to the shell's opener plugin: it opens in the user's
/// default browser, never inside the app window.
fn open_link(url: String) {
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(message) = ipc::open_url(&url).await {
            tracing::warn!(%message, "link could not be opened");
        }
    });
}

// -- Matrix HTML subset ----------------------------------------------------

/// A parsed node of a message's HTML: text or a supported element.
enum HtmlNode {
    Text(String),
    Element {
        tag: String,
        href: Option<String>,
        children: Vec<HtmlNode>,
    },
}

/// One `<…>` the parser recognized.
enum Tag {
    Close(String),
    Open(String, Option<String>),
    /// `<br>` and friends: no content and no closing tag.
    Void(String),
}

impl Tag {
    /// Parse the tag text right after `<`; the remainder starts after
    /// the closing `>`.
    fn parse(input: &str) -> Option<(Self, &str)> {
        let closing = input.starts_with('/');
        let body = input.strip_prefix('/').unwrap_or(input);
        let end = body.find('>')?;
        let head = body[..end].trim_end();
        let head = head.strip_suffix('/').unwrap_or(head).trim_end();
        let mut parts = head.splitn(2, char::is_whitespace);
        let name = parts.next()?.to_ascii_lowercase();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let tag = if closing {
            Tag::Close(name)
        } else if name == "br" || name == "img" {
            Tag::Void(name)
        } else {
            let href = parts
                .next()
                .and_then(|attrs| attr_value(attrs, "href"))
                .and_then(|url| safe_url(&url));
            Tag::Open(name, href)
        };
        Some((tag, &body[end + 1..]))
    }
}

/// Parse message HTML into renderable nodes. The parser is lenient: an
/// unmatched close is ignored, unclosed elements close at the end, and
/// unknown tags render their children — element's sanitizer drops
/// disallowed tags but keeps their content.
fn parse_html(html: &str) -> Vec<HtmlNode> {
    let mut nodes: Vec<HtmlNode> = Vec::new();
    // Open elements, innermost last: (tag, href, children).
    let mut stack: Vec<(String, Option<String>, Vec<HtmlNode>)> = Vec::new();
    let mut text = String::new();
    let mut rest = html;

    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = match after.find("-->") {
                Some(end) => &after[end + 3..],
                None => "",
            };
            continue;
        }
        if let Some(after) = rest.strip_prefix('<') {
            match Tag::parse(after) {
                Some((Tag::Close(tag), remainder)) => {
                    flush_text(&mut stack, &mut nodes, &mut text);
                    close_up_to(&mut stack, &mut nodes, &tag);
                    rest = remainder;
                }
                Some((Tag::Open(tag, href), remainder)) => {
                    flush_text(&mut stack, &mut nodes, &mut text);
                    stack.push((tag, href, Vec::new()));
                    rest = remainder;
                }
                Some((Tag::Void(tag), remainder)) => {
                    flush_text(&mut stack, &mut nodes, &mut text);
                    // `<img>` and friends need the media pipeline; they
                    // stay out of the timeline for now.
                    if tag == "br" {
                        push_node(
                            &mut stack,
                            &mut nodes,
                            HtmlNode::Element {
                                tag,
                                href: None,
                                children: Vec::new(),
                            },
                        );
                    }
                    rest = remainder;
                }
                // A `<` that opens no known tag is literal text.
                None => {
                    text.push('<');
                    rest = after;
                }
            }
            continue;
        }
        let ch = rest.chars().next().expect("non-empty");
        text.push(ch);
        rest = &rest[ch.len_utf8()..];
    }

    flush_text(&mut stack, &mut nodes, &mut text);
    // Unclosed elements close at the end of the message, like a browser.
    let mut pending: Option<HtmlNode> = None;
    while let Some((tag, href, mut children)) = stack.pop() {
        if let Some(node) = pending.take() {
            children.push(node);
        }
        pending = Some(HtmlNode::Element {
            tag,
            href,
            children,
        });
    }
    if let Some(node) = pending {
        nodes.push(node);
    }
    nodes
}

/// Append a node to the innermost open element, or to the document.
fn push_node(
    stack: &mut [(String, Option<String>, Vec<HtmlNode>)],
    nodes: &mut Vec<HtmlNode>,
    node: HtmlNode,
) {
    match stack.last_mut() {
        Some((_, _, children)) => children.push(node),
        None => nodes.push(node),
    }
}

fn flush_text(
    stack: &mut [(String, Option<String>, Vec<HtmlNode>)],
    nodes: &mut Vec<HtmlNode>,
    text: &mut String,
) {
    if text.is_empty() {
        return;
    }
    let taken = std::mem::take(text);
    let decoded = decode_entities(&taken);
    push_node(stack, nodes, HtmlNode::Text(decoded));
}

/// Close the innermost element matching `tag`, nesting any unclosed
/// elements above it inside, like a browser's lenient parsing.
fn close_up_to(
    stack: &mut Vec<(String, Option<String>, Vec<HtmlNode>)>,
    nodes: &mut Vec<HtmlNode>,
    tag: &str,
) {
    let Some(position) = stack.iter().rposition(|(open, _, _)| open.as_str() == tag) else {
        return; // An unmatched close is ignored.
    };
    let mut nested = Vec::new();
    while stack.len() > position + 1 {
        let (tag, href, children) = stack.pop().expect("length checked");
        nested.push(HtmlNode::Element {
            tag,
            href,
            children,
        });
    }
    let (tag, href, mut children) = stack.pop().expect("position in range");
    children.extend(nested);
    push_node(
        stack,
        nodes,
        HtmlNode::Element {
            tag,
            href,
            children,
        },
    );
}

/// One attribute's value from a tag's attribute text.
fn attr_value(attrs: &str, name: &str) -> Option<String> {
    attrs.split_whitespace().find_map(|token| {
        token
            .split_once('=')
            .filter(|(key, _)| *key == name)
            .map(|(_, value)| value.trim_matches(|c| c == '"' || c == '\'').to_string())
    })
}

/// Link targets the client can open; anything else loses its URL.
fn safe_url(url: &str) -> Option<String> {
    let lowered = url.to_ascii_lowercase();
    if lowered.starts_with("https://")
        || lowered.starts_with("http://")
        || lowered.starts_with("mailto:")
    {
        Some(url.to_string())
    } else {
        None
    }
}

/// Decode the entities the Matrix HTML subset uses; anything else stays
/// literal.
fn decode_entities(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find('&') {
        decoded.push_str(&rest[..position]);
        let after = &rest[position + 1..];
        let Some(end) = after.find(';') else {
            decoded.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..end];
        let character = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ => {
                // Numeric references: `&#65;` and `&#x41;`.
                let code = entity
                    .strip_prefix("#x")
                    .or(entity.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| {
                        entity
                            .strip_prefix('#')
                            .and_then(|digits| digits.parse().ok())
                    });
                code.and_then(char::from_u32)
                    .filter(|c| !c.is_ascii_control())
            }
        };
        match character {
            Some(character) => decoded.push(character),
            // Unknown entity: keep it literal.
            None => {
                decoded.push('&');
                decoded.push_str(entity);
                decoded.push(';');
            }
        }
        rest = &after[end + 1..];
    }
    decoded.push_str(rest);
    decoded
}

/// Render a message's Matrix HTML subset into elements.
pub(crate) fn render_message_html(html: &str) -> Element {
    render_nodes(&parse_html(html))
}

fn render_nodes(nodes: &[HtmlNode]) -> Element {
    rsx! { {nodes.iter().map(render_node)} }
}

fn render_node(node: &HtmlNode) -> Element {
    match node {
        HtmlNode::Text(text) => rsx! { "{text}" },
        HtmlNode::Element {
            tag,
            href,
            children,
        } => match tag.as_str() {
            "strong" | "b" => rsx! { strong {{render_nodes(children)}} },
            "em" | "i" => rsx! { em {{render_nodes(children)}} },
            "u" => rsx! { u {{render_nodes(children)}} },
            "del" | "s" | "strike" => rsx! { del {{render_nodes(children)}} },
            "code" => rsx! { code {{render_nodes(children)}} },
            "pre" => rsx! { pre {{render_nodes(children)}} },
            "blockquote" => rsx! { blockquote {{render_nodes(children)}} },
            "ul" => rsx! { ul {{render_nodes(children)}} },
            "ol" => rsx! { ol {{render_nodes(children)}} },
            "li" => rsx! { li {{render_nodes(children)}} },
            "p" => rsx! { p {{render_nodes(children)}} },
            "h1" => rsx! { h1 {{render_nodes(children)}} },
            "h2" => rsx! { h2 {{render_nodes(children)}} },
            "h3" => rsx! { h3 {{render_nodes(children)}} },
            "h4" => rsx! { h4 {{render_nodes(children)}} },
            "h5" => rsx! { h5 {{render_nodes(children)}} },
            "h6" => rsx! { h6 {{render_nodes(children)}} },
            "br" => rsx! { br {} },
            "a" => {
                let href = href.clone();
                match href {
                    Some(href) => rsx! {
                        a {
                            href: "{href}",
                            onclick: move |event| {
                                event.prevent_default();
                                open_link(href.clone());
                            },
                            {render_nodes(children)},
                        }
                    },
                    // A link with an unsafe scheme renders as plain text.
                    None => rsx! { span {{render_nodes(children)}} },
                }
            }
            // Unknown tags render their content, like element's sanitizer.
            _ => render_nodes(children),
        },
    }
}
