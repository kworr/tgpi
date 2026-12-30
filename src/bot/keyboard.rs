//! Inline keyboards: the paginated `/model` picker with catalog refresh.

use tgbot::types::{InlineKeyboardButton, InlineKeyboardMarkup};

use crate::error::{Result, fail};
use crate::pi::cli_session::ModelInfo;

/// Models shown on one picker page.
pub const MODEL_PAGE_SIZE: usize = 10;
pub const CALLBACK_VERSION: u8 = 0;
pub const MAX_CALLBACK_DATA_LEN: usize = 64;

/// Callback data is self-describing and versioned.
///
/// Model selection encodes the index in the picker's in-memory model list, so
/// callback size does not depend on model ID length. Page and refresh callbacks
/// carry the view generation to reject stale redraws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelCallback {
    Pick(u8, usize),
    Page(u8, u64, usize),
    Search(u8),
    Refresh(u8, u64),
    Default(u8, bool),
}

impl ModelCallback {
    pub fn pick(index: usize) -> Self {
        Self::Pick(CALLBACK_VERSION, index)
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

    pub fn default_choice(yes: bool) -> Self {
        Self::Default(CALLBACK_VERSION, yes)
    }

    pub fn encode(&self) -> Result<String> {
        if self.version() != CALLBACK_VERSION {
            return Err(fail("unsupported callback version"));
        }
        let encoded = match self {
            Self::Pick(version, index) => format!("p{version}:{index}"),
            Self::Page(version, generation, page) => format!("g{version}:{generation}:{page}"),
            Self::Search(version) => format!("s{version}"),
            Self::Refresh(version, generation) => format!("r{version}:{generation}"),
            Self::Default(version, yes) => {
                format!("d{version}:{}", if *yes { 'y' } else { 'n' })
            }
        };
        if encoded.len() > MAX_CALLBACK_DATA_LEN {
            return Err(fail(format!(
                "callback data is {} bytes, limit is {MAX_CALLBACK_DATA_LEN}",
                encoded.len()
            )));
        }
        Ok(encoded)
    }

    pub fn decode(data: &str) -> Result<Self> {
        if data.is_empty() || data.len() > MAX_CALLBACK_DATA_LEN {
            return Err(fail(format!(
                "callback data length must be 1..={MAX_CALLBACK_DATA_LEN} bytes"
            )));
        }
        let callback = if let Some(rest) = data.strip_prefix('p') {
            let (version, index) = rest.split_once(':').ok_or_else(|| fail("invalid callback"))?;
            Self::Pick(
                parse_version(version)?,
                index.parse::<usize>().map_err(|_| fail("invalid callback"))?,
            )
        } else if let Some(rest) = data.strip_prefix('g') {
            let mut parts = rest.splitn(3, ':');
            let version = parse_version(parts.next().ok_or_else(|| fail("invalid callback"))?)?;
            let generation = parts
                .next()
                .ok_or_else(|| fail("invalid callback"))?
                .parse::<u64>()
                .map_err(|_| fail("invalid callback"))?;
            let page = parts
                .next()
                .ok_or_else(|| fail("invalid callback"))?
                .parse::<usize>()
                .map_err(|_| fail("invalid callback"))?;
            Self::Page(version, generation, page)
        } else if let Some(rest) = data.strip_prefix('s') {
            Self::Search(parse_version(rest)?)
        } else if let Some(rest) = data.strip_prefix('r') {
            let (version, generation) = rest
                .split_once(':')
                .ok_or_else(|| fail("invalid callback"))?;
            Self::Refresh(
                parse_version(version)?,
                generation
                    .parse::<u64>()
                    .map_err(|_| fail("invalid callback"))?,
            )
        } else if let Some(rest) = data.strip_prefix('d') {
            let (version, choice) = rest.split_once(':').ok_or_else(|| fail("invalid callback"))?;
            let yes = match choice {
                "y" => true,
                "n" => false,
                _ => return Err(fail("invalid callback")),
            };
            Self::Default(parse_version(version)?, yes)
        } else {
            return Err(fail("invalid callback"));
        };
        if callback.version() != CALLBACK_VERSION {
            return Err(fail("unsupported callback version"));
        }
        Ok(callback)
    }

    fn version(&self) -> u8 {
        match self {
            Self::Pick(version, ..) => *version,
            Self::Page(version, ..) => *version,
            Self::Search(version) => *version,
            Self::Refresh(version, ..) => *version,
            Self::Default(version, ..) => *version,
        }
    }
}

fn parse_version(value: &str) -> Result<u8> {
    value.parse::<u8>().map_err(|_| fail("invalid callback"))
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
///
/// Each entry carries its index in the full picker model list.
pub fn model_keyboard(
    models: &[(usize, &ModelInfo)],
    page: usize,
    total_pages: usize,
    current: &str,
    generation: u64,
) -> Result<InlineKeyboardMarkup> {
    let mut rows = models
        .iter()
        .map(|(index, model)| {
            let id = model.to_string();
            let label = if id == current {
                format!("✅ {id} ({})", model.context_window)
            } else {
                format!("{id} ({})", model.context_window)
            };
            let callback = ModelCallback::pick(*index).encode()?;
            Ok(vec![InlineKeyboardButton::for_callback_data(label, callback)])
        })
        .collect::<Result<Vec<_>>>()?;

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

/// Yes/No keyboard for the "Make this model default?" prompt.
pub fn default_question_keyboard() -> Result<InlineKeyboardMarkup> {
    let rows = vec![vec![
        InlineKeyboardButton::for_callback_data(
            "Yes",
            ModelCallback::default_choice(true).encode()?,
        ),
        InlineKeyboardButton::for_callback_data(
            "No",
            ModelCallback::default_choice(false).encode()?,
        ),
    ]];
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
            ModelCallback::pick(0),
            ModelCallback::pick(50),
            ModelCallback::page(0, 1),
            ModelCallback::search(),
            ModelCallback::refresh(0),
            ModelCallback::default_choice(true),
            ModelCallback::default_choice(false),
        ];
        for callback in callbacks {
            let encoded = callback.encode().unwrap();
            assert!(encoded.len() <= MAX_CALLBACK_DATA_LEN);
            assert_eq!(ModelCallback::decode(&encoded).unwrap(), callback);
        }
        assert_eq!(
            ModelCallback::decode("p0:50").unwrap(),
            ModelCallback::pick(50)
        );
        assert_eq!(
            ModelCallback::decode("d0:y").unwrap(),
            ModelCallback::default_choice(true)
        );
        assert!(ModelCallback::decode("p0").is_err());
        assert!(ModelCallback::decode("p0:x").is_err());
        assert!(ModelCallback::decode("d0:maybe").is_err());
        assert!(ModelCallback::decode("s1").is_err());
        assert!(ModelCallback::decode("model_0").is_err());
        assert!(ModelCallback::decode(&"x".repeat(MAX_CALLBACK_DATA_LEN + 1)).is_err());
    }

    #[test]
    fn keyboard_has_one_row_per_model_and_a_nav_row() {
        let a = model("groq", "a");
        let b = model("groq", "b");
        let models = [(0, &a), (1, &b)];
        let rows: Vec<Vec<InlineKeyboardButton>> =
            model_keyboard(&models, 0, 3, "groq/b", 0).unwrap().into();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0][0].text(), "groq/a (128K)");
        assert_eq!(
            ModelCallback::decode(callback_data(&rows[0][0])).unwrap(),
            ModelCallback::pick(0)
        );
        assert_eq!(rows[1][0].text(), "✅ groq/b (128K)");
        assert_eq!(
            ModelCallback::decode(callback_data(&rows[1][0])).unwrap(),
            ModelCallback::pick(1)
        );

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

    #[test]
    fn default_question_keyboard_has_yes_and_no() {
        let rows: Vec<Vec<InlineKeyboardButton>> =
            default_question_keyboard().unwrap().into();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].len(), 2);
        assert_eq!(rows[0][0].text(), "Yes");
        assert_eq!(rows[0][1].text(), "No");
        assert_eq!(
            ModelCallback::decode(callback_data(&rows[0][0])).unwrap(),
            ModelCallback::default_choice(true)
        );
        assert_eq!(
            ModelCallback::decode(callback_data(&rows[0][1])).unwrap(),
            ModelCallback::default_choice(false)
        );
    }
}
