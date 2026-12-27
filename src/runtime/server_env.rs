//! `process.env` in server code: the names an app declares, and no others.
//!
//! `env: ["STRIPE_KEY", "FROM_EMAIL?"]` in `albedo.config.ts` puts those two in
//! `process.env` for pages, actions, middleware, endpoints and jobs. A trailing
//! `?` marks one the app can run without. The rest of the server's environment
//! stays out of reach, and so does all of it in a browser: a value is never
//! written into code that ships, so there `process.env.STRIPE_KEY` is
//! `undefined`.
//!
//! The declared values are the process's, as an environment is, and every engine
//! reads them when it builds a realm. Boot sets them before the first engine
//! starts.

use rquickjs::{Ctx, Object};
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

static DECLARED: RwLock<Option<Arc<BTreeMap<String, String>>>> = RwLock::new(None);

/// Names the server decides itself.
const RESERVED: &[&str] = &["NODE_ENV"];

/// One entry of the `env` list.
fn parse(entry: &str) -> Result<(&str, bool), String> {
    let (name, optional) = entry
        .strip_suffix('?')
        .map_or((entry, false), |name| (name, true));
    let grammar = name
        .bytes()
        .enumerate()
        .all(|(at, b)| b == b'_' || b.is_ascii_alphabetic() || (at > 0 && b.is_ascii_digit()));
    if name.is_empty() || !grammar {
        return Err(format!(
            "`{entry}` is not a variable name: write letters, digits and `_`, with a `?` at the \
             end for one the app can run without"
        ));
    }
    if RESERVED.contains(&name) {
        return Err(format!("`{name}` is set by the server; remove it"));
    }
    Ok((name, optional))
}

/// Check the shape of an `env` list, without reading any value.
///
/// # Errors
/// The first entry that is not a variable name.
pub fn validate(entries: &[String]) -> Result<(), String> {
    entries
        .iter()
        .try_for_each(|entry| parse(entry).map(|_| ()))
}

/// The declared names, without their `?`.
#[must_use]
pub fn names(entries: &[String]) -> Vec<&str> {
    entries
        .iter()
        .filter_map(|entry| parse(entry).ok())
        .map(|(name, _)| name)
        .collect()
}

/// Read the declared variables and hand them to every realm built from now on.
/// Returns the required ones that are unset or empty; what that means is the
/// caller's: a server does not start, a build carries on.
///
/// # Errors
/// As [`validate`].
pub fn declare(
    entries: &[String],
    read: impl Fn(&str) -> Option<String>,
) -> Result<Vec<String>, String> {
    let mut values = BTreeMap::new();
    let mut missing = Vec::new();
    for entry in entries {
        let (name, optional) = parse(entry)?;
        match read(name).filter(|value| !value.is_empty()) {
            Some(value) => {
                values.insert(name.to_string(), value);
            }
            None if optional => {}
            None => missing.push(name.to_string()),
        }
    }
    *DECLARED.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(values));
    Ok(missing)
}

/// Give a server realm its `process`.
pub(crate) fn install(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    let env = Object::new(ctx.clone())?;
    env.set("NODE_ENV", crate::bundler::defines::NODE_ENV_VALUE)?;
    let declared = DECLARED
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    for (name, value) in declared.iter().flat_map(|values| values.iter()) {
        env.set(name.as_str(), value.as_str())?;
    }
    let process = Object::new(ctx.clone())?;
    process.set("env", env)?;
    ctx.globals().set("process", process)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(entries: &[&str]) -> Vec<String> {
        entries.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn an_entry_is_a_name_and_may_be_optional() {
        assert_eq!(names(&list(&["A_KEY", "b2?"])), ["A_KEY", "b2"]);
        for bad in ["", "?", "2A", "A-B", "A B", "A??", "NODE_ENV"] {
            assert!(validate(&list(&[bad])).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_realm_has_the_declared_names_and_no_others() {
        use crate::runtime::engine::RuntimeEngine;
        let missing = declare(&list(&["SENV_KEY", "SENV_GONE", "SENV_MAYBE?"]), |name| {
            (name == "SENV_KEY").then(|| "s3 \"x\"".to_string())
        })
        .expect("declares");
        assert_eq!(missing, ["SENV_GONE"]);
        let mut engine = crate::runtime::quickjs_engine::QuickJsEngine::new();
        engine
            .init(&crate::runtime::engine::BootstrapPayload::default())
            .expect("init");
        let seen: String = engine
            .with_ctx(|ctx| {
                ctx.eval(
                    "JSON.stringify([process.env.SENV_KEY, process.env.SENV_GONE ?? null, \
                     process.env.PATH ?? null, process.env.NODE_ENV])",
                )
                .expect("evaluates")
            })
            .expect("a realm");
        assert_eq!(seen, r#"["s3 \"x\"",null,null,"production"]"#);
    }
}
