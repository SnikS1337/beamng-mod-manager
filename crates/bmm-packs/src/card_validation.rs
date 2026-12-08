use std::collections::HashSet;

use crate::incoming::IncomingItem;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardValidationStatus {
    Matched,
    Possible,
    Mismatch,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardValidation {
    pub status: CardValidationStatus,
    pub reasons: Vec<String>,
    pub observed_titles: Vec<String>,
}

pub struct ExpectedCard<'a> {
    pub title: &'a str,
    pub file_name: Option<&'a str>,
    pub size_bytes: Option<u64>,
}

pub fn validate(expected: &ExpectedCard<'_>, items: &[IncomingItem]) -> CardValidation {
    let expected_tokens = distinctive_tokens(expected.title);
    let expected_file_tokens = expected
        .file_name
        .map(distinctive_tokens)
        .unwrap_or_default();
    let observed_titles = items
        .iter()
        .map(|item| item.title.trim().to_string())
        .filter(|title| !title.is_empty())
        .collect();
    if items.is_empty() {
        return CardValidation {
            status: CardValidationStatus::Unverified,
            reasons: vec!["В архиве нет модов для сравнения.".to_string()],
            observed_titles,
        };
    }
    if expected_tokens.is_empty() && expected_file_tokens.is_empty() {
        return CardValidation {
            status: CardValidationStatus::Unverified,
            reasons: vec!["В названии карточки недостаточно узнаваемых данных.".to_string()],
            observed_titles,
        };
    }

    let results = items
        .iter()
        .map(|item| evaluate_item(expected, &expected_tokens, &expected_file_tokens, item))
        .collect::<Vec<_>>();
    let status = if results
        .iter()
        .any(|result| result.status == CardValidationStatus::Matched)
    {
        CardValidationStatus::Matched
    } else if results
        .iter()
        .any(|result| result.status == CardValidationStatus::Possible)
        || items.len() > 1
    {
        CardValidationStatus::Possible
    } else if results
        .iter()
        .any(|result| result.status == CardValidationStatus::Mismatch)
    {
        CardValidationStatus::Mismatch
    } else {
        CardValidationStatus::Unverified
    };
    let mut reasons = results
        .into_iter()
        .flat_map(|result| result.reasons)
        .collect::<Vec<_>>();
    reasons.sort();
    reasons.dedup();
    if status == CardValidationStatus::Possible && items.len() > 1 {
        reasons.push("Это модпак: программа не нашла однозначного совпадения.".to_string());
    }
    CardValidation {
        status,
        reasons,
        observed_titles,
    }
}

fn evaluate_item(
    expected: &ExpectedCard<'_>,
    expected_tokens: &[String],
    expected_file_tokens: &[String],
    item: &IncomingItem,
) -> CardValidation {
    let title_tokens = distinctive_tokens(&item.title);
    let content_tokens = content_tokens(&item.content);
    let file_tokens = distinctive_tokens(&item.file_name);
    let coverage = expected_tokens
        .iter()
        .filter(|token| {
            title_tokens.contains(token)
                || content_tokens.contains(token)
                || file_tokens.contains(token)
        })
        .count() as f64
        / expected_tokens.len().max(1) as f64;
    let file_coverage = if expected_file_tokens.is_empty() {
        0.0
    } else {
        expected_file_tokens
            .iter()
            .filter(|token| file_tokens.contains(token))
            .count() as f64
            / expected_file_tokens.len() as f64
    };
    let exact_size = expected
        .size_bytes
        .is_some_and(|size| size > 0 && size == item.size);
    let comparable =
        !title_tokens.is_empty() || !content_tokens.is_empty() || !file_tokens.is_empty();

    let (status, reason) = if file_coverage >= 0.8 {
        (
            CardValidationStatus::Matched,
            "Совпало имя файла с выбранной карточкой.".to_string(),
        )
    } else if coverage >= 0.75 {
        (
            CardValidationStatus::Matched,
            "Название или содержимое совпадает с выбранной карточкой.".to_string(),
        )
    } else if exact_size && coverage >= 0.4 {
        (
            CardValidationStatus::Matched,
            "Совпали название и размер файла.".to_string(),
        )
    } else if coverage >= 0.34 || file_coverage >= 0.5 {
        (
            CardValidationStatus::Possible,
            "Есть частичное совпадение с выбранной карточкой.".to_string(),
        )
    } else if exact_size {
        (
            CardValidationStatus::Possible,
            "Размер файла совпал, но название отличается.".to_string(),
        )
    } else if !comparable {
        (
            CardValidationStatus::Unverified,
            "В архиве недостаточно данных для сравнения.".to_string(),
        )
    } else if has_cyrillic(expected.title) != title_tokens.iter().any(|token| has_cyrillic(token))
        && comparable
    {
        (
            CardValidationStatus::Possible,
            "Название написано на другом языке; совпадение не подтверждено.".to_string(),
        )
    } else {
        let mut reason = "Название и содержимое не совпадают с выбранной карточкой.".to_string();
        if let (Some(expected), Some(actual)) = (expected.size_bytes, Some(item.size))
            && expected > 0
            && actual > 0
            && (expected as f64 - actual as f64).abs() / expected as f64 > 0.05
        {
            reason.push_str(" Размер файла также отличается.");
        }
        (CardValidationStatus::Mismatch, reason)
    };
    CardValidation {
        status,
        reasons: vec![reason],
        observed_titles: Vec::new(),
    }
}

fn content_tokens(content: &HashSet<String>) -> Vec<String> {
    crate::incoming::identity_keys(content)
        .into_iter()
        .flat_map(|key| {
            key.split_once('/')
                .map(|(_, name)| distinctive_tokens(name))
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
}

fn distinctive_tokens(text: &str) -> Vec<String> {
    bmm_domain::text::TitleNormalizer::tokens(text)
        .into_iter()
        .filter(|token| !is_stop_word(token))
        .collect()
}

fn is_stop_word(token: &str) -> bool {
    matches!(
        token,
        "beamng"
            | "drive"
            | "mod"
            | "mods"
            | "pack"
            | "package"
            | "dlc"
            | "addon"
            | "add"
            | "on"
            | "for"
            | "and"
            | "the"
            | "zip"
            | "rar"
            | "7z"
            | "beta"
            | "alpha"
            | "release"
            | "version"
            | "latest"
            | "download"
            | "archive"
            | "file"
            | "stock"
            | "unknown"
            | "default"
    ) || (token.chars().all(|ch| ch.is_ascii_digit()) && token.chars().count() != 4)
}

fn has_cyrillic(text: &str) -> bool {
    text.chars()
        .any(|ch| ('\u{0400}'..='\u{04ff}').contains(&ch))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::incoming::IncomingKind;

    fn item(title: &str, file_name: &str, size: u64, content: &[&str]) -> IncomingItem {
        IncomingItem {
            zip_path: PathBuf::from(format!("C:/mods/{file_name}")),
            file_name: file_name.to_string(),
            size,
            title: title.to_string(),
            kind: IncomingKind::New,
            replaces: None,
            replaces_enabled: false,
            replaces_sub_folder: None,
            repacked: false,
            blocked: false,
            warnings: false,
            findings: Vec::new(),
            content: content.iter().map(|key| (*key).to_string()).collect(),
            similar_to: None,
        }
    }

    fn expected<'a>(
        title: &'a str,
        file_name: Option<&'a str>,
        size_bytes: Option<u64>,
    ) -> ExpectedCard<'a> {
        ExpectedCard {
            title,
            file_name,
            size_bytes,
        }
    }

    #[test]
    fn exact_title_matches_even_when_archive_was_renamed() {
        let items = vec![item(
            "BMW M8 Competition v1.0 for BeamNG.drive",
            "downloaded_123.zip",
            1_000,
            &[],
        )];

        let result = validate(&expected("BMW M8 Competition", None, None), &items);

        assert_eq!(
            result.status,
            super::CardValidationStatus::Matched,
            "{result:?}"
        );
    }

    #[test]
    fn content_identity_matches_when_archive_title_is_generic() {
        let items = vec![item("Mod", "renamed.zip", 1_000, &["vehicles/bmw_m8"])];

        let result = validate(&expected("BMW M8", Some("bmw_m8.zip"), Some(1_000)), &items);

        assert_eq!(
            result.status,
            super::CardValidationStatus::Matched,
            "{result:?}"
        );
    }

    #[test]
    fn modpack_matches_when_any_item_belongs_to_the_card() {
        let items = vec![
            item("Audi RS3", "audi.zip", 100, &["vehicles/audi_rs3"]),
            item("BMW M8 Competition", "bmw.zip", 200, &["vehicles/bmw_m8"]),
        ];

        let result = validate(&expected("BMW M8 Competition", None, None), &items);

        assert_eq!(
            result.status,
            super::CardValidationStatus::Matched,
            "{result:?}"
        );
    }

    #[test]
    fn generic_card_title_is_unverified_instead_of_false_mismatch() {
        let items = vec![item("Unknown Mod", "unknown.zip", 1_000, &[])];

        let result = validate(&expected("BeamNG Mod Pack", None, None), &items);

        assert_eq!(
            result.status,
            super::CardValidationStatus::Unverified,
            "{result:?}"
        );
    }

    #[test]
    fn clearly_different_single_mod_is_mismatch() {
        let items = vec![item(
            "Toyota Sienna 2023",
            "sienna.zip",
            900_000,
            &["vehicles/toyota_sienna"],
        )];

        let result = validate(
            &expected("BMW M8 Competition", Some("bmw_m8.zip"), Some(100_000_000)),
            &items,
        );

        assert_eq!(
            result.status,
            super::CardValidationStatus::Mismatch,
            "{result:?}"
        );
        assert!(!result.reasons.is_empty());
    }

    #[test]
    fn weak_title_overlap_is_possible_not_mismatch() {
        let items = vec![item("BMW M8 F92", "m8.zip", 100, &["vehicles/bmw_m8"])];

        let result = validate(&expected("BMW M8 Competition", None, None), &items);

        assert_eq!(
            result.status,
            super::CardValidationStatus::Possible,
            "{result:?}"
        );
    }

    #[test]
    fn missing_observed_metadata_is_unverified() {
        let items = vec![item("", "archive.zip", 0, &[])];

        let result = validate(&expected("BMW M8 Competition", None, None), &items);

        assert_eq!(
            result.status,
            super::CardValidationStatus::Unverified,
            "{result:?}"
        );
    }

    #[test]
    fn cyrillic_and_latin_titles_do_not_produce_false_mismatch() {
        let items = vec![item(
            "Lada Niva 4x4",
            "niva.zip",
            100,
            &["vehicles/lada_niva"],
        )];

        let result = validate(&expected("Лада Нива", None, None), &items);

        assert_eq!(
            result.status,
            super::CardValidationStatus::Possible,
            "{result:?}"
        );
    }

    #[test]
    fn exact_size_supports_a_weak_title_match() {
        let items = vec![item("BMW M8", "file.zip", 123_456, &[])];

        let result = validate(&expected("BMW M8 Competition", None, Some(123_456)), &items);

        assert_eq!(
            result.status,
            super::CardValidationStatus::Matched,
            "{result:?}"
        );
    }

    #[test]
    fn expected_filename_matches_a_renamed_archive_with_same_stem() {
        let items = vec![item("", "BMW_M8_Competition_1.0.zip", 100, &[])];

        let result = validate(
            &expected("BMW M8 Competition", Some("bmw-m8-competition.zip"), None),
            &items,
        );

        assert_eq!(
            result.status,
            super::CardValidationStatus::Matched,
            "{result:?}"
        );
    }

    #[test]
    fn no_items_is_unverified() {
        let result = validate(&expected("BMW M8 Competition", None, None), &[]);

        assert_eq!(
            result.status,
            super::CardValidationStatus::Unverified,
            "{result:?}"
        );
    }

    #[test]
    fn content_keys_are_compared_as_identity_not_stock_folders() {
        let mut content = HashSet::new();
        content.insert("vehicles/common".to_string());
        content.insert("vehicles/etk800".to_string());
        let mut items = vec![item("", "stock.zip", 100, &[])];
        items[0].content = content;

        let result = validate(&expected("BMW M8 Competition", None, None), &items);

        assert_eq!(
            result.status,
            super::CardValidationStatus::Unverified,
            "{result:?}"
        );
    }
}
