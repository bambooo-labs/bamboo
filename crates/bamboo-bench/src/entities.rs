// SPDX-License-Identifier: Elastic-2.0
//! Rule-based entity extraction for the benchmark (`--entities`).
//!
//! LongMemEval's raw transcripts carry no entities, so graph expansion has
//! nothing to follow. This step links each document to the names it
//! mentions, so `memory.recall` can reach facts about the same person,
//! place or product in other sessions. It is deliberately simple and needs
//! no model: a name is a run of capitalised words (up to four), matched
//! case-insensitively. A capitalised word at the start of a sentence counts
//! only when the same question's documents also capitalise it mid-sentence,
//! which keeps "The", "Thanks" and "Can" out. Only names found in at least
//! two documents are kept, since a name in one document links nothing.

use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Words never taken as names, though they are often capitalised.
const STOP: &[&str] = &[
    "i",
    "i'm",
    "i've",
    "i'd",
    "i'll",
    "a",
    "an",
    "the",
    "my",
    "and",
    "but",
    "or",
    "so",
    "if",
    "also",
    "ok",
    "okay",
    "yes",
    "no",
    "hi",
    "hey",
    "hello",
    "thanks",
    "thank",
    "please",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
    "mr",
    "mrs",
    "ms",
    "dr",
];

/// Most words in one name.
const MAX_WORDS: usize = 4;

/// The names each document mentions (lowercased, sorted), for documents
/// of one question.
pub fn extract(docs: &[&str]) -> Vec<Vec<String>> {
    let stop: HashSet<&str> = STOP.iter().copied().collect();
    let parsed: Vec<Vec<Vec<Word>>> = docs.iter().map(|d| sentences(d)).collect();
    // Words capitalised somewhere other than a sentence start.
    let mut mid: HashSet<String> = HashSet::new();
    for doc in &parsed {
        for s in doc {
            for w in s.iter().skip(1) {
                if w.cap {
                    mid.insert(w.text.to_lowercase());
                }
            }
        }
    }
    let per_doc: Vec<BTreeSet<String>> = parsed
        .iter()
        .map(|doc| {
            let mut names = BTreeSet::new();
            for s in doc {
                let mut run: Vec<String> = Vec::new();
                for (i, w) in s.iter().enumerate() {
                    let lw = w.text.to_lowercase();
                    let ok = w.cap && !stop.contains(lw.as_str()) && (i > 0 || mid.contains(&lw));
                    if !ok || run.len() == MAX_WORDS {
                        flush(&mut run, &mut names);
                    }
                    if ok {
                        run.push(lw);
                    }
                    if w.breaks {
                        flush(&mut run, &mut names);
                    }
                }
                flush(&mut run, &mut names);
            }
            names
        })
        .collect();
    let mut df: BTreeMap<&str, usize> = BTreeMap::new();
    for names in &per_doc {
        for n in names {
            *df.entry(n.as_str()).or_default() += 1;
        }
    }
    per_doc
        .iter()
        .map(|names| {
            names
                .iter()
                .filter(|n| df.get(n.as_str()).copied().unwrap_or(0) >= 2)
                .cloned()
                .collect()
        })
        .collect()
}

fn flush(run: &mut Vec<String>, names: &mut BTreeSet<String>) {
    if !run.is_empty() {
        names.insert(run.join(" "));
        run.clear();
    }
}

struct Word {
    text: String,
    /// Starts with a capital letter.
    cap: bool,
    /// Followed by punctuation, which ends any name.
    breaks: bool,
}

/// Sentences as lists of words. A line break ends a sentence, as do `.`,
/// `!`, `?`, `:` and `;`. Words keep inner apostrophes and hyphens; a
/// possessive `'s` is dropped.
fn sentences(text: &str) -> Vec<Vec<Word>> {
    let mut out = Vec::new();
    for line in text.lines() {
        sentences_of_line(line, &mut out);
    }
    out
}

fn sentences_of_line(line: &str, out: &mut Vec<Vec<Word>>) {
    let mut cur: Vec<Word> = Vec::new();
    for raw in line.split_whitespace() {
        let ends = raw.ends_with(['.', '!', '?', ':', ';']);
        let w = raw.trim_matches(|c: char| !c.is_alphanumeric());
        let w = w
            .strip_suffix("'s")
            .or_else(|| w.strip_suffix("’s"))
            .unwrap_or(w);
        if !w.is_empty() {
            let cap = w.chars().next().is_some_and(char::is_uppercase)
                && w.chars().any(char::is_alphabetic);
            let breaks = raw.ends_with(|c: char| !c.is_alphanumeric());
            cur.push(Word {
                text: w.to_string(),
                cap,
                breaks,
            });
        }
        if w.is_empty() {
            // Punctuation alone (a dash, a bullet) ends a name, not the sentence.
            if let Some(last) = cur.last_mut() {
                last.breaks = true;
            }
        }
        if ends && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_shared_by_two_documents_are_kept() {
        let docs = [
            "My friend Emma showed me how to make a Negroni at Bar Basso.",
            "Emma came over again. We made two more negronis.",
            "The weather was nice. Thanks for the tips!",
        ];
        let e = extract(&docs);
        assert_eq!(e[0], vec!["emma"]);
        // Sentence-initial "Emma" counts: it is capitalised mid-sentence elsewhere.
        assert_eq!(e[1], vec!["emma"]);
        // "The" and "Thanks" start sentences only; "Bar Basso" is in one document.
        assert!(e[2].is_empty());
    }

    #[test]
    fn runs_of_capitalised_words_are_one_name() {
        let docs = [
            "I flew United Airlines to New York City last week, and I'm back.",
            "My status on United Airlines is Gold now; New York City was fun.",
        ];
        let e = extract(&docs);
        assert_eq!(e[0], vec!["new york city", "united airlines"]);
        assert_eq!(e[1], vec!["new york city", "united airlines"]);
    }

    #[test]
    fn possessives_stop_words_and_punctuation() {
        let docs = [
            "We went to Priya's place - Tom, Priya and I. On Monday!",
            "Tom said Priya would host on Monday.",
        ];
        let e = extract(&docs);
        assert_eq!(e[0], vec!["priya", "tom"]);
        assert_eq!(e[1], vec!["priya", "tom"]);
        assert!(extract(&[]).is_empty());
        assert_eq!(extract(&["", "..."]), vec![Vec::<String>::new(), vec![]]);
    }

    #[test]
    fn a_line_break_ends_a_sentence() {
        // "Sure" and "Here" start lines only, and names on consecutive lines
        // stay apart.
        let docs = [
            "Sure\nHere is a plan for Emma\nTom\n- Ask Emma about it",
            "Sure\nHere you go, Tom and Emma agreed.",
        ];
        let e = extract(&docs);
        assert_eq!(e[0], vec!["emma", "tom"]);
        assert_eq!(e[1], vec!["emma", "tom"]);
    }
}
