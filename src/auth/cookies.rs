//! Reading cookies out of a `Cookie` header.

/// Read a named cookie out of a `Cookie` header value.
///
/// The first match wins, which is what browsers do, and a value that later
/// turns out to be unusable does **not** cause a fall-through to the next entry
/// of the same name. A
/// reader that keeps looking after a rejection can be walked through a list of
/// guesses. The tab session's reader takes the opposite side deliberately: see
/// `read_session_cookie` in the server crate.
#[must_use]
pub fn read_cookie<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    cookie_entries(cookie_header)
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

/// Split a `Cookie` header value into its `(name, value)` pairs, in the order
/// the client sent them.
///
/// The only cookie tokenizer in the tree, so every reader gives one answer for
/// one header. An entry with no `=` is skipped, not the end of the scan: a
/// valueless cookie is legal, and stopping at a neighbour's would sign the
/// visitor out with nothing to say why.
pub fn cookie_entries(cookie_header: &str) -> impl Iterator<Item = (&str, &str)> + '_ {
    cookie_header.split(';').filter_map(|entry| {
        let (key, value) = entry.trim().split_once('=')?;
        Some((key.trim(), value.trim()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cookie_is_found_among_its_neighbours() {
        let header = "theme=dark; __Host-albedo_session=tok123; __Host-albedo-session=abc";
        assert_eq!(read_cookie(header, "__Host-albedo_session"), Some("tok123"));
        assert_eq!(read_cookie(header, "theme"), Some("dark"));
        assert_eq!(read_cookie(header, "absent"), None);
    }

    /// The two names differ by one character, which a loose match would erase.
    #[test]
    fn the_tab_cookie_is_not_mistaken_for_the_auth_cookie() {
        let header = "__Host-albedo-session=9f1c8a70-0000-4000-8000-000000000000";
        assert_eq!(read_cookie(header, "__Host-albedo_session"), None);
        assert!(read_cookie(header, "__Host-albedo-session").is_some());
    }

    #[test]
    fn a_cookie_header_without_an_equals_sign_does_not_panic() {
        assert_eq!(read_cookie("malformed", "anything"), None);
    }

    /// A valueless entry ahead of the session cookie is the dangerous order:
    /// stopping there returns no token, and a signed-in user is answered as
    /// anonymous with no error anywhere to explain it.
    #[test]
    fn a_valueless_entry_before_the_target_does_not_hide_it() {
        let header = "consent; __Host-albedo_session=tok123";
        assert_eq!(read_cookie(header, "__Host-albedo_session"), Some("tok123"));
    }

    /// The same header the other way round — so the test above cannot pass by
    /// accident on a scan that simply stops early.
    #[test]
    fn a_valueless_entry_after_the_target_does_not_hide_it() {
        let header = "__Host-albedo_session=tok123; consent";
        assert_eq!(read_cookie(header, "__Host-albedo_session"), Some("tok123"));
    }

    #[test]
    fn a_header_of_only_valueless_entries_finds_nothing() {
        assert_eq!(
            read_cookie("consent; dnt; whatever", "__Host-albedo_session"),
            None
        );
    }

    /// The tokenizer is now shared by all three readers, so its behaviour is
    /// tested directly rather than only through whichever caller happens to
    /// exercise it.
    #[test]
    fn the_tokenizer_yields_trimmed_pairs_in_order_and_drops_valueless_entries() {
        let entries: Vec<_> = cookie_entries("  a=1 ; consent;  b = 2 ; ; c=3").collect();
        assert_eq!(entries, vec![("a", "1"), ("b", "2"), ("c", "3")]);
    }

    /// A value may legally contain `=` — base64 padding is the common case, and
    /// a session token is base64url. Splitting on the *first* `=` is what keeps
    /// that intact; splitting on the last, or refusing the entry, would corrupt
    /// the token into something that simply fails to resolve.
    #[test]
    fn a_value_containing_equals_signs_survives_intact() {
        assert_eq!(read_cookie("t=YWJjZA==", "t"), Some("YWJjZA=="));
        assert_eq!(read_cookie("a=1; t=x=y=z", "t"), Some("x=y=z"));
    }

    /// An empty value is a real cookie, distinct from an absent one.
    #[test]
    fn an_empty_value_is_present_not_absent() {
        assert_eq!(read_cookie("a=; b=2", "a"), Some(""));
        assert_eq!(read_cookie("a=; b=2", "c"), None);
    }
}
