// SPDX-License-Identifier: Elastic-2.0
//! Split long memories into overlapping pieces for embedding.
//!
//! One vector for a long session blurs the facts near its end, and models
//! silently cut text past their context. Each piece gets its own vector and
//! a memory scores by its best piece. Pieces end at a paragraph, line,
//! sentence or word boundary where one falls in the second half of the
//! window, and repeat the end of the previous piece so a fact split across
//! the boundary is whole in one of them. Sizes use the same estimate as the
//! token budget: four bytes per token.

/// Target piece size in estimated tokens.
pub const PIECE_TOKENS: usize = 512;
/// Tokens repeated from the end of the previous piece.
pub const PIECE_OVERLAP_TOKENS: usize = 64;
/// Most pieces per memory; text past the last piece is not embedded.
pub const MAX_PIECES: usize = 64;

const BYTES_PER_TOKEN: usize = 4;

/// Split `text` into at most [`MAX_PIECES`] pieces of about `max_tokens`
/// tokens, each repeating about `overlap_tokens` from the one before.
/// Text that fits in one piece comes back whole, trimmed.
pub fn split_pieces(text: &str, max_tokens: usize, overlap_tokens: usize) -> Vec<&str> {
    let text = text.trim();
    let max = max_tokens.max(1) * BYTES_PER_TOKEN;
    let overlap = (overlap_tokens * BYTES_PER_TOKEN).min(max / 2);
    if text.len() <= max {
        return vec![text];
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < text.len() && out.len() < MAX_PIECES {
        let hard_end = floor_boundary(text, (start + max).min(text.len()));
        let end = if hard_end == text.len() {
            hard_end
        } else {
            soft_end(text, start + max / 2, hard_end)
        };
        let piece = text[start..end].trim();
        if !piece.is_empty() {
            out.push(piece);
        }
        if end >= text.len() {
            break;
        }
        // Step back for the overlap, then forward to the start of a word.
        let back = floor_boundary(text, end.saturating_sub(overlap).max(start + 1));
        start = match text[back..end].find(char::is_whitespace) {
            Some(i) if overlap > 0 => back + i,
            _ => end,
        };
        start = ceil_boundary(text, start);
    }
    out
}

/// The best place to cut in `text[from..to]`: after the last paragraph
/// break, else line break, sentence end or space; `to` if there is none.
fn soft_end(text: &str, from: usize, to: usize) -> usize {
    let from = ceil_boundary(text, from.min(to));
    let window = &text[from..to];
    for sep in ["\n\n", "\n", ". ", "? ", "! ", " "] {
        if let Some(i) = window.rfind(sep) {
            return from + i + sep.len();
        }
    }
    to
}

fn floor_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn short_text_is_one_piece() {
        assert_eq!(split_pieces("  one fact  ", 512, 64), ["one fact"]);
        assert_eq!(split_pieces("", 512, 64), [""]);
    }

    #[test]
    fn long_text_splits_at_sentences_with_overlap() {
        let sentences: Vec<String> = (0..40)
            .map(|i| format!("Sentence number {i:02} says something useful."))
            .collect();
        let text = sentences.join(" ");
        let pieces = split_pieces(&text, 64, 8);
        assert!(pieces.len() > 3, "{}", pieces.len());
        for p in &pieces {
            assert!(p.len() <= 64 * 4, "{}", p.len());
        }
        // Every sentence is whole in at least one piece.
        for s in &sentences {
            assert!(pieces.iter().any(|p| p.contains(s.as_str())), "{s}");
        }
        // Cuts land after a sentence, and pieces overlap.
        assert!(pieces[0].ends_with('.'), "{}", pieces[0]);
        let tail = &pieces[0][pieces[0].len() - 10..];
        assert!(pieces[1].contains(tail), "{} / {}", pieces[0], pieces[1]);
        assert!(pieces
            .last()
            .unwrap()
            .ends_with("39 says something useful."));
    }

    #[test]
    fn paragraphs_win_over_sentences() {
        let text = format!("{}\n\n{}", "a. ".repeat(30), "b ".repeat(30));
        let pieces = split_pieces(&text, 30, 0);
        assert!(
            pieces[0].ends_with('.') && !pieces[0].contains('b'),
            "{pieces:?}"
        );
    }

    #[test]
    fn caps_the_number_of_pieces() {
        let text = "word ".repeat(100_000);
        assert_eq!(split_pieces(&text, 8, 2).len(), MAX_PIECES);
    }

    proptest! {
        #[test]
        fn never_panics_and_covers_the_text(s in "\\PC{0,3000}", max in 1usize..200, ov in 0usize..100) {
            let pieces = split_pieces(&s, max, ov);
            prop_assert!(!pieces.is_empty());
            prop_assert!(pieces.len() <= MAX_PIECES);
            for p in &pieces {
                prop_assert!(p.len() <= max * BYTES_PER_TOKEN || pieces.len() == 1);
            }
            // Without the cap, every non-space character is in some piece.
            if pieces.len() < MAX_PIECES {
                let total: usize = s.split_whitespace().map(str::len).sum();
                let covered: usize = pieces.iter().map(|p| p.split_whitespace().map(str::len).sum::<usize>()).sum();
                prop_assert!(covered >= total);
            }
        }
    }
}
