//! Changes to single values of a TOML file that leave every other byte alone.

use std::{collections::BTreeMap, ops::Range};

use toml_parser::{
    Source,
    parser::{Event, EventKind, parse_document},
};

type Span = Range<usize>;

const LAST_EDIT: &str = "# last edited: ";
/// Marks a line that only stays for its comment.
const MOVED: &str = " was here";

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
            // An unused default can itself be a table. Its comments, even
            // those nested in arrays, belong to the value we would replace.
            if event.kind() == EventKind::Comment
                && let Some(table) = open.iter_mut().find(|table| table.path.len() == 2)
            {
                table.comments.push(span);
                continue;
            }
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
            // In braces there is no separate line on which to leave a note.
            if !entry.comments.is_empty() {
                let mut notes = String::new();
                for comment in &entry.comments {
                    notes += &self.text[comment.clone()];
                    notes += self.newline();
                }
                self.edits.push((entry.key_start..entry.key_start, notes));
            }
            self.edits.push((entry.value.clone(), spaced(value)));
        }
    }

    /// Takes the key away.
    pub(crate) fn remove(&mut self, table: &str, key: &str) {
        let Some(index) = self.entry(table, key) else {
            return;
        };
        let entry = &self.entries[index];
        let line_end = self.line_end(entry.value.end);
        let edit = match self.note(entry) {
            Some(note) => (entry.key_start..line_end, note),
            None => (
                self.line_start(entry.key_start)..self.next_line(line_end),
                String::new(),
            ),
        };
        self.edits.push(edit);
    }

    /// Gives the key a value for which nobody wrote its comment.
    pub(crate) fn replace(&mut self, table: &str, key: &str, value: &str) {
        let own_line = self.entry(table, key).map(|index| &self.entries[index]);
        let own_line = own_line.filter(|entry| entry.place != Place::Braces);
        let Some((entry, note)) = own_line.and_then(|entry| Some((entry, self.note(entry)?)))
        else {
            self.set(table, key, value);
            return;
        };
        let indent = &self.text[self.line_start(entry.key_start)..entry.key_start];
        let name = &self.text[entry.key_start..entry.value.start];
        let line = format!("{note}{}{indent}{name}{}", self.newline(), spaced(value));
        let edit = (entry.key_start..self.line_end(entry.value.end), line);
        self.edits.push(edit);
    }

    /// A comment with the old line, if somebody wrote a comment for its value. Otherwise
    /// the remark would seem to belong to another value or to the next key.
    fn note(&self, entry: &Entry) -> Option<String> {
        let line_start = self.line_start(entry.key_start);
        let line_end = self.line_end(entry.value.end);
        if entry.items.is_empty() && !entry.comments.is_empty() {
            let old = &self.text[entry.key_start..line_end];
            return Some(format!("# {}", old.replace('\n', "\n# ")));
        }
        let behind = self.text[entry.value.end..line_end].trim();
        let comments: Vec<&str> = entry
            .comments
            .iter()
            .map(|comment| &self.text[comment.clone()])
            .chain((!behind.is_empty()).then_some(behind))
            .collect();
        let is_explained = self.own_lines().any(|comment| {
            let text = &self.text[comment.clone()];
            self.next_line(self.line_end(comment.end)) == line_start
                && !is_last_edit(text)
                && !(text.contains(" = ") && text.contains(MOVED))
        });
        if comments.is_empty() && !is_explained {
            return None;
        }
        let name = self.text[entry.key_start..entry.value.start].trim_end();
        let name = name.strip_suffix('=').unwrap_or(name).trim_end();
        let value = if entry.items.is_empty() {
            // A string can go over several lines, a comment cannot.
            let words = self.text[entry.value.clone()].split_whitespace();
            words.collect::<Vec<_>>().join(" ")
        } else {
            let items = entry.items.iter().map(|item| &self.text[item.clone()]);
            format!("[{}]", items.collect::<Vec<_>>().join(", "))
        };
        let mut note = format!("# {name} = {value}{MOVED}");
        for comment in comments {
            note += " ";
            note += comment;
        }
        Some(note)
    }

    /// The comments that have a line of their own.
    fn own_lines(&self) -> impl Iterator<Item = &Span> {
        self.comments.iter().filter(|span| {
            let before = &self.text[self.line_start(span.start)..span.start];
            before.trim().is_empty()
        })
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

    /// Notes the time of this change in place of the last one, or on a new first line.
    pub(crate) fn set_last_edit(&mut self, time: &str) {
        let comment = format!("{LAST_EDIT}{time}");
        let old = self
            .own_lines()
            .find(|span| is_last_edit(&self.text[(*span).clone()]));
        let edit = match old {
            Some(old) => (old.clone(), comment),
            None => (0..0, comment + self.newline()),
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

/// Whether a comment is the one that a save writes, and not a remark of somebody that
/// begins with the same words.
fn is_last_edit(comment: &str) -> bool {
    let is_like = |text: &str, form: &str| {
        text.len() == form.len()
            && text
                .bytes()
                .zip(form.bytes())
                .all(|(byte, form)| match form {
                    b'0' => byte.is_ascii_digit(),
                    _ => byte == form,
                })
    };
    let Some((time, zone)) = comment
        .strip_prefix(LAST_EDIT)
        .and_then(|text| text.split_at_checked("0000-00-00T00:00:00".len()))
    else {
        return false;
    };
    // Earlier recorders wrote the local time.
    is_like(time, "0000-00-00T00:00:00") && (is_like(zone, "+00:00") || is_like(zone, "-00:00"))
}
