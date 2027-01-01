// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Pictures from the chat and the read tool, shared by all provider formats.

use std::{collections::VecDeque, io::Read, sync::Arc};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{config::Format, store::Item};

const MAX_MIB: usize = 5;
pub const MAX_BYTES: usize = MAX_MIB * 1024 * 1024;
pub const TOKENS: usize = 1600;
/// What one request holds. Claude takes no large picture beside more than twenty, and no request
/// above 32 MB; others are close to it.
const MOST: usize = 20;
const MOST_SENT: usize = 22 * 1024 * 1024;
pub const SUMMARY: &str = "[picture]";
pub const FALLBACK: &str = "[A picture is here, but it could not be sent to this model.]";
const OLDER: &str = "[An older picture was here. It is not sent any more: read it again, or ask for it, when you need it.]";
pub const NOTICE: &str = "NUVO: the model did not take the picture. It may be too large, or this model sees none: send a smaller one or choose another model.";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Picture {
    mime: Mime,
    data: Arc<str>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
enum Mime {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl Mime {
    /// What a picture is, by its own first bytes. Its name and the sender may be wrong.
    fn of(bytes: &[u8]) -> Option<Self> {
        match bytes {
            [137, b'P', b'N', b'G', 13, 10, 26, 10, ..] => Some(Self::Png),
            [255, 216, 255, ..] => Some(Self::Jpeg),
            [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some(Self::Gif),
            bytes if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => {
                Some(Self::Webp)
            }
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text { text: String },
    Image { picture: Picture },
}

impl Part {
    pub fn block(&self, format: Format, replacement: Option<&str>) -> Value {
        match self {
            Self::Text { text } => text_block(format, text),
            Self::Image { picture } => picture.block(format, replacement),
        }
    }

    pub fn plain(parts: &[Self], replacement: &str) -> String {
        parts
            .iter()
            .map(|part| part.text_with(replacement))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn text_with<'a>(&'a self, replacement: &'a str) -> &'a str {
        match self {
            Self::Text { text } => text,
            Self::Image { .. } => replacement,
        }
    }

    pub fn acp(&self) -> Value {
        match self {
            Self::Text { text } => json!({"type": "text", "text": text}),
            Self::Image { picture } => picture.acp(),
        }
    }
}

impl Picture {
    pub(crate) fn acp(&self) -> Value {
        json!({"type": "image", "mimeType": self.mime.name(), "data": &*self.data})
    }

    pub fn parse(block: &Value) -> Result<Self, String> {
        let invalid = "The picture data is not valid base64.";
        let data = block["data"]
            .as_str()
            .filter(|data| !data.is_empty())
            .ok_or(invalid)?;
        if data.len() > base64::encoded_len(MAX_BYTES, true).unwrap_or(usize::MAX) {
            return Err(too_large());
        }
        let decoded = STANDARD.decode(data).map_err(|_| invalid)?;
        if decoded.len() > MAX_BYTES {
            return Err(too_large());
        }
        let mime = Mime::of(&decoded).ok_or("Pictures must be PNG, JPEG, GIF or WebP.")?;
        Ok(Self {
            mime,
            data: data.into(),
        })
    }

    /// The very same picture of a chat, not only one that looks like it.
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.data, &other.data)
    }

    pub fn read(
        bytes: &mut Vec<u8>,
        reader: &mut impl Read,
    ) -> Option<Result<(Self, String), String>> {
        let mime = Mime::of(bytes)?;
        Some((|| {
            reader
                .take((MAX_BYTES.saturating_sub(bytes.len()) + 1) as u64)
                .read_to_end(bytes)
                .map_err(|why| why.to_string())?;
            if bytes.len() > MAX_BYTES {
                return Err(too_large());
            }
            let label = dimensions(mime, bytes)
                .filter(|(width, height)| *width > 0 && *height > 0)
                .map_or_else(
                    || "Picture".into(),
                    |(width, height)| format!("Picture, {width} x {height}"),
                );
            Ok((
                Self {
                    mime,
                    data: STANDARD.encode(bytes).into(),
                },
                label,
            ))
        })())
    }

    pub fn block(&self, format: Format, replacement: Option<&str>) -> Value {
        if let Some(text) = replacement {
            return text_block(format, text);
        }
        let mime = self.mime.name();
        let address = || format!("data:{mime};base64,{}", self.data);
        match format {
            Format::Responses => {
                json!({"type": "input_image", "image_url": address(), "detail": "auto"})
            }
            Format::ChatCompletions => {
                json!({"type": "image_url", "image_url": {"url": address()}})
            }
            Format::Messages => json!({
                "type": "image", "source": {"type": "base64", "media_type": mime, "data": &*self.data},
            }),
        }
    }
}

/// Leaves only as many pictures as one request may hold; words stand for the oldest. Several go
/// at once, so that what the provider keeps of the chat stays good for a while.
pub fn fit(items: &mut [Item]) {
    let mut sent = VecDeque::new();
    let (mut bytes, mut answers, mut gone) = (0, 0, 0_usize);
    for item in items.iter() {
        answers += usize::from(matches!(item, Item::Assistant { .. }));
        for picture in item.pictures() {
            bytes += picture.data.len();
            sent.push_back((picture.data.len(), answers));
            if sent.len() <= MOST && bytes <= MOST_SENT {
                continue;
            }
            while let Some(&(length, at)) = sent.front()
                && (sent.len() > MOST
                    || bytes > MOST_SENT
                    || at < answers && (sent.len() > MOST / 2 || bytes > MOST_SENT / 2))
            {
                sent.pop_front();
                bytes -= length;
                gone += 1;
            }
        }
    }
    for item in items {
        item.replace_pictures(|_| {
            let old = gone > 0;
            gone = gone.saturating_sub(1);
            old.then_some(OLDER)
        });
    }
}

pub fn text_block(format: Format, text: &str) -> Value {
    let kind = if format == Format::Responses {
        "input_text"
    } else {
        "text"
    };
    json!({"type": kind, "text": text})
}

fn too_large() -> String {
    format!("A picture can be at most {MAX_MIB} MB.")
}

fn dimensions(mime: Mime, bytes: &[u8]) -> Option<(u32, u32)> {
    let be = |at| Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk()?));
    let le = |at| Some(u16::from_le_bytes(*bytes.get(at..)?.first_chunk()?));
    match mime {
        Mime::Png if bytes.get(12..16)? == b"IHDR" => Some((be(16)?, be(20)?)),
        Mime::Gif => Some((le(6)?.into(), le(8)?.into())),
        Mime::Jpeg => jpeg_dimensions(bytes.get(2..)?),
        Mime::Webp => match bytes.get(12..16)? {
            b"VP8X" => {
                let size = |at| {
                    let &[a, b, c, ..] = bytes.get(at..)? else {
                        return None;
                    };
                    Some(u32::from_le_bytes([a, b, c, 0]) + 1)
                };
                Some((size(24)?, size(27)?))
            }
            b"VP8L" if bytes.get(20) == Some(&0x2f) => {
                let bits = u32::from_le_bytes(*bytes.get(21..)?.first_chunk()?);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            b"VP8 " if bytes.get(23..26)? == [0x9d, 0x01, 0x2a] => {
                Some(((le(26)? & 0x3fff).into(), (le(28)? & 0x3fff).into()))
            }
            _ => None,
        },
        Mime::Png => None,
    }
}

fn jpeg_dimensions(mut bytes: &[u8]) -> Option<(u32, u32)> {
    while let Some(rest) = bytes.strip_prefix(&[0xff]) {
        let (&marker, rest) = rest.split_first()?;
        if marker == 0xff {
            bytes = bytes.get(1..)?;
            continue;
        }
        if matches!(marker, 0xd9 | 0xda) {
            break;
        }
        let length = usize::from(u16::from_be_bytes(*rest.first_chunk()?));
        if length < 2 {
            break;
        }
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            let header = rest.get(..length)?;
            let &[_, _, _, h1, h2, w1, w2, ..] = header else {
                return None;
            };
            return Some((
                u16::from_be_bytes([w1, w2]).into(),
                u16::from_be_bytes([h1, h2]).into(),
            ));
        }
        bytes = rest.get(length..)?;
    }
    None
}

/// The provider refused the request because of a picture: the model sees none, or not this one.
pub fn refused(status: Option<u16>, text: &str) -> bool {
    // Some say it inside an answer that began well, so without a status.
    if !matches!(status, None | Some(400 | 404 | 413 | 415 | 422)) {
        return false;
    }
    let text = text.to_ascii_lowercase();
    text.split(|c: char| !c.is_ascii_alphabetic())
        .any(|word| matches!(word, "image" | "images" | "picture" | "pictures" | "vision"))
        || ["content type", "content_type", "content-type"]
            .iter()
            .any(|words| text.contains(words))
            && ["unsupported", "not supported", "does not support"]
                .iter()
                .any(|words| text.contains(words))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(length: usize) -> Item {
        let data = "A".repeat(length).into();
        let picture = Picture {
            mime: Mime::Png,
            data,
        };
        Item::User {
            text: "look\n[picture]".into(),
            parts: vec![
                Part::Text {
                    text: "look".into(),
                },
                Part::Image { picture },
            ],
        }
    }

    fn answer() -> Item {
        Item::Assistant {
            text: "seen".into(),
            calls: Vec::new(),
            reasoning: None,
        }
    }

    /// Which pictures of a chat are still sent.
    fn sent(items: &[Item]) -> Vec<usize> {
        let mut items = items.to_vec();
        fit(&mut items);
        let users = items
            .iter()
            .filter(|item| matches!(item, Item::User { .. }));
        users
            .enumerate()
            .filter(|(_, item)| item.picture_count() == 1)
            .map(|(at, _)| at)
            .collect()
    }

    #[test]
    fn different_picture_sizes_still_fit_the_request() {
        let mut items = vec![asked(6 << 20)];
        items.extend((0..7).map(|_| asked(4 << 20)));
        assert_eq!(sent(&items), (3..8).collect::<Vec<_>>());
    }

    #[test]
    fn a_bad_request_about_an_image_is_a_picture_refusal() {
        assert!(refused(Some(400), "image is unsupported"));
        assert!(!refused(Some(500), "image is unsupported"));
    }

    #[test]
    fn a_long_chat_sends_only_its_newest_pictures() {
        let chat = |count, length| -> Vec<Item> {
            (0..count).flat_map(|_| [asked(length), answer()]).collect()
        };
        assert_eq!(sent(&chat(20, 1)), (0..20).collect::<Vec<_>>());
        // Half of them go at once, so the next ones change nothing before them.
        assert_eq!(sent(&chat(21, 1)), (11..21).collect::<Vec<_>>());
        assert_eq!(sent(&chat(31, 1)), (11..31).collect::<Vec<_>>());
        assert_eq!(sent(&chat(32, 1)), (22..32).collect::<Vec<_>>());
        // Large ones count by their size: 22 MiB hold three of these.
        assert_eq!(sent(&chat(3, 7 << 20)), [0, 1, 2]);
        assert_eq!(sent(&chat(4, 7 << 20)), [3]);
        // Of one message as many stay as there is room for.
        let together: Vec<_> = (0..25).map(|_| asked(1)).collect();
        assert_eq!(sent(&together), (5..25).collect::<Vec<_>>());

        let mut items = chat(21, 1);
        fit(&mut items);
        assert_eq!(items[0], Item::user(format!("look\n{OLDER}")));
    }
}
