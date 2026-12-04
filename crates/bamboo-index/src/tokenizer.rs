// SPDX-License-Identifier: Elastic-2.0
//! Unicode-aware lowercase tokenizer with English stopword removal and
//! Snowball English stemming.
//!
//! Technical tokens keep inner `_`, `-` and `.` (`checkout-api`, `err_504`,
//! `v1.2`), while those characters are trimmed from token edges. Only tokens
//! made entirely of ASCII letters are stemmed (`deployments` → `deploy`), so
//! identifiers, numbers, versions and non-ASCII words are indexed as written.
//! (Words of other languages written in plain ASCII letters are stemmed too.)
//!
//! The same analysis runs at index and query time. Any change to it must bump
//! [`TOKEN_VERSION`], which makes the writer rebuild the keyword index once;
//! until then, queries use the analysis the index was built with
//! ([`tokenize_version`]).

use rust_stemmers::{Algorithm, Stemmer};
use std::borrow::Cow;
use std::sync::OnceLock;

/// Version of the analysis below, stored at `FTS/version`. Stores written with
/// an older version have their `FT/`, `FT$/` and `FTS/stats` entries rebuilt
/// when a writer opens them.
///
/// 1: lowercase and stopwords. 2: adds Snowball English stemming.
pub const TOKEN_VERSION: u32 = 2;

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

fn stemmer() -> &'static Stemmer {
    static STEMMER: OnceLock<Stemmer> = OnceLock::new();
    STEMMER.get_or_init(|| Stemmer::create(Algorithm::English))
}

/// Snowball English stem of a lowercase token made only of ASCII letters;
/// any other token, or one the stemmer leaves alone, is returned as is
/// without a new allocation.
pub fn stem(mut token: String) -> String {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_lowercase()) {
        return token;
    }
    // A stem that only drops a suffix comes back borrowed from the token:
    // shorten the token in place instead of copying it.
    let keep = match stemmer().stem(&token) {
        Cow::Owned(s) if !s.is_empty() => return s,
        Cow::Borrowed(s) if !s.is_empty() && s.as_ptr() == token.as_ptr() => s.len(),
        Cow::Borrowed(s) if !s.is_empty() => return s.to_string(),
        _ => token.len(),
    };
    token.truncate(keep);
    token
}

/// Tokenize `text` into lowercase, stemmed terms, dropping stopwords.
pub fn tokenize(text: &str) -> Vec<String> {
    tokenize_version(text, TOKEN_VERSION)
}

/// Tokenize with the analysis of an index built at `version` (1: no
/// stemming), so a query matches the terms actually stored.
pub fn tokenize_version(text: &str, version: u32) -> Vec<String> {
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
        out.push(if version >= 2 { stem(lower) } else { lower });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_1_analysis_does_not_stem() {
        assert_eq!(
            tokenize_version("Deployments of checkout-api", 1),
            vec!["deployments", "checkout-api"]
        );
        assert_eq!(
            tokenize_version("Deployments of checkout-api", TOKEN_VERSION),
            tokenize("Deployments of checkout-api")
        );
        assert_eq!(tokenize("Deployments"), vec!["deploy"]);
    }

    #[test]
    fn stopwords_are_sorted_for_binary_search() {
        let mut s = STOPWORDS.to_vec();
        s.sort_unstable();
        assert_eq!(s, STOPWORDS.to_vec());
    }

    #[test]
    fn keeps_technical_tokens() {
        let t = tokenize("Alex increased checkout-api timeout to 30 seconds after ERR_504.");
        assert_eq!(
            t,
            vec![
                "alex",
                "increas",
                "checkout-api",
                "timeout",
                "30",
                "second",
                "after",
                "err_504"
            ]
        );
        assert_eq!(t.len(), 8);
    }

    #[test]
    fn unicode_and_punctuation() {
        assert_eq!(tokenize("Größe: ÜBER—alles!"), vec!["größe", "über", "all"]);
        assert_eq!(tokenize("--- ... ___"), Vec::<String>::new());
        assert_eq!(tokenize("svc/v1.2/path"), vec!["svc", "v1.2", "path"]);
        assert!(tokenize("").is_empty());
    }

    #[test]
    fn stems_plain_words_only() {
        // Inflections of one word share a term at index and query time.
        assert_eq!(tokenize("deployments"), tokenize("deploy"));
        assert_eq!(tokenize("Deploying"), tokenize("deployed"));
        assert_eq!(tokenize("running runs"), vec!["run", "run"]);
        // Identifiers, numbers, versions and non-ASCII words are untouched.
        assert_eq!(
            tokenize("payments-api err_504 v1.2 2024 größe"),
            vec!["payments-api", "err_504", "v1.2", "2024", "größe"]
        );
        assert_eq!(stem(String::new()), "");
        assert_eq!(stem("caf\u{e9}s".into()), "caf\u{e9}s");
        assert_eq!(stem("deployments".into()), "deploy");
        assert_eq!(stem("running".into()), "run");
        assert_eq!(stem("news".into()), "news");
    }

    #[test]
    fn tokens_never_contain_slash_or_nul() {
        for t in tokenize("a/b\0c d\te/f") {
            assert!(!t.contains('/') && !t.contains('\0'));
        }
    }
}
