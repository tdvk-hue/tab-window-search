//! A small in-memory BM25F index, written here instead of pulling in a full
//! search engine: a few thousand pages fit easily, the code is auditable, and
//! the dependency tree stays tiny. It never touches the disk.
//!
//! Query semantics: every query word must match (AND). A word matches
//! exactly, by prefix (the word being typed), or with one typo (≥ 4 letters).

use crate::text;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Title = 0,
    Channel = 1,
    Site = 2,
    Headings = 3,
    Description = 4,
    Body = 5,
}
pub const FIELDS: usize = 6;
const BOOST: [f32; FIELDS] = [3.0, 2.5, 2.0, 1.5, 1.2, 1.0];
const K1: f32 = 1.2;
const B: [f32; FIELDS] = [0.3, 0.3, 0.0, 0.5, 0.6, 0.75];

const W_EXACT: f32 = 1.0;
const W_PREFIX: f32 = 0.8;
const W_FUZZY: f32 = 0.6;
const MAX_EXPANSIONS: usize = 200;

/// One page's counts for one word, per field (saturating at 255).
#[derive(Clone, Copy)]
struct Posting {
    doc: u32,
    tf: [u8; FIELDS],
}

/// Words are stored once (interned) and referred to by number; postings are
/// sorted by page id. ~12 bytes per (word, page) pair.
#[derive(Default)]
pub struct Index {
    vocab: BTreeMap<String, u32>,
    names: Vec<String>,
    postings: Vec<Vec<Posting>>,
    free: Vec<u32>,
    doc_terms: HashMap<u32, Vec<u32>>,
    doc_len: HashMap<u32, [u32; FIELDS]>,
    total_len: [u64; FIELDS],
}

pub struct Found {
    pub id: u32,
    pub score: f32,
    /// Index terms that matched; used to highlight the snippet.
    pub matched: HashSet<String>,
    /// Bit per field (1 << Field) in which a matched word occurs.
    pub fields: u8,
}

impl Found {
    pub fn in_field(&self, f: Field) -> bool {
        self.fields & (1 << f as u8) != 0
    }
}

impl Index {
    fn intern(&mut self, term: String) -> u32 {
        if let Some(&id) = self.vocab.get(&term) {
            return id;
        }
        let id = match self.free.pop() {
            Some(id) => {
                self.names[id as usize] = term.clone();
                id
            }
            None => {
                self.names.push(term.clone());
                self.postings.push(Vec::new());
                (self.names.len() - 1) as u32
            }
        };
        self.vocab.insert(term, id);
        id
    }

    pub fn insert(&mut self, id: u32, fields: [&str; FIELDS]) {
        self.remove(id);
        let mut tf: HashMap<String, [u8; FIELDS]> = HashMap::new();
        let mut lens = [0u32; FIELDS];
        for (f, s) in fields.iter().enumerate() {
            for t in text::tokens(s) {
                lens[f] += 1;
                let e = tf.entry(t.term).or_default();
                e[f] = e[f].saturating_add(1);
            }
        }
        let mut terms = Vec::with_capacity(tf.len());
        for (term, counts) in tf {
            let tid = self.intern(term);
            let list = &mut self.postings[tid as usize];
            let p = Posting { doc: id, tf: counts };
            match list.last() {
                Some(last) if last.doc > id => {
                    let pos = list.partition_point(|x| x.doc < id);
                    list.insert(pos, p);
                }
                _ => list.push(p),
            }
            terms.push(tid);
        }
        terms.shrink_to_fit();
        for f in 0..FIELDS {
            self.total_len[f] += lens[f] as u64;
        }
        self.doc_terms.insert(id, terms);
        self.doc_len.insert(id, lens);
    }

    pub fn remove(&mut self, id: u32) {
        let Some(terms) = self.doc_terms.remove(&id) else { return };
        for tid in terms {
            let list = &mut self.postings[tid as usize];
            if let Ok(pos) = list.binary_search_by_key(&id, |p| p.doc) {
                list.remove(pos);
            }
            if list.is_empty() {
                *list = Vec::new();
                let mut name = std::mem::take(&mut self.names[tid as usize]);
                if let Some((mut k, _)) = self.vocab.remove_entry(&name) {
                    zeroize::Zeroize::zeroize(&mut k); // words of closed pages don't linger
                }
                zeroize::Zeroize::zeroize(&mut name);
                self.free.push(tid);
            }
        }
        if let Some(lens) = self.doc_len.remove(&id) {
            for f in 0..FIELDS {
                self.total_len[f] -= lens[f] as u64;
            }
        }
    }

    pub fn clear(&mut self) {
        *self = Index::default();
    }

    fn expansions(&self, q: &str, is_last: bool) -> Vec<(u32, f32)> {
        let mut out: Vec<(u32, f32)> = Vec::new();
        if let Some(&id) = self.vocab.get(q) {
            out.push((id, W_EXACT));
        }
        let qlen = q.chars().count();
        if is_last && qlen >= 2 {
            for (k, &id) in self.vocab.range(q.to_string()..) {
                if !k.starts_with(q) || out.len() >= MAX_EXPANSIONS {
                    break;
                }
                if k != q {
                    out.push((id, W_PREFIX));
                }
            }
        }
        if qlen >= 4 && out.len() < MAX_EXPANSIONS {
            let seen: HashSet<u32> = out.iter().map(|(id, _)| *id).collect();
            for (k, &id) in &self.vocab {
                if out.len() >= MAX_EXPANSIONS {
                    break;
                }
                let klen = k.chars().count();
                if klen.abs_diff(qlen) > 1 || seen.contains(&id) {
                    continue;
                }
                if text::within_distance(q, k, 1) {
                    out.push((id, W_FUZZY));
                }
            }
        }
        out
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<Found> {
        let mut q: Vec<String> = text::terms(query);
        let ends_with_space = query.ends_with(char::is_whitespace);
        q.dedup();
        if q.is_empty() || self.doc_len.is_empty() {
            return Vec::new();
        }
        let n = self.doc_len.len() as f32;
        let avg: [f32; FIELDS] = std::array::from_fn(|f| (self.total_len[f] as f32 / n).max(1.0));

        // doc → (score, matched term ids, field mask)
        let mut total: Option<HashMap<u32, (f32, Vec<u32>, u8)>> = None;
        let last = q.len() - 1;
        for (i, qt) in q.iter().enumerate() {
            let mut per_doc: HashMap<u32, (f32, u32, u8)> = HashMap::new();
            for (tid, weight) in self.expansions(qt, i == last && !ends_with_space) {
                let post = &self.postings[tid as usize];
                let df = post.len() as f32;
                let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                for p in post {
                    let lens = &self.doc_len[&p.doc];
                    let mut s = 0.0;
                    let mut mask = 0u8;
                    for f in 0..FIELDS {
                        let tf = p.tf[f] as f32;
                        if tf == 0.0 {
                            continue;
                        }
                        mask |= 1 << f;
                        let norm = 1.0 - B[f] + B[f] * lens[f] as f32 / avg[f];
                        s += BOOST[f] * tf * (K1 + 1.0) / (tf + K1 * norm);
                    }
                    let s = s * idf * weight;
                    let e = per_doc.entry(p.doc).or_insert((0.0, tid, 0));
                    e.2 |= mask;
                    if s > e.0 {
                        e.0 = s;
                        e.1 = tid;
                    }
                }
            }
            total = Some(match total {
                None => per_doc.into_iter().map(|(d, (s, t, m))| (d, (s, vec![t], m))).collect(),
                Some(mut acc) => {
                    acc.retain(|d, _| per_doc.contains_key(d));
                    for (d, (s, terms, mask)) in acc.iter_mut() {
                        let (s2, t, m) = per_doc[d];
                        *s += s2;
                        terms.push(t);
                        *mask |= m;
                    }
                    acc
                }
            });
            if total.as_ref().is_some_and(|t| t.is_empty()) {
                return Vec::new();
            }
        }
        let mut ranked: Vec<(u32, f32, Vec<u32>, u8)> =
            total.unwrap_or_default().into_iter().map(|(d, (s, t, m))| (d, s, t, m)).collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        ranked.truncate(limit);
        ranked
            .into_iter()
            .map(|(id, score, terms, fields)| Found {
                id,
                score,
                matched: terms.iter().map(|&t| self.names[t as usize].clone()).collect(),
                fields,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(title: &str, channel: &str, body: &str) -> [String; FIELDS] {
        [title.into(), channel.into(), "youtube".into(), String::new(), String::new(), body.into()]
    }

    fn idx(docs: &[[String; FIELDS]]) -> Index {
        let mut i = Index::default();
        for (n, d) in docs.iter().enumerate() {
            i.insert(n as u32, std::array::from_fn(|f| d[f].as_str()));
        }
        i
    }

    #[test]
    fn finds_channel_not_in_title() {
        let i = idx(&[
            doc("He reacts to the new patch", "TechTalk Lab", "comments ..."),
            doc("Cooking pasta", "Chef", "pasta water salt"),
        ]);
        let r = i.search("techtalk", 10);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].id, 0);
    }

    #[test]
    fn prefix_typo_and_and() {
        let i = idx(&[
            doc("Rust async explained", "", "tokio futures executor"),
            doc("Rust traits", "", "generics"),
        ]);
        assert_eq!(i.search("rust asy", 10).len(), 1); // prefix on last word
        assert_eq!(i.search("tokoi", 10).len(), 1); // transposition typo
        assert_eq!(i.search("rust", 10).len(), 2);
        assert!(i.search("rust python", 10).is_empty()); // AND
    }

    #[test]
    fn title_beats_body() {
        let i = idx(&[doc("other", "", "zebra"), doc("zebra", "", "other")]);
        assert_eq!(i.search("zebra", 10)[0].id, 1);
    }

    #[test]
    fn remove_forgets_everything() {
        let mut i = idx(&[doc("alpha", "", "beta")]);
        i.remove(0);
        assert!(i.search("alpha", 10).is_empty());
        assert!(i.vocab.is_empty());
        assert!(i.postings.iter().all(|p| p.is_empty()));
        assert_eq!(i.total_len, [0; FIELDS]);
        // word slots are reused, nothing leaks
        let slots = i.names.len();
        i.insert(1, ["gamma", "", "", "", "", ""]);
        assert_eq!(i.names.len(), slots);
        assert_eq!(i.search("gamma", 10).len(), 1);
    }

    #[test]
    fn adversarial_fuzzy_search_non_ascii_deletion() {
        let i = idx(&[
            doc("приве тест", "", ""),
            doc("日本語", "", ""),
        ]);
        // 1 character deletion on multi-byte UTF-8 words: byte lengths differ by 2-3 bytes (> 1),
        // causing `klen + 1 < q.len()` in expansions() to skip valid distance-1 fuzzy matches.
        assert_eq!(i.search("привет", 10).len(), 1, "Cyrillic 1-char typo missed");
        assert_eq!(i.search("日本語語", 10).len(), 1, "CJK 1-char typo missed");
    }
}
