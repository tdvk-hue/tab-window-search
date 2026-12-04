//! Tokenizing and folding: "Ærlig Ålesund Café" → ["aerlig", "alesund", "cafe"].
//! Lowercase, accents removed (NFD + drop combining marks), and the letters
//! that don't decompose mapped by hand (ø → o, æ → ae, ß → ss, …), so a search
//! typed on any keyboard finds the word.

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

/// Words longer than this are not indexed (hashes, garbage).
pub const MAX_TOKEN_CHARS: usize = 40;

pub fn fold(word: &str) -> String {
    if word.is_ascii() {
        return word.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(word.len());
    for c in word.nfd() {
        if is_combining_mark(c) {
            continue;
        }
        for l in c.to_lowercase() {
            match l {
                'ø' => out.push('o'),
                'æ' => out.push_str("ae"),
                'œ' => out.push_str("oe"),
                'ß' => out.push_str("ss"),
                'đ' | 'ð' => out.push('d'),
                'ł' => out.push('l'),
                'þ' => out.push_str("th"),
                'ı' => out.push('i'),
                _ => out.push(l),
            }
        }
    }
    out
}

/// A word in the original text: byte range plus its folded form.
pub struct Tok {
    pub start: usize,
    pub end: usize,
    pub term: String,
}

/// Iterates the words of `s` (runs of letters/digits).
pub fn tokens(s: &str) -> impl Iterator<Item = Tok> + '_ {
    let mut it = s.char_indices().peekable();
    std::iter::from_fn(move || {
        loop {
            // skip separators
            while let Some(&(_, c)) = it.peek() {
                if c.is_alphanumeric() {
                    break;
                }
                it.next();
            }
            let (start, _) = *it.peek()?;
            let mut end = start;
            let mut n = 0;
            while let Some(&(i, c)) = it.peek() {
                if !c.is_alphanumeric() {
                    break;
                }
                end = i + c.len_utf8();
                n += 1;
                it.next();
            }
            if n > MAX_TOKEN_CHARS {
                continue;
            }
            return Some(Tok { start, end, term: fold(&s[start..end]) });
        }
    })
}

pub fn terms(s: &str) -> Vec<String> {
    tokens(s).map(|t| t.term).collect()
}

/// Optimal-string-alignment distance, giving up above `max` (cheap for the
/// short words we compare).
pub fn within_distance(a: &str, b: &str, max: usize) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max {
        return false;
    }
    let (n, m) = (a.len(), b.len());
    let mut prev2 = vec![0usize; m + 1];
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut cur = vec![0usize; m + 1];
    for i in 1..=n {
        cur[0] = i;
        let mut row_min = cur[0];
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(prev2[j - 2] + 1);
            }
            cur[j] = v;
            row_min = row_min.min(v);
        }
        if row_min > max {
            return false;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[m] <= max
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_norwegian_and_accents() {
        assert_eq!(terms("Ærlig Ålesund Café Øl STRASSE Straße"),
            ["aerlig", "alesund", "cafe", "ol", "strasse", "strasse"]);
    }

    #[test]
    fn token_offsets_point_into_original() {
        let s = "Hi, TechTalk!";
        let t: Vec<_> = tokens(s).collect();
        assert_eq!(&s[t[1].start..t[1].end], "TechTalk");
        assert_eq!(t[1].term, "techtalk");
    }

    #[test]
    fn skips_overlong_tokens() {
        let long = "a".repeat(MAX_TOKEN_CHARS + 1);
        assert_eq!(terms(&format!("x {long} y")), ["x", "y"]);
    }

    #[test]
    fn distance() {
        assert!(within_distance("techtalk", "techtakl", 1)); // transposition
        assert!(within_distance("techtalk", "techtlk", 1));
        assert!(!within_distance("techtalk", "tchtlk", 1));
        assert!(within_distance("video", "videos", 1));
    }
}
