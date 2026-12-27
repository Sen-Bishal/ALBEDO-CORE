//! `<Image>` from `"albedo"`: a picture the browser downloads at the size it shows.
//!
//! ```tsx
//! import { Image } from "albedo";
//! <Image src="/team.jpg" alt="The team" width={640} height={400} />
//! ```
//!
//! becomes, as the module is read and before any renderer sees it,
//!
//! ```tsx
//! <img src="/team.jpg" alt="The team" width={640} height={400}
//!      srcSet="/team.jpg?w=640 1x, /team.jpg?w=1280 2x" loading="lazy" decoding="async" />
//! ```
//!
//! So the build-time renderer, the server's engine and an island in the browser all
//! draw a plain `<img>` and none of them needs an Image case. The smaller copies come
//! from the server's own file door (`public/`), at the picture's own address: a
//! middleware that guards `/team.jpg` guards every size of it, and a host that knows
//! nothing of `?w=` answers with the original.
//!
//! The rewrite adds no line, so a location in an error still points at the source.

use std::fmt::Write as _;
use std::path::Path;
use swc_common::Spanned;
use swc_ecma_ast::{
    Expr, ImportSpecifier, JSXAttr, JSXAttrName, JSXAttrOrSpread, JSXAttrValue, JSXElement,
    JSXElementName, JSXExpr, Lit, Module, ModuleDecl, ModuleExportName, ModuleItem,
};
use swc_ecma_visit::{Visit, VisitWith};

/// The widths the server makes, in pixels. A fixed list, so the copies a visitor can
/// ask it to make are bounded by the pictures the app holds.
pub const WIDTHS: [u32; 6] = [320, 640, 960, 1280, 1920, 2560];

/// The file types the server makes smaller copies of.
pub const RESIZED: [&str; 3] = ["jpg", "jpeg", "png"];

/// `source` with every `<Image>` imported from `"albedo"` lowered to `<img>`, or
/// `None` when it has none. A module that does not parse is left for the loader,
/// which reports it with its own words.
///
/// # Errors
/// An `<Image>` that would make the page jump as it loads (no `width` and `height`),
/// or that has children. Carries the line.
pub fn lower(path: &Path, source: &str) -> Result<Option<String>, String> {
    if !source.contains("Image") || !source.contains("albedo") {
        return Ok(None);
    }
    let Ok(module) = crate::runtime::eval::expr::parse_source(source, path) else {
        return Ok(None);
    };
    let Some(name) = imported_name(&module) else {
        return Ok(None);
    };
    let mut lowering = Lowering {
        name,
        source,
        edits: Vec::new(),
        problem: None,
    };
    module.visit_with(&mut lowering);
    if let Some(problem) = lowering.problem {
        return Err(problem);
    }
    if lowering.edits.is_empty() {
        return Ok(None);
    }
    let mut out = String::with_capacity(source.len() + 256);
    let mut at = 0;
    lowering.edits.sort_by_key(|(start, _, _)| *start);
    for (start, end, text) in lowering.edits {
        out.push_str(&source[at..start]);
        out.push_str(&text);
        at = end;
    }
    out.push_str(&source[at..]);
    Ok(Some(out))
}

/// What the module calls `Image` from `"albedo"`.
fn imported_name(module: &Module) -> Option<String> {
    module.body.iter().find_map(|item| {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            return None;
        };
        if &*import.src.value != "albedo" {
            return None;
        }
        import.specifiers.iter().find_map(|specifier| {
            let ImportSpecifier::Named(named) = specifier else {
                return None;
            };
            let imported = match &named.imported {
                Some(ModuleExportName::Ident(ident)) => ident.sym.as_ref(),
                Some(ModuleExportName::Str(name)) => name.value.as_ref(),
                None => named.local.sym.as_ref(),
            };
            (imported == "Image").then(|| named.local.sym.to_string())
        })
    })
}

struct Lowering<'a> {
    name: String,
    source: &'a str,
    edits: Vec<(usize, usize, String)>,
    problem: Option<String>,
}

impl Lowering<'_> {
    /// Byte offsets of a span: the parser counts from 1.
    fn range(span: swc_common::Span) -> (usize, usize) {
        (
            (span.lo.0 as usize).saturating_sub(1),
            (span.hi.0 as usize).saturating_sub(1),
        )
    }

    fn refuse(&mut self, at: usize, why: &str) {
        let line = self.source[..at].matches('\n').count() + 1;
        self.problem
            .get_or_insert_with(|| format!("line {line}: `<Image>` {why}"));
    }
}

fn attribute<'a>(element: &'a JSXElement, wanted: &str) -> Option<&'a JSXAttr> {
    element.opening.attrs.iter().find_map(|attr| match attr {
        JSXAttrOrSpread::JSXAttr(attr) => match &attr.name {
            JSXAttrName::Ident(name) if name.sym.as_ref() == wanted => Some(attr),
            _ => None,
        },
        JSXAttrOrSpread::SpreadElement(_) => None,
    })
}

/// An attribute's value as written: a literal, or the text of an expression.
enum Written<'a> {
    Text(String),
    Number(f64),
    Expression(&'a Expr),
}

fn written(attr: &JSXAttr) -> Option<Written<'_>> {
    let expr = match attr.value.as_ref()? {
        JSXAttrValue::Lit(Lit::Str(text)) => return Some(Written::Text(text.value.to_string())),
        JSXAttrValue::JSXExprContainer(container) => match &container.expr {
            JSXExpr::Expr(expr) => &**expr,
            JSXExpr::JSXEmptyExpr(_) => return None,
        },
        _ => return None,
    };
    Some(match expr {
        Expr::Lit(Lit::Str(text)) => Written::Text(text.value.to_string()),
        Expr::Lit(Lit::Num(number)) => Written::Number(number.value),
        other => Written::Expression(other),
    })
}

/// The copies to offer, as `(width, descriptor)`: one for the size it is shown at and
/// one for a dense screen, or every width when the page says how wide it gets.
fn copies(shown: Option<f64>, fluid: bool) -> Vec<(u32, String)> {
    match shown {
        Some(shown) if !fluid => {
            let at_least = |wanted: f64| {
                WIDTHS
                    .into_iter()
                    .find(|width| f64::from(*width) >= wanted)
                    .unwrap_or(WIDTHS[WIDTHS.len() - 1])
            };
            vec![
                (at_least(shown), "1x".to_string()),
                (at_least(shown * 2.0), "2x".to_string()),
            ]
        }
        _ => WIDTHS
            .into_iter()
            .map(|width| (width, format!("{width}w")))
            .collect(),
    }
}

impl Visit for Lowering<'_> {
    fn visit_jsx_element(&mut self, element: &JSXElement) {
        element.visit_children_with(self);
        let is_image = matches!(
            &element.opening.name,
            JSXElementName::Ident(ident) if ident.sym.as_ref() == self.name
        );
        if !is_image {
            return;
        }
        let (start, _) = Self::range(element.span);
        if element.closing.is_some() {
            self.refuse(start, "takes no children: write `<Image … />`");
            return;
        }
        let spread = element
            .opening
            .attrs
            .iter()
            .any(|attr| matches!(attr, JSXAttrOrSpread::SpreadElement(_)));
        let sized = attribute(element, "width").is_some() && attribute(element, "height").is_some();
        if !sized && !spread {
            self.refuse(
                start,
                "needs `width` and `height`, so the page keeps its place while it loads",
            );
            return;
        }

        let (name_start, name_end) = Self::range(element.opening.name.span());
        self.edits.push((name_start, name_end, "img".to_string()));

        let mut added = String::new();
        let priority = attribute(element, "priority");
        if let Some(priority) = priority {
            let (from, to) = Self::range(priority.span);
            self.edits.push((from, to, String::new()));
        }
        if attribute(element, "loading").is_none() {
            added.push_str(if priority.is_some() {
                " loading=\"eager\" fetchPriority=\"high\""
            } else {
                " loading=\"lazy\""
            });
        }
        if attribute(element, "decoding").is_none() {
            added.push_str(" decoding=\"async\"");
        }

        let own_set =
            attribute(element, "srcSet").is_some() || attribute(element, "srcset").is_some();
        if let (false, Some(src)) = (own_set, attribute(element, "src").and_then(written)) {
            let shown =
                attribute(element, "width")
                    .and_then(written)
                    .and_then(|width| match width {
                        Written::Number(width) => Some(width),
                        Written::Text(width) => width.parse().ok(),
                        Written::Expression(_) => None,
                    });
            let fluid = attribute(element, "sizes").is_some();
            let copies = copies(shown, fluid);
            let set = match src {
                Written::Text(src) => has_copies(&src).then(|| {
                    let set: Vec<String> = copies
                        .iter()
                        .map(|(width, shown)| format!("{src}?w={width} {shown}"))
                        .collect();
                    serde_json::to_string(&set.join(", ")).unwrap_or_default()
                }),
                Written::Number(_) => None,
                // Known only when the page renders. A picture on another host has no
                // copies here, and is left as it is.
                Written::Expression(expr) => {
                    let (from, to) = Self::range(expr.span());
                    let src = &self.source[from..to];
                    let mut set = String::new();
                    for (index, (width, shown)) in copies.iter().enumerate() {
                        let next = if index == 0 { "" } else { " + \", \" + " };
                        let _ = write!(set, "{next}({src}) + \"?w={width} {shown}\"");
                    }
                    (!src.contains('\n'))
                        .then(|| format!("String({src}).startsWith(\"/\") ? {set} : undefined"))
                }
            };
            if let Some(set) = set {
                let _ = write!(added, " srcSet={{{set}}}");
                if !fluid && shown.is_none() {
                    added.push_str(" sizes=\"100vw\"");
                }
            }
        }
        self.edits.push((name_end, name_end, added));
    }
}

/// Whether the server makes smaller copies of the file at `src`.
#[must_use]
pub fn has_copies(src: &str) -> bool {
    src.starts_with('/')
        && !src.starts_with("//")
        && !src.contains(['?', '#', ' ', ','])
        && Path::new(src)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| RESIZED.iter().any(|known| ext.eq_ignore_ascii_case(known)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lowered(body: &str) -> Result<Option<String>, String> {
        let source =
            format!("import {{ Image }} from \"albedo\";\nexport default (p) => {body};\n");
        lower(Path::new("routes/a.tsx"), &source)
    }

    #[test]
    fn a_local_picture_is_offered_at_its_size_and_twice_it() {
        let out = lowered(r#"<Image src="/a b.jpg" alt="" width={600} height={400} />"#)
            .unwrap()
            .unwrap();
        assert!(
            !out.contains("srcSet"),
            "a space would split the list: {out}"
        );

        let out = lowered(r#"<Image src="/a.jpg" alt="" width={600} height={400} />"#)
            .unwrap()
            .unwrap();
        assert!(out.contains(r#"<img loading="lazy""#), "{out}");
        assert!(
            out.contains(r#"srcSet={"/a.jpg?w=640 1x, /a.jpg?w=1280 2x"}"#),
            "{out}"
        );
        assert_eq!(out.lines().count(), 2, "no line is added");
    }

    #[test]
    fn a_fluid_picture_is_offered_at_every_width() {
        let out =
            lowered(r#"<Image src="/a.png" alt="" width={9} height={4} sizes="50vw" priority />"#)
                .unwrap()
                .unwrap();
        assert!(out.contains("/a.png?w=320 320w"), "{out}");
        assert!(out.contains("/a.png?w=2560 2560w"), "{out}");
        assert!(out.contains(r#"fetchPriority="high""#), "{out}");
        assert!(!out.contains("priority />"), "{out}");
    }

    #[test]
    fn a_picture_elsewhere_or_drawn_as_vectors_is_left_whole() {
        for src in [
            "https://x.example/a.jpg",
            "//x.example/a.jpg",
            "/logo.svg",
            "/a.jpg?v=2",
        ] {
            let out = lowered(&format!(
                r#"<Image src="{src}" alt="" width={{1}} height={{1}} />"#
            ))
            .unwrap()
            .unwrap();
            assert!(!out.contains("srcSet"), "{out}");
        }
    }

    #[test]
    fn a_picture_without_a_size_or_with_children_is_refused_with_its_line() {
        let err = lowered(r#"<Image src="/a.jpg" alt="" />"#).unwrap_err();
        assert!(err.starts_with("line 2: `<Image>` needs `width`"), "{err}");
        let err = lowered(r#"<Image src="/a.jpg" width={1} height={1}>x</Image>"#).unwrap_err();
        assert!(err.contains("takes no children"), "{err}");
    }

    #[test]
    fn a_component_of_the_apps_own_called_image_is_not_touched() {
        let source = "import Image from \"./Image\";\n// albedo\nexport default () => <Image />;\n";
        assert_eq!(lower(Path::new("routes/a.tsx"), source), Ok(None));
    }
}
