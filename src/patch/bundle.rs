//! The bundle as the XML says it: [`Bundle`], its named patches and their ops, and [`parse`],
//! which reads the format strictly — every element and attribute is checked against what the
//! format understands, so a typo is an error that names its line, not an edit that silently
//! does nothing.

use apkscope_core::markup::{Element, Node, parse_xml};

use super::target::Target;

/// One patch bundle, [`parse`]d from its XML.
#[derive(Debug)]
pub struct Bundle {
    pub name: Option<String>,
    pub author: Option<String>,
    pub version: Option<String>,
    pub description: Option<String>,
    /// The app the bundle is for, when it says.
    pub target: Option<Target>,
    /// The named patches, in file order.
    pub patches: Vec<Patch>,
}

/// One named patch, picked or skipped by name, whose ops are applied together.
#[derive(Debug)]
pub struct Patch {
    pub name: String,
    pub description: Option<String>,
    pub ops: Vec<Op>,
}

/// One edit, as the XML says it.
#[derive(Debug)]
pub enum Op {
    /// `<return>`: stub the method's whole body to return a constant.
    Return {
        class: String,
        method: String,
        /// the exact signature `name(params)ret`; omitted: every method of that name
        sig: Option<String>,
        /// the constant, typed by the method's return type (absent: the type's zero, null for
        /// references, nothing for void)
        value: Option<String>,
        line: usize,
    },
    /// `<replace>`: swap smali text inside the method's body. A `from` of one line matches
    /// within a line; of several, the lines exactly, as a consecutive block that `to`
    /// replaces whole (its lines, as many or few as the new code needs).
    Replace {
        class: String,
        method: String,
        sig: Option<String>,
        from: String,
        to: String,
        /// only the first occurrence in each matching method
        once: bool,
        line: usize,
    },
    /// `<string>`: set one string resource.
    Str {
        name: String,
        config: Option<String>,
        value: String,
    },
}

/// Parse a bundle. Every element and attribute is checked against the format: a typo is an
/// error that names its line, not an edit that silently does nothing.
pub fn parse(text: &str) -> Result<Bundle, String> {
    let root = parse_xml(text)?;
    if root.name != "bundle" {
        return Err(format!(
            "line {}: the root element is <bundle>, not <{}>",
            root.line, root.name
        ));
    }
    only(&root, &["name", "author", "version", "description"])?;
    let mut bundle = Bundle {
        name: root.attr("name").map(str::to_string),
        author: root.attr("author").map(str::to_string),
        version: root.attr("version").map(str::to_string),
        description: root.attr("description").map(str::to_string),
        target: None,
        patches: Vec::new(),
    };
    for e in root.elements() {
        match e.name.as_str() {
            "target" => {
                // one target: a second would silently replace the first
                if bundle.target.is_some() {
                    return Err(format!(
                        "line {}: a bundle has one <target>, this is a second",
                        e.line
                    ));
                }
                bundle.target = Some(Target::parse(e)?);
            }
            "patch" => {
                let p = Patch::parse(e)?;
                // a name is how --only and --skip pick a patch, so two of one name is an error
                if bundle.patches.iter().any(|x| x.name == p.name) {
                    return Err(format!("line {}: two patches named {:?}", e.line, p.name));
                }
                bundle.patches.push(p);
            }
            _ => {
                return Err(format!(
                    "line {}: <bundle> has no <{}> inside",
                    e.line, e.name
                ));
            }
        }
    }
    no_stray_text(&root)?;
    Ok(bundle)
}

impl Patch {
    fn parse(e: &Element) -> Result<Self, String> {
        only(e, &["name", "description"])?;
        let mut p = Patch {
            name: req(e, "name")?,
            description: e.attr("description").map(str::to_string),
            ops: Vec::new(),
        };
        for c in e.elements() {
            p.ops.push(op(c)?);
        }
        no_stray_text(e)?;
        Ok(p)
    }
}

fn op(e: &Element) -> Result<Op, String> {
    match e.name.as_str() {
        "return" => {
            only(e, &["class", "method", "sig", "value"])?;
            no_children(e)?;
            Ok(Op::Return {
                class: req(e, "class")?,
                method: req(e, "method")?,
                sig: opt(e, "sig")?,
                value: opt(e, "value")?,
                line: e.line,
            })
        }
        "replace" => {
            only(e, &["class", "method", "sig", "from", "to", "once"])?;
            no_children(e)?;
            Ok(Op::Replace {
                class: req(e, "class")?,
                method: req(e, "method")?,
                sig: opt(e, "sig")?,
                from: req(e, "from")?,
                to: req(e, "to")?,
                once: yes_no(e, "once")?,
                line: e.line,
            })
        }
        "string" => {
            only(e, &["name", "config"])?;
            // the value is text, but markup inside it is not the resource's to take
            no_children(e)?;
            Ok(Op::Str {
                name: req(e, "name")?,
                config: opt(e, "config")?,
                // trimmed: the newline before `</string>` is how the element is laid
                // out, not part of the value
                value: e.text().trim().to_string(),
            })
        }
        _ => Err(format!(
            "line {}: <patch> has no <{}> inside",
            e.line, e.name
        )),
    }
}

pub(super) fn req(e: &Element, k: &str) -> Result<String, String> {
    e.attr(k)
        .map(str::to_string)
        .ok_or_else(|| format!("line {}: <{}> needs {}=...", e.line, e.name, k))
}

fn opt(e: &Element, k: &str) -> Result<Option<String>, String> {
    Ok(e.attr(k).map(str::to_string))
}

/// A yes / no attribute: absent is false, and anything else is an error.
fn yes_no(e: &Element, k: &str) -> Result<bool, String> {
    match e.attr(k) {
        None => Ok(false),
        Some("yes") | Some("true") => Ok(true),
        Some("no") | Some("false") => Ok(false),
        Some(v) => Err(format!("line {}: {} is yes or no, not {v:?}", e.line, k)),
    }
}

/// The XML only allows the attributes the format understands: a typo'd one is an error.
pub(super) fn only(e: &Element, known: &[&str]) -> Result<(), String> {
    match e.attrs.iter().find(|(k, _)| !known.contains(&k.as_str())) {
        Some((k, _)) => Err(format!(
            "line {}: <{}> has no attribute {k}",
            e.line, e.name
        )),
        None => Ok(()),
    }
}

/// `<return>` and `<replace>` are a single line; `<string>` holds text — the resource's new
/// value — but no markup.
pub(super) fn no_children(e: &Element) -> Result<(), String> {
    match e.elements().next() {
        Some(c) => Err(format!(
            "line {}: <{}> has nothing inside, found <{}>",
            e.line, e.name, c.name
        )),
        None => Ok(()),
    }
}

/// `<bundle>` and `<patch>` hold elements, not prose: text between them is a stray typo,
/// an error that names its line. Whitespace between elements is layout and is fine.
fn no_stray_text(e: &Element) -> Result<(), String> {
    match e.children.iter().find_map(|n| match n {
        Node::Text(t) if !t.trim().is_empty() => Some(t.trim().to_string()),
        _ => None,
    }) {
        Some(t) => Err(format!(
            "line {}: <{}> has no stray text, found {t:?}",
            e.line, e.name
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
#[path = "../../tests/apkscope/patch_bundle.rs"]
mod tests;
