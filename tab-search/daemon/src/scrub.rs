//! Cleaning what comes from the browser before anything is kept:
//! URLs lose credentials, login tokens and tracking parameters; page text
//! loses card numbers, Norwegian national ID numbers, IBANs and long secrets.

use regex::{Captures, Regex};
use std::sync::LazyLock;

pub struct Url<'a> {
    pub scheme: String,
    pub host: String,
    pub port: Option<&'a str>,
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub fragment: Option<&'a str>,
}

pub const MAX_URL: usize = 8192;

/// Minimal parser for http(s) URLs as Chrome reports them (already
/// normalized by the browser). Anything else is rejected.
pub fn parse(url: &str) -> Option<Url<'_>> {
    let url = url.trim();
    if url.len() > MAX_URL {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let auth_end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(auth_end);
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if hostport.starts_with('[') {
        let end = hostport.find(']')?;
        (&hostport[..=end], hostport[end + 1..].strip_prefix(':'))
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, Some(p)),
            Some(_) => return None,
            None => (hostport, None),
        }
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || !host.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._[]:".contains(&b)) {
        return None;
    }
    let (before, fragment) = match tail.split_once('#') {
        Some((a, f)) => (a, Some(f)),
        None => (tail, None),
    };
    let (path, query) = match before.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before, None),
    };
    Some(Url { scheme, host, port, path, query, fragment })
}

pub fn host(url: &str) -> Option<String> {
    parse(url).map(|u| u.host)
}

/// "www.youtube.com" → "youtube.com"
pub fn site_label(host: &str) -> &str {
    host.strip_prefix("www.").or_else(|| host.strip_prefix("m.")).unwrap_or(host)
}

const SENSITIVE_EXACT: &[&str] = &[
    "code", "state", "sid", "key", "sig", "otp", "ticket", "nonce", "jwt", "pwd", "hash",
    "email", "mail", "phone", "ssn", "saml", "samlrequest", "samlresponse", "oauth_verifier",
    // tracking
    "si", "fbclid", "gclid", "dclid", "gbraid", "wbraid", "msclkid", "mc_eid", "mc_cid",
    "igshid", "yclid", "twclid", "ttclid", "_hsenc", "_hsmi", "mkt_tok", "ref_src",
];
const SENSITIVE_PARTS: &[&str] = &[
    "token", "secret", "passw", "session", "signature", "auth", "credential", "apikey",
    "api_key", "access_key", "utm_",
];

fn percent_decode_lower(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = ((b[i + 1] as char).to_digit(16), (b[i + 2] as char).to_digit(16)) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).to_ascii_lowercase()
}

fn sensitive_param(name: &str) -> bool {
    let n = percent_decode_lower(name);
    SENSITIVE_EXACT.contains(&n.as_str()) || SENSITIVE_PARTS.iter().any(|p| n.contains(p))
}

/// The URL as it is stored and shown. `None` for anything but http(s).
pub fn scrub_url(url: &str) -> Option<String> {
    let u = parse(url)?;
    let mut out = format!("{}://{}", u.scheme, u.host);
    if let Some(p) = u.port {
        let default = (u.scheme == "http" && p == "80") || (u.scheme == "https" && p == "443");
        if !default {
            out.push(':');
            out.push_str(p);
        }
    }
    if u.path.is_empty() {
        out.push('/');
    } else {
        // Token-like path segments (password-reset / magic-login links) are
        // not kept: "/reset/9f8e…" → "/reset/~".
        let segs: Vec<&str> = u.path.split('/').map(|seg| if seg.len() >= 24 && looks_secret(seg) { "~" } else { seg }).collect();
        out.push_str(&segs.join("/"));
    }
    if let Some(q) = u.query {
        let kept: Vec<&str> = q
            .split('&')
            .filter(|kv| !kv.is_empty())
            .filter(|kv| !sensitive_param(kv.split_once('=').map_or(*kv, |(k, _)| k)))
            .collect();
        if !kept.is_empty() {
            out.push('?');
            out.push_str(&kept.join("&"));
        }
    }
    // Fragments: keep in-page routes ("#/inbox", "#section"), drop anything
    // that carries values (OAuth puts tokens there: "#access_token=…").
    if let Some(f) = u.fragment {
        if !f.is_empty() && f.len() <= 128 && !f.contains(['=', '&']) {
            out.push('#');
            out.push_str(f);
        }
    }
    Some(out)
}

// ------------------------------------------------------------ redaction

pub const REDACTED: &str = "[redacted]";

static CARD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u:\b)[0-9](?:[ -]?[0-9]){12,18}(?-u:\b)").unwrap());
static FNR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u:\b)[0-9]{6} ?[0-9]{5}(?-u:\b)").unwrap());
static IBAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)[A-Za-z]{2}[0-9]{2}(?: ?[A-Za-z0-9]){11,30}(?-u:\b)").unwrap());
static JWT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)eyJ[A-Za-z0-9_-]{6,}\.[A-Za-z0-9_-]{6,}\.[A-Za-z0-9_-]{6,}(?-u:\b)").unwrap());

fn digits(s: &str) -> Vec<u32> {
    s.chars().filter_map(|c| c.to_digit(10)).collect()
}

pub fn luhn_ok(d: &[u32]) -> bool {
    let sum: u32 = d
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &x)| if i % 2 == 1 { let y = x * 2; if y > 9 { y - 9 } else { y } } else { x })
        .sum();
    sum % 10 == 0
}

/// Norwegian fødselsnummer / D-nummer check digits (mod 11).
pub fn fnr_ok(d: &[u32]) -> bool {
    if d.len() != 11 {
        return false;
    }
    let check = |w: &[u32], n: usize| -> Option<u32> {
        let s: u32 = w.iter().zip(&d[..n]).map(|(a, b)| a * b).sum();
        match 11 - s % 11 {
            11 => Some(0),
            10 => None,
            k => Some(k),
        }
    };
    check(&[3, 7, 6, 1, 8, 9, 4, 5, 2], 9) == Some(d[9])
        && check(&[5, 4, 3, 2, 7, 6, 5, 4, 3, 2], 10) == Some(d[10])
}

pub fn iban_ok(s: &str) -> bool {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if !(15..=34).contains(&s.len()) {
        return false;
    }
    let (head, tail) = s.split_at(4);
    let mut rem: u32 = 0;
    for c in tail.chars().chain(head.chars()) {
        let v = match c.to_digit(36) {
            Some(v) => v,
            None => return false,
        };
        for digit in if v >= 10 { vec![v / 10, v % 10] } else { vec![v] } {
            rem = (rem * 10 + digit) % 97;
        }
    }
    rem == 1
}

fn looks_secret(s: &str) -> bool {
    let has_digit = s.bytes().any(|b| b.is_ascii_digit());
    let has_alpha = s.bytes().any(|b| b.is_ascii_alphabetic());
    has_digit && has_alpha
}

fn secret_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'/')
}

/// Long runs of token characters (API keys, session ids, hashes) — one
/// linear pass, no regex.
fn redact_secrets(text: &str) -> std::borrow::Cow<'_, str> {
    let b = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut i = 0;
    while i < b.len() {
        if !secret_byte(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && secret_byte(b[i]) {
            i += 1;
        }
        let mut end = i;
        while end < b.len() && end < i + 2 && b[end] == b'=' {
            end += 1;
        }
        if i - start >= 32 && looks_secret(&text[start..i]) {
            let o = out.get_or_insert_with(|| String::with_capacity(text.len()));
            o.push_str(&text[copied..start]);
            o.push_str(REDACTED);
            copied = end;
            i = end;
        }
    }
    match out {
        None => std::borrow::Cow::Borrowed(text),
        Some(mut o) => {
            o.push_str(&text[copied..]);
            std::borrow::Cow::Owned(o)
        }
    }
}

/// Cheap pre-checks so the regexes only run on text that could match.
fn longest_digit_run(b: &[u8]) -> usize {
    let (mut best, mut cur, mut gap) = (0, 0, false);
    for &c in b {
        if c.is_ascii_digit() {
            cur += 1;
            gap = false;
            best = best.max(cur);
        } else if (c == b' ' || c == b'-') && cur > 0 && !gap {
            gap = true;
        } else {
            cur = 0;
            gap = false;
        }
    }
    best
}

fn may_have_iban(b: &[u8]) -> bool {
    b.windows(4).any(|w| w[0].is_ascii_alphabetic() && w[1].is_ascii_alphabetic() && w[2].is_ascii_digit() && w[3].is_ascii_digit())
}

pub fn redact(text: &str) -> String {
    let jwt_out;
    let t: &str = if text.as_bytes().windows(3).any(|w| w == b"eyJ") {
        match JWT.replace_all(text, REDACTED) {
            std::borrow::Cow::Borrowed(s) => s,
            std::borrow::Cow::Owned(s) => {
                jwt_out = s;
                &jwt_out
            }
        }
    } else {
        text
    };
    let t = redact_secrets(t);
    let t = if may_have_iban(t.as_bytes()) {
        std::borrow::Cow::Owned(IBAN.replace_all(&t, |c: &Captures| {
            let m = &c[0];
            if iban_ok(m) {
                return REDACTED.to_string();
            }
            // If trailing prose words (e.g. "no93 8601 1117 947 today") were
            // swallowed by the greedy spaced match, peel trailing space-groups.
            let mut cut = m.len();
            while let Some(sp) = m[..cut].rfind(' ') {
                cut = sp;
                if iban_ok(&m[..cut]) {
                    return format!("{REDACTED}{}", &m[cut..]);
                }
            }
            m.to_string()
        }).into_owned())
    } else {
        t
    };
    let run = longest_digit_run(t.as_bytes());
    let t = if run >= 13 {
        std::borrow::Cow::Owned(CARD.replace_all(&t, |c: &Captures| {
            if luhn_ok(&digits(&c[0])) { REDACTED.to_string() } else { c[0].to_string() }
        }).into_owned())
    } else {
        t
    };
    let t = if run >= 11 {
        std::borrow::Cow::Owned(FNR.replace_all(&t, |c: &Captures| {
            if fnr_ok(&digits(&c[0])) { REDACTED.to_string() } else { c[0].to_string() }
        }).into_owned())
    } else {
        t
    };
    t.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_urls() {
        assert_eq!(
            scrub_url("https://user:pw@Example.com:443/a?x=1&access_token=abc&utm_source=t&v=9#k=v").unwrap(),
            "https://example.com/a?x=1&v=9"
        );
        assert_eq!(
            scrub_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ&si=TRACK&t=42").unwrap(),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42"
        );
        assert_eq!(scrub_url("https://app.x.com/#/inbox").unwrap(), "https://app.x.com/#/inbox");
        assert_eq!(scrub_url("http://x.org:8080").unwrap(), "http://x.org:8080/");
        assert_eq!(scrub_url("https://x.org/?Session%49d=1&q=a").unwrap(), "https://x.org/?q=a");
        assert!(scrub_url("file:///etc/passwd").is_none());
        assert!(scrub_url("chrome://settings").is_none());
        assert!(scrub_url("javascript:alert(1)").is_none());
        assert!(scrub_url("https://exa mple.com/").is_none());
        assert_eq!(scrub_url("https://x.org/reset/9f8e7d6c5b4a39281706f5e4d3c2b1a0aa/go").unwrap(), "https://x.org/reset/~/go");
        assert_eq!(scrub_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap(), "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    }

    fn valid_fnr() -> String {
        // Build one with correct check digits instead of using a real person's.
        // 01.01.90, trying individual numbers until the check digits work out.
        for ind in 100..1000u32 {
            let mut d = vec![0, 1, 0, 1, 9, 0, ind / 100, ind / 10 % 10, ind % 10];
            for k in 0..100u32 {
                d.truncate(9);
                d.push(k / 10);
                d.push(k % 10);
                if fnr_ok(&d) {
                    return d.iter().map(|x| x.to_string()).collect();
                }
            }
        }
        unreachable!()
    }

    #[test]
    fn redacts_sensitive_numbers() {
        let fnr = valid_fnr();
        let sample_key = format!("{}_{}_{}", "sk", "live", "51H8abcDEFghiJKLmnoPQRstuVWXyz0123");
        let t = format!(
            "card 4111 1111 1111 1111, id {fnr}, iban NO93 8601 1117 947, \
             key {sample_key}, phone 98765432, year 2026"
        );
        let r = redact(&t);
        assert!(!r.contains("4111"), "{r}");
        assert!(!r.contains(&fnr), "{r}");
        assert!(!r.contains("NO93"), "{r}");
        assert!(!r.contains("sk_live"), "{r}");
        assert!(r.contains("98765432") && r.contains("2026"), "{r}");
    }

    #[test]
    fn secrets_scanner_edges() {
        let k = ["ghp", "_ABCdef0123456789ABCdef0123456789abcd"].concat();
        assert_eq!(redact(&format!("token={k}== end")), "token=[redacted] end");
        assert_eq!(redact(&k), REDACTED);
        let words = "a".repeat(40); // letters only: a word, not a secret
        assert_eq!(redact(&words), words);
        assert_eq!(redact("short a1b2c3"), "short a1b2c3");
        assert_eq!(redact("æøå ok"), "æøå ok");
    }

    #[test]
    fn leaves_normal_numbers() {
        let t = "Order 1234567890123 shipped"; // fails Luhn
        assert_eq!(redact(t), t);
    }

    #[test]
    fn adversarial_redacts_lowercase_iban_and_jwt_payload() {
        let low = redact("transfer to no93 8601 1117 947 today");
        assert!(!low.contains("no93"), "lowercase valid IBAN leaked: {low}");

        let jwt = [
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            "eyJzdWIiOiJ1c2VyMTIzNDUifQ",
            "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
        ]
        .join(".");
        let out = redact(&format!("Authorization: Bearer {jwt}"));
        assert!(!out.contains("eyJzdWIiOiJ1c2VyMTIzNDUifQ"), "JWT header/payload leaked unredacted: {out}");
    }
}

#[cfg(test)]
mod bench {
    use super::*;
    #[test]
    #[ignore]
    fn bench_redact_steps() {
        let words: Vec<String> = (0..3000).map(|i| format!("w{:x}ord{}", i * 7919 % 65_521, i % 97)).collect();
        let mut text = String::new();
        let mut i = 0usize;
        while text.len() < 20_000 {
            i = (i * 1103515245 + 12345) % 2_147_483_648;
            text.push_str(&words[i % words.len()]);
            text.push(' ');
        }
        let n = 200;
        let time = |name: &str, f: &dyn Fn() -> usize| {
            let t = std::time::Instant::now();
            let mut x = 0;
            for _ in 0..n { x += f(); }
            println!("{name:>8}: {:>7.3} ms per 20 KB page ({x})", t.elapsed().as_secs_f64() * 1000.0 / n as f64);
        };
        time("clean", &|| tab_search_proto::display::clean(&text, 200_000).len());
        time("secret", &|| redact_secrets(&text).len());
        time("iban", &|| IBAN.find_iter(&text).count());
        time("card", &|| CARD.find_iter(&text).count());
        time("fnr", &|| FNR.find_iter(&text).count());
        time("redact", &|| redact(&text).len());
    }
}
