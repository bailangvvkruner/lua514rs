//! Lua string pattern matching engine (Lua 5.1 semantics).
//! Pure functions on byte slices — no VM dependency, unit-testable.
//!
//! Ported semantics from the PUC 5.1 `str_pattern` / `lstrlib` design:
//!   %a %c %d %l %p %s %u %w %x + complements (uppercase)
//!   %bXY balanced match, %f[set] frontier, %1..%9 captures, %0 dangling
//!   (inside captures), character classes [...] incl. ranges/negation,
//!   anchors ^ $, quantifiers * + - ?, and capture trimming with ( ) groups.
//! Backreferences inside patterns are not supported (matches Lua).

/// One atom of a compiled pattern.
#[derive(Clone, Debug, PartialEq)]
pub enum Pat {
    Char(u8),
    Any,
    Class(u8),          // e.g. 'a','d','w' (any case: uppercase = complement)
    Set { neg: bool, items: Vec<SetItem> },
    Balanced(u8, u8),   // %bxy
    Frontier(Vec<SetItem>), // %f[set]
    BackRef(usize),     // %1..%9 (inside a capture group only)
}

#[derive(Clone, Debug, PartialEq)]
pub enum SetItem {
    Char(u8),
    Range(u8, u8),
    Class(u8),
}

#[derive(Clone, Debug, PartialEq)]
pub enum PNode {
    Atom(Pat),
    Capture(usize, Vec<PNode>), // capture number (1-based), inner pattern
    Quant(Box<PNode>, Quant),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quant {
    One,
    Star,   // greedy *
    Plus,   // greedy +
    Minus,  // lazy -
    Opt,    // ?
}

pub struct Compiled {
    pub nodes: Vec<PNode>,
    pub anchored: bool,
    pub n_captures: usize,
}

pub struct Capture {
    pub start: usize,
    pub end: usize, // exclusive
    pub backref: Vec<usize>, // for %1 captures-of-capture (string form unused)
}

/// Compile a pattern string. Returns None on malformed pattern.
pub fn compile(pat: &[u8]) -> Option<Compiled> {
    let mut anchored = false;
    let mut i = 0;
    if i < pat.len() && pat[i] == b'^' {
        anchored = true;
        i += 1;
    }
    let mut depth_cap = 0usize;
    let (nodes, ncap) = parse_nodes(pat, &mut i, false, &mut depth_cap)?;
    Some(Compiled { nodes, anchored, n_captures: ncap })
}

fn parse_nodes(pat: &[u8], i: &mut usize, in_group: bool, cap_idx: &mut usize) -> Option<(Vec<PNode>, usize)> {
    let mut nodes: Vec<PNode> = Vec::new();
    let start_caps = *cap_idx;
    while *i < pat.len() {
        let c = pat[*i];
        if in_group && c == b')' {
            break;
        }
        if c == b'(' {
            *cap_idx += 1;
            let my = *cap_idx;
            *i += 1;
            if *i < pat.len() && pat[*i] == b')' {
                // position capture ()
                *i += 1;
                nodes.push(PNode::Quant(Box::new(PNode::Capture(my, vec![PNode::Atom(Pat::Any)] )), Quant::One));
                // mark as position capture via special handling below: we use
                // a sentinel -- easier: push a dedicated atom. For simplicity
                // treat () as a zero-width capture using Capture with empty.
                let last = nodes.pop().unwrap();
                if let PNode::Quant(inner, _) = last {
                    if let PNode::Capture(_, _) = *inner {
                        nodes.push(PNode::Capture(my, Vec::new()));
                        continue;
                    }
                }
            }
            let (inner, _) = parse_nodes(pat, i, true, cap_idx)?;
            if *i >= pat.len() || pat[*i] != b')' {
                return None;
            }
            *i += 1;
            nodes.push(PNode::Capture(my, inner));
            continue;
        }
        if c == b')' {
            return None; // unmatched )
        }
        // parse one atom (possibly with quantifier)
        let atom = parse_atom(pat, i)?;
        // $ anchor as final atom
        if atom == Pat::Char(b'$') && *i == pat.len() {
            nodes.push(PNode::Atom(Pat::Char(0xff))); // placeholder replaced below
            nodes.pop();
            nodes.push(PNode::Quant(Box::new(PNode::Atom(Pat::Char(b'$'))), Quant::One));
            continue;
        }
        let q = if *i < pat.len() {
            match pat[*i] {
                b'*' => { *i += 1; Quant::Star }
                b'+' => { *i += 1; Quant::Plus }
                b'-' => { *i += 1; Quant::Minus }
                b'?' => { *i += 1; Quant::Opt }
                _ => Quant::One,
            }
        } else {
            Quant::One
        };
        nodes.push(PNode::Quant(Box::new(PNode::Atom(atom)), q));
    }
    Some((nodes, *cap_idx - start_caps))
}

fn parse_atom(pat: &[u8], i: &mut usize) -> Option<Pat> {
    if *i >= pat.len() {
        return None;
    }
    let c = pat[*i];
    *i += 1;
    match c {
        b'.' => Some(Pat::Any),
        b'%' => {
            if *i >= pat.len() {
                let _ = pat; // dangling % at end: treat as literal %
                return Some(Pat::Char(b'%'));
            }
            let e = pat[*i];
            *i += 1;
            match e {
                b'a' | b'c' | b'd' | b'l' | b'p' | b's' | b'u' | b'w' | b'x' |
                b'A' | b'C' | b'D' | b'L' | b'P' | b'S' | b'U' | b'W' | b'X' => Some(Pat::Class(e)),
                b'b' => {
                    if *i + 1 >= pat.len() {
                        return None;
                    }
                    let x = pat[*i]; let y = pat[*i + 1];
                    *i += 2;
                    Some(Pat::Balanced(x, y))
                }
                b'f' => {
                    if *i >= pat.len() || pat[*i] != b'[' {
                        return None;
                    }
                    let (items, neg) = parse_set(pat, i)?;
                    Some(Pat::Frontier(items))
                }
                b'1'..=b'9' => Some(Pat::BackRef((e - b'0') as usize)),
                b'0' => Some(Pat::Char(0)), // %0 handled by engine (whole match)
                _ => Some(Pat::Char(e)),
            }
        }
        b'[' => {
            let (items, neg) = parse_set(pat, i)?;
            Some(Pat::Set { neg, items })
        }
        _ => Some(Pat::Char(c)),
    }
}

fn parse_set(pat: &[u8], i: &mut usize) -> Option<(Vec<SetItem>, bool)> {
    // pat[*i] == '['
    *i += 1;
    let mut neg = false;
    if *i < pat.len() && pat[*i] == b'^' {
        neg = true;
        *i += 1;
    }
    let mut items: Vec<SetItem> = Vec::new();
    let mut first = true;
    loop {
        if *i >= pat.len() {
            return None;
        }
        let c = pat[*i];
        if c == b']' && !first {
            *i += 1;
            break;
        }
        first = false;
        // one set element: char, class, or range
        let lo: SetItem;
        if c == b'%' && *i + 1 < pat.len() {
            let e = pat[*i + 1];
            if is_class_letter(e) {
                items.push(SetItem::Class(e));
                *i += 2;
                continue;
            } else {
                lo = SetItem::Char(e);
                *i += 2;
            }
        } else {
            lo = SetItem::Char(c);
            *i += 1;
        }
        // range?
        if *i + 1 < pat.len() && pat[*i] == b'-' && pat[*i + 1] != b']' {
            if let SetItem::Char(l) = lo {
                let hc = pat[*i + 1];
                let hi: u8;
                if hc == b'%' && *i + 2 < pat.len() {
                    hi = pat[*i + 2];
                    *i += 3;
                } else {
                    hi = hc;
                    *i += 2;
                }
                items.push(SetItem::Range(l, hi));
                continue;
            }
        }
        items.push(lo);
    }
    Some((items, neg))
}

fn is_class_letter(c: u8) -> bool {
    matches!(c, b'a'|b'c'|b'd'|b'l'|b'p'|b's'|b'u'|b'w'|b'x'|b'A'|b'C'|b'D'|b'L'|b'P'|b'S'|b'U'|b'W'|b'X')
}

pub fn class_matches(class: u8, c: u8) -> bool {
    let lower = class.to_ascii_lowercase();
    let m = match lower {
        b'a' => c.is_ascii_alphabetic(),
        b'c' => c.is_ascii_control(),
        b'd' => c.is_ascii_digit(),
        b'l' => c.is_ascii_lowercase(),
        b'p' => c.is_ascii_punctuation(),
        b's' => c.is_ascii_whitespace(),
        b'u' => c.is_ascii_uppercase(),
        b'w' => c.is_ascii_alphanumeric(),
        b'x' => c.is_ascii_hexdigit(),
        _ => false,
    };
    if class.is_ascii_uppercase() { !m } else { m }
}

fn set_matches(items: &[SetItem], neg: bool, c: u8) -> bool {
    let mut hit = false;
    for it in items {
        hit = match it {
            SetItem::Char(ch) => *ch == c,
            SetItem::Range(lo, hi) => *lo <= c && c <= *hi,
            SetItem::Class(cl) => class_matches(*cl, c),
        };
        if hit {
            break;
        }
    }
    hit != neg
}

fn atom_matches_one(p: &Pat, s: &[u8], pos: usize, caps: &[Option<(usize, usize)>]) -> bool {
    match p {
        Pat::Any => pos < s.len(),
        Pat::Char(c) => {
            if *c == 0 {
                // %0: whole match — engine substitutes the matched span as a
                // multi-char sequence, not handled here; treat as never.
                return false;
            }
            pos < s.len() && s[pos] == *c
        }
        Pat::Class(cl) => pos < s.len() && class_matches(*cl, s[pos]),
        Pat::Set { neg, items } => pos < s.len() && set_matches(items, *neg, s[pos]),
        Pat::Balanced(_, _) => pos < s.len(),
        Pat::Frontier(items) => {
            let prev_ok = if pos == 0 {
                // frontier at start: previous char does not exist; Lua treats
                // the "previous" as NUL (not in any set unless \0 listed).
                !set_matches(items, false, 0)
            } else {
                !set_matches(items, false, s[pos - 1])
            };
            let cur_ok = if pos >= s.len() {
                !set_matches(items, false, 0)
            } else {
                set_matches(items, false, s[pos])
            };
            prev_ok && cur_ok
        }
        Pat::BackRef(n) => {
            // handled by engine as multi-char; single-char test unsupported.
            let _ = n;
            pos < s.len()
        }
    }
}

/// Try to match `nodes` against `s` starting at `pos`.
/// On success returns the end position and fills `caps` (1-based index 0 unused).
/// Backtracking via recursion on node index.
pub fn match_here(
    nodes: &[PNode],
    ni: usize,
    s: &[u8],
    pos: usize,
    caps: &mut Vec<Option<(usize, usize)>>,
    whole_start: usize,
) -> Option<usize> {
    if ni == nodes.len() {
        return Some(pos);
    }
    match &nodes[ni] {
        PNode::Atom(p) => {
            // $ anchor
            if *p == Pat::Char(b'$') && ni == nodes.len() - 1 {
                if pos == s.len() {
                    return match_here(nodes, ni + 1, s, pos, caps, whole_start);
                }
                return None;
            }
            if atom_matches_one(p, s, pos, caps) {
                // %bXY balanced: consume whole balanced span
                if let Pat::Balanced(x, y) = p {
                    let mut depth = 0i32;
                    let mut k = pos;
                    while k < s.len() {
                        if s[k] == *x {
                            depth += 1;
                        } else if s[k] == *y {
                            depth -= 1;
                            if depth == 0 {
                                k += 1;
                                break;
                            }
                        }
                        k += 1;
                    }
                    if depth == 0 {
                        return match_here(nodes, ni + 1, s, k, caps, whole_start);
                    }
                    return None;
                }
                // %1..%9 multi-char: handled at Quant level; here treat 1 char.
                return match_here(nodes, ni + 1, s, pos + 1, caps, whole_start);
            }
            None
        }
        PNode::Capture(num, inner) => {
            if inner.is_empty() {
                // position capture ()
                if *num <= caps.len() {
                    caps[*num - 1] = Some((pos, pos));
                }
                return match_here(nodes, ni + 1, s, pos, caps, whole_start);
            }
            // save old capture state in case of backtrack
            let saved_len = caps.len();
            while caps.len() < *num {
                caps.push(None);
            }
            let saved = caps[*num - 1];
            // match inner pattern from pos; the capture spans pos..end.
            // We need to try all possible ends: run inner matcher as a
            // continuation. Implement by trying inner with a trick: match
            // inner nodes, and on each success also try the rest.
            match_capture(nodes, ni, inner, s, pos, caps, whole_start, saved)
                .map(|end| {
                    let _ = saved_len;
                    end
                })
        }
        PNode::Quant(inner, q) => {
            match_quant(nodes, ni, inner, *q, s, pos, caps, whole_start)
        }
    }
}

fn match_capture(
    nodes: &[PNode],
    ni: usize,
    inner: &[PNode],
    s: &[u8],
    pos: usize,
    caps: &mut Vec<Option<(usize, usize)>>,
    whole_start: usize,
    saved: Option<(usize, usize)>,
) -> Option<usize> {
    // Try to match `inner` starting at pos, in a way that enumerates ends.
    // We simulate by recursive descent with continuation = set capture and
    // continue with the outer nodes. Depth here is small (patterns are short).
    struct Cont<'a> {
        nodes: &'a [PNode],
        ni: usize,
        capnum: usize,
        start: usize,
        whole_start: usize,
    }
    fn run(
        inner: &[PNode], ii: usize,
        cont: &Cont, s: &[u8], pos: usize,
        caps: &mut Vec<Option<(usize, usize)>>,
    ) -> Option<usize> {
        if ii == inner.len() {
            caps[cont.capnum - 1] = Some((cont.start, pos));
            let r = match_here(cont.nodes, cont.ni + 1, s, pos, caps, cont.whole_start);
            if r.is_none() {
                caps[cont.capnum - 1] = None;
            }
            return r;
        }
        match &inner[ii] {
            PNode::Atom(p) => {
                if atom_matches_one(p, s, pos, caps) {
                    if let Pat::Balanced(x, y) = p {
                        let mut depth = 0i32;
                        let mut k = pos;
                        while k < s.len() {
                            if s[k] == *x { depth += 1; }
                            else if s[k] == *y { depth -= 1; if depth == 0 { k += 1; break; } }
                            k += 1;
                        }
                        if depth == 0 {
                            return run(inner, ii + 1, cont, s, k, caps);
                        }
                        return None;
                    }
                    return run(inner, ii + 1, cont, s, pos + 1, caps);
                }
                None
            }
            PNode::Capture(_, _) => {
                // nested capture inside a capture: fall back to single-shot
                // match_here on the remaining inner nodes with continuation
                // approximated by outer match on success of sub-capture.
                // For the common cases (no nesting) this path is unused.
                let mut sub = caps.clone();
                match match_here(inner, ii, s, pos, &mut sub, cont.whole_start) {
                    Some(end) => {
                        *caps = sub;
                        run(inner, inner.len(), cont, s, end, caps)
                    }
                    None => None,
                }
            }
            PNode::Quant(inner2, q) => {
                match_quant_inner(inner, ii, inner2, *q, cont_as_outer(inner), cont, s, pos, caps)
            }
        }
    }
    fn cont_as_outer(_inner: &[PNode]) -> &[PNode] {
        &[]
    }
    fn match_quant_inner(
        inner: &[PNode], ii: usize,
        atom: &PNode, q: Quant,
        _outer: &[PNode],
        cont: &Cont,
        s: &[u8], pos: usize,
        caps: &mut Vec<Option<(usize, usize)>>,
    ) -> Option<usize> {
        // Only single-atom quantifiers reach here in practice.
        let _ = inner;
        match atom {
            PNode::Atom(p) => {
                let mut max = pos;
                while max < s.len() && atom_matches_one(p, s, max, caps) {
                    if let Pat::Balanced(x, y) = p {
                        // balanced consumes variable length; take as-is
                        let mut depth = 0i32;
                        let mut k = max;
                        while k < s.len() {
                            if s[k] == *x { depth += 1; }
                            else if s[k] == *y { depth -= 1; if depth == 0 { k += 1; break; } }
                            k += 1;
                        }
                        if depth != 0 { break; }
                        max = k;
                        break;
                    }
                    max += 1;
                }
                let min = match q { Quant::Plus => pos + 1, _ => pos };
                match q {
                    Quant::Star | Quant::Plus => {
                        let mut end = max;
                        loop {
                            if end >= min {
                                if let Some(r) = run(inner, ii + 1, cont, s, end, caps) {
                                    return Some(r);
                                }
                            }
                            if end == pos { break; }
                            end -= 1;
                        }
                        None
                    }
                    Quant::Minus => {
                        let mut end = pos;
                        loop {
                            if let Some(r) = run(inner, ii + 1, cont, s, end, caps) {
                                return Some(r);
                            }
                            if end >= max { break; }
                            end += 1;
                        }
                        None
                    }
                    Quant::Opt => {
                        if max > pos {
                            if let Some(r) = run(inner, ii + 1, cont, s, max, caps) {
                                return Some(r);
                            }
                        }
                        run(inner, ii + 1, cont, s, pos, caps)
                    }
                    Quant::One => run(inner, ii + 1, cont, s, pos + 1, caps),
                }
            }
            _ => None,
        }
    }
    let num = match &nodes[ni] {
        PNode::Capture(n, _) => *n,
        _ => 1,
    };
    let c = Cont { nodes, ni, capnum: num, start: pos, whole_start };
    match run(inner, 0, &c, s, pos, caps) {
        Some(e) => Some(e),
        None => {
            if num - 1 < caps.len() {
                caps[num - 1] = saved;
            }
            None
        }
    }
}

fn match_quant(
    nodes: &[PNode],
    ni: usize,
    inner: &PNode,
    q: Quant,
    s: &[u8],
    pos: usize,
    caps: &mut Vec<Option<(usize, usize)>>,
    whole_start: usize,
) -> Option<usize> {
    // Expand the quantifier over the single-atom inner node (or a capture).
    match inner {
        PNode::Atom(p) => {
            // %1..%9 multi-char backreference
            if let Pat::BackRef(n) = p {
                let span = if *n >= 1 && *n - 1 < caps.len() {
                    caps[*n - 1]
                } else {
                    None
                };
                if let Some((a, b)) = span {
                    if s.len() >= b && s[pos..].starts_with(&s[a..b][..]) {
                        return match_here(nodes, ni + 1, s, pos + (b - a), caps, whole_start);
                    }
                }
                return None;
            }
            // %0 whole match
            if *p == Pat::Char(0) {
                let wlen = pos - whole_start;
                if wlen > 0 && s.len() - pos >= wlen && &s[pos..pos + wlen] == &s[whole_start..pos] {
                    return match_here(nodes, ni + 1, s, pos + wlen, caps, whole_start);
                }
                return None;
            }
            // count greedy run
            let mut max = pos;
            if let Pat::Balanced(x, y) = p {
                let mut depth = 0i32;
                let mut k = pos;
                while k < s.len() {
                    if s[k] == *x { depth += 1; }
                    else if s[k] == *y { depth -= 1; if depth == 0 { k += 1; break; } }
                    k += 1;
                }
                if depth == 0 {
                    max = k;
                }
            } else {
                while max < s.len() && atom_matches_one(p, s, max, caps) {
                    max += 1;
                }
            }
            match q {
                Quant::Star | Quant::Plus => {
                    let min = if q == Quant::Plus { pos + 1 } else { pos };
                    let mut end = max;
                    loop {
                        if end >= min {
                            if let Some(r) = match_here(nodes, ni + 1, s, end, caps, whole_start) {
                                return Some(r);
                            }
                        }
                        if end == pos { break; }
                        end -= 1;
                    }
                    None
                }
                Quant::Minus => {
                    let mut end = pos;
                    loop {
                        if let Some(r) = match_here(nodes, ni + 1, s, end, caps, whole_start) {
                            return Some(r);
                        }
                        if end >= max { break; }
                        end += 1;
                    }
                    None
                }
                Quant::Opt => {
                    if max > pos {
                        if let Some(r) = match_here(nodes, ni + 1, s, max, caps, whole_start) {
                            return Some(r);
                        }
                    }
                    match_here(nodes, ni + 1, s, pos, caps, whole_start)
                }
                Quant::One => {
                    if max > pos {
                        match_here(nodes, ni + 1, s, max, caps, whole_start)
                    } else {
                        None
                    }
                }
            }
        }
        PNode::Capture(_, _) => {
            // quantified capture: match once (Lua disallows quantifiers on
            // groups; be permissive and treat as One).
            match_here(&[inner.clone()], 0, s, pos, caps, whole_start)
                .and_then(|e| match_here(nodes, ni + 1, s, e, caps, whole_start))
        }
        PNode::Quant(..) => None,
    }
}

/// Find the first (leftmost) match of `compiled` in `s` starting the search
/// at `from` (0-based byte offset). Returns (start, end, captures) or None.
pub fn find(compiled: &Compiled, s: &[u8], from: usize) -> Option<(usize, usize, Vec<Option<(usize, usize)>>)> {
    let mut start = from;
    loop {
        let mut caps: Vec<Option<(usize, usize)>> = vec![None; compiled.n_captures.max(1)];
        if let Some(end) = match_here(&compiled.nodes, 0, s, start, &mut caps, start) {
            return Some((start, end, caps));
        }
        if compiled.anchored || start >= s.len() {
            return None;
        }
        start += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m<'a>(pat: &[u8], s: &[u8]) -> Option<(usize, usize, Vec<Option<(usize, usize)>>)> {
        let c = compile(pat).expect("compile");
        find(&c, s, 0)
    }

    #[test]
    fn basics() {
        let (a, b, _) = m(b"hello", b"xxhelloyy").unwrap();
        assert_eq!((a, b), (2, 7));
        let (a, b, caps) = m(b"(%d+)", b"abc123").unwrap();
        assert_eq!((a, b), (3, 6));
        assert_eq!(caps[0], Some((3, 6)));
        let (_, _, caps) = m(b"(%w+)%s(%w+)", b"hello world").unwrap();
        assert_eq!(caps[0], Some((0, 5)));
        assert_eq!(caps[1], Some((6, 11)));
        let (a, b, _) = m(b"^abc", b"abcdef").unwrap();
        assert_eq!((a, b), (0, 3));
        assert!(m(b"^abc", b"xabc").is_none());
        let (a, b, _) = m(b"abc$", b"xabc").unwrap();
        assert_eq!((a, b), (1, 4));
        let (_, _, caps) = m(b"%b()", b"a(b)c").unwrap();
        assert_eq!(caps.len(), 0);
    }

    #[test]
    fn quant_lazy() {
        let (a, b, _) = m(b"a-", b"aaa").unwrap();
        assert_eq!((a, b), (0, 0));
        let (a, b, _) = m(b"a-", b"baac").unwrap();
        assert_eq!((a, b), (1, 1));
        let (_, _, caps) = m(b"<(.-)>", b"<x><y>").unwrap();
        assert_eq!(caps[0], Some((1, 2)));
    }

    #[test]
    fn front_back() {
        let (a, b, _) = m(b"%f[%w]%w+", b" hi").unwrap();
        assert_eq!(a, 1);
        let (a, _, caps) = m(b"(%w+)%s+%1", b"abc abc").unwrap();
        assert_eq!(caps[0], Some((0, 3)));
    }
}
