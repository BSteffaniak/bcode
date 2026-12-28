//! The model that new conversations open with, chosen in the switcher.

use super::Notice;
use super::inventory::Entry;

/// Open new conversations with `entry` from now on. If they do so already, ask again from now on.
pub async fn toggle(entry: Entry) -> Notice {
    let title = entry.title().to_owned();
    let saved = tokio::task::spawn_blocking(move || {
        let preference = bcode_config::ExecutionPreference {
            model_id: entry.model.model.model_id,
            route: entry.model.route,
            account_reference: entry.model.account_reference,
        };
        let remembered = bcode_config::load_config()
            .map_err(|error| error.to_string())?
            .execution
            .default_selection
            .as_ref()
            == Some(&preference);
        bcode_config::edit::plan_current_execution_preference((!remembered).then_some(&preference))
            .and_then(bcode_config::edit::PolicyConfigEdit::apply)
            .map(|_| !remembered)
            .map_err(|error| error.to_string())
    })
    .await
    .unwrap_or_else(|error| Err(error.to_string()));
    match saved {
        Ok(true) => Notice {
            text: format!("Bcode opens with {title} from now on"),
            error: false,
        },
        Ok(false) => Notice {
            text: "Bcode asks for a model again when it opens".into(),
            error: false,
        },
        Err(error) => Notice {
            text: format!("Not saved: {}", crate::failure_reason(&error)),
            error: true,
        },
    }
}
