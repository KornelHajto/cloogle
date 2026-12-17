//! A tokenizer for text full of identifiers: words are runs of letters and digits, lowercased.
//! A word with inner case or digit boundaries is also split, keeping the whole word, so
//! `ByteBuddy` yields `bytebuddy`, `byte`, `buddy`, and `ABC123` yields `abc123`, `abc`, `123`.
//! `_ . / -` separate words, but words joined by single `_ - .` are also kept as a compound:
//! `load_config.yaml` yields `load_config.yaml`, `load`, `config`, `yaml`, so an
//! exact identifier, path piece or version (`1.4.6`) matches as one rare term.

use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

pub const NAME: &str = "ident";

/// Longer runs are hashes, base64 and the like: noise that only bloats the term dictionary.
const MAX_WORD_BYTES: usize = 40;
const MAX_COMPOUND_BYTES: usize = 64;
const JOINERS: &[u8] = b"_-.";

#[derive(Clone, Default)]
pub struct IdentTokenizer {
    tokens: Vec<Token>,
}

pub struct IdentStream<'a> {
    tokens: &'a mut [Token],
    next: usize,
}

impl Tokenizer for IdentTokenizer {
    type TokenStream<'a> = IdentStream<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> IdentStream<'a> {
        self.tokens.clear();
        tokenize(text, &mut self.tokens);
        IdentStream { tokens: &mut self.tokens, next: 0 }
    }
}

impl TokenStream for IdentStream<'_> {
    fn advance(&mut self) -> bool {
        self.next += 1;
        self.next <= self.tokens.len()
    }

    fn token(&self) -> &Token {
        &self.tokens[self.next - 1]
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.tokens[self.next - 1]
    }
}

pub fn tokenize(text: &str, out: &mut Vec<Token>) {
    let words: Vec<(usize, usize)> =
        words(text).filter(|(from, to)| to - from <= MAX_WORD_BYTES).collect();
    let mut position = 0;
    let mut i = 0;
    while i < words.len() {
        // Words joined by single `_ - .` form a compound, indexed as a whole before its words.
        let mut j = i + 1;
        while j < words.len()
            && words[j].0 == words[j - 1].1 + 1
            && JOINERS.contains(&text.as_bytes()[words[j - 1].1])
        {
            j += 1;
        }
        let (from, to) = (words[i].0, words[j - 1].1);
        if j - i > 1 && to - from <= MAX_COMPOUND_BYTES {
            emit(text, from, to, position, out);
        }
        for &(from, to) in &words[i..j] {
            let parts = parts(&text[from..to]);
            emit(text, from, to, position, out);
            if parts.len() > 1 {
                for (k, &(a, b)) in parts.iter().enumerate() {
                    emit(text, from + a, from + b, position + k, out);
                }
            }
            position += parts.len();
        }
        i = j;
    }
}

fn emit(text: &str, from: usize, to: usize, position: usize, out: &mut Vec<Token>) {
    let word = &text[from..to];
    if word.chars().nth(1).is_some() {
        out.push(Token {
            offset_from: from,
            offset_to: to,
            position,
            text: word.to_lowercase(),
            position_length: 1,
        });
    }
}

/// Byte ranges of the runs of alphanumeric characters.
fn words(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut it = text.char_indices().peekable();
    std::iter::from_fn(move || {
        let (from, _) = it.by_ref().find(|(_, c)| c.is_alphanumeric())?;
        let mut to = text.len();
        while let Some(&(i, c)) = it.peek() {
            if !c.is_alphanumeric() {
                to = i;
                break;
            }
            it.next();
        }
        Some((from, to))
    })
}

/// Splits a word at lower→Upper (`byteBuddy`), at the end of an acronym (`HTTPServer`) and
/// between letters and digits (`java25`).
fn parts(word: &str) -> Vec<(usize, usize)> {
    let chars: Vec<(usize, char)> = word.char_indices().collect();
    let mut out = Vec::new();
    let mut start = 0;
    for k in 1..chars.len() {
        let (i, c) = chars[k];
        let p = chars[k - 1].1;
        let next_lower = chars.get(k + 1).is_some_and(|&(_, n)| n.is_lowercase());
        let split = (p.is_lowercase() && c.is_uppercase())
            || (p.is_uppercase() && c.is_uppercase() && next_lower)
            || (p.is_numeric() != c.is_numeric());
        if split {
            out.push((start, i));
            start = i;
        }
    }
    out.push((start, word.len()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(s: &str) -> Vec<String> {
        let mut v = Vec::new();
        tokenize(s, &mut v);
        v.into_iter().map(|t| t.text).collect()
    }

    #[test]
    fn splits_identifiers() {
        assert_eq!(texts("ByteBuddy"), ["bytebuddy", "byte", "buddy"]);
        assert_eq!(texts("load_config.yaml"), ["load_config.yaml", "load", "config", "yaml"]);
        assert_eq!(texts("HTTPServer PROJ-123"), ["httpserver", "http", "server", "proj-123", "proj", "123"]);
        assert_eq!(texts("a/b-c d"), ["b-c"]);
        assert_eq!(texts("v1.4.6, done. Next"), ["v1.4.6", "v1", "done", "next"]);
        assert_eq!(texts("java25"), ["java25", "java", "25"]);
        assert_eq!(texts("a b é Árvíztűrő"), ["árvíztűrő"]);
        assert!(texts(&"x".repeat(41)).is_empty());
    }

    #[test]
    fn offsets_point_at_the_original_text() {
        let s = "fix ByteBuddy";
        let mut v = Vec::new();
        tokenize(s, &mut v);
        assert_eq!(&s[v[2].offset_from..v[2].offset_to], "Byte");
    }
}
