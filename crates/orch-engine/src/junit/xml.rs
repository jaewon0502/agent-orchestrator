//! A strict XML reader for JUnit files.
//!
//! The reference parses with `xml.etree.ElementTree.XMLParser`, which is expat in namespace
//! mode. A JUnit file is written by worker code, so what matters is that this reader accepts
//! exactly the documents expat accepts and builds the tree ElementTree builds from them; a
//! lenient tokenizer (quick-xml's included) accepts documents expat refuses. The parity test
//! (`tests/junit_parity.rs`) holds the two together.
//!
//! What it does, as expat and ElementTree do:
//! - Line ends become `\n` before anything else (`\r\n` and a lone `\r`).
//! - The XML declaration only at the very start: `version` (`1.` and digits, as expat 2.8.5
//!   and later require; an older expat takes any value), then optional `encoding` (a name starting with a letter) and `standalone`
//!   (`yes` or `no`). With `utf8`, `ascii` or `us-ascii` declared, any non-ASCII byte is an
//!   error (Python's fallback decoder for those names is single-byte).
//! - No DTD: the caller refuses `<!DOCTYPE` and `<!ENTITY` before parsing, so only the five
//!   predefined entities and character references exist.
//! - Names from the XML 1.0 fifth edition, as expat 2.11.0 checks them ([`super::xml_names`];
//!   an older expat's own table is smaller). A name holds at most one `:`, not first or last,
//!   and the part after it starts like a name. Processing-instruction targets hold none, and
//!   one spelled `xml` in any case is an error.
//! - Namespaces: `{uri}local` tags and attribute keys, `xmlns` attributes dropped, `xml`
//!   bound in advance, and expat's errors (unbound prefix, an undeclared prefix, the reserved
//!   prefixes and namespace names, a namespace name holding `}`, duplicate expanded names).
//! - Attribute values: literal tabs and newlines become spaces, references do not.
//! - An element's text is all character data (text, CDATA, references) before its first
//!   child element or its end tag; comments and processing instructions do not split it.
//!
//! Errors carry a short reason only: the reference's line and column are not reproduced.

use std::collections::{HashMap, HashSet};
use std::fmt;

/// Expat's name tables: inclusive ranges of the characters that may start a name and that
/// may follow its first character (`:` aside).
pub use super::xml_names::{NAME_CHAR, NAME_START};

/// The namespace name the `xml` prefix is bound to.
pub const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS_NS: &str = "http://www.w3.org/2000/xmlns/";
/// Cap cumulative expanded `{uri}local` bytes per document so a large namespace URI
/// repeated across many short tags cannot amplify a bounded XML file into OOM.
const MIN_EXPANDED_NAME_BYTES: usize = 64 * 1024;
const MAX_EXPANDED_NAME_BYTES: usize = 64 * 1024 * 1024;
const EXPANDED_NAME_MULTIPLIER: usize = 16;

/// A document expat would refuse, with a short reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlError(pub &'static str);

impl fmt::Display for XmlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for XmlError {}

#[derive(Debug)]
struct Element {
    tag: String,
    attrs: Vec<(String, String)>,
    text: String,
    /// Index after this element's last descendant.
    end: usize,
}

/// A parsed document: its elements in document order, the root first.
#[derive(Debug)]
pub struct Document {
    elements: Vec<Element>,
}

impl Document {
    /// The root element.
    pub fn root(&self) -> Node<'_> {
        Node { doc: self, idx: 0 }
    }
}

/// One element of a [`Document`], as ElementTree's `Element` shows it.
#[derive(Debug, Clone, Copy)]
pub struct Node<'a> {
    doc: &'a Document,
    idx: usize,
}

impl<'a> Node<'a> {
    fn el(&self) -> &'a Element {
        &self.doc.elements[self.idx]
    }

    /// `Element.tag`: `local` or `{namespace}local`.
    pub fn tag(&self) -> &'a str {
        &self.el().tag
    }

    /// `Element.attrib`, in document order.
    pub fn attrs(&self) -> &'a [(String, String)] {
        &self.el().attrs
    }

    /// `Element.get(name)`.
    pub fn get(&self, name: &str) -> Option<&'a str> {
        self.el()
            .attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// `Element.text`, with `None` as `""`.
    pub fn text(&self) -> &'a str {
        &self.el().text
    }

    /// `Element.iter()`: this element and its descendants, in document order.
    pub fn descendants(&self) -> impl Iterator<Item = Node<'a>> + 'a {
        let doc = self.doc;
        (self.idx..self.el().end).map(move |idx| Node { doc, idx })
    }

    /// `Element.iter(tag)`.
    pub fn iter(&self, tag: &'a str) -> impl Iterator<Item = Node<'a>> + 'a {
        self.descendants().filter(move |n| n.tag() == tag)
    }

    /// The direct children, in document order.
    pub fn children(&self) -> impl Iterator<Item = Node<'a>> + 'a {
        let doc = self.doc;
        let end = self.el().end;
        let mut next = self.idx + 1;
        std::iter::from_fn(move || {
            if next >= end {
                return None;
            }
            let node = Node { doc, idx: next };
            next = doc.elements[next].end;
            Some(node)
        })
    }

    /// `Element.find(tag)` for a plain tag: the first direct child with it.
    pub fn find(&self, tag: &str) -> Option<Node<'a>> {
        self.children().find(|n| n.tag() == tag)
    }

    /// Whether two nodes are the same element.
    pub fn same(&self, other: &Node<'_>) -> bool {
        std::ptr::eq(self.doc, other.doc) && self.idx == other.idx
    }
}

fn in_table(table: &[(u32, u32)], c: char) -> bool {
    let cp = c as u32;
    table
        .binary_search_by(|&(a, b)| {
            if b < cp {
                std::cmp::Ordering::Less
            } else if a > cp {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn name_start(c: char) -> bool {
    in_table(NAME_START, c)
}

fn name_char(c: char) -> bool {
    in_table(NAME_CHAR, c)
}

/// XML 1.0 `Char`.
fn xml_char(c: char) -> bool {
    matches!(c as u32, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

fn space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

struct Open {
    idx: usize,
    qname: String,
    scope_len: usize,
    had_child: bool,
}

struct Parser<'s> {
    s: &'s str,
    i: usize,
    elements: Vec<Element>,
    open: Vec<Open>,
    /// Namespace declarations in scope, in order, as prefixes; `""` is the default
    /// namespace. Truncating it ends the scopes of the elements it outlived.
    scopes: Vec<String>,
    /// Each prefix's names, innermost last, so a lookup does not walk every declaration.
    bound: HashMap<String, Vec<String>>,
    expanded_bytes: usize,
    max_expanded_bytes: usize,
}

/// Past this many attributes in one tag, duplicates are found with a set instead of a scan.
const ATTR_SCAN_MAX: usize = 8;

/// Whether `key` is already in `seen`, adding it if not: a scan while the tag is short,
/// a set once it is long.
fn repeated(seen: &[(String, String)], set: &mut Option<HashSet<String>>, key: &str) -> bool {
    if seen.len() < ATTR_SCAN_MAX {
        return seen.iter().any(|(k, _)| k == key);
    }
    let set = set.get_or_insert_with(|| seen.iter().map(|(k, _)| k.clone()).collect());
    !set.insert(key.to_owned())
}

const E_TOKEN: XmlError = XmlError("not well-formed");
const E_UNCLOSED: XmlError = XmlError("unclosed token");

/// Parse a UTF-8 document (byte order mark already removed).
pub fn parse(src: &str) -> Result<Document, XmlError> {
    let text = src.replace("\r\n", "\n").replace('\r', "\n");
    let mut p = Parser {
        s: &text,
        i: 0,
        elements: Vec::new(),
        open: Vec::new(),
        scopes: Vec::new(),
        bound: HashMap::new(),
        expanded_bytes: 0,
        max_expanded_bytes: text
            .len()
            .saturating_mul(EXPANDED_NAME_MULTIPLIER)
            .clamp(MIN_EXPANDED_NAME_BYTES, MAX_EXPANDED_NAME_BYTES),
    };
    if let Some(enc) = p.declaration()? {
        let lower = enc.to_ascii_lowercase();
        match lower.as_str() {
            "utf-8" => {}
            "utf8" | "ascii" | "us-ascii" => {
                if !src.is_ascii() {
                    return Err(E_TOKEN);
                }
            }
            _ => return Err(XmlError("unsupported encoding")),
        }
    }
    p.misc(false)?;
    p.element()?;
    p.misc(true)?;
    Ok(Document {
        elements: p.elements,
    })
}

impl<'s> Parser<'s> {
    fn rest(&self) -> &'s str {
        &self.s[self.i..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn starts(&self, lit: &str) -> bool {
        self.rest().starts_with(lit)
    }

    fn bump(&mut self, c: char) {
        self.i += c.len_utf8();
    }

    fn skip_s(&mut self) -> bool {
        let rest = self.rest();
        let n = rest.len() - rest.trim_start_matches(space).len();
        self.i += n;
        n > 0
    }

    fn expect(&mut self, c: char) -> Result<(), XmlError> {
        match self.peek() {
            Some(x) if x == c => {
                self.bump(c);
                Ok(())
            }
            None => Err(E_UNCLOSED),
            Some(_) => Err(E_TOKEN),
        }
    }

    /// A name with no colon.
    fn ncname(&mut self) -> Result<&'s str, XmlError> {
        let start = self.i;
        match self.peek() {
            Some(c) if name_start(c) => self.bump(c),
            None => return Err(E_UNCLOSED),
            Some(_) => return Err(E_TOKEN),
        }
        while let Some(c) = self.peek() {
            if !name_char(c) {
                break;
            }
            self.bump(c);
        }
        Ok(&self.s[start..self.i])
    }

    /// A name with at most one colon, which is neither first nor last.
    fn qname(&mut self) -> Result<String, XmlError> {
        let start = self.i;
        self.ncname()?;
        if self.peek() == Some(':') {
            self.i += 1;
            self.ncname()?;
            if self.peek() == Some(':') {
                return Err(E_TOKEN);
            }
        }
        Ok(self.s[start..self.i].to_owned())
    }

    /// The XML declaration, if the document starts with one: its encoding, if declared.
    fn declaration(&mut self) -> Result<Option<String>, XmlError> {
        if !self.starts("<?") {
            return Ok(None);
        }
        self.i = 2;
        let target = self.ncname();
        if !matches!(target, Ok("xml")) {
            self.i = 0;
            return Ok(None);
        }
        if !self.skip_s() {
            return Err(E_TOKEN);
        }
        if self.pseudo_name() != "version" {
            return Err(E_TOKEN);
        }
        let version = self.pseudo_value()?;
        let minor = version.strip_prefix("1.").unwrap_or("");
        if minor.is_empty() || !minor.bytes().all(|b| b.is_ascii_digit()) {
            return Err(E_TOKEN);
        }
        let mut ws = self.skip_s();
        if self.starts("?>") {
            self.i += 2;
            return Ok(None);
        }
        if !ws {
            return Err(E_TOKEN);
        }
        let mut name = self.pseudo_name();
        let mut encoding = None;
        if name == "encoding" {
            let value = self.pseudo_value()?;
            if !value.starts_with(|c: char| c.is_ascii_alphabetic()) {
                return Err(E_TOKEN);
            }
            encoding = Some(value);
            ws = self.skip_s();
            if self.starts("?>") {
                self.i += 2;
                return Ok(encoding);
            }
            if !ws {
                return Err(E_TOKEN);
            }
            name = self.pseudo_name();
        }
        if name == "standalone" {
            let value = self.pseudo_value()?;
            if value != "yes" && value != "no" {
                return Err(E_TOKEN);
            }
            self.skip_s();
            if self.starts("?>") {
                self.i += 2;
                return Ok(encoding);
            }
        }
        Err(E_TOKEN)
    }

    fn pseudo_name(&mut self) -> &'s str {
        let rest = self.rest();
        let n = rest.len()
            - rest
                .trim_start_matches(|c: char| c.is_ascii_alphabetic())
                .len();
        self.i += n;
        &rest[..n]
    }

    /// The value of a pseudo-attribute of the declaration, after its name.
    fn pseudo_value(&mut self) -> Result<String, XmlError> {
        self.skip_s();
        self.expect('=')?;
        self.skip_s();
        let quote = match self.peek() {
            Some(q @ ('"' | '\'')) => q,
            None => return Err(E_UNCLOSED),
            Some(_) => return Err(E_TOKEN),
        };
        self.bump(quote);
        let start = self.i;
        loop {
            match self.peek() {
                None => return Err(E_UNCLOSED),
                Some(c) if c == quote => break,
                Some(c) if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') => {
                    self.bump(c)
                }
                Some(_) => return Err(E_TOKEN),
            }
        }
        let value = self.s[start..self.i].to_owned();
        self.bump(quote);
        Ok(value)
    }

    /// Comments, processing instructions and white space outside the root; `after` is true
    /// after the root element (the end of input is then the end of the document).
    fn misc(&mut self, after: bool) -> Result<(), XmlError> {
        loop {
            self.skip_s();
            if self.i == self.s.len() {
                return if after {
                    Ok(())
                } else {
                    Err(XmlError("no element found"))
                };
            }
            if self.starts("<!--") {
                self.comment()?;
            } else if self.starts("<?") {
                self.pi()?;
            } else if !after && self.starts("<") && self.s[self.i + 1..].starts_with(name_start) {
                return Ok(());
            } else if after {
                return Err(XmlError("junk after document element"));
            } else {
                return Err(E_TOKEN);
            }
        }
    }

    fn comment(&mut self) -> Result<(), XmlError> {
        self.i += 4;
        let rest = self.rest();
        let Some(pos) = rest.find("--") else {
            return Err(E_UNCLOSED);
        };
        if !rest[..pos].chars().all(xml_char) {
            return Err(E_TOKEN);
        }
        match rest[pos + 2..].chars().next() {
            Some('>') => {
                self.i += pos + 3;
                Ok(())
            }
            None => Err(E_UNCLOSED),
            Some(_) => Err(E_TOKEN),
        }
    }

    fn pi(&mut self) -> Result<(), XmlError> {
        self.i += 2;
        let target = self.ncname()?;
        if target.eq_ignore_ascii_case("xml") {
            return Err(XmlError("XML declaration not at start"));
        }
        if self.starts("?>") {
            self.i += 2;
            return Ok(());
        }
        if !self.skip_s() {
            return if self.i == self.s.len() {
                Err(E_UNCLOSED)
            } else {
                Err(E_TOKEN)
            };
        }
        let rest = self.rest();
        let Some(pos) = rest.find("?>") else {
            return Err(E_UNCLOSED);
        };
        if !rest[..pos].chars().all(xml_char) {
            return Err(E_TOKEN);
        }
        self.i += pos + 2;
        Ok(())
    }

    /// Character data for the innermost open element.
    fn data(&mut self, text: &str) {
        if let Some(top) = self.open.last()
            && !top.had_child
        {
            self.elements[top.idx].text.push_str(text);
        }
    }

    /// A reference after `&`, appended to `out`.
    fn reference(&mut self, out: &mut String) -> Result<(), XmlError> {
        self.i += 1;
        if self.starts("#") {
            self.i += 1;
            let hex = self.starts("x");
            if hex {
                self.i += 1;
            }
            let radix = if hex { 16 } else { 10 };
            let mut value: u32 = 0;
            let mut digits = 0;
            while let Some(c) = self.peek() {
                let Some(d) = c.to_digit(radix) else { break };
                value = value.saturating_mul(radix).saturating_add(d).min(0x11_0000);
                digits += 1;
                self.bump(c);
            }
            if digits == 0 {
                return Err(if self.i == self.s.len() {
                    E_UNCLOSED
                } else {
                    E_TOKEN
                });
            }
            self.expect(';')?;
            match char::from_u32(value).filter(|&c| xml_char(c)) {
                Some(c) => out.push(c),
                None => return Err(XmlError("reference to invalid character number")),
            }
            return Ok(());
        }
        let name = self.qname()?;
        self.expect(';')?;
        out.push(match name.as_str() {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "apos" => '\'',
            "quot" => '"',
            _ => return Err(XmlError("undefined entity")),
        });
        Ok(())
    }

    fn attr_value(&mut self) -> Result<String, XmlError> {
        let quote = match self.peek() {
            Some(q @ ('"' | '\'')) => q,
            None => return Err(E_UNCLOSED),
            Some(_) => return Err(E_TOKEN),
        };
        self.bump(quote);
        let mut value = String::new();
        loop {
            match self.peek() {
                None => return Err(E_UNCLOSED),
                Some(c) if c == quote => {
                    self.bump(c);
                    return Ok(value);
                }
                Some('<') => return Err(E_TOKEN),
                Some('&') => self.reference(&mut value)?,
                Some(c) if xml_char(c) => {
                    value.push(if space(c) { ' ' } else { c });
                    self.bump(c);
                }
                Some(_) => return Err(E_TOKEN),
            }
        }
    }

    fn declare(&mut self, prefix: &str, value: String) -> Result<(), XmlError> {
        if prefix == "xmlns" {
            return Err(XmlError("reserved prefix (xmlns) must not be declared"));
        }
        if !prefix.is_empty() && value.is_empty() {
            return Err(XmlError("must not undeclare prefix"));
        }
        if prefix == "xml" {
            if value != XML_NS {
                return Err(XmlError("reserved prefix (xml) bound to another namespace"));
            }
        } else if value == XML_NS || value == XMLNS_NS {
            return Err(XmlError("prefix bound to a reserved namespace name"));
        }
        if value.contains('}') {
            return Err(XmlError("syntax error"));
        }
        self.scopes.push(prefix.to_owned());
        self.bound.entry(prefix.to_owned()).or_default().push(value);
        Ok(())
    }

    /// End every declaration after the first `len`.
    fn unscope(&mut self, len: usize) {
        for prefix in self.scopes.drain(len..) {
            if let Some(names) = self.bound.get_mut(&prefix) {
                names.pop();
            }
        }
    }

    fn lookup(&self, prefix: &str) -> Option<&str> {
        if prefix == "xml" {
            return Some(XML_NS);
        }
        self.bound
            .get(prefix)
            .and_then(|names| names.last())
            .map(String::as_str)
    }

    fn expand(&mut self, uri: &str, local: &str) -> Result<String, XmlError> {
        let len = if uri.is_empty() {
            local.len()
        } else {
            uri.len().saturating_add(local.len()).saturating_add(2)
        };
        let next = self.expanded_bytes.saturating_add(len);
        if next > self.max_expanded_bytes {
            return Err(XmlError("expanded name limit exceeded"));
        }
        self.expanded_bytes = next;
        if uri.is_empty() {
            Ok(local.to_owned())
        } else {
            Ok(format!("{{{uri}}}{local}"))
        }
    }

    fn resolve(&mut self, qname: &str, element: bool) -> Result<String, XmlError> {
        match qname.split_once(':') {
            Some((prefix, local)) => match self.lookup(prefix).map(str::to_owned) {
                Some(uri) if !prefix.is_empty() => self.expand(&uri, local),
                _ => Err(XmlError("unbound prefix")),
            },
            None if element => {
                let uri = self.lookup("").unwrap_or("").to_owned();
                self.expand(&uri, qname)
            }
            None => self.expand("", qname),
        }
    }

    /// A start tag after `<`.
    fn start_tag(&mut self) -> Result<(), XmlError> {
        self.i += 1;
        let qname = self.qname()?;
        let mut raw: Vec<(String, String)> = Vec::new();
        let mut raw_set = None;
        let empty = loop {
            let ws = self.skip_s();
            if self.starts("/>") {
                self.i += 2;
                break true;
            }
            if self.starts(">") {
                self.i += 1;
                break false;
            }
            if self.i == self.s.len() {
                return Err(E_UNCLOSED);
            }
            if !ws {
                return Err(E_TOKEN);
            }
            let name = self.qname()?;
            self.skip_s();
            self.expect('=')?;
            self.skip_s();
            let value = self.attr_value()?;
            if repeated(&raw, &mut raw_set, &name) {
                return Err(XmlError("duplicate attribute"));
            }
            raw.push((name, value));
        };
        let scope_len = self.scopes.len();
        let mut plain = Vec::new();
        for (name, value) in raw {
            if name == "xmlns" {
                self.declare("", value)?;
            } else if let Some(prefix) = name.strip_prefix("xmlns:") {
                self.declare(prefix, value)?;
            } else {
                plain.push((name, value));
            }
        }
        let tag = self.resolve(&qname, true)?;
        let mut attrs: Vec<(String, String)> = Vec::with_capacity(plain.len());
        let mut attr_set = None;
        for (name, value) in plain {
            let key = self.resolve(&name, false)?;
            if repeated(&attrs, &mut attr_set, &key) {
                return Err(XmlError("duplicate attribute"));
            }
            attrs.push((key, value));
        }
        if let Some(parent) = self.open.last_mut() {
            parent.had_child = true;
        }
        let idx = self.elements.len();
        self.elements.push(Element {
            tag,
            attrs,
            text: String::new(),
            end: idx + 1,
        });
        if empty {
            self.unscope(scope_len);
        } else {
            self.open.push(Open {
                idx,
                qname,
                scope_len,
                had_child: false,
            });
        }
        Ok(())
    }

    fn close(&mut self) {
        let top = self.open.pop().expect("an open element");
        self.unscope(top.scope_len);
        self.elements[top.idx].end = self.elements.len();
    }

    /// The root element and everything in it.
    fn element(&mut self) -> Result<(), XmlError> {
        self.start_tag()?;
        while !self.open.is_empty() {
            let rest = self.rest();
            let run = rest.find(['<', '&']).unwrap_or(rest.len());
            if run > 0 {
                let text = &rest[..run];
                if text.contains("]]>") || !text.chars().all(xml_char) {
                    return Err(E_TOKEN);
                }
                self.data(text);
                self.i += run;
                continue;
            }
            if self.i == self.s.len() {
                return Err(XmlError("no element found"));
            }
            if self.starts("&") {
                let mut text = String::new();
                self.reference(&mut text)?;
                self.data(&text);
            } else if self.starts("</") {
                self.i += 2;
                let name = self.qname()?;
                self.skip_s();
                self.expect('>')?;
                if self.open.last().map(|o| o.qname.as_str()) != Some(name.as_str()) {
                    return Err(XmlError("mismatched tag"));
                }
                self.close();
            } else if self.starts("<!--") {
                self.comment()?;
            } else if self.starts("<![CDATA[") {
                self.i += 9;
                let rest = self.rest();
                let Some(pos) = rest.find("]]>") else {
                    return Err(E_UNCLOSED);
                };
                let text = &rest[..pos];
                if !text.chars().all(xml_char) {
                    return Err(E_TOKEN);
                }
                self.data(text);
                self.i += pos + 3;
            } else if self.starts("<?") {
                self.pi()?;
            } else if self.s[self.i + 1..].starts_with(name_start) {
                self.start_tag()?;
            } else if self.i + 1 == self.s.len() {
                return Err(E_UNCLOSED);
            } else {
                return Err(E_TOKEN);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(doc: &str) -> Document {
        parse(doc).unwrap_or_else(|e| panic!("{doc:?}: {e}"))
    }

    #[test]
    fn tree_like_elementtree() {
        let d = ok("<a xmlns:p='u' p:x='1\t2' y=\"&#9;\">x<!--c-->y<![CDATA[<z>]]><p:b/>t</a>");
        let r = d.root();
        assert_eq!(r.tag(), "a");
        assert_eq!(r.get("{u}x"), Some("1 2"));
        assert_eq!(r.get("y"), Some("\t"));
        assert_eq!(r.text(), "xy<z>");
        assert_eq!(r.children().map(|n| n.tag()).collect::<Vec<_>>(), ["{u}b"]);
        let d = ok("<?xml version='1.0' encoding='UTF-8'?>\r\n<a>1\r\n2\r3<b><c/></b><b/></a>");
        assert_eq!(d.root().text(), "1\n2\n3");
        assert_eq!(d.root().iter("b").count(), 2);
        assert_eq!(d.root().children().count(), 2);
        assert_eq!(d.root().find("b").map(|b| b.children().count()), Some(1));
    }

    #[test]
    fn refuses_what_expat_refuses() {
        for doc in [
            "",
            "<a>",
            "<a/><b/>",
            "x<a/>",
            " <?xml version='1.0'?><a/>",
            "<?xml version='1.0' standalone='maybe'?><a/>",
            "<?xml version='abc'?><a/>",
            "<?xml version=''?><a/>",
            "<?xml version='1.'?><a/>",
            "<?xml version='2.0'?><a/>",
            "<p:a/>",
            "<a:b:c/>",
            "<a b='1' b='2'/>",
            "<a xmlns:p='u' xmlns:q='u' p:x='1' q:x='2'/>",
            "<a xmlns:p=''/>",
            "<a xmlns:p='u}'/>",
            "<a>&#1;</a>",
            "<a>&nbsp;</a>",
            "<a>]]></a>",
            "<a><!-- a--b --></a>",
            "<a><?XmL x?></a>",
            "<a>\u{1}</a>",
            "<a>\u{fffe}</a>",
            "<a b='1'c='2'/>",
            "<?xml version='1.0' encoding='ascii'?><a>\u{e9}</a>",
            "<\u{f0000}/>",
            "<a\u{f0000}/>",
            "<\u{300}/>",
        ] {
            assert!(parse(doc).is_err(), "{doc:?}");
        }
    }

    /// What this thread has computed so far. Time it waits for a busy machine is not in it.
    fn cpu_time() -> std::time::Duration {
        // SAFETY: a zeroed timespec is valid, and clock_gettime writes only that one.
        let mut now: libc::timespec = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        let read = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut now) };
        assert_eq!(read, 0);
        std::time::Duration::new(
            u64::try_from(now.tv_sec).unwrap(),
            u32::try_from(now.tv_nsec).unwrap(),
        )
    }

    #[test]
    fn long_tags_parse_in_linear_time() {
        // Thousands of attributes, and as many prefixes declared on one tag: a scan per
        // attribute made both quadratic.
        let n = 20_000;
        let plain: String = (0..n).map(|i| format!(" a{i}=\"v\"")).collect();
        let prefixed: String = (0..n)
            .map(|i| format!(" xmlns:p{i}=\"urn:{i}\" p{i}:a=\"v\""))
            .collect();
        for doc in [
            format!("<s{plain}/>"),
            format!("<s{prefixed}><c p0:b=\"w\"/></s>"),
        ] {
            let started = cpu_time();
            let parsed = parse(&doc).unwrap();
            let used = cpu_time() - started;
            assert!(used < std::time::Duration::from_secs(2), "{used:?}");
            assert_eq!(parsed.elements[0].attrs.len(), n);
        }
        let dup = format!("<s{plain} a{}=\"v\"/>", n - 1);
        assert_eq!(parse(&dup).unwrap_err(), XmlError("duplicate attribute"));
        let clash = format!("<s{prefixed} xmlns:q=\"urn:0\" q:a=\"v\"/>");
        assert_eq!(parse(&clash).unwrap_err(), XmlError("duplicate attribute"));
        // A prefix bound in a child goes out of scope with it.
        assert!(parse("<s><c xmlns:p=\"urn:x\"/><d p:a=\"v\"/></s>").is_err());
    }

    #[test]
    fn namespace_uri_amplification_is_bounded() {
        let uri = "u".repeat(4096);
        let children = "<a/>".repeat(200);
        let doc = format!("<r xmlns=\"{uri}\">{children}</r>");
        assert_eq!(
            parse(&doc).unwrap_err(),
            XmlError("expanded name limit exceeded")
        );
    }

    #[test]
    fn takes_fifth_edition_names_outside_the_basic_plane() {
        for doc in [
            "<\u{10000}/>",
            "<a\u{10000}/>",
            "<a\u{effff}/>",
            "<a\u{300}/>",
            "<\u{370}/>",
            "<a b\u{10000}='1'/>",
        ] {
            assert!(parse(doc).is_ok(), "{doc:?}");
        }
    }
}
