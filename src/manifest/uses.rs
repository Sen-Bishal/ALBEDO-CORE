//! One place per use of a component.
//!
//! The evaluator names a component's hole after the component, so a page that
//! draws one twice has two holes with one name. Everything after the build finds
//! a node by the name of its hole, so both came out as the last use: two prices
//! for milk, two counters of which one answered. [`settle`] gives each use a name
//! of its own and hands back what each was given; the builder then makes a node
//! for each.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use swc_ecma_ast::{ArrowExpr, Function, JSXElementName, JSXObject, JSXOpeningElement};
use swc_ecma_visit::{Visit, VisitWith};

use super::holes::{hole_html, replace_holes, Hole};
use super::schema::RenderedNode;

/// One use of a deferred component in a page's static markup.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Use {
    /// The name of the component's node.
    pub base: String,
    /// The name of this use's hole: `base` for the first, `base-2` for the next.
    pub placeholder_id: String,
    /// The props it was given. `None` when the parent's could not be read.
    pub props: Option<Value>,
    /// Markup it was given, by prop.
    pub markup: BTreeMap<String, String>,
}

/// Name every hole of a page apart, in document order, and take what they carry.
/// `body` is the page's shell, in which each of `nodes` has a slot.
pub(super) fn settle(body: &mut String, nodes: &mut [RenderedNode]) -> Vec<Use> {
    let mut settling = Settling::default();
    let slots: Vec<String> = nodes
        .iter()
        .map(|node| format!("<!--__SLOT_{}-->", node.placeholder_id))
        .collect();
    let mut at: Vec<(usize, usize)> = slots
        .iter()
        .enumerate()
        .filter_map(|(index, slot)| body.find(slot).map(|found| (found, index)))
        .collect();
    at.sort_unstable();

    let mut settled = String::with_capacity(body.len());
    let mut from = 0;
    for (found, index) in at {
        settled.push_str(&settling.name_apart(&body[from..found]));
        settled.push_str(&slots[index]);
        nodes[index].html = settling.name_apart(&nodes[index].html);
        from = found + slots[index].len();
    }
    settled.push_str(&settling.name_apart(&body[from..]));
    *body = settled;
    settling.uses
}

#[derive(Default)]
struct Settling {
    seen: HashMap<String, usize>,
    uses: Vec<Use>,
}

impl Settling {
    fn name_apart(&mut self, html: &str) -> String {
        replace_holes(html, |hole| Some(self.name(hole)))
    }

    fn name(&mut self, hole: &Hole) -> String {
        let count = self.seen.entry(hole.placeholder_id.clone()).or_default();
        *count += 1;
        let placeholder_id = match *count {
            1 => hole.placeholder_id.clone(),
            n => format!("{}-{n}", hole.placeholder_id),
        };
        let mut given = hole.carried.clone().flatten();
        let mut markup = BTreeMap::new();
        if hole.tier == 'b' {
            if let Some(Value::Object(mut both)) = given.take() {
                given = both.remove("props");
                if let Some(Value::Object(html)) = both.remove("markup") {
                    for (prop, value) in html {
                        if let Value::String(value) = value {
                            markup.insert(prop, value);
                        }
                    }
                }
            }
        }
        let own = hole_html(&placeholder_id, hole.tier);
        let index = self.uses.len();
        self.uses.push(Use {
            base: hole.placeholder_id.clone(),
            placeholder_id,
            props: given,
            markup: BTreeMap::new(),
        });
        // Holes inside the markup it was given come after it.
        for value in markup.values_mut() {
            *value = self.name_apart(value);
        }
        self.uses[index].markup = markup;
        own
    }
}

/// The component elements written in a piece of code: each tag, and whether it
/// is inside a function of its own, where it can be drawn any number of times.
#[derive(Default)]
pub(super) struct Elements {
    depth: usize,
    pub found: Vec<(String, bool)>,
}

impl Visit for Elements {
    fn visit_function(&mut self, function: &Function) {
        self.depth += 1;
        function.visit_children_with(self);
        self.depth -= 1;
    }

    fn visit_arrow_expr(&mut self, arrow: &ArrowExpr) {
        self.depth += 1;
        arrow.visit_children_with(self);
        self.depth -= 1;
    }

    fn visit_jsx_opening_element(&mut self, element: &JSXOpeningElement) {
        fn object(node: &JSXObject) -> String {
            match node {
                JSXObject::Ident(ident) => ident.sym.to_string(),
                JSXObject::JSXMemberExpr(member) => {
                    format!("{}.{}", object(&member.obj), member.prop.sym)
                }
            }
        }
        let tag = match &element.name {
            JSXElementName::Ident(ident) => ident.sym.to_string(),
            JSXElementName::JSXMemberExpr(member) => {
                format!("{}.{}", object(&member.obj), member.prop.sym)
            }
            JSXElementName::JSXNamespacedName(_) => String::new(),
        };
        if tag.contains('.') || tag.starts_with(char::is_uppercase) {
            self.found.push((tag, self.depth > 0));
        }
        element.visit_children_with(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::holes::hole_html_with;
    use crate::manifest::schema::DomPosition;
    use serde_json::json;

    fn node(id: &str, html: String) -> RenderedNode {
        RenderedNode {
            component_id: id.to_string(),
            placeholder_id: id.to_string(),
            html,
            position: DomPosition {
                parent_placeholder: None,
                slot: "default".to_string(),
                order: 0,
            },
        }
    }

    #[test]
    fn each_use_has_its_own_place_and_its_own_props_in_document_order() {
        let counter =
            |label: &str| hole_html_with("__c_counter_1", 'c', &json!({ "label": label }));
        let mut body = format!("<body>{}<!--__SLOT_a-->{}", counter("nav"), counter("foot"));
        let mut nodes = [node("a", format!("<main>{}</main>", counter("main")))];
        let uses = settle(&mut body, &mut nodes);

        let given: Vec<_> = uses
            .iter()
            .map(|one| {
                (
                    one.placeholder_id.as_str(),
                    one.props.clone().unwrap()["label"].clone(),
                )
            })
            .collect();
        assert_eq!(
            given,
            [
                ("__c_counter_1", json!("nav")),
                ("__c_counter_1-2", json!("main")),
                ("__c_counter_1-3", json!("foot")),
            ]
        );
        assert_eq!(
            nodes[0].html,
            format!("<main>{}</main>", hole_html("__c_counter_1-2", 'c'))
        );
        assert_eq!(
            body,
            format!(
                "<body>{}<!--__SLOT_a-->{}",
                hole_html("__c_counter_1", 'c'),
                hole_html("__c_counter_1-3", 'c')
            )
        );
    }

    #[test]
    fn markup_given_to_a_component_is_settled_with_the_page() {
        let inside = hole_html_with("__c_like_2", 'c', &json!({ "id": 1 }));
        let card = json!({ "props": { "of": "Tea" }, "markup": { "children": inside } });
        let mut body = format!(
            "{}{}",
            hole_html_with("__b_card_1", 'b', &card),
            hole_html_with("__c_like_2", 'c', &json!({ "id": 2 }))
        );
        let uses = settle(&mut body, &mut []);
        assert_eq!(uses.len(), 3);
        assert_eq!(uses[0].props, Some(json!({ "of": "Tea" })));
        assert_eq!(uses[0].markup["children"], hole_html("__c_like_2", 'c'));
        assert_eq!(uses[1].props, Some(json!({ "id": 1 })));
        assert_eq!(uses[2].placeholder_id, "__c_like_2-2");
        assert!(!body.contains("data-albedo-props"), "{body}");
    }

    #[test]
    fn a_component_used_once_keeps_its_name() {
        let mut body = hole_html("__b_stat_1", 'b');
        let uses = settle(&mut body, &mut []);
        assert_eq!(body, hole_html("__b_stat_1", 'b'));
        assert_eq!((uses.len(), uses[0].props.clone()), (1, None));
    }
}
