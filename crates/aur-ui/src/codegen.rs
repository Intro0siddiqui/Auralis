//! Minimal standalone `.aui` → Rust AOT compiler (zero proc-macros, `std`-only).

#![allow(clippy::byte_char_slices)]
use std::fmt::Write as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileError {
    pub code: &'static str,
    pub message: String,
    pub line: usize,
    pub col: usize,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "error[{}]: {} (line {}, col {})",
            self.code, self.message, self.line, self.col
        )
    }
}

impl std::error::Error for CompileError {}

#[derive(Debug)]
pub struct AuiFile {
    pub views: Vec<ViewDecl>,
}

#[derive(Debug)]
pub struct ViewDecl {
    pub name: String,
    pub params: Vec<(String, String)>,
    pub body: Vec<Stmt>,
    pub span: Span,
}

#[derive(Debug)]
pub enum Stmt {
    Node(Node),
    If {
        cond: String,
        then_body: Vec<Stmt>,
        else_body: Option<Vec<Stmt>>,
        span: Span,
    },
    For {
        item: String,
        iter: String,
        body: Vec<Stmt>,
        span: Span,
    },
    Let {
        name: String,
        expr: String,
        span: Span,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Row,
    Col,
    Stack,
    Box,
    Text,
    Image,
    Button,
    Slider,
    Scroll,
    Input,
}

impl NodeKind {
    fn from_ident(s: &str) -> Option<Self> {
        match s {
            "row" => Some(Self::Row),
            "col" => Some(Self::Col),
            "stack" => Some(Self::Stack),
            "box" => Some(Self::Box),
            "text" => Some(Self::Text),
            "image" => Some(Self::Image),
            "button" => Some(Self::Button),
            "slider" => Some(Self::Slider),
            "scroll" => Some(Self::Scroll),
            "input" => Some(Self::Input),
            _ => None,
        }
    }

    fn runtime_variant(self) -> &'static str {
        match self {
            Self::Row => "Kind::Row",
            Self::Col => "Kind::Col",
            Self::Stack => "Kind::Stack",
            Self::Box => "Kind::Box",
            Self::Text => "Kind::Text",
            Self::Image => "Kind::Image",
            Self::Button => "Kind::Button",
            Self::Slider => "Kind::Slider",
            Self::Scroll => "Kind::Scroll",
            Self::Input => "Kind::Input",
        }
    }
}

#[derive(Debug)]
pub struct Node {
    pub kind: NodeKind,
    pub props: Vec<Prop>,
    pub text_arg: Option<PropVal>,
    pub children: Vec<Stmt>,
    pub span: Span,
}

#[derive(Debug)]
pub struct Prop {
    pub name: String,
    pub val: PropVal,
    pub span: Span,
}

#[derive(Debug)]
pub enum PropVal {
    Float(f32),
    Bool(bool),
    Str(String),
    Color(u32),
    Pad([f32; 4]),
    Border { width: f32, color: u32 },
    Event { name: String, arg: Option<String> },
    Expr(String),
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line_starts: Vec<usize>,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        let mut line_starts = vec![0];
        for (i, b) in src.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line_starts,
        }
    }

    fn line_col(&self, offset: usize) -> (usize, usize) {
        let idx = self
            .line_starts
            .partition_point(|&s| s <= offset)
            .saturating_sub(1);
        (idx + 1, offset - self.line_starts[idx] + 1)
    }

    fn err(&self, code: &'static str, msg: impl Into<String>, offset: usize) -> CompileError {
        let (line, col) = self.line_col(offset);
        CompileError {
            code,
            message: msg.into(),
            line,
            col,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else if b == b'/' && self.bytes.get(self.pos + 1) == Some(&b'/') {
                self.pos += 2;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), CompileError> {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(self.err(
                "AUI001",
                format!("expected '{}'", expected as char),
                self.pos,
            ))
        }
    }

    fn parse_ident(&mut self) -> Result<String, CompileError> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(self.err("AUI001", "expected identifier", start));
        }
        Ok(self.src[start..self.pos].to_string())
    }

    fn parse_string(&mut self) -> Result<String, CompileError> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' && self.pos < self.bytes.len() {
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    other => out.push(other as char),
                }
            } else {
                out.push(b as char);
            }
        }
        Err(self.err("AUI002", "unterminated string literal", self.pos))
    }

    /// Reads balanced Rust tokens inside `{ ... }` (consumes outer `{` and `}`).
    fn parse_braced_expr(&mut self) -> Result<String, CompileError> {
        let open_pos = self.pos;
        self.expect_byte(b'{')?;
        let start = self.pos;
        let mut depth = 1usize;
        let mut in_str = false;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if in_str {
                if b == b'\\' {
                    self.pos += 2;
                    continue;
                }
                if b == b'"' {
                    in_str = false;
                }
                self.pos += 1;
                continue;
            }
            match b {
                b'"' => in_str = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        let expr = self.src[start..self.pos].trim().to_string();
                        self.pos += 1;
                        return Ok(expr);
                    }
                }
                _ => {}
            }
            self.pos += 1;
        }
        Err(self.err("AUI002", "unclosed '{' expression", open_pos))
    }

    /// Reads balanced tokens up to one of `stops` at nesting depth 0.
    fn parse_until(&mut self, stops: &[u8]) -> Result<String, CompileError> {
        self.skip_ws();
        let start = self.pos;
        let mut paren = 0usize;
        let mut brace = 0usize;
        let mut bracket = 0usize;
        let mut angle = 0usize;
        let mut in_str = false;

        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if in_str {
                if b == b'\\' {
                    self.pos += 2;
                    continue;
                }
                if b == b'"' {
                    in_str = false;
                }
                self.pos += 1;
                continue;
            }
            if paren == 0 && brace == 0 && bracket == 0 && angle == 0 && stops.contains(&b) {
                return Ok(self.src[start..self.pos].trim().to_string());
            }
            match b {
                b'"' => in_str = true,
                b'(' => paren += 1,
                b')' => paren = paren.saturating_sub(1),
                b'{' => brace += 1,
                b'}' => brace = brace.saturating_sub(1),
                b'[' => bracket += 1,
                b']' => bracket = bracket.saturating_sub(1),
                b'<' => angle += 1,
                b'>' => angle = angle.saturating_sub(1),
                _ => {}
            }
            self.pos += 1;
        }
        Err(self.err("AUI002", "unexpected EOF while reading expression", start))
    }

    fn parse_number_px(&mut self) -> Result<f32, CompileError> {
        self.skip_ws();
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.pos < self.bytes.len()
            && (self.bytes[self.pos].is_ascii_digit() || self.bytes[self.pos] == b'.')
        {
            self.pos += 1;
        }
        let num_str = &self.src[start..self.pos];
        let val: f32 = num_str
            .parse()
            .map_err(|_| self.err("AUI011", format!("invalid number '{num_str}'"), start))?;
        if self.src[self.pos..].starts_with("px") {
            self.pos += 2;
        }
        Ok(val)
    }

    fn parse_hex_color(&mut self) -> Result<u32, CompileError> {
        let start = self.pos;
        self.expect_byte(b'#')?;
        let hex_start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_hexdigit() {
            self.pos += 1;
        }
        let hex = &self.src[hex_start..self.pos];
        match hex.len() {
            6 => {
                let rgb = u32::from_str_radix(hex, 16)
                    .map_err(|_| self.err("AUI011", "invalid hex color", start))?;
                Ok((rgb << 8) | 0xff)
            }
            8 => u32::from_str_radix(hex, 16)
                .map_err(|_| self.err("AUI011", "invalid hex color", start)),
            _ => Err(self.err("AUI011", "expected #RRGGBB or #RRGGBBAA color", start)),
        }
    }

    fn parse_file(&mut self) -> Result<AuiFile, CompileError> {
        let mut views = Vec::new();
        while self.peek().is_some() {
            let kw_pos = self.pos;
            let kw = self.parse_ident()?;
            if kw != "view" {
                return Err(self.err("AUI001", format!("expected 'view', found '{kw}'"), kw_pos));
            }
            views.push(self.parse_view(kw_pos)?);
        }
        Ok(AuiFile { views })
    }

    fn parse_view(&mut self, start: usize) -> Result<ViewDecl, CompileError> {
        let name = self.parse_ident()?;
        self.expect_byte(b'(')?;
        let mut params = Vec::new();
        while self.peek() != Some(b')') {
            let pname = self.parse_ident()?;
            self.expect_byte(b':')?;
            let pty = self.parse_until(&[b',', b')'])?;
            params.push((pname, pty));
            if self.peek() == Some(b',') {
                self.pos += 1;
            }
        }
        self.expect_byte(b')')?;
        let body = self.parse_block()?;
        Ok(ViewDecl {
            name,
            params,
            body,
            span: Span {
                start,
                end: self.pos,
            },
        })
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>, CompileError> {
        self.expect_byte(b'{')?;
        let mut stmts = Vec::new();
        while self.peek() != Some(b'}') {
            if self.peek().is_none() {
                return Err(self.err("AUI002", "unclosed block '{'", self.pos));
            }
            stmts.push(self.parse_stmt()?);
        }
        self.expect_byte(b'}')?;
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<Stmt, CompileError> {
        self.skip_ws();
        let start = self.pos;
        let kw = self.parse_ident()?;
        match kw.as_str() {
            "let" => {
                let name = self.parse_ident()?;
                self.expect_byte(b'=')?;
                let expr = self.parse_until(&[b';'])?;
                self.expect_byte(b';')?;
                Ok(Stmt::Let {
                    name,
                    expr,
                    span: Span {
                        start,
                        end: self.pos,
                    },
                })
            }
            "if" => {
                let cond = self.parse_until(&[b'{'])?;
                let then_body = self.parse_block()?;
                let else_body = if self.peek_ident("else") {
                    let _ = self.parse_ident()?;
                    if self.peek_ident("if") {
                        Some(vec![self.parse_stmt()?])
                    } else {
                        Some(self.parse_block()?)
                    }
                } else {
                    None
                };
                Ok(Stmt::If {
                    cond,
                    then_body,
                    else_body,
                    span: Span {
                        start,
                        end: self.pos,
                    },
                })
            }
            "for" => {
                let item = self.parse_ident()?;
                let in_pos = self.pos;
                let in_kw = self.parse_ident()?;
                if in_kw != "in" {
                    return Err(self.err("AUI001", "expected 'in' after for binding", in_pos));
                }
                let iter = self.parse_until(&[b'{'])?;
                let body = self.parse_block()?;
                Ok(Stmt::For {
                    item,
                    iter,
                    body,
                    span: Span {
                        start,
                        end: self.pos,
                    },
                })
            }
            other => {
                let kind = NodeKind::from_ident(other).ok_or_else(|| {
                    self.err("AUI001", format!("unknown node kind '{other}'"), start)
                })?;
                Ok(Stmt::Node(self.parse_node(kind, start)?))
            }
        }
    }

    fn peek_ident(&mut self, expected: &str) -> bool {
        self.skip_ws();
        let rest = &self.src[self.pos..];
        if let Some(after) = rest.strip_prefix(expected) {
            after
                .bytes()
                .next()
                .map(|b| !(b.is_ascii_alphanumeric() || b == b'_'))
                .unwrap_or(true)
        } else {
            false
        }
    }

    fn parse_node(&mut self, kind: NodeKind, start: usize) -> Result<Node, CompileError> {
        let mut props = Vec::new();
        if self.peek() == Some(b'(') {
            self.pos += 1;
            while self.peek() != Some(b')') {
                let pstart = self.pos;
                let pname = self.parse_ident()?;
                self.expect_byte(b':')?;
                let pval = self.parse_prop_val(&pname)?;
                props.push(Prop {
                    name: pname,
                    val: pval,
                    span: Span {
                        start: pstart,
                        end: self.pos,
                    },
                });
                if self.peek() == Some(b',') {
                    self.pos += 1;
                }
            }
            self.expect_byte(b')')?;
        }

        let mut text_arg = None;
        let mut children = Vec::new();

        match self.peek() {
            Some(b'{') if kind == NodeKind::Text => {
                let expr = self.parse_braced_expr()?;
                text_arg = Some(PropVal::Expr(expr));
                if self.peek() == Some(b';') {
                    self.pos += 1;
                }
            }
            Some(b'"') if kind == NodeKind::Text => {
                let s = self.parse_string()?;
                text_arg = Some(PropVal::Str(s));
                if self.peek() == Some(b';') {
                    self.pos += 1;
                }
            }
            Some(b'{') => {
                children = self.parse_block()?;
            }
            Some(b';') => {
                self.pos += 1;
            }
            _ => {}
        }

        Ok(Node {
            kind,
            props,
            text_arg,
            children,
            span: Span {
                start,
                end: self.pos,
            },
        })
    }

    fn parse_prop_val(&mut self, pname: &str) -> Result<PropVal, CompileError> {
        self.skip_ws();
        if pname == "on_click"
            || pname == "on_change"
            || pname == "on_scroll"
            || pname == "on_focus"
        {
            let ev_name = self.parse_ident()?;
            let arg = if self.peek() == Some(b'(') {
                self.pos += 1;
                let a = self.parse_until(&[b')'])?;
                self.expect_byte(b')')?;
                if a.is_empty() {
                    None
                } else {
                    Some(a)
                }
            } else {
                None
            };
            return Ok(PropVal::Event { name: ev_name, arg });
        }

        match self.peek() {
            Some(b'{') => Ok(PropVal::Expr(self.parse_braced_expr()?)),
            Some(b'"') => Ok(PropVal::Str(self.parse_string()?)),
            Some(b'#') => Ok(PropVal::Color(self.parse_hex_color()?)),
            Some(b'(') if pname == "pad" => {
                self.pos += 1;
                let mut vals = Vec::new();
                while self.peek() != Some(b')') {
                    vals.push(self.parse_number_px()?);
                    if self.peek() == Some(b',') {
                        self.pos += 1;
                    }
                }
                self.expect_byte(b')')?;
                let pad = match vals.as_slice() {
                    [a] => [*a, *a, *a, *a],
                    [v, h] => [*v, *h, *v, *h],
                    [t, r, b, l] => [*t, *r, *b, *l],
                    _ => return Err(self.err("AUI011", "pad expects 1, 2, or 4 values", self.pos)),
                };
                Ok(PropVal::Pad(pad))
            }
            Some(b) if b.is_ascii_digit() || b == b'-' => {
                let v = self.parse_number_px()?;
                if pname == "border" && self.peek() == Some(b'#') {
                    let color = self.parse_hex_color()?;
                    return Ok(PropVal::Border { width: v, color });
                }
                if pname == "pad" {
                    return Ok(PropVal::Pad([v, v, v, v]));
                }
                Ok(PropVal::Float(v))
            }
            Some(_) => {
                let id_pos = self.pos;
                let ident = self.parse_ident()?;
                match ident.as_str() {
                    "true" => Ok(PropVal::Bool(true)),
                    "false" => Ok(PropVal::Bool(false)),
                    _ => Err(self.err(
                        "AUI011",
                        format!("unexpected value '{ident}' for property '{pname}' (wrap Rust expressions in {{ ... }})"),
                        id_pos,
                    )),
                }
            }
            None => Err(self.err("AUI002", "unexpected EOF in property value", self.pos)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventKind {
    Click,
    Slider,
    Scroll,
    Focus,
}

#[derive(Clone, Debug)]
struct EventDef {
    name: String,
    kind: EventKind,
    has_arg: bool,
    tag: u16,
}

/// Parse `.aui` source into an AST.
pub fn parse(src: &str) -> Result<AuiFile, CompileError> {
    Parser::new(src).parse_file()
}

/// Compile `.aui` source into plain, readable Rust source code.
pub fn compile_to_rust(src: &str, source_label: &str) -> Result<String, CompileError> {
    let parser = Parser::new(src);
    let file = parse(src)?;

    let mut events: Vec<EventDef> = Vec::new();
    for v in &file.views {
        collect_events(&v.body, &mut events);
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "// @generated by aur-ui-codegen from {source_label} — do not edit manually."
    );
    let _ = writeln!(out, "use aur_ui::runtime::{{flags, EventSlot, Kind, NodeIdx, RawHitEvent, UiFrame, UiNode, NO_NODE}};\n");

    if !events.is_empty() {
        let _ = writeln!(out, "#[derive(Clone, Copy, Debug, PartialEq)]");
        let _ = writeln!(out, "pub enum UiEvent {{");
        for ev in &events {
            match (ev.kind, ev.has_arg) {
                (EventKind::Slider, true) => {
                    let _ = writeln!(out, "    {} {{ id: u64, value: f32 }},", ev.name);
                }
                (EventKind::Slider, false) => {
                    let _ = writeln!(out, "    {} {{ value: f32 }},", ev.name);
                }
                (EventKind::Scroll, true) => {
                    let _ = writeln!(out, "    {} {{ id: u64, delta_y: f32 }},", ev.name);
                }
                (EventKind::Scroll, false) => {
                    let _ = writeln!(out, "    {} {{ delta_y: f32 }},", ev.name);
                }
                (EventKind::Click | EventKind::Focus, true) => {
                    let _ = writeln!(out, "    {} {{ id: u64 }},", ev.name);
                }
                (EventKind::Click | EventKind::Focus, false) => {
                    let _ = writeln!(out, "    {},", ev.name);
                }
            }
        }
        let _ = writeln!(out, "}}\n");

        let _ = writeln!(
            out,
            "pub fn dispatch_ui_event(raw: RawHitEvent) -> UiEvent {{"
        );
        let _ = writeln!(out, "    match raw {{");
        for ev in &events {
            match (ev.kind, ev.has_arg) {
                (EventKind::Slider, true) => {
                    let _ = writeln!(
                        out,
                        "        RawHitEvent::Slider {{ slot, value }} if slot.tag == {} => UiEvent::{} {{ id: slot.arg_u64, value }},",
                        ev.tag, ev.name
                    );
                }
                (EventKind::Slider, false) => {
                    let _ = writeln!(
                        out,
                        "        RawHitEvent::Slider {{ slot, value }} if slot.tag == {} => UiEvent::{} {{ value }},",
                        ev.tag, ev.name
                    );
                }
                (EventKind::Scroll, true) => {
                    let _ = writeln!(
                        out,
                        "        RawHitEvent::Scroll {{ slot, delta_y }} if slot.tag == {} => UiEvent::{} {{ id: slot.arg_u64, delta_y }},",
                        ev.tag, ev.name
                    );
                }
                (EventKind::Scroll, false) => {
                    let _ = writeln!(
                        out,
                        "        RawHitEvent::Scroll {{ slot, delta_y }} if slot.tag == {} => UiEvent::{} {{ delta_y }},",
                        ev.tag, ev.name
                    );
                }
                (EventKind::Focus, true) => {
                    let _ = writeln!(
                        out,
                        "        RawHitEvent::Focus(slot) if slot.tag == {} => UiEvent::{} {{ id: slot.arg_u64 }},",
                        ev.tag, ev.name
                    );
                }
                (EventKind::Focus, false) => {
                    let _ = writeln!(
                        out,
                        "        RawHitEvent::Focus(slot) if slot.tag == {} => UiEvent::{},",
                        ev.tag, ev.name
                    );
                }
                (EventKind::Click, true) => {
                    let _ = writeln!(
                        out,
                        "        RawHitEvent::Click(slot) if slot.tag == {} => UiEvent::{} {{ id: slot.arg_u64 }},",
                        ev.tag, ev.name
                    );
                }
                (EventKind::Click, false) => {
                    let _ = writeln!(
                        out,
                        "        RawHitEvent::Click(slot) if slot.tag == {} => UiEvent::{},",
                        ev.tag, ev.name
                    );
                }
            }
        }
        let _ = writeln!(out, "        _ => unreachable!(\"invalid UiEvent tag\"),");
        let _ = writeln!(out, "    }}");
        let _ = writeln!(out, "}}\n");
    }

    let mut counter = 0usize;
    for v in &file.views {
        let mut sig = format!("pub fn build_{}(f: &mut UiFrame, parent: NodeIdx", v.name);
        for (pname, pty) in &v.params {
            let _ = write!(sig, ", {pname}: {pty}");
        }
        sig.push_str(") -> NodeIdx {");
        let _ = writeln!(out, "{sig}");
        let _ = writeln!(out, "    let mut _last_root: NodeIdx = NO_NODE;");
        let _ = writeln!(
            out,
            "    let _parent_key: u64 = if parent == NO_NODE {{ 1 }} else {{ f.nodes[parent as usize].id }};"
        );
        for stmt in &v.body {
            emit_stmt(
                stmt,
                "parent",
                "_parent_key",
                true,
                &events,
                &parser,
                source_label,
                &mut counter,
                1,
                &mut out,
            )?;
        }
        let _ = writeln!(out, "    _last_root");
        let _ = writeln!(out, "}}\n");
    }

    Ok(out)
}

fn collect_events(stmts: &[Stmt], out: &mut Vec<EventDef>) {
    for s in stmts {
        match s {
            Stmt::Node(n) => {
                for p in &n.props {
                    if let PropVal::Event { name, arg } = &p.val {
                        if !out.iter().any(|e| e.name == *name) {
                            let tag = out.len() as u16;
                            let kind = match p.name.as_str() {
                                "on_change" => EventKind::Slider,
                                "on_scroll" => EventKind::Scroll,
                                "on_focus" => EventKind::Focus,
                                _ => EventKind::Click,
                            };
                            out.push(EventDef {
                                name: name.clone(),
                                kind,
                                has_arg: arg.is_some(),
                                tag,
                            });
                        }
                    }
                }
                collect_events(&n.children, out);
            }
            Stmt::If {
                then_body,
                else_body,
                ..
            } => {
                collect_events(then_body, out);
                if let Some(eb) = else_body {
                    collect_events(eb, out);
                }
            }
            Stmt::For { body, .. } => collect_events(body, out),
            Stmt::Let { .. } => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_stmt(
    stmt: &Stmt,
    parent_var: &str,
    parent_key_var: &str,
    is_top: bool,
    events: &[EventDef],
    parser: &Parser<'_>,
    source_label: &str,
    counter: &mut usize,
    indent: usize,
    out: &mut String,
) -> Result<(), CompileError> {
    let pad = "    ".repeat(indent);
    match stmt {
        Stmt::Let { name, expr, .. } => {
            let _ = writeln!(out, "{pad}let {name} = {expr};");
        }
        Stmt::If {
            cond,
            then_body,
            else_body,
            ..
        } => {
            let _ = writeln!(out, "{pad}if {cond} {{");
            for s in then_body {
                emit_stmt(
                    s,
                    parent_var,
                    parent_key_var,
                    is_top,
                    events,
                    parser,
                    source_label,
                    counter,
                    indent + 1,
                    out,
                )?;
            }
            if let Some(eb) = else_body {
                let _ = writeln!(out, "{pad}}} else {{");
                for s in eb {
                    emit_stmt(
                        s,
                        parent_var,
                        parent_key_var,
                        is_top,
                        events,
                        parser,
                        source_label,
                        counter,
                        indent + 1,
                        out,
                    )?;
                }
            }
            let _ = writeln!(out, "{pad}}}");
        }
        Stmt::For {
            item, iter, body, ..
        } => {
            let _ = writeln!(out, "{pad}for {item} in {iter} {{");
            for s in body {
                emit_stmt(
                    s,
                    parent_var,
                    parent_key_var,
                    is_top,
                    events,
                    parser,
                    source_label,
                    counter,
                    indent + 1,
                    out,
                )?;
            }
            let _ = writeln!(out, "{pad}}}");
        }
        Stmt::Node(node) => {
            let idx = *counter;
            *counter += 1;
            let (line, col) = parser.line_col(node.span.start);
            let _ = writeln!(out, "{pad}// aur-ui:{source_label}:{line}:{col}");

            let mut id_expr = format!("f.hash_id({parent_key_var}, {}u64)", idx + 1);
            let mut w_expr = "0.0f32".to_string();
            let mut h_expr = "0.0f32".to_string();
            let mut has_w = false;
            let mut has_h = false;
            let mut pad_expr = "[0.0f32; 4]".to_string();
            let mut gap_expr = "0.0f32".to_string();
            let mut grow_expr = "0.0f32".to_string();
            let mut radius_expr = "0.0f32".to_string();
            let mut border_w_expr = "0.0f32".to_string();
            let mut border_color_expr = "0u32".to_string();
            let mut scroll_y_expr = "0.0f32".to_string();
            let mut has_border = false;
            let mut bg_expr: Option<String> = None;
            let mut fg_expr = "0xffff_ffffu32".to_string();
            let mut font_size_expr = "14.0f32".to_string();
            let mut clip_flag = node.kind == NodeKind::Scroll;
            let mut text_expr: Option<String> = None;
            let mut input_val_expr: Option<String> = None;
            let mut placeholder_expr: Option<String> = None;
            let mut focused_expr: Option<String> = None;
            let mut img_expr: Option<String> = None;
            let mut slider_expr: Option<String> = None;
            let mut click_ev: Option<(u16, String)> = None;
            let mut change_ev: Option<(u16, String)> = None;
            let mut scroll_ev: Option<(u16, String)> = None;
            let mut focus_ev: Option<(u16, String)> = None;

            if let Some(ta) = &node.text_arg {
                text_expr = Some(match ta {
                    PropVal::Str(s) => format!("{s:?}"),
                    PropVal::Expr(e) => e.clone(),
                    _ => "\"\"".to_string(),
                });
            }

            for p in &node.props {
                match p.name.as_str() {
                    "id" => {
                        id_expr = match &p.val {
                            PropVal::Expr(e) => {
                                format!("f.hash_id({parent_key_var}, ({e}) as u64)")
                            }
                            PropVal::Str(s) => {
                                let mut h = 0xcbf2_9ce4_8422_2325u64;
                                for b in s.as_bytes() {
                                    h ^= *b as u64;
                                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                                }
                                format!("f.hash_id({parent_key_var}, {h}u64)")
                            }
                            PropVal::Float(v) => {
                                format!("f.hash_id({parent_key_var}, {}u64)", *v as u64)
                            }
                            _ => id_expr,
                        };
                    }
                    "w" => {
                        has_w = true;
                        w_expr = val_to_f32(&p.val);
                    }
                    "h" => {
                        has_h = true;
                        h_expr = val_to_f32(&p.val);
                    }
                    "pad" => {
                        pad_expr = match &p.val {
                            PropVal::Pad([t, r, b, l]) => {
                                format!("[{t:?}f32, {r:?}f32, {b:?}f32, {l:?}f32]")
                            }
                            PropVal::Float(v) => format!("[{v:?}f32; 4]"),
                            PropVal::Expr(e) => e.clone(),
                            _ => pad_expr,
                        };
                    }
                    "gap" => gap_expr = val_to_f32(&p.val),
                    "grow" => grow_expr = val_to_f32(&p.val),
                    "radius" => radius_expr = val_to_f32(&p.val),
                    "scroll_y" => scroll_y_expr = val_to_f32(&p.val),
                    "bg" => bg_expr = Some(val_to_u32(&p.val)),
                    "color" => fg_expr = val_to_u32(&p.val),
                    "size" => font_size_expr = val_to_f32(&p.val),
                    "clip" => {
                        if let PropVal::Bool(b) = p.val {
                            clip_flag = b;
                        }
                    }
                    "border" => {
                        has_border = true;
                        if let PropVal::Border { width, color } = p.val {
                            border_w_expr = format!("{width:?}f32");
                            border_color_expr = format!("0x{color:08x}u32");
                        }
                    }
                    "text" => {
                        text_expr = Some(match &p.val {
                            PropVal::Str(s) => format!("{s:?}"),
                            PropVal::Expr(e) => e.clone(),
                            _ => "\"\"".to_string(),
                        });
                    }
                    "placeholder" => {
                        placeholder_expr = Some(match &p.val {
                            PropVal::Str(s) => format!("{s:?}"),
                            PropVal::Expr(e) => e.clone(),
                            _ => "\"\"".to_string(),
                        });
                    }
                    "focused" => {
                        focused_expr = Some(match &p.val {
                            PropVal::Bool(b) => b.to_string(),
                            PropVal::Expr(e) => e.clone(),
                            _ => "false".to_string(),
                        });
                    }
                    "src" => {
                        img_expr = Some(match &p.val {
                            PropVal::Expr(e) => format!("({e}) as u32"),
                            PropVal::Float(v) => format!("{}u32", *v as u32),
                            _ => "0u32".to_string(),
                        });
                    }
                    "value" => {
                        if node.kind == NodeKind::Input {
                            input_val_expr = Some(match &p.val {
                                PropVal::Str(s) => format!("{s:?}"),
                                PropVal::Expr(e) => e.clone(),
                                _ => "\"\"".to_string(),
                            });
                        } else {
                            slider_expr = Some(val_to_f32(&p.val));
                        }
                    }
                    "on_click" => {
                        if let PropVal::Event { name, arg } = &p.val {
                            let tag = events
                                .iter()
                                .find(|e| e.name == *name)
                                .map(|e| e.tag)
                                .unwrap_or(0);
                            let arg_e = arg
                                .as_deref()
                                .map(|a| format!("({a}) as u64"))
                                .unwrap_or_else(|| "0u64".to_string());
                            click_ev = Some((tag, arg_e));
                        }
                    }
                    "on_change" => {
                        if let PropVal::Event { name, arg } = &p.val {
                            let tag = events
                                .iter()
                                .find(|e| e.name == *name)
                                .map(|e| e.tag)
                                .unwrap_or(0);
                            let arg_e = arg
                                .as_deref()
                                .map(|a| format!("({a}) as u64"))
                                .unwrap_or_else(|| "0u64".to_string());
                            change_ev = Some((tag, arg_e));
                        }
                    }
                    "on_scroll" => {
                        if let PropVal::Event { name, arg } = &p.val {
                            let tag = events
                                .iter()
                                .find(|e| e.name == *name)
                                .map(|e| e.tag)
                                .unwrap_or(0);
                            let arg_e = arg
                                .as_deref()
                                .map(|a| format!("({a}) as u64"))
                                .unwrap_or_else(|| "0u64".to_string());
                            scroll_ev = Some((tag, arg_e));
                        }
                    }
                    "on_focus" => {
                        if let PropVal::Event { name, arg } = &p.val {
                            let tag = events
                                .iter()
                                .find(|e| e.name == *name)
                                .map(|e| e.tag)
                                .unwrap_or(0);
                            let arg_e = arg
                                .as_deref()
                                .map(|a| format!("({a}) as u64"))
                                .unwrap_or_else(|| "0u64".to_string());
                            focus_ev = Some((tag, arg_e));
                        }
                    }
                    other => {
                        return Err(parser.err(
                            "AUI012",
                            format!("unknown property '{other}'"),
                            p.span.start,
                        ));
                    }
                }
            }

            let id_var = format!("_id_{idx}");
            let node_var = format!("_n_{idx}");
            let _ = writeln!(out, "{pad}let {id_var}: u64 = {id_expr};");

            let payload_expr = if node.kind == NodeKind::Input {
                let pv = format!("_inp_{idx}");
                let val_e = input_val_expr.unwrap_or_else(|| "\"\"".to_string());
                let ph_e = placeholder_expr.unwrap_or_else(|| "\"\"".to_string());
                let _ = writeln!(out, "{pad}let {pv} = f.push_input({val_e}, {ph_e});");
                pv
            } else if let Some(te) = text_expr {
                let pv = format!("_txt_{idx}");
                let _ = writeln!(out, "{pad}let {pv} = f.push_text({te});");
                pv
            } else if let Some(ie) = img_expr {
                let pv = format!("_img_{idx}");
                let _ = writeln!(out, "{pad}let {pv} = f.push_image({ie});");
                pv
            } else if let Some(se) = slider_expr {
                let pv = format!("_sl_{idx}");
                let _ = writeln!(out, "{pad}let {pv} = f.push_slider({se});");
                pv
            } else {
                "0u32".to_string()
            };

            let ev_expr = if let Some((tag, arg_e)) = &change_ev {
                let ev = format!("_ev_{idx}");
                let _ = writeln!(
                    out,
                    "{pad}let {ev} = f.push_event(EventSlot {{ tag: {tag}, arg_u64: {arg_e} }});"
                );
                ev
            } else if let Some((tag, arg_e)) = &scroll_ev {
                let ev = format!("_ev_{idx}");
                let _ = writeln!(
                    out,
                    "{pad}let {ev} = f.push_event(EventSlot {{ tag: {tag}, arg_u64: {arg_e} }});"
                );
                ev
            } else if let Some((tag, arg_e)) = &focus_ev {
                let ev = format!("_ev_{idx}");
                let _ = writeln!(
                    out,
                    "{pad}let {ev} = f.push_event(EventSlot {{ tag: {tag}, arg_u64: {arg_e} }});"
                );
                ev
            } else if let Some((tag, arg_e)) = &click_ev {
                let ev = format!("_ev_{idx}");
                let _ = writeln!(
                    out,
                    "{pad}let {ev} = f.push_event(EventSlot {{ tag: {tag}, arg_u64: {arg_e} }});"
                );
                ev
            } else {
                "NO_NODE".to_string()
            };

            let bg_var = format!("_bg_{idx}");
            let bg_val = bg_expr.unwrap_or_else(|| "0u32".to_string());
            let _ = writeln!(out, "{pad}let {bg_var}: u32 = {bg_val};");

            let mut flag_terms: Vec<String> = Vec::new();
            if clip_flag {
                flag_terms.push("flags::CLIP".into());
            }
            if node.kind == NodeKind::Scroll || scroll_ev.is_some() {
                flag_terms.push("flags::HIT_SCROLL".into());
            }
            if node.kind == NodeKind::Input || focus_ev.is_some() {
                flag_terms.push("flags::HIT_FOCUS".into());
            }
            if let Some(fe) = &focused_expr {
                flag_terms.push(format!("if {fe} {{ flags::FOCUSED }} else {{ 0 }}"));
            }
            if has_w {
                flag_terms.push("flags::FIXED_W".into());
            }
            if has_h {
                flag_terms.push("flags::FIXED_H".into());
            }
            if has_border {
                flag_terms.push("flags::HAS_BORDER".into());
            }
            if node.kind == NodeKind::Text {
                flag_terms.push("flags::HAS_TEXT".into());
            }
            if node.kind == NodeKind::Image {
                flag_terms.push("flags::HAS_IMAGE".into());
            }
            if click_ev.is_some() {
                flag_terms.push("flags::HIT_CLICK".into());
            }
            if change_ev.is_some() {
                flag_terms.push("flags::HIT_DRAG".into());
            }
            flag_terms.push(format!(
                "if ({bg_var} & 0xff) != 0 {{ flags::HAS_BG }} else {{ 0 }}"
            ));
            let flags_expr = flag_terms.join(" | ");

            let _ = writeln!(
                out,
                "{pad}let {node_var} = f.push_node(UiNode {{ parent: {parent_var}, id: {id_var}, w: {w_expr}, h: {h_expr}, pad: {pad_expr}, gap: {gap_expr}, grow: {grow_expr}, radius: {radius_expr}, border_w: {border_w_expr}, scroll_y: {scroll_y_expr}, bg: {bg_var}, border_color: {border_color_expr}, fg: {fg_expr}, font_size: {font_size_expr}, payload_idx: {payload_expr}, event_idx: {ev_expr}, kind: {}, flags: {flags_expr}, ..UiNode::default() }});",
                node.kind.runtime_variant()
            );
            if is_top {
                let _ = writeln!(out, "{pad}_last_root = {node_var};");
            }

            for child in &node.children {
                emit_stmt(
                    child,
                    &node_var,
                    &id_var,
                    false,
                    events,
                    parser,
                    source_label,
                    counter,
                    indent,
                    out,
                )?;
            }
        }
    }
    Ok(())
}

fn val_to_f32(v: &PropVal) -> String {
    match v {
        PropVal::Float(f) => format!("{f:?}f32"),
        PropVal::Expr(e) => format!("({e}) as f32"),
        _ => "0.0f32".to_string(),
    }
}

fn val_to_u32(v: &PropVal) -> String {
    match v {
        PropVal::Color(c) => format!("0x{c:08x}u32"),
        PropVal::Float(f) => format!("{}u32", *f as u32),
        PropVal::Expr(e) => format!("({e}) as u32"),
        _ => "0u32".to_string(),
    }
}
