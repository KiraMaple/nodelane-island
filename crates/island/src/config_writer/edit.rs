//! toml_edit's source spans let us splice the original bytes. Serializing a whole DocumentMut
//! would normalize line endings, final newlines and the order/spelling of dotted keys.

use super::{same, values};
use anyhow::{Result, ensure};
use std::{fmt::Write as _, ops::Range};
use toml::{Table, Value};
use toml_edit::{
    Array, ArrayOfTables, ImDocument, InlineTable, Item, Key, RawString, Value as Lex,
};

pub(super) fn render(
    doc: &ImDocument<&str>,
    before: &Table,
    after: &Table,
) -> Result<Option<String>> {
    let source = doc.raw();
    let eol = match source.find('\n') {
        Some(i) if !source[..i].ends_with('\r') => "\n",
        _ => "\r\n",
    };
    let mut edit = Editor {
        source,
        eol,
        patches: Vec::new(),
        row_headers: Vec::new(),
        sections: String::new(),
    };
    edit.table(
        doc.as_table(),
        before,
        after,
        &mut Vec::new(),
        Section::default(),
    );
    // A field added to the preceding row can share an insertion point with a new [[row]].
    // Emit all such fields before the new header takes ownership of subsequent assignments.
    edit.patches.append(&mut edit.row_headers);
    if edit.patches.is_empty() && edit.sections.is_empty() {
        return Ok(None);
    }
    edit.patches
        .sort_by_key(|(range, _)| (range.start, range.end));
    let mut out = String::with_capacity(source.len());
    let mut pos = 0;
    for (range, text) in edit.patches {
        ensure!(pos <= range.start, "overlapping TOML edits");
        out.push_str(&source[pos..range.start]);
        out.push_str(&text);
        pos = range.end;
    }
    out.push_str(&source[pos..]);
    if !edit.sections.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(&edit.sections);
    }
    // Guard the publication boundary, including the TOML scoping rules for nested table arrays.
    let actual = values(ImDocument::parse(out.as_str())?)?;
    ensure!(
        actual.len() == after.len()
            && after
                .iter()
                .all(|(k, v)| actual.get(k).is_some_and(|a| same(v, a))),
        "TOML edit changed a different configuration value"
    );
    Ok(Some(out))
}

#[derive(Clone, Copy, Default)]
struct Section {
    at: usize,
    depth: usize,
    in_array: bool,
}

struct Editor<'a> {
    source: &'a str,
    eol: &'static str,
    patches: Vec<(Range<usize>, String)>,
    row_headers: Vec<(Range<usize>, String)>,
    sections: String,
}

fn spelling(key: &str) -> String {
    Key::new(key).to_string()
}

fn span(value: &Lex) -> Range<usize> {
    value.span().expect("a parsed literal has a source span")
}

fn raw(raw: Option<&RawString>) -> Range<usize> {
    raw.and_then(RawString::span)
        .expect("parsed token decoration has a source span")
}

impl Editor<'_> {
    fn line_start(&self, pos: usize) -> usize {
        self.source[..pos].rfind('\n').map_or(0, |i| i + 1)
    }

    fn next_line(&self, pos: usize) -> usize {
        self.source[pos..]
            .find('\n')
            .map_or(self.source.len(), |i| pos + i + 1)
    }

    fn lines(&self, at: usize, mut text: String) -> (Range<usize>, String) {
        if at != 0 && !self.source[..at].ends_with('\n') {
            text.insert_str(0, self.eol);
        }
        (at..at, text)
    }

    fn literal(&self, value: &Value) -> String {
        value.to_string().replace('\n', self.eol)
    }

    fn table(
        &mut self,
        table: &toml_edit::Table,
        before: &Table,
        after: &Table,
        path: &mut Vec<String>,
        mut section: Section,
    ) {
        if let Some(span) = table.span() {
            section.depth = path.len();
            section.at = if span.end != 0 {
                self.next_line(span.end)
            } else if table.is_empty() {
                self.source.len() // a file containing only comments
            } else {
                0 // root with only child sections
            };
        }
        let mut additions = Vec::new();
        for (key, item) in table.iter() {
            let Some(new) = after.get(key) else {
                self.erase(item);
                continue;
            };
            let old = &before[key];
            if same(old, new) {
                continue;
            }
            path.push(spelling(key));
            match (item, new) {
                (Item::Value(v), _) => self.value(v, old, new, self.line_start(span(v).start)),
                (Item::Table(t), Value::Table(map)) if !t.is_implicit() || !map.is_empty() => {
                    self.table(t, old.as_table().expect("parsed table"), map, path, section);
                }
                (Item::ArrayOfTables(a), Value::Array(rows))
                    if !rows.is_empty() && rows.iter().all(Value::is_table) =>
                {
                    self.rows(
                        a,
                        old.as_array().expect("parsed table array"),
                        rows,
                        path,
                        section,
                    );
                }
                _ => {
                    self.erase(item);
                    additions.push((key, new));
                }
            }
            path.pop();
        }
        additions.extend(
            after
                .iter()
                .filter(|(k, _)| !before.contains_key(*k))
                .map(|(k, v)| (k.as_str(), v)),
        );

        let mut body = String::new();
        let new_header = table.is_implicit() && !table.is_dotted() && !section.in_array;
        for (key, value) in additions {
            let key = spelling(key);
            if let Value::Table(new) = value
                && !table.is_dotted()
                && !section.in_array
            {
                path.push(key);
                self.new_table(path, new);
                path.pop();
            } else {
                if !new_header {
                    for component in &path[section.depth..] {
                        body.push_str(component);
                        body.push('.');
                    }
                }
                let _ = write!(body, "{key} = {}{}", self.literal(value), self.eol);
            }
        }
        if !body.is_empty() {
            if new_header {
                let _ = write!(self.sections, "[{}]{}{body}", path.join("."), self.eol);
            } else {
                self.patches.push(self.lines(section.at, body));
            }
        }
    }

    /// Only newly introduced tables are formatted. Skip headers for implicit ancestors.
    fn new_table(&mut self, path: &mut Vec<String>, table: &Table) {
        if table.is_empty() || table.values().any(|v| !v.is_table()) {
            let _ = write!(self.sections, "[{}]{}", path.join("."), self.eol);
            for (k, v) in table.iter().filter(|(_, v)| !v.is_table()) {
                let _ = write!(
                    self.sections,
                    "{} = {}{}",
                    spelling(k),
                    self.literal(v),
                    self.eol
                );
            }
        }
        for (k, child) in table.iter().filter_map(|(k, v)| Some((k, v.as_table()?))) {
            path.push(spelling(k));
            self.new_table(path, child);
            path.pop();
        }
    }

    fn rows(
        &mut self,
        array: &ArrayOfTables,
        old: &[Value],
        new: &[Value],
        path: &mut Vec<String>,
        mut section: Section,
    ) {
        section.in_array = true;
        let (a, b) = middle(old, new);
        let shared = a.len().min(b.len());
        for i in a.clone().take(shared) {
            let row = array.get(i).expect("parsed table array");
            self.table(
                row,
                old[i].as_table().expect("parsed row"),
                new[i].as_table().expect("checked row"),
                path,
                section,
            );
        }
        for i in a.clone().skip(shared) {
            self.erase_table(array.get(i).expect("parsed table array"));
        }
        if b.len() > shared {
            let at = match array.get(a.end) {
                Some(next) => next.decor().prefix().and_then(RawString::span).map_or_else(
                    || self.line_start(next.span().expect("parsed header").start),
                    |prefix| prefix.start,
                ),
                None => self.next_line(last_table_byte(
                    array
                        .get(array.len() - 1)
                        .expect("nonempty parsed table array"),
                )),
            };
            let mut text = String::new();
            for i in b.skip(shared) {
                let _ = write!(text, "[[{}]]{}", path.join("."), self.eol);
                for (k, v) in new[i].as_table().expect("checked row") {
                    let _ = write!(text, "{} = {}{}", spelling(k), self.literal(v), self.eol);
                }
            }
            self.row_headers.push(self.lines(at, text));
        }
    }

    fn erase(&mut self, item: &Item) {
        match item {
            Item::Table(t) => self.erase_table(t),
            Item::ArrayOfTables(a) => a.iter().for_each(|t| self.erase_table(t)),
            Item::Value(v) => {
                let token = span(v);
                self.erase_line(token, self.notes(v));
            }
            Item::None => {}
        }
    }

    fn erase_table(&mut self, table: &toml_edit::Table) {
        if let Some(range) = table.span() {
            self.erase_line(
                range.start..raw(table.decor().suffix()).start,
                String::new(),
            );
        }
        for (_, v) in table.iter() {
            self.erase(v);
        }
    }

    fn erase_line(&mut self, token: Range<usize>, mut notes: String) {
        let start = self.line_start(token.start);
        let end = self.next_line(token.end);
        let suffix = &self.source[token.end..end];
        if suffix.contains('#') {
            let line = &self.source[start..token.start];
            notes.push_str(&line[..line.len() - line.trim_start_matches([' ', '\t']).len()]);
            notes.push_str(suffix.trim_start_matches([' ', '\t']));
        }
        self.patches.push((start..end, notes));
    }

    fn value(&mut self, lex: &Lex, old: &Value, new: &Value, line: usize) {
        if same(old, new) {
            return;
        }
        match (lex, old, new) {
            (Lex::Array(a), Value::Array(old), Value::Array(new)) => self.array(a, old, new, line),
            (Lex::InlineTable(t), Value::Table(old), Value::Table(new)) => {
                self.inline(t, old, new, line)
            }
            _ => {
                self.keep_notes(lex, line);
                self.patches.push((span(lex), self.literal(new)));
            }
        }
    }

    fn array(&mut self, array: &Array, old: &[Value], new: &[Value], line: usize) {
        let (a, b) = middle(old, new);
        let shared = a.len().min(b.len());
        for i in a.clone().take(shared) {
            self.value(
                array.get(i).expect("parsed array element"),
                &old[i],
                &new[i],
                line,
            );
        }
        for i in a.clone().skip(shared) {
            let v = array.get(i).expect("parsed array element");
            self.keep_notes(v, line);
            self.patches.push((span(v), String::new()));
            if i + 1 < old.len() || array.trailing_comma() {
                let comma = raw(v.decor().suffix()).end;
                self.patches.push((comma..comma + 1, String::new()));
            }
        }
        if b.len() > shared {
            let text = b
                .skip(shared)
                .map(|i| self.literal(&new[i]))
                .collect::<Vec<_>>()
                .join(", ");
            let (at, text) = if let Some(next) = array.get(a.end) {
                (raw(next.decor().prefix()).start, format!("{text}, "))
            } else if let Some(last) = array.iter().last() {
                let end = raw(last.decor().suffix()).end;
                if array.trailing_comma() {
                    (end + 1, format!(" {text},"))
                } else {
                    (end, format!(", {text}"))
                }
            } else {
                (array.span().expect("parsed array").start + 1, text)
            };
            self.patches.push((at..at, text));
        }
    }

    fn inline(&mut self, table: &InlineTable, old: &Table, new: &Table, line: usize) {
        let mut entries = table.get_values();
        entries.sort_by_key(|(_, v)| span(v).start);
        let mut added = Vec::new();
        inline_additions(table, new, "", &mut added);
        let last_kept = entries
            .iter()
            .rposition(|(keys, _)| lookup(new, keys).is_some());
        for (i, (keys, lex)) in entries.iter().enumerate() {
            let range = span(lex);
            let after = lookup(new, keys);
            if let Some(v) = after {
                self.value(lex, lookup(old, keys).expect("parsed inline key"), v, line);
            } else {
                self.keep_notes(lex, line);
                let key = keys.last().expect("parsed inline key");
                let start = raw(key.leaf_decor().prefix()).end;
                self.patches.push((start..range.end, String::new()));
            }
            if i + 1 < entries.len() && (after.is_none() || last_kept == Some(i)) {
                let comma = raw(lex.decor().suffix()).end;
                self.patches.push((comma..comma + 1, String::new()));
            }
        }
        if !added.is_empty() {
            let at = entries.last().map_or_else(
                || table.span().expect("parsed inline table").start + 1,
                |(_, v)| span(v).end,
            );
            let prefix = if last_kept.is_some() { ", " } else { "" };
            self.patches.push((
                at..at,
                format!("{prefix}{}", added.join(", ").replace('\n', self.eol)),
            ));
        }
    }

    fn keep_notes(&mut self, value: &Lex, line: usize) {
        let notes = self.notes(value);
        if !notes.is_empty() {
            self.patches.push((line..line, notes));
        }
    }

    // When the annotated value itself disappears, retain its array comments and blank lines as
    // standalone lines. Only parser-identified trivia is eligible (a '#' in a string is data).
    fn notes(&self, value: &Lex) -> String {
        fn visit(v: &Lex, spans: &mut Vec<Range<usize>>) {
            match v {
                Lex::Array(a) => {
                    for v in a.iter() {
                        spans.push(raw(v.decor().prefix()));
                        visit(v, spans);
                        spans.push(raw(v.decor().suffix()));
                    }
                    spans.extend(a.trailing().span());
                }
                Lex::InlineTable(t) => t.get_values().iter().for_each(|(_, v)| visit(v, spans)),
                _ => {}
            }
        }
        let mut spans = Vec::new();
        visit(value, &mut spans);
        spans.sort_by_key(|s| s.start);
        let mut out = String::new();
        for range in spans {
            let mut at = range.start;
            for line in self.source[range].split_inclusive('\n') {
                if line.contains('#') || (self.line_start(at) == at && line.ends_with('\n')) {
                    out.push_str(line);
                }
                at += line.len();
            }
        }
        out
    }
}

fn lookup<'a>(table: &'a Table, keys: &[&Key]) -> Option<&'a Value> {
    let (first, rest) = keys.split_first()?;
    rest.iter()
        .try_fold(table.get(first.get())?, |v, k| v.get(k.get()))
}

fn inline_additions(table: &InlineTable, new: &Table, prefix: &str, additions: &mut Vec<String>) {
    for (k, v) in new {
        let key = format!("{prefix}{}", spelling(k));
        if let Some(old) = table.get(k) {
            if !old.as_inline_table().is_some_and(InlineTable::is_dotted) {
                continue;
            }
            if let Some(child) = v.as_table().filter(|m| !m.is_empty()) {
                inline_additions(
                    old.as_inline_table().expect("dotted inline table"),
                    child,
                    &format!("{key}."),
                    additions,
                );
                continue;
            }
        }
        additions.push(format!("{key} = {v}"));
    }
}

fn last_table_byte(t: &toml_edit::Table) -> usize {
    let children = t.iter().map(|(_, i)| match i {
        Item::Table(t) => last_table_byte(t),
        Item::ArrayOfTables(a) => a.iter().map(last_table_byte).max().unwrap_or(0),
        _ => i.span().map_or(0, |s| s.end),
    });
    children.chain(t.span().map(|s| s.end)).max().unwrap_or(0)
}

/// Preserve the spelling and comments of the untouched prefix and suffix when rows move.
fn middle(old: &[Value], new: &[Value]) -> (Range<usize>, Range<usize>) {
    let start = old.iter().zip(new).take_while(|(a, b)| same(a, b)).count();
    let tail = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(|(a, b)| same(a, b))
        .count();
    (start..old.len() - tail, start..new.len() - tail)
}
