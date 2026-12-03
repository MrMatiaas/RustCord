//! Port of Vencord's GifProviderSwitcher: search Tenor or Giphy for GIFs instead of
//! Klipy, Discord's provider.
//!
//! Klipy is asked through Discord's own GIF endpoints; Tenor and Giphy are asked directly
//! (with the public keys Vencord uses), so they keep working whatever Discord's endpoints
//! offer. What gets sent is the GIF's page link, which Discord embeds as a GIF either way.
//! The client does the fetching (it looks this plugin up by [`ID`] and asks [`provider`]).

use crate::{Plugin, PluginMeta, PluginSettings, SettingDef};
use discord::model::Gif;
use serde_json::{json, Value};

pub struct GifProviderSwitcher;

pub const ID: &str = "GifProviderSwitcher";

const PROVIDERS: &[(&str, &str)] = &[("tenor", "Tenor"), ("giphy", "Giphy"), ("klipy", "Klipy")];

/// Tenor's v1 key from the GBoard app on iOS (as in Vencord).
const TENOR_KEY: &str = "3Z0688EVWYKH";
/// Giphy's key from the giphy.com website (as in Vencord).
const GIPHY_KEY: &str = "Gc7131jiJuvI7IdN0HZ1D7nh0ow5BU6g";
/// Results per search or trending list.
const LIMIT: u32 = 50;

impl Plugin for GifProviderSwitcher {
    fn meta(&self) -> PluginMeta {
        PluginMeta {
            id: ID,
            name: "GifProviderSwitcher",
            description: "Allows you to use Tenor or Giphy GIF search instead of Klipy.",
            authors: &["Vencord", "RustCord"],
            vencord_equivalent: Some("GifProviderSwitcher"),
            default_enabled: false,
        }
    }

    fn settings(&self) -> Vec<SettingDef> {
        vec![SettingDef::select(
            "provider",
            "Provider",
            "The provider to use. You can also change this directly in the GIF picker.",
            "tenor",
            PROVIDERS,
        )]
    }
}

/// Where GIF search goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GifProvider {
    /// Through Discord's endpoints, as RustCord does without the plugin.
    #[default]
    Discord,
    /// Through Discord's endpoints, asking for Klipy.
    Klipy,
    /// api.tenor.com, directly.
    Tenor,
    /// api.giphy.com, directly.
    Giphy,
}

/// The provider the plugin's settings choose.
pub fn provider(settings: &PluginSettings) -> GifProvider {
    match settings.text("provider").as_str() {
        "giphy" => GifProvider::Giphy,
        "klipy" => GifProvider::Klipy,
        _ => GifProvider::Tenor,
    }
}

/// The picker's settings value for a provider (for the switcher in the picker).
pub fn setting_value(provider: GifProvider) -> &'static str {
    match provider {
        GifProvider::Giphy => "giphy",
        GifProvider::Klipy => "klipy",
        GifProvider::Tenor | GifProvider::Discord => "tenor",
    }
}

pub const CHOICES: &[(GifProvider, &str)] = &[(GifProvider::Tenor, "Tenor"), (GifProvider::Giphy, "Giphy"), (GifProvider::Klipy, "Klipy")];

impl GifProvider {
    /// The name in "Search …".
    pub fn label(self) -> &'static str {
        match self {
            Self::Discord | Self::Tenor => "Tenor",
            Self::Klipy => "Klipy",
            Self::Giphy => "Giphy",
        }
    }

    /// Discord's `provider=` parameter, for the providers asked through Discord.
    pub fn discord_param(self) -> Option<&'static str> {
        match self {
            Self::Discord => Some("tenor"),
            Self::Klipy => Some("klipy"),
            Self::Tenor | Self::Giphy => None,
        }
    }

    /// Search (or trending, without a query) on a provider asked directly.
    pub fn url(self, query: Option<&str>) -> Option<String> {
        let q = query.map(encode);
        match (self, q) {
            (Self::Tenor, Some(q)) => Some(format!("https://api.tenor.com/v1/search?key={TENOR_KEY}&locale=en_us&q={q}&limit={LIMIT}")),
            (Self::Tenor, None) => Some(format!("https://api.tenor.com/v1/trending?key={TENOR_KEY}&locale=en_us&limit={LIMIT}")),
            (Self::Giphy, Some(q)) => Some(format!("https://api.giphy.com/v1/gifs/search?api_key={GIPHY_KEY}&lang=en&q={q}&limit={LIMIT}")),
            (Self::Giphy, None) => Some(format!("https://api.giphy.com/v1/gifs/trending?api_key={GIPHY_KEY}&lang=en&limit={LIMIT}")),
            _ => None,
        }
    }

    /// The picker's category tiles on a provider asked directly.
    pub fn categories_url(self) -> Option<String> {
        match self {
            Self::Tenor => Some(format!("https://api.tenor.com/v1/categories?key={TENOR_KEY}&locale=en_us&type=featured")),
            Self::Giphy => Some(format!("https://api.giphy.com/v1/gifs/categories?api_key={GIPHY_KEY}&lang=en")),
            _ => None,
        }
    }

    /// A direct provider's search/trending answer as Discord-style GIFs (MP4 clips).
    pub fn parse_gifs(self, v: &Value) -> Vec<Gif> {
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let n = |v: &Value| v.as_f64().or_else(|| v.as_str()?.parse().ok()).unwrap_or(0.0) as f32;
        match self {
            Self::Tenor => v["results"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    let media = r["media"].get(0)?;
                    let clip = ["mp4", "tinymp4"].iter().map(|k| &media[*k]).find(|m| m["url"].is_string())?;
                    Some(Gif {
                        url: s(&r["itemurl"]),
                        src: s(&clip["url"]),
                        gif_src: media["gif"]["url"].as_str().map(String::from),
                        preview: clip["preview"].as_str().or(media["gif"]["preview"].as_str()).map(String::from),
                        width: n(&clip["dims"][0]),
                        height: n(&clip["dims"][1]),
                    })
                })
                .filter(|g| !g.url.is_empty() && !g.src.is_empty())
                .collect(),
            Self::Giphy => v["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    let images = &r["images"];
                    let clip = &images["fixed_height"];
                    Some(Gif {
                        url: s(&r["url"]),
                        src: clip["mp4"].as_str()?.to_string(),
                        gif_src: images["original"]["url"].as_str().map(String::from),
                        preview: images["fixed_height_still"]["url"].as_str().map(String::from),
                        width: n(&clip["width"]),
                        height: n(&clip["height"]),
                    })
                })
                .filter(|g| !g.url.is_empty() && !g.src.is_empty())
                .collect(),
            Self::Discord | Self::Klipy => Vec::new(),
        }
    }

    /// A direct provider's categories in Discord's shape: `{"categories": [{name, src}]}`.
    pub fn parse_categories(self, v: &Value) -> Value {
        let list: Vec<Value> = match self {
            Self::Tenor => v["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| Some(json!({ "name": t["searchterm"].as_str()?, "src": t["image"].as_str()? })))
                .collect(),
            Self::Giphy => v["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| Some(json!({ "name": c["name"].as_str()?, "src": c["gif"]["images"]["fixed_height"]["url"].as_str()? })))
                .collect(),
            Self::Discord | Self::Klipy => Vec::new(),
        };
        json!({ "categories": list })
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenor_and_giphy_answers_become_gifs() {
        let tenor = json!({ "results": [{
            "id": "1", "itemurl": "https://tenor.com/view/cat-1",
            "media": [{ "gif": { "url": "https://media.tenor.com/a.gif", "preview": "https://media.tenor.com/a.png" },
                        "mp4": { "url": "https://media.tenor.com/a.mp4", "preview": "https://media.tenor.com/b.png", "dims": [498, 280] } }]
        }]});
        let gifs = GifProvider::Tenor.parse_gifs(&tenor);
        assert_eq!(gifs.len(), 1);
        assert_eq!(gifs[0].url, "https://tenor.com/view/cat-1");
        assert_eq!(gifs[0].src, "https://media.tenor.com/a.mp4");
        assert_eq!((gifs[0].width, gifs[0].height), (498.0, 280.0));
        let giphy = json!({ "data": [{
            "url": "https://giphy.com/gifs/cat-2",
            "images": { "original": { "url": "https://media.giphy.com/o.gif" },
                        "fixed_height": { "mp4": "https://media.giphy.com/f.mp4", "width": "356", "height": "200" },
                        "fixed_height_still": { "url": "https://media.giphy.com/s.gif" } }
        }]});
        let gifs = GifProvider::Giphy.parse_gifs(&giphy);
        assert_eq!(gifs[0].src, "https://media.giphy.com/f.mp4");
        assert_eq!((gifs[0].width, gifs[0].height), (356.0, 200.0));
        assert_eq!(GifProvider::Giphy.parse_categories(&json!({ "data": [{ "name": "cats", "gif": { "images": { "fixed_height": { "url": "u" } } } }] }))["categories"][0]["name"], "cats");
    }

    #[test]
    fn queries_are_encoded() {
        assert!(GifProvider::Tenor.url(Some("good morning&x")).unwrap().contains("q=good%20morning%26x"));
        assert!(GifProvider::Klipy.url(Some("x")).is_none());
        assert_eq!(GifProvider::Klipy.discord_param(), Some("klipy"));
    }
}
