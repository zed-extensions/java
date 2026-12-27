//! `TODO` comments as diagnostics.
//!
//! JDTLS reports the task tags of a Java file (`TODO`, `FIXME`, `XXX`) as
//! information diagnostics. The IntelliJ server does not, so they are added
//! here to its answer to `textDocument/diagnostic`. The tags are those of the
//! text the editor asks about, which is kept from its `didOpen`, `didChange`
//! and `didClose`. The server answers every request in full; an `unchanged`
//! answer would pass as it is.

use proxy_common::{contains_subslice, encode_lsp, parse_lsp_content, raw_has_id};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    ops::Range,
    sync::Mutex,
    time::{Duration, Instant},
};

const TAGS: [&str; 3] = ["TODO", "FIXME", "XXX"];
const SOURCE: &str = "todo";
const INFORMATION: u8 = 3;
const MAX_PER_FILE: usize = 1000;
/// A request the server never answers is forgotten after this time.
const MAX_WAIT: Duration = Duration::from_secs(600);

#[derive(Default)]
pub struct TodoComments {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    texts: HashMap<String, String>,
    /// The diagnostics to add, by the id of the editor's request.
    answers: HashMap<Value, Awaited>,
}

struct Awaited {
    todos: Vec<Value>,
    since: Instant,
}

impl TodoComments {
    /// Editor → server: follow the text of open Java files, and find the tags
    /// when the editor asks for diagnostics.
    pub fn watch(&self, raw: &[u8]) {
        if !contains_subslice(raw, b"\"textDocument/di") {
            return;
        }
        let Some(message) = parse_lsp_content(raw) else {
            return;
        };
        let params = &message["params"];
        let Some(uri) = params["textDocument"]["uri"].as_str() else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        match message["method"].as_str() {
            Some("textDocument/didOpen") => state.open(uri, &params["textDocument"]),
            Some("textDocument/didChange") => state.change(uri, &params["contentChanges"]),
            Some("textDocument/didClose") => {
                state.texts.remove(uri);
            }
            Some("textDocument/diagnostic") => {
                state.expect_answer(uri, message.get("id"), Instant::now())
            }
            _ => {}
        }
    }

    /// Server → editor: add the tags to the answer of a diagnostics request.
    pub fn for_editor(&self, raw: Vec<u8>) -> Vec<u8> {
        if !self.expects_answers() || !raw_has_id(&raw) {
            return raw;
        }
        let Some(mut message) = parse_lsp_content(&raw) else {
            return raw;
        };
        if message.get("method").is_some() {
            return raw;
        }
        let Some(todos) = self.take(&message["id"]) else {
            return raw;
        };
        if !add_to(&mut message, todos) {
            return raw;
        }
        encode_lsp(&message).into_bytes()
    }

    fn expects_answers(&self) -> bool {
        !self.state.lock().unwrap().answers.is_empty()
    }

    fn take(&self, id: &Value) -> Option<Vec<Value>> {
        self.state.lock().unwrap().take(id, Instant::now())
    }
}

impl State {
    fn open(&mut self, uri: &str, document: &Value) {
        if document["languageId"] != "java" {
            return;
        }
        if let Some(text) = document["text"].as_str() {
            self.texts.insert(uri.to_owned(), text.to_owned());
        }
    }

    fn change(&mut self, uri: &str, changes: &Value) {
        let (Some(text), Some(changes)) = (self.texts.get_mut(uri), changes.as_array()) else {
            return;
        };
        for change in changes {
            apply_change(text, change);
        }
    }

    fn expect_answer(&mut self, uri: &str, id: Option<&Value>, now: Instant) {
        let (Some(text), Some(id)) = (self.texts.get(uri), id) else {
            return;
        };
        let todos = diagnostics(text);
        if todos.is_empty() {
            return;
        }
        self.forget_old(now);
        self.answers
            .insert(id.clone(), Awaited { todos, since: now });
    }

    fn take(&mut self, id: &Value, now: Instant) -> Option<Vec<Value>> {
        let awaited = self.answers.remove(id);
        self.forget_old(now);
        awaited.map(|awaited| awaited.todos)
    }

    fn forget_old(&mut self, now: Instant) {
        self.answers
            .retain(|_, awaited| now.duration_since(awaited.since) < MAX_WAIT);
    }
}

fn add_to(answer: &mut Value, todos: Vec<Value>) -> bool {
    if answer["result"]["kind"] != "full" {
        return false;
    }
    let Some(items) = answer
        .pointer_mut("/result/items")
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    items.extend(todos);
    true
}

/// Apply one `TextDocumentContentChangeEvent`, incremental or full.
fn apply_change(text: &mut String, change: &Value) {
    let Some(new_text) = change["text"].as_str() else {
        return;
    };
    let range = &change["range"];
    if range.is_null() {
        *text = new_text.to_owned();
        return;
    }
    let start = offset_at(text, &range["start"]);
    let end = offset_at(text, &range["end"]);
    if start <= end {
        text.replace_range(start..end, new_text);
    }
}

/// The byte offset of an LSP position (line and UTF-16 column). A column past
/// the end of its line means the end of the line, a line past the last one the
/// end of the text.
fn offset_at(text: &str, position: &Value) -> usize {
    let line = position["line"].as_u64().unwrap_or(0);
    let column = position["character"].as_u64().unwrap_or(0);
    let mut line_start = 0;
    for _ in 0..line {
        match text[line_start..].find('\n') {
            Some(length) => line_start += length + 1,
            None => return text.len(),
        }
    }
    let line_text = text[line_start..].split(['\n', '\r']).next().unwrap_or("");
    let mut units = 0;
    for (index, character) in line_text.char_indices() {
        if units >= column {
            return line_start + index;
        }
        units += character.len_utf16() as u64;
    }
    line_start + line_text.len()
}

fn diagnostics(text: &str) -> Vec<Value> {
    let mut positions = Positions::new(text);
    find(text)
        .into_iter()
        .map(|todo| {
            let start = positions.at(todo.start);
            let end = positions.at(todo.end);
            json!({
                "range": { "start": start, "end": end },
                "severity": INFORMATION,
                "source": SOURCE,
                "message": &text[todo],
            })
        })
        .collect()
}

/// The tags in the comments of the Java source `text`, each with its text up
/// to the end of the line or the next tag. Code, string and character literals
/// and text blocks are skipped.
fn find(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while index < bytes.len() && found.len() < MAX_PER_FILE {
        match (bytes[index], bytes.get(index + 1)) {
            (b'/', Some(b'/')) => {
                let end = find_byte(bytes, index + 2, b'\n');
                tags_in(text, index + 2..end, false, &mut found);
                index = end;
            }
            (b'/', Some(b'*')) => {
                let end = find_pair(bytes, index + 2, b"*/").unwrap_or(bytes.len());
                tags_in(text, index + 2..end, true, &mut found);
                index = end + 2;
            }
            (b'"', _) if bytes[index..].starts_with(b"\"\"\"") => {
                index = text_block_end(bytes, index + 3);
            }
            (quote @ (b'"' | b'\''), _) => index = literal_end(bytes, index + 1, quote),
            _ => index += 1,
        }
    }
    found.truncate(MAX_PER_FILE);
    found
}

fn tags_in(text: &str, comment: Range<usize>, is_block: bool, found: &mut Vec<Range<usize>>) {
    let mut line_start = comment.start;
    while line_start < comment.end && found.len() < MAX_PER_FILE {
        let line_end = find_byte(&text.as_bytes()[..comment.end], line_start, b'\n');
        let line = &text[line_start..line_end];
        let mut starts = (0..line.len()).filter(|&at| is_tag_at(line, at)).peekable();
        while let Some(start) = starts.next() {
            let end = starts.peek().copied().unwrap_or(line.len());
            let length = trimmed_length(&line.as_bytes()[start..end], is_block);
            found.push(line_start + start..line_start + start + length);
        }
        line_start = line_end + 1;
    }
}

/// Whether a tag starts at the byte `at` as a whole word (`TODO`, not `TODOS`).
fn is_tag_at(line: &str, at: usize) -> bool {
    let rest = &line.as_bytes()[at..];
    let Some(tag) = TAGS.iter().find(|tag| rest.starts_with(tag.as_bytes())) else {
        return false;
    };
    let before = line[..at].chars().next_back();
    let after = line[at + tag.len()..].chars().next();
    !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
}

fn is_word_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '$'
}

/// The length of `text` without the whitespace at its end, and in a block
/// comment without the stars that close it (`/* TODO x **/`).
fn trimmed_length(text: &[u8], is_block: bool) -> usize {
    let is_trimmed = |byte: &u8| byte.is_ascii_whitespace() || is_block && *byte == b'*';
    text.iter()
        .rposition(|byte| !is_trimmed(byte))
        .map_or(0, |last| last + 1)
}

fn find_byte(bytes: &[u8], from: usize, byte: u8) -> usize {
    bytes[from..]
        .iter()
        .position(|&candidate| candidate == byte)
        .map_or(bytes.len(), |offset| from + offset)
}

fn find_pair(bytes: &[u8], from: usize, pair: &[u8; 2]) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(2)
        .position(|window| window == pair)
        .map(|offset| from + offset)
}

/// The end of a string or character literal whose content starts at `index`.
/// A literal that is still being typed ends with its line.
fn literal_end(bytes: &[u8], mut index: usize, quote: u8) -> usize {
    while index < bytes.len() {
        match bytes[index] {
            b'\n' => return index,
            byte if byte == quote => return index + 1,
            b'\\' if bytes.get(index + 1) != Some(&b'\n') => index += 2,
            _ => index += 1,
        }
    }
    bytes.len()
}

fn text_block_end(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index += 2;
        } else if bytes[index..].starts_with(b"\"\"\"") {
            return index + 3;
        } else {
            index += 1;
        }
    }
    bytes.len()
}

/// Turns byte offsets that do not decrease into LSP positions in one pass.
struct Positions<'a> {
    text: &'a str,
    offset: usize,
    line: usize,
    column: usize,
}

impl<'a> Positions<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            offset: 0,
            line: 0,
            column: 0,
        }
    }

    fn at(&mut self, offset: usize) -> Value {
        for character in self.text[self.offset..offset].chars() {
            if character == '\n' {
                self.line += 1;
                self.column = 0;
            } else {
                self.column += character.len_utf16();
            }
        }
        self.offset = offset;
        json!({ "line": self.line, "character": self.column })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "file:///p/src/Greeter.java";

    fn frame(message: &Value) -> Vec<u8> {
        encode_lsp(message).into_bytes()
    }

    fn notify(todos: &TodoComments, method: &str, params: Value) {
        todos.watch(&frame(
            &json!({ "jsonrpc": "2.0", "method": method, "params": params }),
        ));
    }

    fn open_at(todos: &TodoComments, uri: &str, language: &str, text: &str) {
        let document = json!({ "uri": uri, "languageId": language, "version": 1, "text": text });
        notify(
            todos,
            "textDocument/didOpen",
            json!({ "textDocument": document }),
        );
    }

    fn open(todos: &TodoComments, text: &str) {
        open_at(todos, URI, "java", text);
    }

    fn change(todos: &TodoComments, changes: Value) {
        let params =
            json!({ "textDocument": { "uri": URI, "version": 2 }, "contentChanges": changes });
        notify(todos, "textDocument/didChange", params);
    }

    fn close(todos: &TodoComments, uri: &str) {
        notify(
            todos,
            "textDocument/didClose",
            json!({ "textDocument": { "uri": uri } }),
        );
    }

    fn ask_at(todos: &TodoComments, uri: &str, id: Value) {
        todos.watch(&frame(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "textDocument/diagnostic",
            "params": { "textDocument": { "uri": uri } }
        })));
    }

    fn ask(todos: &TodoComments, id: u64) {
        ask_at(todos, URI, json!(id));
    }

    fn answer(todos: &TodoComments, id: Value, result: Value) -> Value {
        let answer = frame(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        parse_lsp_content(&todos.for_editor(answer)).unwrap()
    }

    fn full(items: Value) -> Value {
        json!({ "kind": "full", "items": items })
    }

    fn messages(answer: &Value) -> Vec<&str> {
        answer["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["message"].as_str().unwrap())
            .collect()
    }

    fn added(todos: &TodoComments, id: u64) -> Vec<String> {
        let answer = answer(todos, json!(id), full(json!([])));
        messages(&answer).into_iter().map(str::to_owned).collect()
    }

    fn awaited(todos: &TodoComments) -> usize {
        todos.state.lock().unwrap().answers.len()
    }

    fn found(text: &str) -> Vec<&str> {
        find(text).into_iter().map(|todo| &text[todo]).collect()
    }

    fn at(line: u64, character: u64) -> Value {
        json!({ "line": line, "character": character })
    }

    #[test]
    fn tags_are_found_in_line_and_block_comments() {
        let text = "class A {\n  // TODO: greet in the person's language\n  /* FIXME upper case */\n  /**\n   * XXX check this\n   */\n  int a; // TODO\n}\n";
        assert_eq!(
            found(text),
            [
                "TODO: greet in the person's language",
                "FIXME upper case",
                "XXX check this",
                "TODO"
            ]
        );
    }

    #[test]
    fn tags_outside_comments_are_not_found() {
        let text = "class A {\n  String a = \"// TODO in a string\";\n  String b = \"\"\"\n    // FIXME in a text block \\\"\"\" \n    \"\"\";\n  char c = '\"'; int TODO = 1; // real TODO\n  char d = '\\''; // FIXME too\n  String open = \"TODO\n  // XXX after a string without an end\n  String cut = \"FIXME \\\n  // TODO after a backslash\n}\n";
        assert_eq!(
            found(text),
            [
                "TODO",
                "FIXME too",
                "XXX after a string without an end",
                "TODO after a backslash"
            ]
        );
    }

    #[test]
    fn tags_are_whole_words_in_upper_case() {
        assert_eq!(
            found("// TODOS todo myTODO TODO_x \u{e4}TODO $FIXME XXX\u{e9}"),
            [""; 0]
        );
        assert_eq!(found("// (TODO) FIXME: a"), ["TODO)", "FIXME: a"]);
        assert_eq!(
            found("// TODO\u{ff1a}fix\n// \u{201c}FIXME\u{201d} x\n// \u{1f525}XXX\u{2014}y"),
            ["TODO\u{ff1a}fix", "FIXME\u{201d} x", "XXX\u{2014}y"]
        );
    }

    #[test]
    fn a_tag_ends_with_its_line_the_next_tag_or_the_comment() {
        assert_eq!(found("// TODO a FIXME b \r\n"), ["TODO a", "FIXME b"]);
        assert_eq!(found("/* TODO x **/ int a;"), ["TODO x"]);
        assert_eq!(
            found("/* TODO one\n * FIXME two */"),
            ["TODO one", "FIXME two"]
        );
        assert_eq!(found("/* TODO without an end"), ["TODO without an end"]);
        assert_eq!(found(""), [""; 0]);
    }

    #[test]
    fn a_file_reports_a_limited_number_of_tags() {
        assert_eq!(
            find(&"// TODO\n".repeat(MAX_PER_FILE + 5)).len(),
            MAX_PER_FILE
        );
        assert_eq!(
            find(&format!("// {}", "TODO ".repeat(MAX_PER_FILE + 5))).len(),
            MAX_PER_FILE
        );
    }

    #[test]
    fn diagnostics_are_at_utf16_positions() {
        let text = "/* \u{1f600} */ // TODO a\n// \u{e4} FIXME \u{1f600} b\n";
        assert_eq!(
            diagnostics(text),
            [
                json!({
                    "range": { "start": at(0, 12), "end": at(0, 18) },
                    "severity": 3,
                    "source": "todo",
                    "message": "TODO a",
                }),
                json!({
                    "range": { "start": at(1, 5), "end": at(1, 15) },
                    "severity": 3,
                    "source": "todo",
                    "message": "FIXME \u{1f600} b",
                }),
            ]
        );
    }

    #[test]
    fn tags_are_added_after_the_servers_diagnostics() {
        let todos = TodoComments::default();
        open(&todos, "class A {} // TODO one\n");
        ask(&todos, 1);
        let error = json!({ "message": "Incompatible types.", "severity": 1 });
        let answer = answer(&todos, json!(1), full(json!([error])));
        assert_eq!(messages(&answer), ["Incompatible types.", "TODO one"]);
    }

    #[test]
    fn the_tags_are_those_of_the_text_the_editor_asked_about() {
        let todos = TodoComments::default();
        open(&todos, "// \u{1f600} TODO one\nclass A {}\n");
        change(
            &todos,
            json!([
                { "range": { "start": at(0, 11), "end": at(0, 14) }, "text": "two" },
                { "range": { "start": at(9, 0), "end": at(9, 0) }, "text": "// FIXME last\n" },
            ]),
        );
        ask(&todos, 1);
        change(&todos, json!([{ "text": "class B {}\n" }]));
        ask(&todos, 2);
        change(
            &todos,
            json!([{ "range": { "start": at(0, 99), "end": at(0, 99) }, "text": " // XXX" }]),
        );
        ask(&todos, 3);

        assert_eq!(added(&todos, 1), ["TODO two", "FIXME last"]);
        assert_eq!(added(&todos, 2), [""; 0]);
        assert_eq!(added(&todos, 3), ["XXX"]);
    }

    #[test]
    fn changes_follow_lines_that_end_with_a_carriage_return() {
        let todos = TodoComments::default();
        open(&todos, "// TODO one\r\nclass A {}\r\n// FIXME two\r\n");
        change(
            &todos,
            json!([
                { "range": { "start": at(0, 11), "end": at(0, 11) }, "text": " more" },
                { "range": { "start": at(0, 16), "end": at(1, 0) }, "text": " " },
                { "range": { "start": at(1, 3), "end": at(1, 8) }, "text": "XXX" },
            ]),
        );
        ask(&todos, 1);
        let answer = answer(&todos, json!(1), full(json!([])));
        assert_eq!(messages(&answer), ["TODO one more class A {}", "XXX two"]);
        let second = &answer["result"]["items"][1]["range"];
        assert_eq!(second, &json!({ "start": at(1, 3), "end": at(1, 10) }));
    }

    #[test]
    fn each_answer_gets_the_tags_of_its_own_request() {
        let todos = TodoComments::default();
        let (first, second) = ("file:///p/A.java", "file:///p/B.java");
        open_at(&todos, first, "java", "// TODO first\n");
        open_at(&todos, second, "java", "// FIXME second\n");
        ask_at(&todos, first, json!(1));
        ask_at(&todos, second, json!("b-2"));
        close(&todos, second);

        let answer_b = answer(&todos, json!("b-2"), full(json!([])));
        assert_eq!(messages(&answer_b), ["FIXME second"]);
        let answer_a = answer(&todos, json!(1), full(json!([])));
        assert_eq!(messages(&answer_a), ["TODO first"]);
        assert_eq!(awaited(&todos), 0);
    }

    #[test]
    fn other_answers_pass_as_they_are() {
        let todos = TodoComments::default();
        open(&todos, "// TODO one\n");
        let other = frame(&json!({ "jsonrpc": "2.0", "id": 7, "result": full(json!([])) }));
        assert_eq!(todos.for_editor(other.clone()), other);

        ask(&todos, 1);
        assert_eq!(todos.for_editor(other.clone()), other);
        let request =
            frame(&json!({ "jsonrpc": "2.0", "id": 1, "method": "workspace/configuration" }));
        assert_eq!(todos.for_editor(request.clone()), request);
        let unchanged = json!({ "kind": "unchanged", "resultId": "a" });
        assert_eq!(
            answer(&todos, json!(1), unchanged.clone())["result"],
            unchanged
        );

        ask(&todos, 2);
        let error = frame(
            &json!({ "jsonrpc": "2.0", "id": 2, "error": { "code": -32800, "message": "cancelled" } }),
        );
        assert_eq!(todos.for_editor(error.clone()), error);
        assert_eq!(awaited(&todos), 0);
    }

    #[test]
    fn only_open_java_files_are_followed() {
        let todos = TodoComments::default();
        ask(&todos, 1);
        open_at(&todos, URI, "kotlin", "// TODO one\n");
        ask(&todos, 2);
        assert_eq!(awaited(&todos), 0);

        open(&todos, "// TODO one\n");
        close(&todos, URI);
        ask(&todos, 3);
        assert_eq!(awaited(&todos), 0);
    }

    #[test]
    fn a_request_without_an_answer_is_forgotten_after_a_while() {
        let todos = TodoComments::default();
        open(&todos, "// TODO one\n");
        ask(&todos, 1);
        let later = Instant::now() + MAX_WAIT;
        let mut state = todos.state.lock().unwrap();
        state.expect_answer(URI, Some(&json!(2)), later);
        assert_eq!(state.answers.keys().collect::<Vec<_>>(), [&json!(2)]);
        assert_eq!(state.take(&json!(7), later + MAX_WAIT), None);
        assert!(state.answers.is_empty());
    }
}
