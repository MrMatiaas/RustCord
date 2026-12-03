//! Built-in Rencord plugins. To add one: implement [`crate::Plugin`] in a new
//! module and register it in [`builtin`].

mod clear_urls;
pub mod fake_nitro;
pub mod fake_soundboard;
pub mod gif_provider_switcher;
mod message_logger;
pub mod message_select;

pub use clear_urls::ClearUrls;
pub use fake_nitro::FakeNitro;
pub use fake_soundboard::FakeSoundboard;
pub use gif_provider_switcher::GifProviderSwitcher;
pub use message_logger::MessageLogger;
pub use message_select::MessageSelect;

use crate::Plugin;

pub fn builtin() -> Vec<Box<dyn Plugin>> {
    vec![
        Box::new(MessageLogger),
        Box::new(ClearUrls),
        Box::new(MessageSelect),
        Box::new(FakeNitro),
        Box::new(FakeSoundboard),
        Box::new(GifProviderSwitcher),
    ]
}
