//! FakeSoundboard: play any server's soundboard sounds in a call without Nitro.
//!
//! Discord only lets Nitro members send sounds from other servers. With this plugin,
//! RustCord downloads the sound and plays it through your microphone instead, so everyone
//! in the call hears it (it shows as you speaking, not as a soundboard sound). Sounds from
//! the call's own server, and everything for Nitro members, still go through Discord.
//! The client does the work (it looks this plugin up by [`ID`]).

use crate::{Plugin, PluginMeta, SettingDef};

pub struct FakeSoundboard;

pub const ID: &str = "FakeSoundboard";

impl Plugin for FakeSoundboard {
    fn meta(&self) -> PluginMeta {
        PluginMeta {
            id: ID,
            name: "FakeSoundboard",
            description: "Use sounds from any server without Nitro: they're played through your microphone.",
            authors: &["RustCord"],
            vencord_equivalent: None,
            default_enabled: false,
        }
    }

    fn settings(&self) -> Vec<SettingDef> {
        vec![SettingDef::bool(
            "allSounds",
            "Use it for every sound",
            "Play even the call server's own sounds through the microphone (no soundboard notice for others).",
            false,
        )]
    }
}
