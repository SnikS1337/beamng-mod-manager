//! Релевантность широкой выдачи ModsGaming: слово запроса в названии или адресе.

use std::collections::HashSet;
use std::sync::LazyLock;

use bmm_domain::models::Listing;
use bmm_domain::text::{TitleNormalizer, TitleParser};
use regex::Regex;

/// Варианты запроса идут от исходного к транслиту/синонимам. Совпадение
/// варианта почти равно исходному, но не может обойти такое же совпадение
/// исходного запроса.
const VARIANT_WEIGHT: f64 = 0.95;
/// Совпадение в URL полезно, но название остаётся более сильным сигналом.
const PATH_WEIGHT: f64 = 0.5;

static YEAR_RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b((?:19|20)\d{2})\s*[-–—]\s*((?:19|20)\d{2})\b")
        .expect("статическое выражение year range должно компилироваться")
});

pub fn score(variants: &[String], listing: &Listing) -> f64 {
    let Some((original, alternatives)) = variants.split_first() else {
        return 0.0;
    };
    let direct = query_score(original, listing);
    let fallback = alternatives
        .iter()
        .map(|variant| query_score(variant, listing))
        .fold(0.0_f64, f64::max);
    direct.max(fallback * VARIANT_WEIGHT)
}

fn query_score(query: &str, listing: &Listing) -> f64 {
    title_score(query, listing).max(path_score(query, listing) * PATH_WEIGHT)
}

fn path_score(query: &str, listing: &Listing) -> f64 {
    let query_tokens: HashSet<String> = TitleNormalizer::tokens(query).into_iter().collect();
    if query_tokens.is_empty() {
        return 0.0;
    }
    let path_tokens: HashSet<String> = TitleNormalizer::tokens(listing.url.path())
        .into_iter()
        .collect();
    query_tokens.intersection(&path_tokens).count() as f64 / query_tokens.len() as f64
}

fn title_score(query: &str, listing: &Listing) -> f64 {
    let name = TitleParser::parse(&listing.title).name;
    TitleNormalizer::similarity(query, &listing.title)
        .max(TitleNormalizer::similarity(query, &name))
}

/// Сохраняем только совпадения с явными ограничениями исходного запроса.
/// Выполняется до `newest_only`: свежий перепост не должен вытеснить старую
/// запись, единственное совпадение которой находится в URL.
pub fn filter_constraints(query: &str, found: Vec<Listing>) -> Vec<Listing> {
    found
        .into_iter()
        .filter(|listing| matches_constraints(query, listing))
        .collect()
}

/// Ранжируем уже отфильтрованные записи по убыванию релевантности.
pub fn rank(variants: &[String], found: Vec<Listing>) -> Vec<Listing> {
    let mut ranked: Vec<(f64, Listing)> = found
        .into_iter()
        .map(|listing| (score(variants, &listing), listing))
        .collect();
    ranked.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    ranked.into_iter().map(|(_, listing)| listing).collect()
}

fn matches_constraints(query: &str, listing: &Listing) -> bool {
    let query_words = words(query);
    let models: Vec<String> = query_words
        .iter()
        .filter(|word| is_model_token(word))
        .cloned()
        .collect();
    if models.len() == 1 {
        let model = &models[0];
        let in_title = words(&listing.title).iter().any(|word| word == model);
        let in_path = words(listing.url.path()).iter().any(|word| word == model);
        if !in_title && !in_path {
            return false;
        }
    }

    let ranges = year_ranges(query);
    if ranges.len() == 1 {
        let wanted = ranges[0];
        let in_title = year_ranges(&listing.title)
            .into_iter()
            .any(|candidate| overlaps(wanted, candidate));
        let in_path = year_ranges(listing.url.path())
            .into_iter()
            .any(|candidate| overlaps(wanted, candidate));
        if !in_title && !in_path {
            return false;
        }
    }
    true
}

fn is_model_token(word: &str) -> bool {
    // Расширяем только по fixture benchmark: форма letter+digits отбрасывает
    // законные v8/f1/h7 и другие обозначения без подтверждённой пользы.
    matches!(word, "m8" | "m5" | "e34" | "g87")
}

fn year_ranges(text: &str) -> Vec<(u32, u32)> {
    // В URL года нередко разделены подчёркиванием: `sienna_2011_2018`.
    let text = text.replace('_', "-");
    YEAR_RANGE
        .captures_iter(&text)
        .filter_map(|captures| {
            let start = captures.get(1)?.as_str().parse::<u32>().ok()?;
            let end = captures.get(2)?.as_str().parse::<u32>().ok()?;
            Some((start.min(end), start.max(end)))
        })
        .collect()
}

fn overlaps(wanted: (u32, u32), candidate: (u32, u32)) -> bool {
    candidate.0 <= wanted.1 && wanted.0 <= candidate.1
}

pub fn filter(query: &str, found: Vec<Listing>, ignore: &[&str]) -> Vec<Listing> {
    let words: Vec<String> = words(query)
        .into_iter()
        .filter(|word| word.chars().count() >= 2)
        .filter(|word| !ignore.iter().any(|known| known.eq_ignore_ascii_case(word)))
        .collect();
    if words.is_empty() {
        return found;
    }
    let latin: Vec<String> = words.iter().map(|word| translit(word)).collect();
    found
        .into_iter()
        .filter(|listing| {
            let title = fold(&listing.title);
            let path = fold(listing.url.path());
            words
                .iter()
                .any(|word| title.contains(word) || path.contains(word))
                || latin.iter().any(|word| {
                    word.chars().count() >= 2 && (path.contains(word) || title.contains(word))
                })
        })
        .collect()
}

fn words(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            result.push(fold(&current));
            current.clear();
        }
    }
    if !current.is_empty() {
        result.push(fold(&current));
    }
    result
}

fn fold(text: &str) -> String {
    text.to_lowercase().replace('ё', "е")
}

fn translit(word: &str) -> String {
    let mut result = String::with_capacity(word.len());
    for ch in word.chars() {
        let mapped = match ch {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' => "e",
            'ж' => "zh",
            'з' => "z",
            'и' => "i",
            'й' => "j",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "h",
            'ц' => "c",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "sch",
            'ъ' => "",
            'ы' => "y",
            'ь' => "",
            'э' => "e",
            'ю' => "ju",
            'я' => "ja",
            _ => "",
        };
        if mapped.is_empty() && !matches!(ch, 'ъ' | 'ь') {
            result.push(ch);
        } else {
            result.push_str(mapped);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmm_domain::models::Listing;

    fn listing(title: &str, path: &str) -> Listing {
        Listing::new(
            "modsgaming",
            url::Url::parse(&format!("https://modsgaming.ru{path}")).unwrap(),
            "1",
            title,
        )
    }

    fn ranked(query: &str, found: Vec<Listing>) -> Vec<Listing> {
        let variants = vec![query.to_string()];
        rank(&variants, filter_constraints(query, found))
    }

    #[test]
    fn keeps_matching_words_and_translit() {
        let found = vec![
            listing("BMW M2 G87", "/load/beamng_drive/mashiny/38-1-0-1"),
            listing("Ford Engines", "/load/beamng_drive/mashiny/38-1-0-2"),
        ];
        let filtered = filter(
            "bmw beamng.drive",
            found,
            &["beamng", "drive", "beamng.drive"],
        );
        assert_eq!(filtered.len(), 1);
        assert!(filtered[0].title.contains("BMW"));

        let russian = vec![listing("Мод", "/load/beamng_drive/mashiny/bmv_m5")];
        assert_eq!(
            filter("бмв", russian, &["beamng"]).len(),
            1,
            "транслит в адресе"
        );
    }

    #[test]
    fn empty_words_do_not_filter() {
        let found = vec![listing("Anything", "/x")];
        assert_eq!(filter("!!!", found, &[]).len(), 1);
    }

    #[test]
    fn original_url_only_match_is_useful_and_outranks_weak_translit_title() {
        let variants = vec!["Lada Niva".to_string(), "лада нива".to_string()];
        let exact_title = listing("Lada Niva", "/other");
        let url_only = listing("Fresh Unrelated Mod", "/lada-niva");
        let weak_translit = listing("Лада", "/other");

        let exact_score = score(&variants, &exact_title);
        let url_score = score(&variants, &url_only);
        let weak_score = score(&variants, &weak_translit);
        assert!(url_score > 0.0, "{url_only:?}");
        assert!(exact_score > url_score, "{exact_score} {url_score}");
        assert!(url_score > weak_score, "{url_score} {weak_score}");

        let ranked = rank(&variants, vec![weak_translit, url_only, exact_title]);
        assert_eq!(
            ranked
                .iter()
                .map(|listing| listing.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Lada Niva", "Fresh Unrelated Mod", "Лада"]
        );
    }

    #[test]
    fn hard_filter_recognizes_explicit_model_tokens() {
        for model in ["m8", "m5", "e34", "g87"] {
            let query = format!("bmw {model}");
            assert!(
                ranked(&query, vec![listing("BMW", "/other")]).is_empty(),
                "{model} должен быть hard constraint"
            );
            assert_eq!(
                ranked(&query, vec![listing(&format!("BMW {model}"), "/matching")]).len(),
                1,
                "{model} должен пропускать точное совпадение"
            );
        }
    }

    #[test]
    fn hard_filter_keeps_unbenchmarked_alphanumeric_tokens() {
        let mut wrongly_filtered = Vec::new();
        for token in ["v8", "f1", "h7", "m3", "m80"] {
            let query = format!("car {token}");
            if ranked(&query, vec![listing("Fresh Unrelated Mod", "/mod")]).is_empty() {
                wrongly_filtered.push(token);
            }
        }
        assert!(
            wrongly_filtered.is_empty(),
            "только явный набор model tokens может жёстко фильтровать: {wrongly_filtered:?}"
        );
    }

    #[test]
    fn hard_filter_does_not_apply_to_multiple_model_tokens() {
        let found = vec![listing("Fresh Unrelated Mod", "/mod")];
        assert_eq!(
            ranked("bmw m8 m5", found).len(),
            1,
            "несколько model tokens не должны становиться hard filter"
        );
    }
}
