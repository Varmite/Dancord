//! Emoji by name, as in Discord: `:smile:` becomes 😄 when sent, and typing `:smi` offers the emoji that match.
//! A server's own (custom) emoji win over the standard ones, which use GitHub's gemoji names, as Discord's do.

/// A server's custom emoji: (name, the code Discord wants: `<:name:id>` or `<a:name:id>`).
pub type Custom<'a> = (&'a str, &'a str);

/// Every `:name:` in `text` that names an emoji, swapped for it. Anything else is left exactly as typed: unknown names,
/// times like 12:30:45, custom-emoji codes already written out (`<:pog:123>`), and code (between backticks: `x` or
/// triple-backtick blocks), as Discord leaves it.
pub fn expand(text: &str, customs: &[Custom]) -> String {
    // the stretches between backticks alternate: text, code, text, … (a ``` fence is three toggles, so it works too)
    text.split('`').enumerate().map(|(i, part)| if i % 2 == 0 { expand_text(part, customs) } else { part.to_owned() })
        .collect::<Vec<_>>().join("`")
}

fn expand_text(text: &str, customs: &[Custom]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find(':') {
        let after = &rest[open + 1..];
        let name_len = after.find(|c: char| !is_name_char(c)).unwrap_or(after.len());
        let closed = after[name_len..].starts_with(':');
        // `<:name:id>` / `<a:name:id>`: already a custom emoji's code
        let in_code = rest[..open].ends_with('<') || rest[..open].ends_with("<a");
        let found = (name_len > 0 && closed && !in_code).then(|| lookup(&after[..name_len], customs)).flatten();
        match found {
            Some(e) => { out.push_str(&rest[..open]); out.push_str(&e); rest = &after[name_len + 1..]; }
            None => { out.push_str(&rest[..open + 1]); rest = after; }
        }
    }
    out.push_str(rest);
    out
}

fn is_name_char(c: char) -> bool { c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '+' }

fn lookup(name: &str, customs: &[Custom]) -> Option<String> {
    if let Some((_, code)) = customs.iter().find(|(n, _)| *n == name) { return Some((*code).to_owned()); }
    emojis::get_by_shortcode(name).map(|e| e.as_str().to_owned())
}

/// One suggestion while typing `:na…`.
pub struct Suggestion {
    pub name: String,         // shown as :name:
    pub insert: String,       // what replaces the typed `:na…`
    pub glyph: Option<String>, // a standard emoji's character (drawn from Twemoji); None: one of the server's own
}

/// If the text ends in `:` and at least two name characters, typed at the start or after a space, where that `:` is
/// and the emoji whose names start that way (custom ones first, then shortest names first), at most `max`.
pub fn suggest(text: &str, customs: &[Custom], max: usize) -> Option<(usize, Vec<Suggestion>)> {
    let colon = text.rfind(':')?;
    let typed = &text[colon + 1..];
    if typed.len() < 2 || !typed.chars().all(is_name_char) { return None; }
    if colon > 0 && !text[..colon].ends_with(char::is_whitespace) { return None; } // mid-word, or right after a :code:
    let q = typed.to_lowercase();
    let mut out: Vec<Suggestion> = customs.iter().filter(|(n, _)| n.to_lowercase().starts_with(&q))
        .map(|(n, _)| Suggestion { name: (*n).to_owned(), insert: format!(":{n}: "), glyph: None }).take(max).collect();
    let mut standard: Vec<(&str, &emojis::Emoji)> = emojis::iter().flat_map(|e| e.shortcodes().map(move |s| (s, e))).filter(|(s, _)| s.starts_with(&q)).collect();
    standard.sort_by_key(|(s, _)| (s.len(), *s));
    out.extend(standard.into_iter().take(max.saturating_sub(out.len()))
        .map(|(s, e)| Suggestion { name: s.to_owned(), insert: format!("{} ", e.as_str()), glyph: Some(e.as_str().to_owned()) }));
    (!out.is_empty()).then_some((colon, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_emoji() {
        let customs = [("pog", "<:pog:77>"), ("smile", "<:smile:88>")];
        assert_eq!(expand("hi :wave: there", &[]), "hi 👋 there");
        assert_eq!(expand(":heart::+1:", &[]), "❤️👍");
        assert_eq!(expand("so :pog: and :smile:", &customs), "so <:pog:77> and <:smile:88>"); // the server's own first
        assert_eq!(expand("already <:pog:77> and <a:dance:9>", &customs), "already <:pog:77> and <a:dance:9>");
        assert_eq!(expand("at 12:30:45, :notanemoji: :", &[]), "at 12:30:45, :notanemoji: :");
        assert_eq!(expand("no colons", &[]), "no colons");
        assert_eq!(expand(":wave: `:wave:` :wave:", &[]), "👋 `:wave:` 👋"); // code stays as typed
        assert_eq!(expand("```\n:wave:\n``` :wave:", &[]), "```\n:wave:\n``` 👋");
    }

    #[test]
    fn typing_offers_matches() {
        let customs = [("smirkcat", "<:smirkcat:1>")];
        let (at, list) = suggest("hello :smi", &customs, 8).unwrap();
        assert_eq!(at, 6);
        assert_eq!(list[0].name, "smirkcat"); // custom first
        assert!(list.iter().any(|s| s.name == "smile" && s.insert == "😄 "));
        assert!(list.len() <= 8);
        assert!(suggest("hello :s", &customs, 8).is_none()); // one letter: not yet
        assert!(suggest("hello:smi", &customs, 8).is_none()); // mid-word
        assert!(suggest(":smile: more", &customs, 8).is_none()); // nothing being typed
        assert!(suggest("time 12:30", &customs, 8).is_none()); // digits after a non-space
    }
}
