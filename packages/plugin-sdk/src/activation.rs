//! Activation contributions for plugins on the shared author API.
//!
//! A plugin that offers commands or authentication providers extends the
//! `bcode.activation.activation-contributions/v1` extension point:
//!
//! ```ignore
//! impl Plugin for MyPlugin {
//!     fn declare(d: &mut Declarations<Self>) {
//!         d.extend::<activation::point::Point>();
//!     }
//! }
//!
//! impl activation::point::Behavior for MyPlugin {
//!     async fn contributions(&self, _cx: &Call) -> author::Result<ActivationContributions> {
//!         activation::contributions(&[my_command()], &[])
//!     }
//! }
//! ```
//!
//! The host reads the contributions once, after the plugin activates, and validates each
//! against its owning registry when it publishes them.

pub use bcode_plugin_models::activation::{ActivationContributions, point};

/// The contributions record carrying `commands` and `auth_providers` in their owning
/// contracts' representation.
///
/// # Errors
/// Returns an error when a contribution cannot be encoded.
pub fn contributions(
    commands: &[bcode_command::CommandContribution],
    auth_providers: &[bcode_provider_auth_models::AuthProviderContribution],
) -> bmux_plugin_sdk::author::Result<ActivationContributions> {
    let encode = |value: serde_json::Result<serde_json::Value>| {
        value.map_err(|error| bmux_plugin_sdk::author::Error::failed(error.to_string()))
    };
    Ok(ActivationContributions {
        commands: commands
            .iter()
            .map(|command| encode(serde_json::to_value(command)))
            .collect::<bmux_plugin_sdk::author::Result<_>>()?,
        auth_providers: auth_providers
            .iter()
            .map(|provider| encode(serde_json::to_value(provider)))
            .collect::<bmux_plugin_sdk::author::Result<_>>()?,
    })
}
