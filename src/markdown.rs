//! Discord's message formatting, taken apart for drawing: **bold**, *italics*, __underline__, ~~strikethrough~~, `code`,
//! ||spoilers||, # headings, -# small print, > quotes, - lists, ``` blocks, [links](url) and <t:…> times.

use crate::discord;

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub code: bool,
    pub spoiler: Option<usize>, // which of the message's spoilers this is in: each is revealed by itself
}

#[derive(PartialEq, Debug)]
pub enum Span<'a> {
    Text(&'a str, Style), // may still hold emoji codes and bare links
    Link { text: &'a str, url: &'a str, style: Style },
    Time(i64, char, Style), // unix seconds, and how to write it (Discord's t T d D f F R)
}

#[derive(PartialEq, Debug)]
pub enum Block<'a> {
    Text(Vec<Span<'a>>),
    Heading(u8, Vec<Span<'a>>), // 1 (biggest) to 3
    Small(Vec<Span<'a>>),
    Quote(Vec<Span<'a>>),
    Bullet(usize, Vec<Span<'a>>), // how far it's indented
    Code(&'a str, Option<usize>), // and the spoiler it's in
}

/// Goes before a mark in a name we put into a message's text, so it's drawn and not taken for formatting.
/// A private-use character: unlike a backslash, `plain` can tell it from what people typed.
const ESC: char = '\u{e0ff}';

/// A name to put into text that `parse` gets to see.
pub fn literal(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for (i, c) in name.char_indices().filter(|(_, c)| *c != ESC) {
        let in_word = c == '_' && name[..i].ends_with(char::is_alphanumeric) && name[i + 1..].starts_with(char::is_alphanumeric);
        if "\\*_~|`[<".contains(c) && !in_word { out.push(ESC); }
        out.push(c);
    }
    out
}

/// The text as people see it, without what `literal` added.
pub fn plain(text: &str) -> String { text.replace(ESC, "") }

/// Whether the link `url` is only in spoilers of `text`, so its preview has to be hidden too.
pub fn in_spoiler(text: &str, url: &str) -> bool {
    let all = Whole::new(text);
    // the whole address, not the start of a longer one
    let whole = |i: usize| { let rest = text[i + url.len()..].trim_start_matches('/'); rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || "|)>*_~`\"',".contains(c)) };
    let mut at = text.match_indices(url).filter(|(i, _)| !url.is_empty() && whole(*i)).map(|(i, _)| all.spoiler(i).is_some()).peekable();
    // Discord may write the address a little differently: then any link in a spoiler could be the one
    if at.peek().is_none() { return all.hidden.iter().any(|&(from, to)| text[from..to].contains("://")); }
    at.all(|hidden| hidden)
}

/// The whole message, with where its spoilers are: one can span lines, lists and code blocks, so they're found first.
struct Whole<'a> {
    text: &'a str,
    fences: Vec<(usize, usize)>, // ``` blocks, marks included
    hidden: Vec<(usize, usize)>, // where the two || of each spoiler start
}

impl<'a> Whole<'a> {
    fn new(text: &'a str) -> Self {
        let (mut fences, mut at) = (Vec::new(), 0);
        while let Some(start) = text[at..].find("```").map(|n| at + n) {
            let Some(len) = text[start + 3..].find("```") else { break };
            if text[start + 3..start + 3 + len].trim().is_empty() || text[..start].ends_with('\\') { break; }
            at = start + 6 + len;
            fences.push((start, at));
        }
        // a mark opened in a quote, heading or list item closes there or not at all; one in plain text may run on through them
        let (b, mut hidden, mut open, mut i, mut next) = (text.as_bytes(), Vec::new(), None::<(usize, usize)>, 0, 0); // open: (where, until where it can close)
        let (mut block_end, mut plain) = (0, true); // of the block `i` is in
        while i < b.len() {
            while fences.get(next).is_some_and(|f| f.0 < i) { next += 1; }
            let fence = fences.get(next).copied().unwrap_or((b.len(), b.len()));
            if i == fence.0 {
                i = fence.1;
                if let Some((_, until)) = &mut open { *until = (*until).max(text[i..].find('\n').map_or(b.len(), |n| i + n)); }
                continue;
            }
            if i >= block_end {
                let len = block_len(&text[i..]);
                (plain, block_end) = (len.is_none(), i + len.unwrap_or(0));
                while plain && block_end < b.len() { // up to the next line that starts a block
                    block_end = text[block_end..].find('\n').map_or(b.len(), |n| block_end + n + 1);
                    if block_len(&text[block_end..]).is_some() { break; }
                }
            }
            if open.is_some_and(|(_, until)| i >= until) { open = None; }
            match b[i] {
                b'\\' => i += 1 + b.get(i + 1).is_some_and(u8::is_ascii_punctuation) as usize,
                b'`' => i += code_span(&text[i..fence.0.min(block_end)]).map_or_else(|| run(b, i), |(len, _)| len),
                b'|' if run(b, i) >= 2 => match open {
                    None => { open = Some((i, if plain { usize::MAX } else { block_end })); i += 2; }
                    Some((from, _)) => {
                        let (n, to) = (run(b, i), i + run(b, i) - 2);
                        if to > from + 2 { hidden.push((from, to)); open = None; }
                        i += n;
                    }
                },
                _ if b[i..].starts_with(ESC.to_string().as_bytes()) => i += ESC.len_utf8() + 1,
                _ => i += 1,
            }
        }
        Whole { text, fences, hidden }
    }

    /// Where `part`, a piece of the text, starts in it.
    fn at(&self, part: &str) -> usize { part.as_ptr() as usize - self.text.as_ptr() as usize }

    /// Which spoiler that place is in.
    fn spoiler(&self, at: usize) -> Option<usize> {
        let i = self.hidden.partition_point(|h| h.0 <= at).checked_sub(1)?;
        (at < self.hidden[i].1).then_some(i)
    }

    /// The first || of a spoiler from `at` on.
    fn next_mark(&self, at: usize) -> usize {
        match self.hidden.get(self.hidden.partition_point(|h| h.1 < at)) { Some(h) if h.0 >= at => h.0, Some(h) => h.1, None => usize::MAX }
    }
}

/// How long the quote, heading, small print or list item at the start of `text` is; None: it's plain text. As `lines` tells them apart.
fn block_len(text: &str) -> Option<usize> {
    if text.starts_with(">>> ") { return Some(text.len()); }
    let line = |from: usize| text[from..].find('\n').map_or(text.len(), |n| from + n + 1);
    if text.starts_with("> ") {
        let mut end = 0;
        while text[end..].starts_with("> ") { end = line(end); }
        return Some(end);
    }
    let first = &text[..line(0)];
    let inner = first.trim_start_matches(' ');
    let t = ["# ", "## ", "### ", "-# "].iter().find_map(|m| first.strip_prefix(m)).or(inner.strip_prefix("- ")).or(inner.strip_prefix("* "))?;
    (!t.trim().is_empty()).then_some(first.len())
}

/// How many times the byte at `i` is repeated.
fn run(b: &[u8], i: usize) -> usize { b[i..].iter().take_while(|&&x| x == b[i]).count() }

pub fn parse(text: &str) -> Vec<Block<'_>> {
    let (all, mut out, mut at) = (Whole::new(text), Vec::new(), 0);
    for &(start, end) in &all.fences {
        let before = &text[at..start];
        lines(&all, before.strip_suffix('\n').unwrap_or(before), &mut out);
        let body = &text[start + 3..end - 3];
        // the first line names the language, if it's one word with code after it
        let code = match body.split_once('\n') {
            Some((lang, code)) if !code.trim().is_empty() && lang.chars().all(|c| c.is_alphanumeric() || "+-_.#".contains(c)) => code,
            _ => body,
        };
        out.push(Block::Code(code.trim_end(), all.spoiler(start)));
        at = end + text[end..].starts_with('\n') as usize;
    }
    lines(&all, &text[at..], &mut out);
    out
}

fn lines<'a>(all: &Whole<'a>, text: &'a str, out: &mut Vec<Block<'a>>) {
    let (mut start, mut at) = (0, 0); // plain lines since `start` belong together
    let spans = |t: &'a str| { let mut out = Vec::new(); inline(all, t, Style::default(), 0, &mut out); out };
    let flush = |range: std::ops::Range<usize>, out: &mut Vec<Block<'a>>| {
        let t = &text[range];
        let s = spans(t.strip_suffix('\n').unwrap_or(t));
        if !s.is_empty() { out.push(Block::Text(s)); }
    };
    let line_end = |from: usize| text[from..].find('\n').map_or(text.len(), |n| from + n);
    while at < text.len() {
        let (begin, end) = (at, line_end(at));
        let body = &text[begin..end];
        at = (end + 1).min(text.len());
        if let Some(q) = text[begin..].strip_prefix(">>> ") { // everything after it
            flush(start..begin, out);
            out.push(Block::Quote(spans(q)));
            return;
        }
        if body.starts_with("> ") { // and the quoted lines after it
            let (mut s, mut blank) = (Vec::new(), true);
            at = begin;
            while text[at..].starts_with("> ") {
                let (from, end) = (at + 2, line_end(at));
                at = (end + 1).min(text.len());
                blank &= text[from..end].trim().is_empty();
                s.extend(spans(&text[from..if text[at..].starts_with("> ") { at } else { end }]));
            }
            if blank { continue; }
            flush(start..begin, out);
            start = at;
            out.push(Block::Quote(s));
            continue;
        }
        let inner = body.trim_start_matches(' ');
        let (n, t): (usize, _) = if let Some(t) = body.strip_prefix("# ") { (1, t) }
            else if let Some(t) = body.strip_prefix("## ") { (2, t) }
            else if let Some(t) = body.strip_prefix("### ") { (3, t) }
            else if let Some(t) = body.strip_prefix("-# ") { (4, t) }
            else if let Some(t) = inner.strip_prefix("- ").or(inner.strip_prefix("* ")) { (6, t) }
            else { continue };
        if t.trim().is_empty() { continue; }
        flush(start..begin, out);
        start = at;
        let s = spans(t);
        out.push(match n { 4 => Block::Small(s), 6 => Block::Bullet((body.len() - inner.len()).min(12), s), _ => Block::Heading(n as u8, s) });
    }
    flush(start..text.len(), out);
}

fn inline<'a>(all: &Whole<'a>, text: &'a str, style: Style, depth: usize, out: &mut Vec<Span<'a>>) {
    let (mut i, mut start) = (0, 0); // text since `start` isn't in `out` yet
    let mut dead: Vec<&str> = Vec::new(); // marks nothing further on closes: not searched for again
    let here = |t: &str| Style { spoiler: all.spoiler(all.at(t)), ..style };
    let push = |out: &mut Vec<Span<'a>>, t: &'a str| if !t.is_empty() { out.push(Span::Text(t, here(t))) };
    'next: while i < text.len() {
        let rest = &text[i..];
        let mark = all.next_mark(all.at(rest)).saturating_sub(all.at(rest)); // how far the next || is
        if mark == 0 {
            push(out, &text[start..i]);
            i += 2;
            start = i;
            continue;
        }
        // links and emoji codes keep their underscores and stars
        if rest.starts_with("https://") || rest.starts_with("http://") {
            i += rest.find(|c: char| c.is_whitespace() || c == '<' || c == '>').unwrap_or(rest.len()).min(mark);
            continue;
        }
        if rest.strip_prefix(['\\', ESC]).is_some_and(|r| r.starts_with(|c: char| c.is_ascii_punctuation())) {
            push(out, &text[start..i]);
            start = i + rest.chars().next().map_or(1, char::len_utf8);
            i = start + 1;
            continue;
        }
        match rest.as_bytes()[0] {
            b'<' => {
                if let Some((len, ..)) = discord::custom_emoji_at(rest) { i += len; continue; }
                if let Some((len, span)) = angled(rest, here(rest)).filter(|(len, _)| *len <= mark) {
                    push(out, &text[start..i]);
                    out.push(span);
                    i += len;
                    start = i;
                    continue;
                }
            }
            b'[' => if let Some((len, label, url)) = masked(rest).filter(|(len, ..)| *len <= mark) {
                push(out, &text[start..i]);
                out.push(Span::Link { text: label, url, style: here(rest) });
                i += len;
                start = i;
                continue;
            },
            b'`' => {
                match code_span(rest) {
                    Some((len, code)) => {
                        push(out, &text[start..i]);
                        out.push(Span::Text(code, Style { code: true, ..here(rest) }));
                        i += len;
                        start = i;
                    }
                    None => i += run(rest.as_bytes(), 0),
                }
                continue;
            }
            b'*' | b'_' | b'~' if depth < 12 => for d in ["***", "**", "*", "___", "__", "_", "~~"] {
                let Some(after) = rest.strip_prefix(d) else { continue };
                // snake_case, @user_names and runs of stars aren't formatting
                let word = d.starts_with('_') && text[..i].ends_with(|c: char| c.is_alphanumeric() || c == '@');
                if word || dead.contains(&d) || after.starts_with(&d[..1]) || (d.len() == 1 && after.starts_with(char::is_whitespace)) { continue; }
                let from = i + d.len();
                let Some(end) = closing(text, from, d) else { dead.push(d); continue };
                push(out, &text[start..i]);
                let mut s = style;
                match d {
                    "***" => (s.bold, s.italic) = (true, true),
                    "**" => s.bold = true,
                    "___" => (s.underline, s.italic) = (true, true),
                    "__" => s.underline = true,
                    "~~" => s.strike = true,
                    _ => s.italic = true,
                }
                inline(all, &text[from..end], s, depth + 1, out);
                i = end + d.len();
                start = i;
                continue 'next;
            },
            _ => {}
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }
    push(out, &text[start..]);
}

/// Where the `d` that closes one opened just before `from` starts.
fn closing(text: &str, from: usize, d: &str) -> Option<usize> {
    let (b, c, mut i) = (text.as_bytes(), d.as_bytes()[0], from);
    while i < b.len() {
        if b[i] == b'\\' { i += 2; continue; }
        if b[i..].starts_with(ESC.to_string().as_bytes()) { i += ESC.len_utf8() + 1; continue; }
        if b[i] == b'`' { i += code_span(&text[i..]).map_or(1, |(len, _)| len); continue; }
        if b[i] != c { i += 1; continue; }
        let run = b[i..].iter().take_while(|&&x| x == c).count();
        let at = (i + run).saturating_sub(d.len()); // of a longer run, the last ones: the rest closes something inside
        let fits = if d.len() == 1 { run != 2 } else { run >= d.len() };
        let word = c == b'_' && text[i + run..].starts_with(char::is_alphanumeric);
        if fits && at > from && !word && !(d.len() == 1 && text[..i].ends_with(char::is_whitespace)) { return Some(at); }
        i += run;
    }
    None
}

/// `code` or ``code with a ` in it`` at the start of `s`: (length, the code).
fn code_span(s: &str) -> Option<(usize, &str)> {
    let n = s.bytes().take_while(|&b| b == b'`').count();
    let mut i = n;
    while let Some(off) = s[i..].find('`') {
        let at = i + off;
        let run = s[at..].bytes().take_while(|&b| b == b'`').count();
        if run == n { return Some((at + n, &s[n..at])); }
        i = at + run;
    }
    None
}

/// `<t:1700000000:R>` or `<https://…>` (a link without its preview) at the start of `s`.
fn angled(s: &str, style: Style) -> Option<(usize, Span<'_>)> {
    let end = s.find('>')?;
    let body = &s[1..end];
    if let Some(t) = body.strip_prefix("t:") {
        let (secs, how) = t.split_once(':').unwrap_or((t, "f"));
        let how = how.chars().next().filter(|c| how.len() == 1 && "tTdDfFR".contains(*c))?;
        return Some((end + 1, Span::Time(secs.parse().ok()?, how, style)));
    }
    let link = (body.starts_with("https://") || body.starts_with("http://")) && !body.contains(char::is_whitespace);
    link.then_some((end + 1, Span::Link { text: body, url: body, style }))
}

/// `[text](https://…)` at the start of `s`: (length, text, url). FakeNitro's emoji links are left for the emoji drawing.
fn masked(s: &str) -> Option<(usize, &str, &str)> {
    let mid = s.find("](")?;
    let (label, rest) = (&s[1..mid], &s[mid + 2..]);
    // addresses can have pairs of parentheses of their own
    let mut depth = 0;
    let end = rest.find(|c| { match c { '(' => depth += 1, ')' => depth -= 1, _ => {} } depth < 0 })?;
    let url = rest[..end].trim_start_matches('<').trim_end_matches('>');
    let ok = (url.starts_with("https://") || url.starts_with("http://")) && !url.contains(char::is_whitespace)
        && !label.trim().is_empty() && !label.contains(['\n', ']']) && !label.contains("://") // one address posing as another
        && discord::fake_emoji_url(url).is_none();
    ok.then_some((mid + 2 + end + 1, label, url))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> Vec<Span<'_>> {
        match parse(text).pop() { Some(Block::Text(s)) => s, other => panic!("{other:?}") }
    }
    const P: Style = Style { bold: false, italic: false, underline: false, strike: false, code: false, spoiler: None };
    const B: Style = Style { bold: true, ..P };
    const I: Style = Style { italic: true, ..P };

    #[test]
    fn inline_styles() {
        assert_eq!(one("a **b** c"), [Span::Text("a ", P), Span::Text("b", B), Span::Text(" c", P)]);
        assert_eq!(one("**a *b***"), [Span::Text("a ", B), Span::Text("b", Style { italic: true, ..B })]);
        assert_eq!(one("*a **b***"), [Span::Text("a ", I), Span::Text("b", Style { bold: true, ..I })]);
        assert_eq!(one("***x*** _y_ __z__ ~~w~~"), [Span::Text("x", Style { italic: true, ..B }), Span::Text(" ", P), Span::Text("y", I), Span::Text(" ", P),
            Span::Text("z", Style { underline: true, ..P }), Span::Text(" ", P), Span::Text("w", Style { strike: true, ..P })]);
        assert_eq!(one("`a*b*` ``c`d``"), [Span::Text("a*b*", Style { code: true, ..P }), Span::Text(" ", P), Span::Text("c`d", Style { code: true, ..P })]);
        assert_eq!(one("||a|| ||**b**||"), [Span::Text("a", Style { spoiler: Some(0), ..P }), Span::Text(" ", P), Span::Text("b", Style { spoiler: Some(1), ..B })]);
        assert_eq!(one(r"\*a\* ¯\\\_(ツ)\_/¯"), [Span::Text("*a", P), Span::Text("* ¯", P), Span::Text("\\", P), Span::Text("_(ツ)", P), Span::Text("_/¯", P)]);
    }

    #[test]
    fn leaves_ordinary_text_alone() {
        for t in ["snake_case_name", "2 * 3 * 4", "f*** you", "s****t", "@some_user_ hi", "https://a.b/x_y_z*w*", "<:my_pog_x:123>", "a < b > c", "**", "_", "||", "`", "\\", "[a](b)", "[https://good.com](https://evil.com)", "é*", "x ``` y"] {
            assert_eq!(one(t), [Span::Text(t, P)], "{t}");
        }
        // hostile input: quick, and no endless nesting
        for t in ["*".repeat(4000), "*_".repeat(2000), "||a".repeat(1300), "`".repeat(3999), "**a ".repeat(1000), "[".repeat(4000), "\\".repeat(4000), "|| ".repeat(1300), "\u{e0ff}é|".repeat(700), "> ||\n".repeat(800), "||`".repeat(1300), "- ||`\n".repeat(700), "> \n".repeat(1300), "\\\n".repeat(1300), "||```a\n".repeat(570), "- é\\é||\n".repeat(400)] { parse(&t); in_spoiler(&t, "x"); }
    }

    #[test]
    fn links_and_times() {
        assert_eq!(one("[docs](https://a.b/c_d) <https://x.y> <t:1700000000:R> <t:5>"), [Span::Link { text: "docs", url: "https://a.b/c_d", style: P }, Span::Text(" ", P),
            Span::Link { text: "https://x.y", url: "https://x.y", style: P }, Span::Text(" ", P), Span::Time(1_700_000_000, 'R', P), Span::Text(" ", P), Span::Time(5, 'f', P)]);
        let fake = "[pog](https://cdn.discordapp.com/emojis/123.webp?size=48&name=pog)";
        assert_eq!(one(fake), [Span::Text(fake, P)]);
        assert_eq!(one("**https://a.b/c**"), [Span::Text("https://a.b/c", B)]);
    }

    /// Whatever is between two || stays hidden, whichever blocks it runs through.
    #[test]
    fn spoilers_hide_everything_in_them() {
        fn shown(text: &str) -> String { // what can be read without opening a spoiler
            parse(text).iter().map(|b| match b {
                Block::Code(c, sp) => if sp.is_none() { (*c).to_owned() } else { String::new() },
                Block::Text(s) | Block::Heading(_, s) | Block::Small(s) | Block::Quote(s) | Block::Bullet(_, s) => s.iter().map(|s| match s {
                    Span::Text(t, st) | Span::Link { text: t, style: st, .. } => if st.spoiler.is_none() { *t } else { "" },
                    Span::Time(_, _, st) => if st.spoiler.is_none() { "time" } else { "" },
                }).collect(),
            }).collect()
        }
        for t in ["a||Ending:\n- he dies\n- she lives||b", "a||```code```||b", "a ||```rs\nx || y\n```||b", "a||**b||** b", "a**||x||**b", "a||https://x.y/z||b", "a||[x](https://y.z)||b",
            "a||x\n# y\nz||b", "a||<t:5>||b", "a||`x`||b", "a|| x ||b", "a||*x||*b"] {
            assert!(!shown(t).contains(['x', 'y', 'z', 'd', 'E', 't', '|']), "{t}: {}", shown(t));
        }
        assert_eq!(shown("> ||a\n> b||\n> c"), "\nc");
        // a stray mark in one block doesn't reach into the next
        assert_eq!(shown("- I don`t mind\n- ||he dies||\n- can`t wait"), "I don`t mindcan`t wait");
        assert_eq!(shown("> if (a || b)\n||he dies||"), "if (a || b)");
        assert_eq!(shown("# a || b\n- c || d\n- ||he dies||\n||x|| y"), "a || bc || d y");
        assert_eq!(shown("> ||```he dies```||"), "");
        assert_eq!(shown("- ||```\nhe dies\n```|| ok"), " ok");
        assert_eq!(shown("[||x||](https://a.b)"), "[](https://a.b)");
        assert_eq!(shown("`||` a || b"), "|| a || b"); // marks in code, and one alone, hide nothing
        assert!(in_spoiler("see ||https://a.b/c.png||", "https://a.b/c.png") && in_spoiler("||https://a.b||", "https://a.b/") && !in_spoiler("https://a.b ||no||", "https://a.b"));
        assert!(!in_spoiler("https://a.b ||https://a.b||", "https://a.b") && !in_spoiler("hi ||there||", "https://a.b") && !in_spoiler("hi", ""));
        assert!(in_spoiler("not https://a.b/12 but ||https://a.b/1||", "https://a.b/1") && !in_spoiler("see (https://a.b/1) ||https://c.d||", "https://a.b/1"));
    }

    /// Names are put into the text before it's parsed: their own stars and underscores stay.
    #[test]
    fn names_are_not_formatting() {
        for name in ["*~Luna~*", "^_^", "a_b", "_x_", "||y||", "`z`", "[n](https://a.b)", "<t:5>"] {
            let text = format!("@{0} hi @{0}", literal(name));
            let read: String = one(&text).iter().map(|s| match s { Span::Text(t, st) if *st == P => *t, other => panic!("{name}: {other:?}") }).collect();
            assert_eq!(read, format!("@{name} hi @{name}"));
            assert_eq!(plain(&text), read);
        }
        assert_eq!(literal("some_user"), "some_user");
        assert_eq!(one(&format!("*hi @{}*", literal("a*"))), [Span::Text("hi @a", I), Span::Text("*", I)]);
    }

    #[test]
    fn blocks() {
        assert_eq!(parse("> first\n> \n> second\nx"), [Block::Quote(vec![Span::Text("first\n", P), Span::Text("\n", P), Span::Text("second", P)]), Block::Text(vec![Span::Text("x", P)])]);
        assert_eq!(one("[Rust](https://en.wikipedia.org/wiki/Rust_(language)) x")[0], Span::Link { text: "Rust", url: "https://en.wikipedia.org/wiki/Rust_(language)", style: P });
        assert_eq!(parse("# Big\nhi\nyou\n-# small\n> said\n- one\n  - two"), [Block::Heading(1, vec![Span::Text("Big", P)]), Block::Text(vec![Span::Text("hi\nyou", P)]),
            Block::Small(vec![Span::Text("small", P)]), Block::Quote(vec![Span::Text("said", P)]), Block::Bullet(0, vec![Span::Text("one", P)]), Block::Bullet(2, vec![Span::Text("two", P)])]);
        assert_eq!(parse("see\n```rust\nlet **x**;\n```\nok"), [Block::Text(vec![Span::Text("see", P)]), Block::Code("let **x**;", None), Block::Text(vec![Span::Text("ok", P)])]);
        assert_eq!(parse("```one line```"), [Block::Code("one line", None)]);
        assert_eq!(parse("a\n>>> b\n# c"), [Block::Text(vec![Span::Text("a", P)]), Block::Quote(vec![Span::Text("b\n# c", P)])]);
        assert_eq!(parse("#hash\n#"), [Block::Text(vec![Span::Text("#hash\n#", P)])]);
        assert!(parse("").is_empty());
    }
}
