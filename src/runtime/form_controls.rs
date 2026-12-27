//! What `value` and `defaultValue` mean on `<textarea>` and `<select>`.
//!
//! JSX gives every form control its value as a prop. HTML gives only `<input>`
//! an attribute for it: a textarea's value is its text, and a select's is the
//! option marked `selected`. Written as an attribute the value is ignored, so an
//! edit form shows an empty box, and saving it overwrites what was there.
//!
//! Both server renderers apply this rule. The pure-Rust one calls it; `QuickJS`'s
//! `h` has the same two steps in JavaScript, and `tests/form_control_values.rs`
//! compares their output.

use serde_json::Value;

use crate::runtime::eval::component::{escape_attr, escape_html, value_to_string};

/// Whether `tag` shows its value as content rather than as an attribute.
#[must_use]
pub fn value_is_content(tag: &str) -> bool {
    matches!(tag, "textarea" | "select")
}

/// Take the value out of a control's props: `value` when it is set, else
/// `defaultValue`.
pub fn take_value(attrs: &mut Vec<(String, Value)>) -> Option<Value> {
    let mut value = None;
    let mut fallback = None;
    attrs.retain(|(name, given)| {
        let slot = match name.as_str() {
            "value" => &mut value,
            "defaultValue" => &mut fallback,
            _ => return true,
        };
        if !given.is_null() {
            *slot = Some(given.clone());
        }
        false
    });
    value.or(fallback)
}

/// A control's content with `value` in it. `inner` is its rendered children.
#[must_use]
pub fn content_with_value(tag: &str, inner: String, value: &Value) -> String {
    if tag == "select" {
        return select_options(&inner, value);
    }
    let text = escape_html(&value_to_string(value));
    // The HTML parser drops a line break that opens a textarea.
    if text.starts_with('\n') {
        format!("\n{text}")
    } else {
        text
    }
}

/// Mark the options of a rendered `<select>` whose value is `value`, or is in it
/// when it is a list.
fn select_options(inner: &str, value: &Value) -> String {
    let wanted: Vec<String> = match value {
        Value::Array(values) => values.iter().map(value_to_string).collect(),
        one => vec![value_to_string(one)],
    };
    let mut out = String::with_capacity(inner.len() + 9);
    let mut rest = inner;
    while let Some(at) = rest.find("<option") {
        let (before, option) = rest.split_at(at);
        out.push_str(before);
        // Attribute values are escaped, so the first `>` ends the tag.
        let Some(end) = option.find('>') else {
            rest = option;
            break;
        };
        let tag = &option[..end];
        let after = &option[end + 1..];
        let chosen = match tag.split_once(" value=\"") {
            Some((_, from)) => {
                let written = from.split('"').next().unwrap_or_default();
                wanted.iter().any(|value| escape_attr(value) == written)
            }
            None => {
                let text = after.split('<').next().unwrap_or_default().trim();
                wanted.iter().any(|value| escape_html(value) == text)
            }
        };
        out.push_str(tag);
        if chosen {
            out.push_str(" selected");
        }
        out.push('>');
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn value_wins_over_default_value_and_neither_stays_an_attribute() {
        let mut attrs = vec![
            ("defaultValue".to_string(), json!("a")),
            ("name".to_string(), json!("n")),
            ("value".to_string(), json!("b")),
        ];
        assert_eq!(take_value(&mut attrs), Some(json!("b")));
        assert_eq!(attrs, vec![("name".to_string(), json!("n"))]);
        let mut unset = vec![
            ("value".to_string(), Value::Null),
            ("defaultValue".to_string(), json!("a")),
        ];
        assert_eq!(take_value(&mut unset), Some(json!("a")));
        assert_eq!(take_value(&mut Vec::new()), None);
    }

    #[test]
    fn a_textarea_holds_its_text() {
        let shown = |text: &str| content_with_value("textarea", String::new(), &json!(text));
        assert_eq!(shown("a </textarea><b>"), "a &lt;/textarea&gt;&lt;b&gt;");
        assert_eq!(shown("\none"), "\n\none", "the parser drops the first");
    }

    #[test]
    fn a_select_marks_the_options_it_holds() {
        let options = r#"<option data-x="1" value="a&amp;b">A</option><optgroup><option> c </option></optgroup><option value="">-</option>"#;
        let marked = |value: Value| {
            content_with_value("select", options.to_string(), &value)
                .matches(" selected>")
                .count()
        };
        assert!(
            content_with_value("select", options.to_string(), &json!("a&b"))
                .starts_with(r#"<option data-x="1" value="a&amp;b" selected>A"#)
        );
        assert_eq!(marked(json!("c")), 1);
        assert_eq!(marked(json!("A")), 0, "an option's value is not its label");
        assert_eq!(marked(json!(["c", ""])), 2);
        assert_eq!(marked(json!("nowhere")), 0);
    }
}
