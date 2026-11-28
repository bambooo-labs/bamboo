// SPDX-License-Identifier: Elastic-2.0
//! openCypher lexer.

use bamboo_core::error::{BambooError, Result};

/// Token kinds. Keywords are lexed as [`Tok::Ident`] and matched
/// case-insensitively by the parser; backtick-quoted names are
/// [`Tok::Quoted`] and never treated as keywords.
#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Ident(String),
    Quoted(String),
    Int(i64),
    Float(f64),
    Str(String),
    Param(String),
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Dot,
    DotDot,
    Colon,
    Semicolon,
    Pipe,
    Star,
    Plus,
    PlusEq,
    Minus,
    Slash,
    Percent,
    Caret,
    Eq,
    Neq,
    Lt,
    Gt,
    Le,
    Ge,
    Eof,
}

/// A token with its 1-based source position.
#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub tok: Tok,
    pub line: usize,
    pub col: usize,
    /// Byte offset of the token start.
    pub offset: usize,
}

fn err(line: usize, col: usize, msg: impl Into<String>) -> BambooError {
    BambooError::Syntax {
        line,
        column: col,
        message: msg.into(),
    }
}

/// Maximum accepted query size.
pub const MAX_QUERY_BYTES: usize = 1 << 20;

/// Tokenize a query.
pub fn lex(src: &str) -> Result<Vec<Token>> {
    if src.len() > MAX_QUERY_BYTES {
        return Err(BambooError::ResourceLimit(format!(
            "query exceeds {MAX_QUERY_BYTES} bytes"
        )));
    }
    let chars: Vec<(usize, char)> = src.char_indices().collect();
    let mut out = Vec::new();
    let (mut i, mut line, mut col) = (0usize, 1usize, 1usize);
    let peek = |j: usize| chars.get(j).map(|c| c.1);
    while i < chars.len() {
        let (off, c) = chars[i];
        let (tl, tc) = (line, col);
        let adv = |n: usize, i: &mut usize, col: &mut usize| {
            *i += n;
            *col += n;
        };
        if c == '\n' {
            i += 1;
            line += 1;
            col = 1;
            continue;
        }
        if c.is_whitespace() {
            adv(1, &mut i, &mut col);
            continue;
        }
        // Comments
        if c == '/' && peek(i + 1) == Some('/') {
            while i < chars.len() && chars[i].1 != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && peek(i + 1) == Some('*') {
            i += 2;
            col += 2;
            loop {
                match peek(i) {
                    None => return Err(err(tl, tc, "unterminated block comment")),
                    Some('*') if peek(i + 1) == Some('/') => {
                        i += 2;
                        col += 2;
                        break;
                    }
                    Some('\n') => {
                        i += 1;
                        line += 1;
                        col = 1;
                    }
                    Some(_) => {
                        i += 1;
                        col += 1;
                    }
                }
            }
            continue;
        }
        let push = |tok: Tok, out: &mut Vec<Token>| {
            out.push(Token {
                tok,
                line: tl,
                col: tc,
                offset: off,
            })
        };
        // Identifiers / keywords
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while let Some(ch) = peek(i) {
                if ch.is_alphanumeric() || ch == '_' {
                    i += 1;
                } else {
                    break;
                }
            }
            let s: String = chars[start..i].iter().map(|x| x.1).collect();
            col += i - start;
            push(Tok::Ident(s), &mut out);
            continue;
        }
        if c == '`' {
            let mut s = String::new();
            i += 1;
            col += 1;
            loop {
                match peek(i) {
                    None => return Err(err(tl, tc, "unterminated quoted identifier")),
                    Some('`') if peek(i + 1) == Some('`') => {
                        s.push('`');
                        i += 2;
                        col += 2;
                    }
                    Some('`') => {
                        i += 1;
                        col += 1;
                        break;
                    }
                    Some(ch) => {
                        if ch == '\n' {
                            line += 1;
                            col = 0;
                        }
                        s.push(ch);
                        i += 1;
                        col += 1;
                    }
                }
            }
            if s.is_empty() {
                return Err(err(tl, tc, "empty quoted identifier"));
            }
            push(Tok::Quoted(s), &mut out);
            continue;
        }
        // Parameters
        if c == '$' {
            let start = i + 1;
            let mut j = start;
            while let Some(ch) = peek(j) {
                if ch.is_alphanumeric() || ch == '_' {
                    j += 1;
                } else {
                    break;
                }
            }
            if j == start {
                return Err(err(tl, tc, "expected parameter name after `$`"));
            }
            let s: String = chars[start..j].iter().map(|x| x.1).collect();
            col += j - i;
            i = j;
            push(Tok::Param(s), &mut out);
            continue;
        }
        // Numbers (a leading `.` followed by a digit is not a number here; `..` ranges matter)
        if c.is_ascii_digit() {
            let start = i;
            let mut is_float = false;
            while let Some(ch) = peek(i) {
                if ch.is_ascii_digit() {
                    i += 1;
                } else if ch == '.' && !is_float && peek(i + 1).is_some_and(|d| d.is_ascii_digit())
                {
                    is_float = true;
                    i += 1;
                } else if (ch == 'e' || ch == 'E')
                    && (peek(i + 1).is_some_and(|d| d.is_ascii_digit())
                        || (matches!(peek(i + 1), Some('-') | Some('+'))
                            && peek(i + 2).is_some_and(|d| d.is_ascii_digit())))
                {
                    is_float = true;
                    i += 2;
                } else {
                    break;
                }
            }
            let s: String = chars[start..i].iter().map(|x| x.1).collect();
            col += i - start;
            let tok = if is_float {
                Tok::Float(
                    s.parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite())
                        .ok_or_else(|| err(tl, tc, format!("invalid float `{s}`")))?,
                )
            } else {
                Tok::Int(
                    s.parse()
                        .map_err(|_| err(tl, tc, format!("integer `{s}` out of range")))?,
                )
            };
            push(tok, &mut out);
            continue;
        }
        // Strings
        if c == '\'' || c == '"' {
            let q = c;
            let mut s = String::new();
            i += 1;
            col += 1;
            loop {
                match peek(i) {
                    None => return Err(err(tl, tc, "unterminated string literal")),
                    Some(ch) if ch == q => {
                        i += 1;
                        col += 1;
                        break;
                    }
                    Some('\\') => {
                        let e = peek(i + 1).ok_or_else(|| err(tl, tc, "dangling escape"))?;
                        let r = match e {
                            'n' => '\n',
                            't' => '\t',
                            'r' => '\r',
                            '0' => '\0',
                            '\\' => '\\',
                            '\'' => '\'',
                            '"' => '"',
                            'u' => {
                                let hex: String = (0..4).filter_map(|k| peek(i + 2 + k)).collect();
                                // `from_str_radix` would also accept a sign
                                // (`\u+041`), so require exactly 4 hex digits.
                                let cp = (hex.len() == 4
                                    && hex.chars().all(|h| h.is_ascii_hexdigit()))
                                .then(|| u32::from_str_radix(&hex, 16).ok())
                                .flatten()
                                .and_then(char::from_u32)
                                .ok_or_else(|| err(line, col, "invalid \\u escape"))?;
                                i += 4;
                                col += 4;
                                cp
                            }
                            other => {
                                return Err(err(line, col, format!("unknown escape `\\{other}`")))
                            }
                        };
                        s.push(r);
                        i += 2;
                        col += 2;
                    }
                    Some(ch) => {
                        if ch == '\n' {
                            line += 1;
                            col = 0;
                        }
                        s.push(ch);
                        i += 1;
                        col += 1;
                    }
                }
            }
            push(Tok::Str(s), &mut out);
            continue;
        }
        // Punctuation
        let two = (c, peek(i + 1));
        let (tok, n) = match two {
            ('.', Some('.')) => (Tok::DotDot, 2),
            ('+', Some('=')) => (Tok::PlusEq, 2),
            ('<', Some('>')) => (Tok::Neq, 2),
            ('!', Some('=')) => (Tok::Neq, 2),
            ('<', Some('=')) => (Tok::Le, 2),
            ('>', Some('=')) => (Tok::Ge, 2),
            ('(', _) => (Tok::LParen, 1),
            (')', _) => (Tok::RParen, 1),
            ('[', _) => (Tok::LBracket, 1),
            (']', _) => (Tok::RBracket, 1),
            ('{', _) => (Tok::LBrace, 1),
            ('}', _) => (Tok::RBrace, 1),
            (',', _) => (Tok::Comma, 1),
            ('.', _) => (Tok::Dot, 1),
            (':', _) => (Tok::Colon, 1),
            (';', _) => (Tok::Semicolon, 1),
            ('|', _) => (Tok::Pipe, 1),
            ('*', _) => (Tok::Star, 1),
            ('+', _) => (Tok::Plus, 1),
            ('-', _) => (Tok::Minus, 1),
            ('/', _) => (Tok::Slash, 1),
            ('%', _) => (Tok::Percent, 1),
            ('^', _) => (Tok::Caret, 1),
            ('=', _) => (Tok::Eq, 1),
            ('<', _) => (Tok::Lt, 1),
            ('>', _) => (Tok::Gt, 1),
            (other, _) => return Err(err(tl, tc, format!("unexpected character `{other}`"))),
        };
        i += n;
        col += n;
        push(tok, &mut out);
    }
    out.push(Token {
        tok: Tok::Eof,
        line,
        col,
        offset: src.len(),
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<Tok> {
        lex(s).unwrap().into_iter().map(|t| t.tok).collect()
    }

    #[test]
    fn lexes_pattern_and_literals() {
        assert_eq!(
            toks("MATCH (n:Fact {k: $p})-[r:T*1..3]->(m) RETURN 1.5, 'it''s'"),
            vec![
                Tok::Ident("MATCH".into()),
                Tok::LParen,
                Tok::Ident("n".into()),
                Tok::Colon,
                Tok::Ident("Fact".into()),
                Tok::LBrace,
                Tok::Ident("k".into()),
                Tok::Colon,
                Tok::Param("p".into()),
                Tok::RBrace,
                Tok::RParen,
                Tok::Minus,
                Tok::LBracket,
                Tok::Ident("r".into()),
                Tok::Colon,
                Tok::Ident("T".into()),
                Tok::Star,
                Tok::Int(1),
                Tok::DotDot,
                Tok::Int(3),
                Tok::RBracket,
                Tok::Minus,
                Tok::Gt,
                Tok::LParen,
                Tok::Ident("m".into()),
                Tok::RParen,
                Tok::Ident("RETURN".into()),
                Tok::Float(1.5),
                Tok::Comma,
                Tok::Str("it".into()),
                Tok::Str("s".into()),
                Tok::Eof
            ]
        );
    }

    #[test]
    fn strings_escapes_comments_quoted() {
        assert_eq!(
            toks("// c\n\"a\\n\\u00e9\" /* x\n y */ `we ird` <> != <= += 1e3"),
            vec![
                Tok::Str("a\né".into()),
                Tok::Quoted("we ird".into()),
                Tok::Neq,
                Tok::Neq,
                Tok::Le,
                Tok::PlusEq,
                Tok::Float(1000.0),
                Tok::Eof
            ]
        );
    }

    #[test]
    fn reports_positions() {
        let e = lex("MATCH (n)\n  RETURN 'oops").unwrap_err();
        assert!(
            matches!(
                e,
                BambooError::Syntax {
                    line: 2,
                    column: 10,
                    ..
                }
            ),
            "{e:?}"
        );
        assert!(lex("RETURN #").is_err());
        assert!(lex("RETURN 99999999999999999999").is_err());
        assert!(lex("RETURN $").is_err());
    }
}
