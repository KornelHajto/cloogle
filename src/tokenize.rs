//! A tokenizer for text full of identifiers: words are runs of letters and digits, lowercased.
//! A word with inner case or digit boundaries is also split, keeping the whole word, so
//! `ByteBuddy` yields `bytebuddy`, `byte`, `buddy`, and `ABC123` yields `abc123`, `abc`, `123`.
//! `_ . / -` separate words, but words joined by single `_ - .` are also kept as a compound:
//! `load_config.yaml` yields `load_config.yaml`, `load`, `config`, `yaml`, so an
//! exact identifier, path piece or version (`1.4.6`) matches as one rare term.
//!
//! It runs on every indexed turn and on every snippet, so it is written for speed: bytes are
//! scanned with an ASCII fast path, and token strings are reused between calls.

use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

pub const NAME: &str = "ident";

/// Longer runs are hashes, base64 and the like: noise that only bloats the term dictionary.
const MAX_WORD_BYTES: usize = 40;
const MAX_COMPOUND_BYTES: usize = 64;
const JOINERS: &[u8] = b"_-.";

#[derive(Default)]
pub struct IdentTokenizer {
    /// Scratch space: `tokens[..len]` are the current text's tokens; the rest keep their
    /// allocations for the next text.
    tokens: Vec<Token>,
    scratch: Scratch,
}

/// tantivy clones the tokenizer per indexing thread and per snippet: the clone needs no copy of
/// the scratch space.
impl Clone for IdentTokenizer {
    fn clone(&self) -> Self {
        IdentTokenizer::default()
    }
}

pub struct IdentStream<'a> {
    tokens: &'a mut [Token],
    next: usize,
}

impl Tokenizer for IdentTokenizer {
    type TokenStream<'a> = IdentStream<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> IdentStream<'a> {
        let len = fill(text, &mut self.tokens, &mut self.scratch);
        IdentStream { tokens: &mut self.tokens[..len], next: 0 }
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
    let len = fill(text, out, &mut Scratch::default());
    out.truncate(len);
}

#[derive(Default)]
struct Scratch {
    words: Vec<(usize, usize)>,
    parts: Vec<(usize, usize)>,
}

/// Writes the tokens of `text` into `tokens[..n]`, reusing the strings already there, and
/// returns n.
fn fill(text: &str, tokens: &mut Vec<Token>, scratch: &mut Scratch) -> usize {
    let Scratch { words, parts } = scratch;
    words.clear();
    word_ranges(text, words);
    words.retain(|(from, to)| to - from <= MAX_WORD_BYTES);
    let bytes = text.as_bytes();
    let mut n = 0;
    let mut position = 0;
    let mut i = 0;
    while i < words.len() {
        // Words joined by single `_ - .` form a compound, indexed as a whole before its words.
        let mut j = i + 1;
        while j < words.len()
            && words[j].0 == words[j - 1].1 + 1
            && JOINERS.contains(&bytes[words[j - 1].1])
        {
            j += 1;
        }
        let (from, to) = (words[i].0, words[j - 1].1);
        if j - i > 1 && to - from <= MAX_COMPOUND_BYTES {
            emit(text, from, to, position, tokens, &mut n);
        }
        for &(from, to) in &words[i..j] {
            split(&text[from..to], parts);
            emit(text, from, to, position, tokens, &mut n);
            if parts.len() > 1 {
                for (k, &(a, b)) in parts.iter().enumerate() {
                    emit(text, from + a, from + b, position + k, tokens, &mut n);
                }
            }
            position += parts.len();
        }
        i = j;
    }
    n
}

fn emit(text: &str, from: usize, to: usize, position: usize, tokens: &mut Vec<Token>, n: &mut usize) {
    let word = &text[from..to];
    // One-character words are noise; a non-ASCII character can be up to 4 bytes.
    if word.len() < 2 || (word.len() <= 4 && word.chars().nth(1).is_none()) {
        return;
    }
    if *n == tokens.len() {
        tokens.push(Token::default());
    }
    let token = &mut tokens[*n];
    *n += 1;
    token.offset_from = from;
    token.offset_to = to;
    token.position = position;
    token.position_length = 1;
    token.text.clear();
    if word.is_ascii() {
        token.text.push_str(word);
        token.text.make_ascii_lowercase();
    } else {
        token.text.extend(word.chars().flat_map(char::to_lowercase));
    }
}

/// Appends the byte ranges of the runs of alphanumeric characters to `out`.
fn word_ranges(text: &str, out: &mut Vec<(usize, usize)>) {
    let bytes = text.as_bytes();
    let mut start = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let (word, len) = if b < 0x80 {
            (b.is_ascii_alphanumeric(), 1)
        } else {
            let c = text[i..].chars().next().expect("i is a char boundary");
            (c.is_alphanumeric(), c.len_utf8())
        };
        match (word, start) {
            (true, None) => start = Some(i),
            (false, Some(from)) => {
                out.push((from, i));
                start = None;
            }
            _ => {}
        }
        i += len;
    }
    if let Some(from) = start {
        out.push((from, bytes.len()));
    }
}

/// Splits a word at lower→Upper (`byteBuddy`), at the end of an acronym (`HTTPServer`) and
/// between letters and digits (`java25`), into `out` as byte ranges within the word.
fn split(word: &str, out: &mut Vec<(usize, usize)>) {
    out.clear();
    let mut start = 0;
    if word.is_ascii() {
        let b = word.as_bytes();
        for k in 1..b.len() {
            let (p, c) = (b[k - 1], b[k]);
            let next_lower = b.get(k + 1).is_some_and(u8::is_ascii_lowercase);
            if (p.is_ascii_lowercase() && c.is_ascii_uppercase())
                || (p.is_ascii_uppercase() && c.is_ascii_uppercase() && next_lower)
                || (p.is_ascii_digit() != c.is_ascii_digit())
            {
                out.push((start, k));
                start = k;
            }
        }
    } else {
        let mut chars = word.char_indices().peekable();
        let mut prev = chars.next().map(|(_, c)| c);
        while let (Some(p), Some((i, c))) = (prev, chars.next()) {
            let next_lower = chars.peek().is_some_and(|&(_, n)| n.is_lowercase());
            if (p.is_lowercase() && c.is_uppercase())
                || (p.is_uppercase() && c.is_uppercase() && next_lower)
                || (p.is_numeric() != c.is_numeric())
            {
                out.push((start, i));
                start = i;
            }
            prev = Some(c);
        }
    }
    out.push((start, word.len()));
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
        assert_eq!(texts("ÁrvízTűrő2"), ["árvíztűrő2", "árvíz", "tűrő"]);
        assert!(texts(&"x".repeat(41)).is_empty());
    }

    #[test]
    fn offsets_point_at_the_original_text() {
        let s = "fix ByteBuddy";
        let mut v = Vec::new();
        tokenize(s, &mut v);
        assert_eq!(&s[v[2].offset_from..v[2].offset_to], "Byte");
    }

    #[test]
    fn a_reused_tokenizer_yields_only_the_new_text() {
        let mut t = IdentTokenizer::default();
        let mut collect = |s: &str| {
            let mut stream = t.token_stream(s);
            let mut out = Vec::new();
            while stream.advance() {
                out.push(stream.token().text.clone());
            }
            out
        };
        assert_eq!(collect("alpha beta gamma"), ["alpha", "beta", "gamma"]);
        assert_eq!(collect("Delta"), ["delta"]);
    }
}

