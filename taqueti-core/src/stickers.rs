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
}
