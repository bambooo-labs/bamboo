// SPDX-License-Identifier: Elastic-2.0
//! Unicode-aware lowercase tokenizer with English stopword removal.
//!
//! Technical tokens keep inner `_`, `-` and `.` (`checkout-api`, `err_504`,
//! `v1.2`), while those characters are trimmed from token edges.

/// Lucene's classic English stopword set.
pub const STOPWORDS: [&str; 33] = [
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is", "it",
    "no", "not", "of", "on", "or", "such", "that", "the", "their", "then", "there", "these",
    "they", "this", "to", "was", "will", "with",
];

/// Maximum token length in bytes (longer tokens are dropped).
pub const MAX_TERM_LEN: usize = 128;

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-' || c == '.'
}

fn is_edge_char(c: char) -> bool {
    c == '_' || c == '-' || c == '.'
}

pub fn is_stopword(t: &str) -> bool {
    STOPWORDS.binary_search(&t).is_ok()
}

/// Tokenize `text` into lowercase terms, dropping stopwords.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| !is_word_char(c)) {
        let trimmed = raw.trim_matches(is_edge_char);
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if lower.len() > MAX_TERM_LEN || is_stopword(&lower) {
            continue;
        }
        out.push(lower);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopwords_are_sorted_for_binary_search() {
        let mut s = STOPWORDS.to_vec();
        s.sort_unstable();
        assert_eq!(s, STOPWORDS.to_vec());
    }

    #[test]
    fn keeps_technical_tokens() {
        let t = tokenize("Arun increased checkout-api timeout to 30 seconds after ERR_504.");
        assert_eq!(
            t,
            vec![
                "arun",
                "increased",
                "checkout-api",
                "timeout",
                "30",
                "seconds",
                "after",
                "err_504"
            ]
        );
        assert_eq!(t.len(), 8);
    }

    #[test]
    fn unicode_and_punctuation() {
        assert_eq!(
            tokenize("Größe: ÜBER—alles!"),
            vec!["größe", "über", "alles"]
        );
        assert_eq!(tokenize("--- ... ___"), Vec::<String>::new());
        assert_eq!(tokenize("svc/v1.2/path"), vec!["svc", "v1.2", "path"]);
        assert!(tokenize("").is_empty());
    }

    #[test]
    fn tokens_never_contain_slash_or_nul() {
        for t in tokenize("a/b\0c d\te/f") {
            assert!(!t.contains('/') && !t.contains('\0'));
        }
    }
}
