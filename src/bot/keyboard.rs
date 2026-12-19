//! Inline keyboards: the paginated `/model` picker with catalog refresh.

use tgbot::types::{InlineKeyboardButton, InlineKeyboardMarkup};

use crate::pi::cli_session::ModelInfo;

/// Models shown on one picker page.
pub const MODEL_PAGE_SIZE: usize = 10;

/// Callback data prefix for picking a model: `model_<index>`.
pub const CB_PICK: &str = "model_";
/// Callback data prefix for another page: `model_p<page>`.
pub const CB_PAGE: &str = "model_p";
/// Callback data that opens the filter prompt.
pub const CB_SEARCH: &str = "model_search";
/// Callback data that forces a model catalog refresh.
pub const CB_REFRESH: &str = "model_refresh";

/// Resolve one page of `total` models.
///
/// Returns `(page, start, end, total_pages)`; `page` is clamped to the last
/// page, and an empty list still has one page.
pub fn page_slice(total: usize, page: usize) -> (usize, usize, usize, usize) {
    let total_pages = total.div_ceil(MODEL_PAGE_SIZE).max(1);
    let page = page.min(total_pages - 1);
    let start = page * MODEL_PAGE_SIZE;
    let end = (start + MODEL_PAGE_SIZE).min(total);
    (page, start, end, total_pages)
}

/// Whether `model` matches a `/model` filter string.
///
/// The filter is a case-insensitive substring of `provider/model`; an empty
/// filter matches everything.
pub fn matches_filter(model: &ModelInfo, filter: &str) -> bool {
    let filter = filter.trim().to_lowercase();
    if filter.is_empty() {
        return true;
    }
    format!("{}/{}", model.provider, model.model)
        .to_lowercase()
        .contains(&filter)
}

/// Build the picker keyboard for the models on one page.
///
/// `start` is the index of the first model in the filtered list, so every
/// button carries its absolute index. The last row is always Back, Search,
/// Refresh, Next — on the first and last page the arrow repeats the current page.
pub fn model_keyboard(
    models: &[&ModelInfo],
    page: usize,
    start: usize,
    total_pages: usize,
    current: &str,
) -> InlineKeyboardMarkup {
    let mut rows: Vec<Vec<InlineKeyboardButton>> = models
        .iter()
        .enumerate()
        .map(|(i, model)| {
            let id = format!("{}/{}", model.provider, model.model);
            let label = if id == current {
                format!("✅ {id} ({})", model.context_window)
            } else {
                format!("{id} ({})", model.context_window)
            };
            vec![InlineKeyboardButton::for_callback_data(
                label,
                format!("{CB_PICK}{}", start + i),
            )]
        })
        .collect();

    let back = page.saturating_sub(1);
    let next = (page + 1).min(total_pages - 1);
    rows.push(vec![
        InlineKeyboardButton::for_callback_data("◀️ Back", format!("{CB_PAGE}{back}")),
        InlineKeyboardButton::for_callback_data("🔍 Search", CB_SEARCH),
        InlineKeyboardButton::for_callback_data("🔄", CB_REFRESH),
        InlineKeyboardButton::for_callback_data("Next ▶️", format!("{CB_PAGE}{next}")),
    ]);

    InlineKeyboardMarkup::from(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tgbot::types::{InlineKeyboardButton, InlineKeyboardButtonType};

    fn model(provider: &str, name: &str) -> ModelInfo {
        ModelInfo {
            provider: provider.to_string(),
            model: name.to_string(),
            context_window: "128K".to_string(),
            max_output: "8K".to_string(),
            supports_thinking: false,
            supports_images: false,
        }
    }

    #[test]
    fn page_slice_covers_the_list() {
        assert_eq!(page_slice(0, 0), (0, 0, 0, 1));
        assert_eq!(page_slice(47, 0), (0, 0, 10, 5));
        assert_eq!(page_slice(47, 4), (4, 40, 47, 5));
        assert_eq!(page_slice(10, 3), (0, 0, 10, 1));
        assert_eq!(page_slice(47, 9), (4, 40, 47, 5));
    }

    #[test]
    fn filter_matches_any_part_of_the_id() {
        let m = model("mistral", "devstral-latest");
        assert!(matches_filter(&m, ""));
        assert!(matches_filter(&m, "  "));
        assert!(matches_filter(&m, "DEVS"));
        assert!(matches_filter(&m, "mistral/"));
        assert!(matches_filter(&m, "mistral/devstral"));
        assert!(!matches_filter(&m, "groq"));
    }

    fn callback_data(button: &InlineKeyboardButton) -> &str {
        match button.button_type() {
            InlineKeyboardButtonType::CallbackData(data) => data,
            other => panic!("unexpected button type: {other:?}"),
        }
    }

    #[test]
    fn keyboard_has_one_row_per_model_and_a_nav_row() {
        let a = model("groq", "a");
        let b = model("groq", "b");
        let models = [&a, &b];
        let rows: Vec<Vec<InlineKeyboardButton>> =
            model_keyboard(&models, 0, 10, 3, "groq/b").into();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0][0].text(), "groq/a (128K)");
        assert_eq!(callback_data(&rows[0][0]), "model_10");
        assert_eq!(rows[1][0].text(), "✅ groq/b (128K)");

        let nav = &rows[2];
        assert_eq!(nav.len(), 4);
        assert_eq!(callback_data(&nav[0]), "model_p0");
        assert_eq!(callback_data(&nav[1]), "model_search");
        assert_eq!(nav[2].text(), "🔄");
        assert_eq!(callback_data(&nav[2]), "model_refresh");
        assert_eq!(callback_data(&nav[3]), "model_p1");
    }

    #[test]
    fn keyboard_without_models_still_has_the_nav_row() {
        let rows: Vec<Vec<InlineKeyboardButton>> = model_keyboard(&[], 0, 0, 1, "default").into();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].len(), 4);
    }
}
