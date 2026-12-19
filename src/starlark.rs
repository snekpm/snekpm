//! Reads the plain subset of Starlark that most build files use.
//!
//! It never runs code. Whatever it doesn't understand becomes `Expr::Opaque` or `Statement::Opaque`,
//! so that the audit can report it, rather than being skipped.

use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Text(String),
    Bool(bool),
    None,
    Name(String),
    Number,
    /// A `glob` of literal patterns, which only lists files.
    Glob,
    List(Vec<Expr>),
    Dict(Vec<(Expr, Expr)>),
    Sum(Box<Expr>, Box<Expr>),
    Opaque,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Argument {
    pub line: usize,
    /// `None` if it is positional, `*args` or `**kwargs`.
    pub name: Option<String>,
    pub value: Expr,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    Assign { line: usize, name: String, value: Expr },
    Call { line: usize, function: String, arguments: Vec<Argument> },
    Docstring,
    Opaque { line: usize },
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Name(String),
    /// `None` if it has an escape that we don't decode.
    Text(Option<String>),
    Symbol(char),
    /// Whether it is a plain decimal integer.
    Number(bool),
    /// The end of a logical line. The next one starts with this much space.
    Newline,
}

struct Lexed {
    token: Token,
    line: usize,
    column: usize,
}

/// Past these, a file is refused, since reading it recurses.
const MAX_DEPTH: usize = 50;
const MAX_TERMS: usize = 500;

#[cfg(test)]
impl Expr {
    /// Whether any part of it wasn't read.
    pub fn is_opaque(&self) -> bool {
        match self {
            Self::Opaque => true,
            Self::List(items) => items.iter().any(Self::is_opaque),
            Self::Dict(items) => items.iter().any(|(key, value)| key.is_opaque() || value.is_opaque()),
            Self::Sum(left, right) => left.is_opaque() || right.is_opaque(),
            Self::Text(_) | Self::Bool(_) | Self::None | Self::Name(_) | Self::Number | Self::Glob => false,
        }
    }
}

pub fn parse(text: &str) -> Result<Vec<Statement>> {
    let tokens = lex(text)?;
    let mut parser = Parser { tokens, at: 0, depth: 0, too_deep: false };
    let mut statements = Vec::new();
    while parser.at < parser.tokens.len() {
        if parser.eat(&Token::Newline) {
            continue;
        }
        statements.push(parser.statement());
        if parser.too_deep {
            bail!("an expression is nested too deeply or is too long");
        }
    }
    Ok(statements)
}

fn lex(text: &str) -> Result<Vec<Lexed>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let chars: Vec<char> = text.chars().collect();
    let (mut at, mut line, mut start, mut depth) = (0, 1, 0, 0usize);
    let mut tokens = Vec::new();
    while at < chars.len() {
        let (c, first, column) = (chars[at], line, at - start);
        let token = match c {
            '\n' => {
                at += 1;
                line += 1;
                start = at;
                if depth > 0 {
                    continue;
                }
                Token::Newline
            }
            ' ' | '\t' | '\r' => {
                at += 1;
                continue;
            }
            '#' => {
                while at < chars.len() && chars[at] != '\n' {
                    at += 1;
                }
                continue;
            }
            '\\' if chars.get(at + 1) == Some(&'\n') => {
                at += 2;
                line += 1;
                start = at;
                continue;
            }
            '"' | '\'' => Token::Text(string(&chars, &mut at, &mut line, &mut start, false)?),
            _ if c.is_alphabetic() || c == '_' => {
                let begin = at;
                while at < chars.len() && (chars[at].is_alphanumeric() || chars[at] == '_') {
                    at += 1;
                }
                let name: String = chars[begin..at].iter().collect();
                if matches!(chars.get(at), Some('"' | '\'')) {
                    // Raw strings are read. The audit doesn't need byte strings.
                    let value = string(&chars, &mut at, &mut line, &mut start, true)?;
                    Token::Text(if name == "r" { value } else { None })
                } else {
                    Token::Name(name)
                }
            }
            _ if c.is_ascii_digit() => {
                let begin = at;
                while at < chars.len() && (chars[at].is_alphanumeric() || "._".contains(chars[at])) {
                    at += 1;
                }
                Token::Number(chars[begin..at].iter().all(char::is_ascii_digit))
            }
            _ => {
                at += 1;
                match c {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' if depth == 0 => bail!("line {line}: unmatched `{c}`"),
                    ')' | ']' | '}' => depth -= 1,
                    _ => {}
                }
                Token::Symbol(c)
            }
        };
        tokens.push(Lexed { token, line: first, column });
    }
    if depth > 0 {
        bail!("a bracket is never closed");
    }
    Ok(tokens)
}

fn string(chars: &[char], at: &mut usize, line: &mut usize, start: &mut usize, raw: bool) -> Result<Option<String>> {
    let (quote, first) = (chars[*at], *line);
    let long = chars.get(*at + 1) == Some(&quote) && chars.get(*at + 2) == Some(&quote);
    *at += if long { 3 } else { 1 };
    let mut value = Some(String::new());
    loop {
        let Some(&c) = chars.get(*at) else { bail!("line {first}: a string never ends") };
        if c == quote && (!long || chars.get(*at + 1) == Some(&quote) && chars.get(*at + 2) == Some(&quote)) {
            *at += if long { 3 } else { 1 };
            return Ok(value);
        }
        *at += 1;
        if c == '\n' {
            if !long {
                bail!("line {first}: a string never ends");
            }
            *line += 1;
            *start = *at;
        }
        if c == '\\' {
            let Some(&next) = chars.get(*at) else { bail!("line {first}: a string never ends") };
            *at += 1;
            if next == '\n' {
                *line += 1;
                *start = *at;
            }
            match next {
                '\\' | '"' | '\'' if !raw => value.iter_mut().for_each(|it| it.push(next)),
                _ => value = None,
            }
        } else if let Some(value) = &mut value {
            value.push(c);
        }
    }
}

struct Parser {
    tokens: Vec<Lexed>,
    at: usize,
    depth: usize,
    too_deep: bool,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at).map(|it| &it.token)
    }

    fn next_is(&self, symbol: char) -> bool {
        self.peek() == Some(&Token::Symbol(symbol))
    }

    fn eat(&mut self, token: &Token) -> bool {
        let found = self.peek() == Some(token);
        self.at += usize::from(found);
        found
    }

    fn line(&self) -> usize {
        self.tokens.get(self.at).or(self.tokens.last()).map_or(1, |it| it.line)
    }

    fn statement(&mut self) -> Statement {
        let (begin, line) = (self.at, self.line());
        if let Some(statement) = self.simple_statement(line)
            && matches!(self.peek(), None | Some(Token::Newline))
            && self.tokens[begin].column == 0
        {
            return statement;
        }
        // Skip the statement, along with any indented block that it has.
        self.at = begin;
        loop {
            while !matches!(self.peek(), None | Some(Token::Newline)) {
                self.at += 1;
            }
            while self.eat(&Token::Newline) {}
            if self.tokens.get(self.at).is_none_or(|it| it.column == 0) {
                return Statement::Opaque { line };
            }
        }
    }

    fn simple_statement(&mut self, line: usize) -> Option<Statement> {
        if let Some(Token::Text(_)) = self.peek() {
            self.at += 1;
            return Some(Statement::Docstring);
        }
        let Some(Token::Name(name)) = self.peek().cloned() else { return None };
        self.at += 1;
        if self.eat(&Token::Symbol('(')) {
            return Some(Statement::Call { line, function: name, arguments: self.arguments() });
        }
        if self.eat(&Token::Symbol('=')) && !self.next_is('=') {
            return Some(Statement::Assign { line, name, value: self.expression() });
        }
        None
    }

    /// The arguments after a `(`, and the `)`. The lexer has checked that brackets match up in number.
    fn arguments(&mut self) -> Vec<Argument> {
        let mut arguments = Vec::new();
        while self.peek().is_some() && !self.eat(&Token::Symbol(')')) {
            let line = self.line();
            let name = match (self.peek(), self.tokens.get(self.at + 1), self.tokens.get(self.at + 2)) {
                (Some(Token::Name(name)), Some(equals), after)
                    if equals.token == Token::Symbol('=') && after.is_none_or(|it| it.token != Token::Symbol('=')) =>
                {
                    Some(name.clone())
                }
                _ => None,
            };
            self.at += if name.is_some() { 2 } else { 0 };
            let value = self.expression();
            arguments.push(Argument { line, name, value });
            if !self.eat(&Token::Symbol(',')) && !self.next_is(')') {
                // A bracket of another kind. Without this step, the loop would never end.
                self.at += 1;
                arguments.push(Argument { line, name: None, value: Expr::Opaque });
            }
        }
        arguments
    }

    /// Always stops at a `,`, a closing bracket or the end of the line.
    fn expression(&mut self) -> Expr {
        if self.depth == MAX_DEPTH {
            self.too_deep = true;
            return self.skip();
        }
        self.depth += 1;
        let value = self.sum();
        self.depth -= 1;
        value
    }

    fn sum(&mut self) -> Expr {
        let mut value = self.operand();
        let mut terms = 1;
        while self.eat(&Token::Symbol('+')) {
            terms += 1;
            if terms > MAX_TERMS {
                self.too_deep = true;
                return self.skip();
            }
            value = Expr::Sum(Box::new(value), Box::new(self.operand()));
        }
        if self.at_end() { value } else { self.skip() }
    }

    fn at_end(&self) -> bool {
        matches!(self.peek(), None | Some(Token::Newline | Token::Symbol(',' | ')' | ']' | '}')))
    }

    fn skip(&mut self) -> Expr {
        let mut depth = 0;
        while depth > 0 || !self.at_end() {
            match self.peek() {
                None => break,
                Some(Token::Symbol('(' | '[' | '{')) => depth += 1,
                Some(Token::Symbol(')' | ']' | '}')) => depth -= 1,
                _ => {}
            }
            self.at += 1;
        }
        Expr::Opaque
    }

    fn operand(&mut self) -> Expr {
        let value = match self.peek() {
            Some(Token::Text(Some(text))) => Expr::Text(text.clone()),
            Some(Token::Name(name))
                if name == "glob" && self.tokens.get(self.at + 1).is_some_and(|it| it.token == Token::Symbol('(')) =>
            {
                self.at += 2;
                let literal = |it: &Argument| match &it.value {
                    Expr::List(items) => items.iter().all(|it| matches!(it, Expr::Text(_))),
                    Expr::Bool(_) => true,
                    _ => false,
                };
                return if self.arguments().iter().all(literal) { Expr::Glob } else { Expr::Opaque };
            }
            Some(Token::Name(name)) => match name.as_str() {
                "True" => Expr::Bool(true),
                "False" => Expr::Bool(false),
                "None" => Expr::None,
                _ => Expr::Name(name.clone()),
            },
            Some(Token::Number(true)) => Expr::Number,
            Some(Token::Symbol('{')) => return self.dict(),
            Some(Token::Symbol('[')) => {
                self.at += 1;
                let mut items = Vec::new();
                while self.peek().is_some() && !self.eat(&Token::Symbol(']')) {
                    items.push(self.expression());
                    if !self.eat(&Token::Symbol(',')) && !self.next_is(']') {
                        // Brackets of different kinds that don't match.
                        self.at += 1;
                        items.push(Expr::Opaque);
                    }
                }
                return Expr::List(items);
            }
            _ => return self.skip(),
        };
        self.at += 1;
        value
    }

    fn dict(&mut self) -> Expr {
        let begin = self.at;
        self.at += 1;
        let mut items = Vec::new();
        while !self.eat(&Token::Symbol('}')) {
            // A key is one string or name, since `expression` doesn't stop at a colon.
            let key = match self.peek() {
                Some(Token::Text(Some(text))) => Expr::Text(text.clone()),
                Some(Token::Name(name)) => Expr::Name(name.clone()),
                _ => Expr::Opaque,
            };
            self.at += 1;
            if key == Expr::Opaque || !self.eat(&Token::Symbol(':')) {
                self.at = begin;
                return self.skip();
            }
            items.push((key, self.expression()));
            if !self.eat(&Token::Symbol(',')) && !self.next_is('}') {
                self.at = begin;
                return self.skip();
            }
        }
        Expr::Dict(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> Expr {
        match parse(&format!("x = {text}\n")).unwrap().remove(0) {
            Statement::Assign { value, .. } => value,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn reads_literals() {
        let text = |it: &str| Expr::Text(it.into());
        assert_eq!(value("['a', \"b\", r'c',]"), Expr::List(vec![text("a"), text("b"), text("c")]));
        assert_eq!(value("'''a\nb'''"), text("a\nb"));
        assert_eq!(
            value("A + ['b']"),
            Expr::Sum(Box::new(Expr::Name("A".into())), Box::new(Expr::List(vec![text("b")])))
        );
        assert_eq!(value("False"), Expr::Bool(false));
    }

    #[test]
    fn marks_what_it_cannot_read() {
        for text in [
            "select({'a': ['b']})",
            "x if y else z",
            "(1, 2)",
            "'\\x41'",
            "b'a'",
            "0x3",
            "-1",
            "{f(): 1}",
            "a.b",
            "a[0]",
            "'%s' % a",
        ] {
            assert_eq!(value(text), Expr::Opaque, "{text}");
        }
        assert_eq!(value("[a + '.b' for a in ('x', 'y')]"), Expr::List(vec![Expr::Opaque]));
    }

    #[test]
    fn marks_other_statements() {
        let text = "def f():\n    g(a = 1)\n\n    h()\nfor x in y:\n  z()\na.append('b')\na += ['c']\nok(name = 'd')\n";
        let found = parse(text).unwrap();
        assert_eq!(found.len(), 5, "{found:?}");
        assert!(found[..4].iter().all(|it| matches!(it, Statement::Opaque { .. })));
        assert!(matches!(&found[4], Statement::Call { line: 9, function, .. } if function == "ok"));
    }

    #[test]
    fn keeps_going_after_an_argument_it_cannot_read() {
        let found = parse("f(a = select({'x': 1}), b = 'c', **d)\n").unwrap();
        let Statement::Call { arguments, .. } = &found[0] else { panic!() };
        let names: Vec<_> = arguments.iter().map(|it| it.name.as_deref()).collect();
        assert_eq!(names, [Some("a"), Some("b"), None]);
        assert_eq!(arguments[1].value, Expr::Text("c".into()));
    }

    #[test]
    fn reads_dicts_and_numbers() {
        let dict = Expr::Dict(vec![(Expr::Text("a".into()), Expr::List(vec![Expr::Number]))]);
        assert_eq!(value("{'a': [12],}"), dict);
        assert!(value("{'a': f()}").is_opaque());
        assert!(value("{a: 1 for a in b}").is_opaque());
    }

    #[test]
    fn refuses_deep_or_long_expressions() {
        for text in [
            "[".repeat(200_000) + &"]".repeat(200_000),
            "a+".repeat(300_000) + "a",
            "{a:".repeat(99_999) + &"}".repeat(99_999),
        ] {
            assert!(parse(&format!("x = {text}\n")).is_err());
        }
    }

    #[test]
    fn never_hangs_or_panics() {
        for text in [
            "f(",
            "x = [",
            "x = [a)",
            "x = (a]\n",
            "f(a]\n",
            "'",
            "'''",
            "\\",
            "x = [(]a)\n",
            ")",
            "f(a b)",
            "  x()\n",
            "x = ",
            "x = {",
            "x = {a:1]\n",
            "x = {a}\n",
            "f(=)",
            "'\\",
        ] {
            let _ = parse(text);
        }
    }
}
