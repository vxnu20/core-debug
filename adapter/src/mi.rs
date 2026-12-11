//! Minimal GDB/MI output parser.
//!
//! Tuples become JSON objects, lists become JSON arrays (keys of `[name=value, ...]`
//! lists are dropped), and constants become JSON strings.

use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq)]
pub enum Record {
    /// `token^class,results` (done, running, connected, error, exit)
    Result { token: Option<u64>, class: String, results: Value },
    /// `*class,results` (running, stopped)
    Exec { class: String, results: Value },
    /// `=class,results` and `+class,results`
    Notify { class: String, results: Value },
    /// `~"..."` console output
    Console(String),
    /// `@"..."` target output
    Target(String),
    /// `&"..."` log output
    Log(String),
    /// `(gdb)` prompt or anything unparseable
    Other(String),
}

pub fn parse_line(line: &str) -> Record {
    let line = line.trim_end_matches(['\r', '\n']);
    let mut p = Parser { s: line.as_bytes(), i: 0 };

    if line.starts_with("(gdb)") {
        return Record::Other(line.to_string());
    }

    let token = p.token();
    let Some(kind) = p.peek() else {
        return Record::Other(line.to_string());
    };
    match kind {
        b'~' | b'@' | b'&' => {
            p.i += 1;
            let text = p.cstring().unwrap_or_default();
            match kind {
                b'~' => Record::Console(text),
                b'@' => Record::Target(text),
                _ => Record::Log(text),
            }
        }
        b'^' | b'*' | b'=' | b'+' => {
            p.i += 1;
            let class = p.ident();
            let mut results = Map::new();
            while p.peek() == Some(b',') {
                p.i += 1;
                let (k, v) = p.result();
                results.insert(k, v);
            }
            let results = Value::Object(results);
            match kind {
                b'^' => Record::Result { token, class, results },
                b'*' => Record::Exec { class, results },
                _ => Record::Notify { class, results },
            }
        }
        _ => Record::Other(line.to_string()),
    }
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn token(&mut self) -> Option<u64> {
        let start = self.i;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.i += 1;
        }
        std::str::from_utf8(&self.s[start..self.i]).ok()?.parse().ok()
    }

    fn ident(&mut self) -> String {
        let start = self.i;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            self.i += 1;
        }
        String::from_utf8_lossy(&self.s[start..self.i]).into_owned()
    }

    /// `name=value`, tolerating a bare value (older GDBs emit these in lists).
    fn result(&mut self) -> (String, Value) {
        if matches!(self.peek(), Some(b'"' | b'{' | b'[')) {
            return (String::new(), self.value());
        }
        let key = self.ident();
        if self.peek() == Some(b'=') {
            self.i += 1;
        }
        (key, self.value())
    }

    fn value(&mut self) -> Value {
        match self.peek() {
            Some(b'"') => Value::String(self.cstring().unwrap_or_default()),
            Some(b'{') => {
                self.i += 1;
                let mut map = Map::new();
                while let Some(c) = self.peek() {
                    if c == b'}' {
                        self.i += 1;
                        break;
                    }
                    if c == b',' {
                        self.i += 1;
                        continue;
                    }
                    let (k, v) = self.result();
                    map.insert(k, v);
                }
                Value::Object(map)
            }
            Some(b'[') => {
                self.i += 1;
                let mut items = Vec::new();
                while let Some(c) = self.peek() {
                    if c == b']' {
                        self.i += 1;
                        break;
                    }
                    if c == b',' {
                        self.i += 1;
                        continue;
                    }
                    let (_, v) = self.result();
                    items.push(v);
                }
                Value::Array(items)
            }
            _ => {
                // Unexpected; skip a byte so we always make progress.
                self.i += 1;
                Value::Null
            }
        }
    }

    /// C string with GDB's escapes, including octal escapes for raw bytes.
    fn cstring(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.i += 1;
        let mut out = Vec::new();
        while let Some(c) = self.peek() {
            self.i += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let Some(e) = self.peek() else { break };
                    self.i += 1;
                    match e {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' => out.push(b'\r'),
                        b'e' => out.push(0x1b),
                        b'0'..=b'7' => {
                            let mut v = (e - b'0') as u32;
                            for _ in 0..2 {
                                match self.peek() {
                                    Some(d @ b'0'..=b'7') => {
                                        v = v * 8 + (d - b'0') as u32;
                                        self.i += 1;
                                    }
                                    _ => break,
                                }
                            }
                            out.push(v as u8);
                        }
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
        Some(String::from_utf8_lossy(&out).into_owned())
    }
}

/// Quote a string as an MI c-string argument.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Fetch a string field from an MI result object.
pub fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_stopped() {
        let r = parse_line(
            r#"*stopped,reason="breakpoint-hit",disp="keep",bkptno="1",frame={addr="0x08000120",func="main",args=[],file="src/main.c",fullname="/p/src/main.c",line="12"},thread-id="1",stopped-threads="all""#,
        );
        let Record::Exec { class, results } = r else { panic!() };
        assert_eq!(class, "stopped");
        assert_eq!(results["reason"], "breakpoint-hit");
        assert_eq!(results["frame"]["line"], "12");
        assert_eq!(results["frame"]["args"], json!([]));
    }

    #[test]
    fn parses_result_with_token_and_list_of_results() {
        let r = parse_line(
            r#"12^done,stack=[frame={level="0",func="a"},frame={level="1",func="b"}]"#,
        );
        let Record::Result { token, class, results } = r else { panic!() };
        assert_eq!(token, Some(12));
        assert_eq!(class, "done");
        assert_eq!(results["stack"][1]["func"], "b");
    }

    #[test]
    fn parses_streams_and_escapes() {
        assert_eq!(
            parse_line(r#"~"hello \"world\"\n""#),
            Record::Console("hello \"world\"\n".into())
        );
        assert_eq!(parse_line(r#"@"\303\251""#), Record::Target("é".into()));
    }

    #[test]
    fn parses_error() {
        let r = parse_line(r#"3^error,msg="No symbol \"foo\" in current context.""#);
        let Record::Result { class, results, .. } = r else { panic!() };
        assert_eq!(class, "error");
        assert_eq!(results["msg"], "No symbol \"foo\" in current context.");
    }

    #[test]
    fn quotes() {
        assert_eq!(quote(r#"a "b" \c"#), r#""a \"b\" \\c""#);
    }
}
