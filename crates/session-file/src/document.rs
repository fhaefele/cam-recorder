//! Changes to single values of a TOML file that leave every other byte alone.

use std::{collections::BTreeMap, ops::Range};

use toml_parser::{
    Source,
    parser::{Event, EventKind, parse_document},
};

type Span = Range<usize>;

/// Where the parts of a session file are.
///
/// The text must be a valid session file. So there are only tables of the top level
/// with plain values, and nothing here has to report an error.
pub(crate) struct Document<'a> {
    text: &'a str,
    entries: Vec<Entry>,
    /// The name of each `[table]` and the end of its header.
    headers: Vec<(String, usize)>,
    /// Comments outside of values.
    comments: Vec<Span>,
    edits: Vec<(Span, String)>,
    /// The lines of tables that are new at the end of the file.
    new_tables: BTreeMap<String, Vec<String>>,
}

/// `key = value`, where the value can also be a table in braces.
struct Entry {
    /// The table, unless this is one itself, and the key.
    path: Vec<String>,
    key_start: usize,
    value: Span,
    place: Place,
    /// The numbers of a plain array.
    items: Vec<Span>,
    comments: Vec<Span>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// A line below a `[table]`.
    Table,
    /// A line above all headers, whose key contains the name of the table.
    Dotted,
    /// Between braces.
    Braces,
}

impl<'a> Document<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        let source = Source::new(text);
        let mut events: Vec<Event> = Vec::new();
        parse_document(&source.lex().into_vec(), &mut events, &mut ());

        let mut document = Self {
            text,
            entries: Vec::new(),
            headers: Vec::new(),
            comments: Vec::new(),
            edits: Vec::new(),
            new_tables: BTreeMap::new(),
        };
        let mut header: Vec<String> = Vec::new();
        let mut in_header = false;
        let mut key: Vec<String> = Vec::new();
        let mut key_start = 0;
        // Tables in braces and the array that are open at this place.
        let mut open: Vec<Entry> = Vec::new();
        let mut array: Option<(Entry, usize)> = None;
        for event in &events {
            let span = event.span().start()..event.span().end();
            if let Some((entry, depth)) = &mut array {
                match event.kind() {
                    EventKind::ArrayOpen | EventKind::InlineTableOpen => {
                        *depth += 1;
                        entry.items.clear();
                    }
                    EventKind::Scalar if *depth == 1 => entry.items.push(span),
                    EventKind::Comment => entry.comments.push(span),
                    EventKind::ArrayClose | EventKind::InlineTableClose => {
                        *depth -= 1;
                        if *depth == 0
                            && let Some((mut entry, _)) = array.take()
                        {
                            entry.value.end = span.end;
                            document.entries.push(entry);
                        }
                    }
                    _ => {}
                }
                continue;
            }
            let entry = |key: &mut Vec<String>, open: &[Entry]| {
                let (outer, place) = match open.last() {
                    Some(table) => (&table.path, Place::Braces),
                    None if header.is_empty() => (&header, Place::Dotted),
                    None => (&header, Place::Table),
                };
                let mut path = outer.clone();
                path.append(key);
                Entry {
                    path,
                    key_start,
                    value: span.clone(),
                    place,
                    items: Vec::new(),
                    comments: Vec::new(),
                }
            };
            match event.kind() {
                EventKind::StdTableOpen => in_header = true,
                EventKind::StdTableClose => {
                    in_header = false;
                    header = std::mem::take(&mut key);
                    document.headers.push((header.join("."), span.end));
                }
                EventKind::SimpleKey => {
                    if key.is_empty() && !in_header {
                        key_start = span.start;
                    }
                    let mut name = String::new();
                    if let Some(raw) = source.get(event) {
                        raw.decode_key(&mut name, &mut ());
                    }
                    key.push(name);
                }
                EventKind::Scalar => {
                    let entry = entry(&mut key, &open);
                    document.entries.push(entry);
                }
                EventKind::ArrayOpen => array = Some((entry(&mut key, &open), 1)),
                EventKind::InlineTableOpen => {
                    let entry = entry(&mut key, &open);
                    open.push(entry);
                }
                EventKind::InlineTableClose => {
                    if let Some(mut table) = open.pop() {
                        table.value.end = span.end;
                        document.entries.push(table);
                    }
                }
                EventKind::Comment => document.comments.push(span),
                _ => {}
            }
        }
        document
    }

    fn entry(&self, table: &str, key: &str) -> Option<usize> {
        self.entries.iter().position(|entry| {
            let [of, name] = entry.path.as_slice() else {
                return false;
            };
            of == table && name == key
        })
    }

    /// The value as written.
    pub(crate) fn value(&self, table: &str, key: &str) -> Option<&'a str> {
        let entry = &self.entries[self.entry(table, key)?];
        Some(&self.text[entry.value.clone()])
    }

    /// Whether a key can be taken away without the key next to it.
    pub(crate) fn has_own_line(&self, table: &str, key: &str) -> bool {
        self.entry(table, key)
            .is_some_and(|entry| self.entries[entry].place != Place::Braces)
    }

    /// Gives the key a value, at its place or behind the other keys of its table.
    pub(crate) fn set(&mut self, table: &str, key: &str, value: &str) {
        let Some(index) = self.entry(table, key) else {
            self.add(table, key, value);
            return;
        };
        let entry = &self.entries[index];
        let numbers: Vec<&str> = value
            .trim_matches(['[', ']'])
            .split(',')
            .map(str::trim)
            .collect();
        if value.starts_with('[') && numbers.len() == entry.items.len() {
            // This keeps the layout of the array and the comments in it.
            let edits = entry.items.iter().cloned();
            let edits: Vec<_> = edits.zip(numbers.iter().map(|n| (*n).to_owned())).collect();
            self.edits.extend(edits);
        } else {
            self.edits.push((entry.value.clone(), spaced(value)));
        }
    }

    /// Takes the key away. Comments of it and in it stay.
    pub(crate) fn remove(&mut self, table: &str, key: &str) {
        let Some(index) = self.entry(table, key) else {
            return;
        };
        let entry = &self.entries[index];
        let line_end = self.line_end(entry.value.end);
        let rest = self.text[entry.value.end..line_end].trim();
        let comments: Vec<&str> = entry
            .comments
            .iter()
            .map(|comment| &self.text[comment.clone()])
            .chain((!rest.is_empty()).then_some(rest))
            .collect();
        let line_start = self.line_start(entry.key_start);
        let edit = if comments.is_empty() {
            (line_start..self.next_line(line_end), String::new())
        } else {
            let indent = &self.text[line_start..entry.key_start];
            let between = format!("{}{indent}", self.newline());
            (entry.key_start..line_end, comments.join(&between))
        };
        self.edits.push(edit);
    }

    fn add(&mut self, table: &str, key: &str, value: &str) {
        let value = spaced(value);
        let last = self
            .entries
            .iter()
            .rfind(|entry| entry.path.len() == 2 && entry.path[0] == table);
        let braces = self
            .entries
            .iter()
            .find(|entry| entry.path == [table] && self.text[entry.value.clone()].starts_with('{'));
        let header = self.headers.iter().find(|(name, _)| name == table);
        let (at, line) = match (last, braces, header) {
            (Some(last), _, _) if last.place == Place::Braces => {
                (last.value.end, format!(", {key} = {value}"))
            }
            (Some(last), _, _) => {
                let indent = &self.text[self.line_start(last.key_start)..last.key_start];
                let name = match last.place {
                    Place::Dotted => format!("{table}.{key}"),
                    Place::Table | Place::Braces => key.to_owned(),
                };
                self.new_line(last.value.end, format!("{indent}{name} = {value}"))
            }
            (None, Some(braces), _) => {
                let at = braces.value.start + 1;
                let is_first = !self.edits.iter().any(|(span, _)| span.start == at);
                let separator = if is_first { " " } else { ", " };
                (at, format!("{separator}{key} = {value}"))
            }
            (None, None, Some((_, end))) => self.new_line(*end, format!("{key} = {value}")),
            (None, None, None) => {
                let lines = self.new_tables.entry(table.to_owned()).or_default();
                lines.push(format!("{key} = {value}"));
                return;
            }
        };
        self.edits.push((at..at, line));
    }

    /// Replaces the first line with a comment that starts with `start`, or puts
    /// `comment` on a new first line.
    pub(crate) fn set_comment(&mut self, start: &str, comment: &str) {
        let old = self
            .comments
            .iter()
            .filter(|span| {
                let before = &self.text[self.line_start(span.start)..span.start];
                before.trim().is_empty()
            })
            .find(|span| self.text[(*span).clone()].starts_with(start));
        let edit = match old {
            Some(old) => (old.clone(), comment.to_owned()),
            None => (0..0, format!("{comment}{}", self.newline())),
        };
        self.edits.push(edit);
    }

    pub(crate) fn finish(mut self) -> String {
        // Additions at one place keep their order and come before a change that
        // starts there.
        self.edits.sort_by_key(|(span, _)| (span.start, span.end));
        let mut result = String::with_capacity(self.text.len() + 256);
        let mut copied = 0;
        for (span, replacement) in &self.edits {
            result += &self.text[copied..span.start];
            if span.start == self.text.len() && !result.is_empty() && !result.ends_with('\n') {
                result += self.newline();
            }
            result += replacement;
            copied = span.end;
        }
        result += &self.text[copied..];
        // At the end, no line of another table can follow.
        let newline = self.newline();
        for (table, lines) in &self.new_tables {
            if !result.ends_with('\n') {
                result += newline;
            }
            let lines = lines.join(newline);
            result += &format!("{newline}[{table}]{newline}{lines}{newline}");
        }
        result
    }

    /// The place after the line that contains `at`, and the text for a line there.
    fn new_line(&self, at: usize, line: String) -> (usize, String) {
        let line = line + self.newline();
        (self.next_line(self.line_end(at)), line)
    }

    fn line_start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map_or(0, |newline| newline + 1)
    }

    /// The end of the line without its line break.
    fn line_end(&self, at: usize) -> usize {
        let rest = &self.text[at..];
        let line = rest.split('\n').next().unwrap_or(rest);
        at + line.strip_suffix('\r').unwrap_or(line).len()
    }

    fn next_line(&self, line_end: usize) -> usize {
        self.text[line_end..]
            .find('\n')
            .map_or(self.text.len(), |newline| line_end + newline + 1)
    }

    /// The line break that the file uses.
    fn newline(&self) -> &'static str {
        match self.text.find('\n') {
            Some(at) if self.text[..at].ends_with('\r') => "\r\n",
            _ => "\n",
        }
    }
}

/// Values come without spaces between the numbers of an array.
fn spaced(value: &str) -> String {
    if value.starts_with('[') {
        value.replace(',', ", ")
    } else {
        value.to_owned()
    }
}
