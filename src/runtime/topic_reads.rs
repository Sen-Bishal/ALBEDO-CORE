//! Every `useSharedSlot("name")` in a project, checked against what can write it.

use std::collections::BTreeSet;

/// One `useSharedSlot("literal")` found in the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiteralTopicRead {
    /// Where it was written, for the error message.
    pub module_spec: String,
    pub function_name: String,
    /// The local name the read is assigned to.
    pub binding_name: String,
    /// The topic string as written.
    pub topic: String,
}

impl LiteralTopicRead {
    fn site(&self) -> String {
        format!(
            "{}::{} (`{}`)",
            self.module_spec,
            self.function_name,
            self.binding_name
                .strip_prefix(crate::transforms::shared_slots::DEFAULTED_SLOT_PREFIX)
                .unwrap_or(&self.binding_name)
        )
    }
}

/// Every topic the project can ever **write**, when that set is knowable.
///
/// `None` means a handler broadcasts to a computed topic, so the set is open
/// and nothing can be judged unreachable. See
/// [`validate_literal_topic_reads`].
#[derive(Debug, Clone, Default)]
pub struct WritableTopics {
    /// Literal topics some action broadcasts to.
    pub broadcast: BTreeSet<String>,
    /// False when any handler's broadcast target could not be resolved to a
    /// literal, which makes the whole set a lower bound rather than the truth.
    pub exhaustive: bool,
}

/// Check every literal `useSharedSlot("…")` against what the project can write.
///
/// A mistyped topic (`useSharedSlot("guestbok")`) compiles, boots and answers
/// 200 with the value simply absent, so it is a build error here. A topic is
/// real when an action broadcasts to it. One that broadcasts to a computed topic
/// makes the set open, and then nothing is judged: a missing error costs less
/// than refusing correct code.
///
/// # Errors
/// One message per unaccounted read.
pub fn validate_literal_topic_reads(
    reads: &[LiteralTopicRead],
    writable: &WritableTopics,
) -> Result<(), Vec<String>> {
    if !writable.exhaustive {
        return Ok(());
    }
    let problems: Vec<String> = reads
        .iter()
        .filter(|read| !writable.broadcast.contains(&read.topic))
        .map(|read| {
            format!(
                "{}: nothing ever writes to topic `{}`, so this read stays empty forever. \
                 `broadcast(\"{}\", …)` to it from an action, or declare a source and read that",
                read.site(),
                read.topic,
                read.topic
            )
        })
        .collect();

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(topic: &str) -> LiteralTopicRead {
        LiteralTopicRead {
            module_spec: "routes/home.tsx".into(),
            function_name: "Home".into(),
            binding_name: "count".into(),
            topic: topic.into(),
        }
    }

    #[test]
    fn a_topic_nothing_writes_is_refused_when_the_set_is_known() {
        let mut writable = WritableTopics {
            broadcast: BTreeSet::from(["visits".to_string()]),
            exhaustive: true,
        };
        assert!(validate_literal_topic_reads(&[read("visits")], &writable).is_ok());
        let problems = validate_literal_topic_reads(&[read("visist"), read("other")], &writable)
            .expect_err("refused");
        assert_eq!(problems.len(), 2);
        assert!(problems[0].contains("routes/home.tsx::Home") && problems[0].contains("visist"));
        writable.exhaustive = false;
        assert!(validate_literal_topic_reads(&[read("visist")], &writable).is_ok());
    }
}
