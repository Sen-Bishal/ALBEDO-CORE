//! `import data from "./data.json"`.
//!
//! A `.json` file is a module where another file imports it, and data everywhere
//! else, so nothing here looks for JSON files: the scanner and the evaluator each
//! take the ones the app's modules name. From then on it is a module like any
//! other, because [`crate::markdown::read_module_source`] hands every loader the
//! JavaScript it lowers to: `export default <the file>`.

use std::io::{Error, ErrorKind};
use std::path::Path;

/// Whether `path` names a JSON module.
#[must_use]
pub fn is_json_module(path: impl AsRef<Path>) -> bool {
    path.as_ref().extension().is_some_and(|ext| ext == "json")
}

/// Whether an import specifier names a JSON file of this project.
#[must_use]
pub fn is_json_import(source: &str) -> bool {
    source.starts_with('.') && is_json_module(source)
}

/// The module `text` stands for.
///
/// The text goes in as it is written once it is known to be JSON, which is also
/// JavaScript: printing the parsed value again would lose the order of its keys.
///
/// # Errors
/// `InvalidData`, naming the file, when it is not JSON.
pub fn lower(path: &Path, text: &str) -> std::io::Result<String> {
    let text = text.trim_start_matches('\u{feff}').trim();
    serde_json::from_str::<serde::de::IgnoredAny>(text).map_err(|err| {
        Error::new(
            ErrorKind::InvalidData,
            format!("{} is not valid JSON: {err}", path.display()),
        )
    })?;
    Ok(format!("export default ({text});\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_json_file_is_a_module_with_its_keys_in_order() {
        let lowered = lower(Path::new("a.json"), "\u{feff}{\"z\": 1, \"a\": [true]}\n").unwrap();
        assert_eq!(lowered, "export default ({\"z\": 1, \"a\": [true]});\n");
    }

    #[test]
    fn what_is_not_json_is_refused_by_name() {
        for text in ["", "{a: 1}", "[1,]", "1); alert(1); ("] {
            let error = lower(Path::new("bad.json"), text).unwrap_err().to_string();
            assert!(error.contains("bad.json"), "{text:?}: {error}");
        }
    }

    #[test]
    fn only_relative_json_specifiers_are_the_projects() {
        assert!(is_json_import("../data.json"));
        assert!(!is_json_import("some-package/data.json"));
        assert!(!is_json_import("./data"));
    }
}
