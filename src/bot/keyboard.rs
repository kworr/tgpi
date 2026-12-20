//! Inline keyboards: the paginated `/model` picker with catalog refresh.

use serde::{Deserialize, Serialize};
use tgbot::types::{InlineKeyboardButton, InlineKeyboardMarkup};

use crate::error::TgpiError;
use crate::pi::cli_session::ModelInfo;

/// Models shown on one picker page.
pub const MODEL_PAGE_SIZE: usize = 10;
pub const CALLBACK_VERSION: u8 = 0;
pub const MAX_CALLBACK_DATA_LEN: usize = 64;

/// Callback data is self-describing and versioned.
///
/// Model selection uses the model ID rather than a list index, so an old and a
/// new picker produce the same callback for the same model. Page and refresh
/// callbacks also carry the view generation to reject stale redraws.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelCallback {
    Pick(u8, String),
    Page(u8, u64, usize),
    Search(u8),
    Refresh(u8, u64),
}

impl ModelCallback {
    pub fn pick(model_id: impl Into<String>) -> Self {
        Self::Pick(CALLBACK_VERSION, model_id.into())
    }

    pub fn page(generation: u64, page: usize) -> Self {
        Self::Page(CALLBACK_VERSION, generation, page)
    }

    pub fn search() -> Self {
        Self::Search(CALLBACK_VERSION)
    }

    pub fn refresh(generation: u64) -> Self {
        Self::Refresh(CALLBACK_VERSION, generation)
    }

    pub fn encode(&self) -> Result<String, TgpiError> {
        if self.version() != CALLBACK_VERSION {
            return Err(TgpiError::InvalidMessage("unsupported callback version".into()));
        }
        let encoded = toml::to_string(self)
            .map_err(|e| TgpiError::InvalidMessage(format!("cannot encode callback: {e}")))?;
        if encoded.is_empty() {
            return Err(TgpiError::InvalidMessage("callback data is empty".into()));
        }
        if encoded.len() > MAX_CALLBACK_DATA_LEN {
            return Err(TgpiError::InvalidMessage(format!(
                "callback data is {} bytes, limit is {MAX_CALLBACK_DATA_LEN}",
                encoded.len()
            )));
        }
        Ok(encoded)
    }

    pub fn decode(data: &str) -> Result<Self, TgpiError> {
        if data.is_empty() || data.len() > MAX_CALLBACK_DATA_LEN {
            return Err(TgpiError::InvalidMessage(format!(
                "callback data length must be 1..={MAX_CALLBACK_DATA_LEN} bytes"
            )));
        }
        let callback: Self = toml::from_str(data)
            .map_err(|e| TgpiError::InvalidMessage(format!("invalid callback: {e}")))?;
        if callback.version() != CALLBACK_VERSION {
            return Err(TgpiError::InvalidMessage("unsupported callback version".into()));
        }
        Ok(callback)
    }

    fn version(&self) -> u8 {
        match self {
            Self::Pick(version, ..) => *version,
            Self::Page(version, ..) => *version,
            Self::Search(version) => *version,
            Self::Refresh(version, ..) => *version,
        }
    }
}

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
pub fn model_keyboard(
    models: &[&ModelInfo],
    page: usize,
    total_pages: usize,
    current: &str,
    generation: u64,
) -> Result<InlineKeyboardMarkup, TgpiError> {
    let mut rows = models
        .iter()
        .map(|model| {
            let id = model.to_string();
            let label = if id == current {
                format!("✅ {id} ({})", model.context_window)
            } else {
                format!("{id} ({})", model.context_window)
            };
            let callback = ModelCallback::pick(id).encode()?;
            Ok(vec![InlineKeyboardButton::for_callback_data(label, callback)])
        })
        .collect::<Result<Vec<_>, TgpiError>>()?;

    let back = page.saturating_sub(1);
    let next = (page + 1).min(total_pages - 1);
    rows.push(vec![
        InlineKeyboardButton::for_callback_data(
            "◀️ Back",
            ModelCallback::page(generation, back).encode()?,
        ),
        InlineKeyboardButton::for_callback_data("🔍 Search", ModelCallback::search().encode()?),
        InlineKeyboardButton::for_callback_data(
            "🔄",
            ModelCallback::refresh(generation).encode()?,
        ),
        InlineKeyboardButton::for_callback_data(
            "Next ▶️",
            ModelCallback::page(generation, next).encode()?,
        ),
    ]);

    Ok(InlineKeyboardMarkup::from(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tgbot::types::InlineKeyboardButtonType;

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
    fn callback_roundtrip_and_length_limit() {
        let callbacks = [
            ModelCallback::pick("groq/a"),
            ModelCallback::page(0, 1),
            ModelCallback::search(),
            ModelCallback::refresh(0),
            ModelCallback::pick("openrouter/deepseek/deepseek-v4.1-flash-1017"),
        ];
        for callback in callbacks {
            let encoded = callback.encode().unwrap();
            assert!(encoded.len() <= MAX_CALLBACK_DATA_LEN);
            assert_eq!(ModelCallback::decode(&encoded).unwrap(), callback);
        }
        assert!(ModelCallback::pick("x".repeat(100)).encode().is_err());

        let mut exact = ModelCallback::pick("groq/a").encode().unwrap();
        exact.push_str(&" ".repeat(MAX_CALLBACK_DATA_LEN - exact.len()));
        assert_eq!(exact.len(), MAX_CALLBACK_DATA_LEN);
        assert!(ModelCallback::decode(&exact).is_ok());
        assert!(ModelCallback::decode(&format!("{exact} ")).is_err());
        assert!(ModelCallback::decode("model_0").is_err());
    }

    #[test]
    fn keyboard_has_one_row_per_model_and_a_nav_row() {
        let a = model("groq", "a");
        let b = model("groq", "b");
        let models = [&a, &b];
        let rows: Vec<Vec<InlineKeyboardButton>> =
            model_keyboard(&models, 0, 3, "groq/b", 0).unwrap().into();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0][0].text(), "groq/a (128K)");
        assert_eq!(
            ModelCallback::decode(callback_data(&rows[0][0])).unwrap(),
            ModelCallback::pick("groq/a")
        );
        assert_eq!(rows[1][0].text(), "✅ groq/b (128K)");

        let nav = &rows[2];
        assert_eq!(nav.len(), 4);
        assert_eq!(
            ModelCallback::decode(callback_data(&nav[0])).unwrap(),
            ModelCallback::page(0, 0)
        );
        assert_eq!(
            ModelCallback::decode(callback_data(&nav[1])).unwrap(),
            ModelCallback::search()
        );
        assert_eq!(nav[2].text(), "🔄");
        assert_eq!(
            ModelCallback::decode(callback_data(&nav[2])).unwrap(),
            ModelCallback::refresh(0)
        );
        assert_eq!(
            ModelCallback::decode(callback_data(&nav[3])).unwrap(),
            ModelCallback::page(0, 1)
        );
    }

    #[test]
    fn keyboard_without_models_still_has_the_nav_row() {
        let rows: Vec<Vec<InlineKeyboardButton>> =
            model_keyboard(&[], 0, 1, "default", 0).unwrap().into();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].len(), 4);
    }
}
