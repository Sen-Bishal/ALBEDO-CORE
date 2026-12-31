//! Holes: where a page's markup waits for a component drawn somewhere else.
//!
//! A page's static HTML does not hold the markup of a component the server
//! draws per request, nor of an island. It holds
//! `<div id="{placeholder}" data-albedo-tier="{b|c}"></div>` where the component
//! was written, and whoever draws the component replaces that exact div.
//!
//! One placeholder id names one *component*, so a page that used a component
//! twice had two identical holes, and both were filled with the same markup:
//! `<Price of="Tea" /><Price of="Milk" />` was two prices for milk. So a hole can
//! also carry **what this use of the component was given**, in
//! [`PROPS_ATTR`]. The attribute never reaches a browser: the build settles the
//! holes it can, and the serve path consumes the rest.

use std::collections::BTreeMap;

use serde_json::Value;

/// Carries a hole's own props, as escaped JSON.
pub const PROPS_ATTR: &str = "data-albedo-props";

/// One hole found in rendered markup.
#[derive(Debug, Clone, PartialEq)]
pub struct Hole {
    /// Byte range of the whole `<div …></div>`.
    pub start: usize,
    pub end: usize,
    pub placeholder_id: String,
    /// `b` or `c`.
    pub tier: char,
    /// `None`: no attribute. `Some(None)`: an attribute that did not parse.
    pub carried: Option<Option<Value>>,
}

/// The empty hole for `placeholder_id`, as every fill pass matches it.
#[must_use]
pub fn hole_html(placeholder_id: &str, tier: char) -> String {
    format!("<div id=\"{placeholder_id}\" data-albedo-tier=\"{tier}\"></div>")
}

/// [`hole_html`], carrying `props`.
#[must_use]
pub fn hole_html_with(placeholder_id: &str, tier: char, props: &Value) -> String {
    format!(
        "<div id=\"{placeholder_id}\" data-albedo-tier=\"{tier}\" {PROPS_ATTR}=\"{}\"></div>",
        escape_attr(&props.to_string())
    )
}

/// Every hole in `html`, in document order.
#[must_use]
pub fn find_holes(html: &str) -> Vec<Hole> {
    const OPEN: &str = "<div id=\"__";
    const TIER: &str = "\" data-albedo-tier=\"";
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = html[from..].find(OPEN) {
        let start = from + offset;
        from = start + OPEN.len();
        if let Some(hole) = read_hole(html, start, "<div id=\"".len(), TIER) {
            from = hole.end;
            found.push(hole);
        }
    }
    found
}

/// The hole whose `<div` is at `start`, or `None` when that div is not one.
fn read_hole(html: &str, start: usize, id_at: usize, tier_open: &str) -> Option<Hole> {
    let rest = html.get(start + id_at..)?;
    let (placeholder_id, rest) = rest
        .split_once('"')
        .map(|(id, _)| (id, &rest[id.len()..]))?;
    let rest = rest.strip_prefix(tier_open)?;
    let tier = rest
        .chars()
        .next()
        .filter(|tier| matches!(tier, 'b' | 'c'))?;
    let rest = rest[1..].strip_prefix('"')?;
    let (carried, rest) = match rest
        .strip_prefix(' ')
        .and_then(|rest| rest.strip_prefix(PROPS_ATTR))
        .and_then(|rest| rest.strip_prefix("=\""))
    {
        Some(value) => {
            let close = value.find('"')?;
            let parsed = serde_json::from_str(&unescape_attr(&value[..close])).ok();
            (Some(parsed), &value[close + 1..])
        }
        None => (None, rest),
    };
    let rest = rest.strip_prefix("></div>")?;
    Some(Hole {
        start,
        end: html.len() - rest.len(),
        placeholder_id: placeholder_id.to_string(),
        tier,
        carried,
    })
}

/// `html` with each hole replaced by what `fill` answers for it. `None` leaves
/// the hole as it was.
pub fn replace_holes(html: &str, mut fill: impl FnMut(&Hole) -> Option<String>) -> String {
    let holes = find_holes(html);
    if holes.is_empty() {
        return html.to_string();
    }
    let mut out = String::with_capacity(html.len());
    let mut at = 0;
    for hole in &holes {
        if let Some(filled) = fill(hole) {
            out.push_str(&html[at..hole.start]);
            out.push_str(&filled);
            at = hole.end;
        }
    }
    out.push_str(&html[at..]);
    out
}

/// What stands for a piece of the page's own markup in a component's props while
/// it is drawn: markup is not data, and a string would come out escaped. The
/// private-use characters around it are ones no page writes.
fn markup_token(prop: &str) -> String {
    format!("\u{e000}albedo-markup:{prop}\u{e000}")
}

/// Put a stand-in for each piece of `markup` into `props`.
pub fn hand_markup(props: &mut serde_json::Map<String, Value>, markup: &BTreeMap<String, String>) {
    for prop in markup.keys() {
        props.insert(prop.clone(), Value::String(markup_token(prop)));
    }
}

/// Put each piece of `markup` where the component drew its stand-in.
#[must_use]
pub fn place_markup(mut html: String, markup: &BTreeMap<String, String>) -> String {
    for (prop, given) in markup {
        html = html.replace(&markup_token(prop), given);
    }
    html
}

/// The attribute escape both renderers use.
fn escape_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The inverse of [`escape_attr`]. `&amp;` last, or `&amp;quot;` would lose one
/// level more than it was given.
fn unescape_attr(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_hole_is_found_with_what_it_carries() {
        let props = json!({ "label": "a\"b&quot;<c>", "start": 5 });
        let html = format!(
            "<main>{}<p id=\"__x\">no</p>{}</main>",
            hole_html("__b_stat_1", 'b'),
            hole_html_with("__c_lab_2", 'c', &props)
        );
        let holes = find_holes(&html);
        assert_eq!(holes.len(), 2);
        assert_eq!(holes[0].placeholder_id, "__b_stat_1");
        assert_eq!((holes[0].tier, holes[0].carried.clone()), ('b', None));
        assert_eq!(holes[1].placeholder_id, "__c_lab_2");
        assert_eq!(holes[1].carried, Some(Some(props)));
        assert_eq!(&html[holes[1].end..], "</main>");
    }

    #[test]
    fn a_div_that_is_not_a_hole_is_left_alone() {
        for html in [
            r#"<div id="__c_a_1" data-albedo-tier="c">filled</div>"#,
            r#"<div id="__c_a_1"></div>"#,
            r#"<div id="__c_a_1" data-albedo-tier="x"></div>"#,
            r#"<div id="__c_a_1" data-albedo-tier="c" data-albedo-props="{"#,
            r#"<div id="__"#,
        ] {
            assert!(find_holes(html).is_empty(), "{html}");
            assert_eq!(replace_holes(html, |_| Some("X".into())), html);
        }
    }

    #[test]
    fn holes_are_replaced_in_place() {
        let html = format!(
            "a{}b{}c",
            hole_html("__c_a_1", 'c'),
            hole_html("__c_b_2", 'c')
        );
        let out = replace_holes(&html, |hole| {
            (hole.placeholder_id == "__c_b_2").then(|| "B".to_string())
        });
        assert_eq!(out, format!("a{}bBc", hole_html("__c_a_1", 'c')));
    }

    #[test]
    fn an_unreadable_attribute_is_told_from_no_attribute() {
        let html = r#"<div id="__c_a_1" data-albedo-tier="c" data-albedo-props="{oops"></div>"#;
        assert_eq!(find_holes(html)[0].carried, Some(None));
    }
}
