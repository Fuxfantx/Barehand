//! The interface language and the strings Settings shows first.
//!
//! Barehand ships English and Simplified Chinese. The choice is saved in `config.json` as `language`
//! and read on every frame, so switching applies immediately: there is no restart and no cached
//! catalogue. Coverage grows page by page; the rest of the interface stays English.

use barehand_core::config::Language;

/// The one string to show for this language.
pub(crate) fn t(language: Language, en: &'static str, zh: &'static str) -> &'static str {
    match language {
        Language::English => en,
        Language::Chinese => zh,
    }
}

/// The language picker's options, in display order.
pub(super) const OPTIONS: [(&str, Language); 2] = [
    ("English", Language::English),
    ("简体中文", Language::Chinese),
];

/// The index of a language in [`OPTIONS`].
pub(super) fn option_index(language: Language) -> usize {
    OPTIONS
        .iter()
        .position(|(_, option)| *option == language)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_languages_have_distinct_strings() {
        assert_eq!(t(Language::English, "Models", "模型"), "Models");
        assert_eq!(t(Language::Chinese, "Models", "模型"), "模型");
        assert_eq!(option_index(Language::English), 0);
        assert_eq!(option_index(Language::Chinese), 1);
        assert_eq!(OPTIONS[1].0, "简体中文");
    }
}
