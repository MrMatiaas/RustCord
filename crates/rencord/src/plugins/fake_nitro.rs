//! Port of Vencord's FakeNitro: send other servers' (and animated) emoji and stickers
//! without Nitro, as links to their pictures, and show the ones others send that way as
//! the real thing. Go Live also defaults to Nitro quality.
//!
//! Choosing emoji and stickers is UI state, so the client does the sending side (it looks
//! this plugin up by [`ID`] and calls [`outgoing_emoji`] / [`sticker_link`]); the plugin
//! itself turns received fake emoji and stickers back into real ones.

use crate::{Cx, Plugin, PluginMeta, PluginSettings, SettingDef};
use discord::model::{Id, Message, StickerItem};
use regex::Regex;
use std::sync::OnceLock;

pub struct FakeNitro;

pub const ID: &str = "FakeNitro";

const SIZES: &[(&str, &str)] = &[
    ("16", "16 px"),
    ("32", "32 px"),
    ("48", "48 px"),
    ("56", "56 px"),
    ("64", "64 px"),
    ("96", "96 px"),
    ("128", "128 px"),
    ("160", "160 px"),
    ("256", "256 px"),
    ("512", "512 px"),
    ("1024", "1024 px"),
];

/// Discord's sticker formats.
pub const STICKER_PNG: u8 = 1;
pub const STICKER_APNG: u8 = 2;
pub const STICKER_LOTTIE: u8 = 3;
pub const STICKER_GIF: u8 = 4;

impl Plugin for FakeNitro {
    fn meta(&self) -> PluginMeta {
        PluginMeta {
            id: ID,
            name: "FakeNitro",
            description: "Allows you to send fake emojis/stickers, use nitro themes, and stream in nitro quality.",
            authors: &["Vencord", "RustCord"],
            vencord_equivalent: Some("FakeNitro"),
            default_enabled: false,
        }
    }

    fn settings(&self) -> Vec<SettingDef> {
        vec![
            SettingDef::bool("enableEmojiBypass", "Fake emojis", "Allows sending fake emojis (also bypasses missing permission to use custom emojis).", true),
            SettingDef::select("emojiSize", "Emoji size", "Size of the emojis when sending.", "48", SIZES),
            SettingDef::bool("transformEmojis", "Show fake emojis as emojis", "Whether to transform fake emojis into real ones.", true),
            SettingDef::bool("enableStickerBypass", "Fake stickers", "Allows sending fake stickers (also bypasses missing permission to use stickers). Animated (APNG) stickers are turned into a GIF you upload.", true),
            SettingDef::select("stickerSize", "Sticker size", "Size of the stickers when sending.", "160", SIZES),
            SettingDef::bool("transformStickers", "Show fake stickers as stickers", "Whether to transform fake stickers into real ones.", true),
            SettingDef::bool("transformCompoundSentence", "Transform in sentences", "Whether to transform fake stickers and emojis in compound sentences (sentences with more content than just the fake emoji or sticker link).", false),
            SettingDef::bool("enableStreamQualityBypass", "Nitro stream quality", "Allow streaming in nitro quality (Go Live starts at 1080p 60 FPS).", true),
            SettingDef::bool("useHyperLinks", "Use hyperlinks", "Whether to use hyperlinks when sending fake emojis and stickers.", true),
            SettingDef::text("hyperLinkText", "Hyperlink text", "What text the hyperlink should use. {{NAME}} will be replaced with the emoji/sticker name.", "{{NAME}}", false),
        ]
    }

    fn message_create(&mut self, cx: &Cx, msg: &mut Message) {
        transform_incoming(cx.settings, msg);
    }

    fn message_update(&mut self, cx: &Cx, _old: &Message, new: &mut Message) {
        transform_incoming(cx.settings, new);
    }

    fn message_loaded(&mut self, cx: &Cx, msg: &mut Message) {
        transform_incoming(cx.settings, msg);
    }
}

fn size(settings: &PluginSettings, key: &str, fallback: u32) -> u32 {
    settings.text(key).parse().ok().filter(|s| SIZES.iter().any(|(v, _)| v.parse() == Ok(*s))).unwrap_or(fallback)
}

/// Percent-encode a query value (names can hold spaces and any letters).
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Markdown can't hold `[`/`]` in a link's text.
fn link_text(settings: &PluginSettings, name: &str) -> String {
    let template = settings.text("hyperLinkText");
    let template = if template.trim().is_empty() { "{{NAME}}" } else { template.as_str() };
    template.replace("{{NAME}}", name).replace(['[', ']'], "")
}

fn wrap(settings: &PluginSettings, name: &str, url: &str) -> String {
    if settings.bool("useHyperLinks") {
        format!("[{}]({url})", link_text(settings, name))
    } else {
        url.to_string()
    }
}

/// The picture link a fake emoji is sent as.
pub fn emoji_url(settings: &PluginSettings, id: Id, name: &str, animated: bool) -> String {
    let size = size(settings, "emojiSize", 48);
    let ext = if animated { "gif" } else { "webp" };
    format!("https://cdn.discordapp.com/emojis/{id}.{ext}?size={size}&name={}&lossless=true", encode(name))
}

/// A sticker's picture (`passthrough` keeps an APNG animated instead of its first frame).
pub fn sticker_url(settings: &PluginSettings, id: Id, format: u8, passthrough: bool) -> String {
    let size = size(settings, "stickerSize", 160);
    let ext = if format == STICKER_GIF { "gif" } else { "png" };
    let extra = if passthrough { "&passthrough=true" } else { "" };
    format!("https://media.discordapp.net/stickers/{id}.{ext}?size={size}{extra}")
}

/// What to send for a sticker you can't use: its link (PNG and GIF stickers). Lottie
/// stickers are Discord's own and free; APNG ones are converted to a GIF by the client.
pub fn sticker_link(settings: &PluginSettings, id: Id, name: &str, format: u8) -> Option<String> {
    if !settings.bool("enableStickerBypass") || matches!(format, STICKER_LOTTIE | STICKER_APNG) {
        return None;
    }
    let url = format!("{}&name={}&lossless=true", sticker_url(settings, id, format, false), encode(name));
    Some(wrap(settings, name, &url))
}

fn custom_emoji() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<(a?):([A-Za-z0-9_~]{1,32}):(\d{15,21})>").expect("emoji regex"))
}

/// Byte ranges of `code spans` and ```code blocks```, which are sent as written.
fn code_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let run = bytes[i..].iter().take_while(|b| **b == b'`').count();
        let fence = &text[i..i + run];
        match text[i + run..].find(fence) {
            Some(end) => {
                let close = i + run + end + run;
                ranges.push(i..close);
                i = close;
            }
            None => i += run,
        }
    }
    ranges
}

/// A space before/after the link when it would touch other text (Vencord's word boundary).
fn spaced(text: &str, start: usize, end: usize, link: &str) -> String {
    let before = text[..start].chars().next_back().is_some_and(|c| !c.is_whitespace());
    let after = text[end..].chars().next().is_some_and(|c| !c.is_whitespace());
    format!("{}{link}{}", if before { " " } else { "" }, if after { " " } else { "" })
}

/// Replace the custom emoji in an outgoing message that you can't use with their picture
/// links. `fake(id)` gives the emoji's name and whether it's animated when it needs
/// faking (`None` for ones you can use, or unknown ones). Returns whether anything changed.
pub fn outgoing_emoji(settings: &PluginSettings, content: &mut String, fake: impl Fn(Id) -> Option<(String, bool)>) -> bool {
    if !settings.bool("enableEmojiBypass") {
        return false;
    }
    let code = code_ranges(content);
    let mut out = String::with_capacity(content.len());
    let mut last = 0;
    let mut changed = false;
    for m in custom_emoji().captures_iter(content) {
        let whole = m.get(0).expect("match");
        let escaped = content[..whole.start()].ends_with('\\');
        if escaped || code.iter().any(|r| r.contains(&whole.start())) {
            continue;
        }
        let Some(id) = m[3].parse::<u64>().ok().map(Id) else { continue };
        let Some((name, animated)) = fake(id) else { continue };
        let animated = animated || &m[1] == "a";
        let link = wrap(settings, &name, &emoji_url(settings, id, &name, animated));
        out.push_str(&content[last..whole.start()]);
        out.push_str(&spaced(content, whole.start(), whole.end(), &link));
        last = whole.end();
        changed = true;
    }
    if changed {
        out.push_str(&content[last..]);
        *content = out;
    }
    changed
}

fn fake_link() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // A masked link to a picture, or the bare URL. Groups: 1 = masked URL, 2 = bare URL.
    RE.get_or_init(|| {
        Regex::new(r"\[[^\]\n]*\]\(<?(https?://[^\s)>]+)>?\)|(https?://[^\s<>]+)").expect("link regex")
    })
}

fn emoji_in_url() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^https?://(?:cdn|media)\.discordapp\.(?:com|net)/emojis/(\d+)\.(png|webp|gif)").expect("emoji url regex"))
}

fn sticker_in_url() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^https?://(?:cdn|media)\.discordapp\.(?:com|net)/stickers/(\d+)\.(png|gif|webp)").expect("sticker url regex"))
}

fn query(url: &str, key: &str) -> Option<String> {
    url::Url::parse(url).ok()?.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
}

/// Turn received fake emoji links into `<:name:id>` (drawn as emoji) and fake sticker
/// links into stickers, dropping the picture embeds Discord made for them.
pub fn transform_incoming(settings: &PluginSettings, msg: &mut Message) {
    let (emojis, stickers) = (settings.bool("transformEmojis"), settings.bool("transformStickers"));
    if (!emojis && !stickers) || !msg.content.contains("discordapp.") {
        return;
    }
    let compound = settings.bool("transformCompoundSentence");
    let content = msg.content.clone();
    // Without "compound sentences", only messages made of nothing but fake links change.
    if !compound {
        let rest = fake_link().replace_all(&content, |c: &regex::Captures| {
            let url = c.get(1).or(c.get(2)).map_or("", |m| m.as_str());
            if (emojis && emoji_in_url().is_match(url)) || (stickers && sticker_in_url().is_match(url)) {
                String::new()
            } else {
                c[0].to_string()
            }
        });
        if !rest.trim().is_empty() {
            return;
        }
    }
    let code = code_ranges(&content);
    let mut out = String::with_capacity(content.len());
    let mut last = 0;
    let mut gone: Vec<String> = Vec::new();
    for c in fake_link().captures_iter(&content) {
        let whole = c.get(0).expect("match");
        if code.iter().any(|r| r.contains(&whole.start())) {
            continue;
        }
        let url = c.get(1).or(c.get(2)).map_or("", |m| m.as_str());
        let replacement = if let Some(e) = emojis.then(|| emoji_in_url().captures(url)).flatten() {
            let name = query(url, "name").filter(|n| custom_emoji().is_match(&format!("<:{n}:{}>", &e[1]))).unwrap_or_else(|| "FakeNitroEmoji".into());
            let animated = &e[2] == "gif" || query(url, "animated").as_deref() == Some("true");
            format!("<{}:{name}:{}>", if animated { "a" } else { "" }, &e[1])
        } else if let Some(s) = stickers.then(|| sticker_in_url().captures(url)).flatten() {
            let Ok(id) = s[1].parse::<u64>() else { continue };
            if !msg.sticker_items.iter().any(|i| i.id.0 == id) {
                msg.sticker_items.push(StickerItem {
                    id: Id(id),
                    name: query(url, "name").unwrap_or_else(|| "FakeNitroSticker".into()),
                    format_type: if &s[2] == "gif" { STICKER_GIF } else { STICKER_PNG },
                });
            }
            String::new()
        } else {
            continue;
        };
        gone.push(url.to_string());
        out.push_str(&content[last..whole.start()]);
        out.push_str(&replacement);
        last = whole.end();
    }
    if gone.is_empty() {
        return;
    }
    out.push_str(&content[last..]);
    msg.content = out.trim().to_string();
    let base = |u: &str| u.split(['?', '#']).next().unwrap_or(u).to_string();
    let bases: Vec<String> = gone.iter().map(|u| base(u)).collect();
    msg.embeds.retain(|e| {
        let urls = [e.url.as_deref(), e.image.as_ref().map(|m| m.url.as_str()), e.thumbnail.as_ref().map(|m| m.url.as_str())];
        !urls.into_iter().flatten().any(|u| bases.contains(&base(u)))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SettingValue;

    fn settings() -> PluginSettings {
        PluginSettings::new(FakeNitro.settings(), Default::default())
    }

    #[test]
    fn locked_emoji_become_links_and_the_rest_stay() {
        let s = settings();
        let mut text = "hi<:pog:111111111111111111> and <a:dance:222222222222222222>, ok <:mine:333333333333333333> `<:pog:111111111111111111>`".to_string();
        let changed = outgoing_emoji(&s, &mut text, |id| match id.0 {
            111111111111111111 => Some(("pog".into(), false)),
            222222222222222222 => Some(("dance".into(), true)),
            _ => None,
        });
        assert!(changed);
        assert_eq!(
            text,
            "hi [pog](https://cdn.discordapp.com/emojis/111111111111111111.webp?size=48&name=pog&lossless=true) and [dance](https://cdn.discordapp.com/emojis/222222222222222222.gif?size=48&name=dance&lossless=true) , ok <:mine:333333333333333333> `<:pog:111111111111111111>`"
        );
    }

    #[test]
    fn plain_urls_without_hyperlinks() {
        let mut s = settings();
        s.set("useHyperLinks", SettingValue::Bool(false));
        s.set("emojiSize", SettingValue::Text("96".into()));
        let mut text = "<:pog:111111111111111111>".to_string();
        outgoing_emoji(&s, &mut text, |_| Some(("pog".into(), false)));
        assert_eq!(text, "https://cdn.discordapp.com/emojis/111111111111111111.webp?size=96&name=pog&lossless=true");
    }

    #[test]
    fn received_fake_emoji_and_stickers_turn_real() {
        let s = settings();
        let mut msg = Message {
            content: "[pog](https://cdn.discordapp.com/emojis/111111111111111111.webp?size=48&name=pog&lossless=true) https://media.discordapp.net/stickers/444444444444444444.png?size=160&name=Hello%20there&lossless=true".into(),
            ..Default::default()
        };
        transform_incoming(&s, &mut msg);
        assert_eq!(msg.content, "<:pog:111111111111111111>");
        assert_eq!(msg.sticker_items.len(), 1);
        assert_eq!(msg.sticker_items[0].name, "Hello there");
        // A sentence around them is left alone unless "compound sentences" is on.
        let mut msg = Message {
            content: "look [pog](https://cdn.discordapp.com/emojis/111111111111111111.gif?size=48&name=pog)".into(),
            ..Default::default()
        };
        transform_incoming(&s, &mut msg);
        assert!(msg.content.starts_with("look [pog]"));
        let mut s = s;
        s.set("transformCompoundSentence", SettingValue::Bool(true));
        transform_incoming(&s, &mut msg);
        assert_eq!(msg.content, "look <a:pog:111111111111111111>");
    }

    #[test]
    fn sticker_links_follow_the_format() {
        let s = settings();
        assert_eq!(
            sticker_link(&s, Id(5), "Cat Wave", STICKER_PNG).unwrap(),
            "[Cat Wave](https://media.discordapp.net/stickers/5.png?size=160&name=Cat%20Wave&lossless=true)"
        );
        assert!(sticker_link(&s, Id(5), "x", STICKER_APNG).is_none());
        assert!(sticker_link(&s, Id(5), "x", STICKER_LOTTIE).is_none());
    }
}
