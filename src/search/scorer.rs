use std::collections::HashSet;

pub const JACCARD_FUZZY_THRESHOLD: f64 = 0.25;
pub const FUZZY_WEIGHT_FACTOR: f64 = 0.25;

/// Truncate a string to `max_len` characters, appending "…" if cut.
pub fn truncate(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_string()
    } else {
        format!("{}…", &s.chars().take(max_len).collect::<String>())
    }
}

/// Return true when `c` is a CJK ideograph covered by the common CJK ranges.
pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF)
}

fn flush_cjk_run(run: &mut Vec<char>, out: &mut Vec<String>) {
    if run.is_empty() {
        return;
    }
    if run.len() == 1 {
        out.push(run[0].to_string());
    } else {
        for w in run.windows(2) {
            out.push(w.iter().collect());
        }
    }
    run.clear();
}

/// Extract CJK bigrams from contiguous CJK runs.
/// A run of length 1 yields the single character; length >= 2 yields
/// sliding 2-character windows.
pub fn extract_cjk_bigrams(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut run: Vec<char> = Vec::new();
    for c in text.chars() {
        if is_cjk(c) {
            run.push(c);
        } else {
            flush_cjk_run(&mut run, &mut result);
        }
    }
    flush_cjk_run(&mut run, &mut result);
    result
}

fn flush_mixed_segment(
    current: &mut String,
    mode: &mut Option<bool>,
    out: &mut Vec<String>,
) {
    if !current.is_empty() {
        out.push(current.clone());
        current.clear();
    }
    *mode = None;
}

/// Split a mixed Chinese/English string into lowercase alphanumeric word
/// segments and contiguous CJK segments.
pub fn split_mixed_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut mode: Option<bool> = None; // Some(true) = CJK, Some(false) = non-CJK alnum

    for c in text.chars() {
        let cjk = is_cjk(c);
        if cjk || c.is_alphanumeric() {
            if let Some(prev) = mode {
                if prev != cjk {
                    flush_mixed_segment(&mut current, &mut mode, &mut out);
                }
            }
            mode = Some(cjk);
            if cjk {
                current.push(c);
            } else {
                for lc in c.to_lowercase() {
                    current.push(lc);
                }
            }
        } else {
            flush_mixed_segment(&mut current, &mut mode, &mut out);
        }
    }
    flush_mixed_segment(&mut current, &mut mode, &mut out);
    out
}

/// Check if `word` appears as a whole token in `text`, case-insensitive.
/// Splits on non-alphanumeric boundaries, handling snake_case, kebab-case,
/// and camelCase sub-words (e.g. "LoginScreen" splits into ["Login", "Screen"]).
/// CJK words fall back to a direct substring check after lowercasing.
#[inline]
pub fn contains_word(text: &str, word: &str) -> bool {
    if word.chars().any(is_cjk) {
        return text.to_lowercase().contains(&word.to_lowercase());
    }
    text.split(|c: char| !c.is_alphanumeric())
        .any(|w| {
            let wl = w.to_lowercase();
            wl == word || wl.starts_with(word)
        })
}

/// Compute Jaccard similarity between two strings using character n-grams.
/// Returns [0.0, 1.0]. n=3 (trigram) is the default.
pub fn ngram_jaccard(a: &str, b: &str, n: usize) -> f64 {
    if a.is_empty() || b.is_empty() || n == 0 {
        return 0.0;
    }
    let al = a.to_lowercase();
    let bl = b.to_lowercase();
    let ac: Vec<char> = al.chars().collect();
    let bc: Vec<char> = bl.chars().collect();
    if ac.len() < n || bc.len() < n {
        return if al.contains(&bl) || bl.contains(&al) {
            0.5
        } else {
            0.0
        };
    }

    let ngrams_a: HashSet<Vec<char>> = ac.windows(n).map(|w| w.to_vec()).collect();
    let ngrams_b: HashSet<Vec<char>> = bc.windows(n).map(|w| w.to_vec()).collect();

    let intersection = ngrams_a.intersection(&ngrams_b).count();

    if ngrams_a.is_empty() || ngrams_b.is_empty() {
        0.0
    } else {
        // Use Dice coefficient for stronger recall on short tokens.
        2.0 * intersection as f64 / (ngrams_a.len() + ngrams_b.len()) as f64
    }
}

/// Hybrid scoring: exact word-boundary (precision) + trigram Jaccard (recall).
/// Score = sum(weight * exact_hit) + sum(weight * 0.25 * jaccard if jaccard > threshold)
/// CJK tokens are scored with substring / CJK-bigram overlap instead.
pub fn score_match_v3(query: &str, fields: &[(f64, &str)]) -> f64 {
    if query.is_empty() {
        return 0.0;
    }

    let query_lower = query.to_lowercase();
    let tokens: Vec<&str> = query_lower.split_whitespace().collect();
    let mut total: f64 = 0.0;

    for &(weight, field) in fields {
        let field_lower = field.to_lowercase();

        for token in &tokens {
            if !token.chars().any(is_cjk) {
                // 1. Exact word-boundary match (high precision)
                if contains_word(&field_lower, token) {
                    total += weight;
                    continue; // do not double-count fuzzy for exact hits
                }

                // 2. Fuzzy n-gram match (high recall)
                let jaccard = ngram_jaccard(token, &field_lower, 3);
                if jaccard > JACCARD_FUZZY_THRESHOLD {
                    total += weight * FUZZY_WEIGHT_FACTOR * jaccard;
                }
            } else {
                // Mixed / CJK token: split into ASCII word segments and CJK runs.
                for seg in split_mixed_tokens(token) {
                    if seg.chars().any(is_cjk) {
                        if field_lower.contains(&seg) {
                            total += weight;
                        } else if seg.chars().count() >= 2 {
                            let bigrams = extract_cjk_bigrams(&seg);
                            let total_bg = bigrams.len();
                            if total_bg > 0 {
                                let matched = bigrams
                                    .iter()
                                    .filter(|bg| field_lower.contains(bg.as_str()))
                                    .count();
                                if matched >= 2 || (total_bg == 1 && matched == 1) {
                                    let ratio = (matched as f64 / total_bg as f64)
                                        .clamp(0.25, 0.9);
                                    total += weight * ratio;
                                }
                            }
                        }
                    } else if contains_word(&field_lower, &seg) {
                        total += weight;
                    } else {
                        let jaccard = ngram_jaccard(&seg, &field_lower, 3);
                        if jaccard > JACCARD_FUZZY_THRESHOLD {
                            total += weight * FUZZY_WEIGHT_FACTOR * jaccard;
                        }
                    }
                }
            }
        }

        // 3. Exact phrase bonus (full query appears as substring)
        if tokens.len() >= 2 && field_lower.contains(&query_lower) {
            total += weight * 0.5;
        }
    }

    total
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Scoring tests (score_match_v3) ──────────────────────────────────────

    #[test]
    fn test_score_match_exact() {
        let s = score_match_v3("auth token", &[(1.0, "Authentication token validation")]);
        assert_eq!(s, 2.0);
    }

    #[test]
    fn test_score_match_no_match() {
        let s = score_match_v3("database", &[(1.0, "HTTP routing")]);
        assert_eq!(s, 0.0);
    }

    #[test]
    fn test_score_match_partial() {
        let s = score_match_v3(
            "login page",
            &[(1.0, "Implement user authentication and login flow")],
        );
        assert_eq!(s, 1.0); // "login" matches
    }

    // ── Word-boundary tests ─────────────────────────────────────────────────

    #[test]
    fn test_contains_word_exact() {
        assert!(contains_word("Authentication token validation", "auth"));
    }

    #[test]
    fn test_contains_word_no_false_positive() {
        assert!(!contains_word("partition", "art"));
    }

    // ── N-gram Jaccard tests ────────────────────────────────────────────────

    #[test]
    fn test_ngram_jaccard_fuzzy_match() {
        let j = ngram_jaccard("auth", "authentication", 3);
        assert!(j > 0.25, "expected fuzzy match > 0.25, got {}", j);
    }

    #[test]
    fn test_ngram_jaccard_no_false_match() {
        let j = ngram_jaccard("database", "authentication", 3);
        assert_eq!(j, 0.0);
    }

    // ── Scoring priority tests ──────────────────────────────────────────────

    #[test]
    fn test_score_v3_exact_ranks_above_fuzzy() {
        let exact = score_match_v3("auth", &[(10.0, "auth module")]);
        let fuzzy = score_match_v3("auth", &[(10.0, "unauthorized access")]);
        assert!(
            exact > fuzzy,
            "exact match ({}) should score higher than fuzzy match ({})",
            exact,
            fuzzy
        );
    }

    #[test]
    fn test_score_v3_phrase_bonus() {
        let with_phrase = score_match_v3("auth token", &[(10.0, "auth token validation")]);
        let without_phrase = score_match_v3("auth token", &[(10.0, "auth and token validation")]);
        assert!(
            with_phrase > without_phrase,
            "phrase bonus should make contiguous match score higher"
        );
    }

    // ── Truncate tests ──────────────────────────────────────────────────────

    #[test]
    fn test_truncate_short() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn test_truncate_long() {
        let result = truncate("hello world this is long", 10);
        assert!(result.ends_with('…'));
        assert!(result.len() <= 13); // 10 chars + "…" (3 bytes)
    }

    // ── CJK / mixed-token tests ─────────────────────────────────────────────

    #[test]
    fn test_is_cjk_ranges() {
        assert!(is_cjk('数'));
        assert!(is_cjk('據'));
        assert!(!is_cjk('a'));
        assert!(!is_cjk('1'));
        assert!(!is_cjk('，'));
    }

    #[test]
    fn test_extract_cjk_bigrams() {
        assert_eq!(extract_cjk_bigrams("库"), vec!["库"]);
        assert_eq!(extract_cjk_bigrams("数据库"), vec!["数据", "据库"]);
        assert_eq!(
            extract_cjk_bigrams("PostgreSQL数据库使用"),
            vec!["数据", "据库", "库使", "使用"]
        );
    }

    #[test]
    fn test_split_mixed_tokens() {
        assert_eq!(
            split_mixed_tokens("PostgreSQL数据库"),
            vec!["postgresql", "数据库"]
        );
        assert_eq!(
            split_mixed_tokens("本项目数据库使用 PostgreSQL"),
            vec!["本项目数据库使用", "postgresql"]
        );
    }

    #[test]
    fn test_ngram_jaccard_cjk() {
        let j = ngram_jaccard("数据库", "数据库设计", 2);
        assert!(j > 0.5, "expected CJK bigram overlap, got {}", j);
        let none = ngram_jaccard("数据库", "前端动画", 2);
        assert_eq!(none, 0.0);
    }

    #[test]
    fn test_contains_word_cjk_substring() {
        assert!(contains_word("本项目数据库使用 PostgreSQL", "数据库"));
        assert!(!contains_word("本项目数据库使用 PostgreSQL", "前端动画"));
    }

    #[test]
    fn test_score_cjk_exact_term() {
        let s = score_match_v3("数据库", &[(4.0, "本项目数据库使用 PostgreSQL")]);
        assert_eq!(s, 4.0);
    }

    #[test]
    fn test_score_cjk_natural_language_question() {
        let s = score_match_v3(
            "上次的数据库决策是什么",
            &[(4.0, "本项目数据库使用 PostgreSQL")],
        );
        assert!(
            s > 0.0,
            "natural-language CJK question should recall matching field, got {}",
            s
        );
    }

    #[test]
    fn test_score_mixed_cjk_english() {
        let s = score_match_v3(
            "PostgreSQL数据库",
            &[(4.0, "本项目数据库使用 PostgreSQL")],
        );
        assert_eq!(s, 8.0); // both "postgresql" and "数据库" match
    }

    #[test]
    fn test_score_cjk_unrelated_is_zero() {
        let s = score_match_v3("花园里的玫瑰花", &[(4.0, "本项目数据库使用 PostgreSQL")]);
        assert_eq!(s, 0.0);
    }
}
