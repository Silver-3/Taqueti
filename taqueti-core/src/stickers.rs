//! The bundled sticker set: the art the picker shows and the upload
//! sends. Element delegates its sticker picker to a widget; Taqueti
//! bundles its own art so the picker works without one.

/// One bundled sticker: its identity, the alt text the event carries,
/// and the art bytes the upload sends.
pub struct Sticker {
    /// The stable identifier the picker and the mxc cache key on.
    pub id: &'static str,
    /// The alt text and search name.
    pub name: &'static str,
    /// The filename the upload carries.
    pub filename: &'static str,
    /// The art bytes.
    pub data: &'static [u8],
}

/// The bundled set, in picker order.
pub fn bundled() -> &'static [Sticker] {
    &[
        Sticker {
            id: "heart",
            name: "Heart",
            filename: "heart.svg",
            data: include_bytes!("../stickers/heart.svg"),
        },
        Sticker {
            id: "star",
            name: "Star",
            filename: "star.svg",
            data: include_bytes!("../stickers/star.svg"),
        },
        Sticker {
            id: "smile",
            name: "Smile",
            filename: "smile.svg",
            data: include_bytes!("../stickers/smile.svg"),
        },
        Sticker {
            id: "check",
            name: "Check",
            filename: "check.svg",
            data: include_bytes!("../stickers/check.svg"),
        },
        Sticker {
            id: "wave",
            name: "Wave",
            filename: "wave.svg",
            data: include_bytes!("../stickers/wave.svg"),
        },
        Sticker {
            id: "thumbsup",
            name: "Thumbs up",
            filename: "thumbsup.svg",
            data: include_bytes!("../stickers/thumbsup.svg"),
        },
        Sticker {
            id: "fire",
            name: "Fire",
            filename: "fire.svg",
            data: include_bytes!("../stickers/fire.svg"),
        },
        Sticker {
            id: "rocket",
            name: "Rocket",
            filename: "rocket.svg",
            data: include_bytes!("../stickers/rocket.svg"),
        },
        Sticker {
            id: "coffee",
            name: "Coffee",
            filename: "coffee.svg",
            data: include_bytes!("../stickers/coffee.svg"),
        },
        Sticker {
            id: "tada",
            name: "Tada",
            filename: "tada.svg",
            data: include_bytes!("../stickers/tada.svg"),
        },
    ]
}

/// Look a bundled sticker up by its ID.
pub fn find(id: &str) -> Option<&'static Sticker> {
    bundled().iter().find(|sticker| sticker.id == id)
}

/// The art's intrinsic size, for the event's `info.w`/`info.h`: clients
/// size a sticker from them without fetching the file — element uses
/// them in the hover tooltip, and its encrypted-media gate trusts them
/// over a probe. Read from the `<svg>` tag's `width`/`height`
/// attributes, falling back to its `viewBox` box.
pub fn dimensions(data: &[u8]) -> Option<(u64, u64)> {
    let text = std::str::from_utf8(data).ok()?;
    let start = text.find("<svg")?;
    let end = start + text[start..].find('>')?;
    let tag = &text[start..=end];
    if let (Some(width), Some(height)) = (tag_attribute(tag, "width"), tag_attribute(tag, "height"))
    {
        return Some((width as u64, height as u64));
    }
    let view_box = tag_value(tag, "viewBox")?;
    let mut numbers = view_box.split_whitespace();
    let width: f64 = numbers.nth(2)?.parse().ok()?;
    let height: f64 = numbers.next()?.parse().ok()?;
    Some((width as u64, height as u64))
}

/// A numeric attribute's value from an SVG tag.
fn tag_attribute(tag: &str, name: &str) -> Option<f64> {
    tag_value(tag, name)?.trim().parse().ok()
}

/// A quoted attribute's value from an SVG tag, ignoring longer names
/// that end in it (`stroke-width` when asking for `width`).
fn tag_value<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let mut from = 0;
    while let Some(relative) = tag[from..].find(name) {
        let start = from + relative;
        let boundary = start == 0 || bytes[start - 1].is_ascii_whitespace();
        let rest = &tag[start + name.len()..];
        let value = rest
            .strip_prefix("=\"")
            .map(|value| value.split('"').next().unwrap_or(value))
            .or_else(|| {
                rest.strip_prefix("='")
                    .map(|value| value.split('\'').next().unwrap_or(value))
            });
        if boundary && let Some(value) = value {
            return Some(value);
        }
        from = start + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sticker_has_art_and_a_unique_id() {
        let stickers = bundled();
        assert!(!stickers.is_empty());
        for (index, sticker) in stickers.iter().enumerate() {
            assert!(!sticker.data.is_empty(), "{} has no art", sticker.id);
            assert!(
                sticker.data.starts_with(b"<?xml") || sticker.data.starts_with(b"<svg"),
                "{} is not SVG",
                sticker.id
            );
            assert!(stickers[..index].iter().all(|other| other.id != sticker.id));
        }
    }

    #[test]
    fn find_looks_up_by_id() {
        assert!(find("heart").is_some());
        assert!(find("nope").is_none());
    }

    #[test]
    fn dimensions_come_from_the_svg_tag() {
        assert_eq!(
            dimensions(b"<svg viewBox=\"0 0 64 32\" width=\"64\" height=\"32\">"),
            Some((64, 32))
        );
        // viewBox-only art falls back to its box.
        assert_eq!(dimensions(b"<svg viewBox=\"0 0 96 96\">"), Some((96, 96)));
        // A longer attribute name ending in the queried one is ignored.
        assert_eq!(
            dimensions(b"<svg stroke-width=\"9\" width=\"10\" height=\"20\">"),
            Some((10, 20))
        );
        assert_eq!(dimensions(b"not svg"), None);
    }

    #[test]
    fn every_bundled_sticker_has_dimensions() {
        for sticker in bundled() {
            let (width, height) = dimensions(sticker.data).expect("bundled art declares its size");
            assert!(width > 0 && height > 0, "{} has no size", sticker.id);
        }
    }
}
