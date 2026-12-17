use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

const MAX_ARRAY_LENGTH: usize = 1_000_000;
const MAX_SOURCE_SIZE: usize = 1024 * 1024;

pub struct ObjectValue {
    properties: HashMap<String, Value>,
}

pub struct ArrayValue {
    elements: RefCell<Vec<Value>>,
    properties: RefCell<HashMap<String, Value>>,
}

type HostCallback = dyn Fn(&[Value]) -> Result<Value, JsError>;
type ContextHostCallback = dyn for<'a> Fn(&[Value], &mut CallContext<'a>) -> Result<Value, JsError>;

enum NativeFunctionKind {
    ArrayPush(Rc<ArrayValue>),
    ArrayPop(Rc<ArrayValue>),
    ArraySome(Rc<ArrayValue>),
    ArrayFind(Rc<ArrayValue>),
    StringSplit(String),
    Host(Rc<HostCallback>),
    HostWithContext(Rc<ContextHostCallback>),
}

pub struct NativeFunctionValue {
    name: String,
    kind: NativeFunctionKind,
}

impl std::fmt::Debug for ObjectValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ObjectValue")
            .field("property_count", &self.properties.len())
            .finish()
    }
}

impl std::fmt::Debug for ArrayValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let length = self
            .elements
            .try_borrow()
            .map(|elements| elements.len())
            .unwrap_or_default();

        formatter
            .debug_struct("ArrayValue")
            .field("length", &length)
            .finish()
    }
}

impl std::fmt::Debug for NativeFunctionValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeFunctionValue")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Opaque object provided by a trusted embedding application.
pub trait HostObject: std::fmt::Debug + std::any::Any {
    /// Provides a Rust-side type view for validating host-object arguments.
    fn as_any(&self) -> &dyn std::any::Any;
    fn get(&self, property: &str) -> Result<Value, JsError>;
    fn set(&self, property: &str, value: Value) -> Result<(), JsError>;

    /// Return values exposed by this object to array spread, if iterable.
    fn iterable_values(&self) -> Result<Option<Vec<Value>>, JsError> {
        Ok(None)
    }
}

#[derive(Clone, Debug)]
pub enum Value {
    Undefined,
    Null,
    Boolean(bool),
    Number(f64),
    String(String),
    Function(Rc<FunctionValue>),
    Object(Rc<RefCell<ObjectValue>>),
    Array(Rc<ArrayValue>),
    NativeFunction(Rc<NativeFunctionValue>),
    HostObject(Rc<dyn HostObject>),
    ModuleNamespace(Rc<ModuleNamespaceValue>),
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Undefined, Self::Undefined) => true,
            (Self::Null, Self::Null) => true,
            (Self::Boolean(a), Self::Boolean(b)) => a == b,
            (Self::Number(a), Self::Number(b)) => a == b,
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Function(a), Self::Function(b)) => Rc::ptr_eq(a, b),
            (Self::Object(a), Self::Object(b)) => Rc::ptr_eq(a, b),
            (Self::Array(a), Self::Array(b)) => Rc::ptr_eq(a, b),
            (Self::NativeFunction(a), Self::NativeFunction(b)) => Rc::ptr_eq(a, b),
            (Self::HostObject(a), Self::HostObject(b)) => Rc::ptr_eq(a, b),
            (Self::ModuleNamespace(a), Self::ModuleNamespace(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl Value {
    /// Construct a JavaScript array from host-provided values.
    pub fn array(elements: Vec<Value>) -> Result<Self, JsError> {
        if elements.len() > MAX_ARRAY_LENGTH {
            return Err(JsError::LimitExceeded("array length"));
        }

        Ok(Self::Array(Rc::new(ArrayValue {
            elements: RefCell::new(elements),
            properties: RefCell::new(HashMap::new()),
        })))
    }

    /// Creates a native function backed by trusted embedding code.
    pub fn native_function<F>(name: impl Into<String>, callback: F) -> Self
    where
        F: Fn(&[Value]) -> Result<Value, JsError> + 'static,
    {
        Self::NativeFunction(Rc::new(NativeFunctionValue {
            name: name.into(),
            kind: NativeFunctionKind::Host(Rc::new(callback)),
        }))
    }

    /// Creates a native function that can invoke interpreted JavaScript.
    ///
    /// Calls made through its context share the active execution budget and
    /// the runtime's normal function-call depth checks.
    pub fn native_function_with_context<F>(name: impl Into<String>, callback: F) -> Self
    where
        F: for<'a> Fn(&[Value], &mut CallContext<'a>) -> Result<Value, JsError> + 'static,
    {
        Self::NativeFunction(Rc::new(NativeFunctionValue {
            name: name.into(),
            kind: NativeFunctionKind::HostWithContext(Rc::new(callback)),
        }))
    }

    /// Read an own data property from a plain JavaScript object.
    ///
    /// This deliberately does not invoke accessors or expose internal storage.
    pub fn get_own_property(&self, property: &str) -> Option<Value> {
        match self {
            Self::Object(object) => object.try_borrow().ok()?.properties.get(property).cloned(),
            _ => None,
        }
    }

    pub fn to_number(&self) -> f64 {
        match self {
            Self::Number(value) => *value,
            Self::Boolean(value) => {
                if *value {
                    1.0
                } else {
                    0.0
                }
            }
            Self::Null => 0.0,
            Self::Undefined
            | Self::Function(_)
            | Self::Object(_)
            | Self::Array(_)
            | Self::NativeFunction(_)
            | Self::HostObject(_)
            | Self::ModuleNamespace(_) => f64::NAN,
            Self::String(value) => value.trim().parse().unwrap_or(f64::NAN),
        }
    }

    pub fn to_js_string(&self) -> String {
        self.to_js_string_inner(&mut Vec::new(), 0)
    }

    fn to_js_string_inner(&self, seen: &mut Vec<usize>, depth: usize) -> String {
        if depth >= 64 {
            return "...".into();
        }

        match self {
            Self::Undefined => "undefined".into(),
            Self::Null => "null".into(),
            Self::Boolean(value) => value.to_string(),
            Self::Number(value) => {
                if value.fract() == 0.0 && value.is_finite() {
                    format!("{value:.0}")
                } else {
                    value.to_string()
                }
            }
            Self::String(value) => value.clone(),
            Self::Function(function) => {
                format!("function {}() {{ [interpreted code] }}", function.name)
            }
            Self::NativeFunction(function) => {
                format!("function {}() {{ [native code] }}", function.name)
            }
            Self::HostObject(_) => "[object HostObject]".into(),
            Self::ModuleNamespace(_) => "[object Module]".into(),
            Self::Object(_) => "[object Object]".into(),
            Self::Array(array) => {
                let identity = Rc::as_ptr(array) as usize;

                if seen.contains(&identity) {
                    return String::new();
                }

                seen.push(identity);

                let result = array
                    .elements
                    .borrow()
                    .iter()
                    .map(|value| {
                        if matches!(value, Self::Undefined | Self::Null) {
                            String::new()
                        } else {
                            value.to_js_string_inner(seen, depth + 1)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(",");

                let _ = seen.pop();
                result
            }
        }
    }

    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Boolean(value) => *value,
            Self::Number(value) => *value != 0.0 && !value.is_nan(),
            Self::String(value) => !value.is_empty(),
            Self::Function(_)
            | Self::NativeFunction(_)
            | Self::Object(_)
            | Self::Array(_)
            | Self::HostObject(_)
            | Self::ModuleNamespace(_) => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum JsError {
    Syntax(String),
    Reference(String),
    Type(String),
    LimitExceeded(&'static str),
    Unsupported(String),
}

impl std::fmt::Display for JsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Syntax(message) => write!(formatter, "SyntaxError: {message}"),
            Self::Reference(message) => write!(formatter, "ReferenceError: {message}"),
            Self::Type(message) => write!(formatter, "TypeError: {message}"),
            Self::LimitExceeded(message) => {
                write!(formatter, "Execution limit exceeded: {message}")
            }
            Self::Unsupported(message) => {
                write!(formatter, "Unsupported JavaScript: {message}")
            }
        }
    }
}

impl std::error::Error for JsError {}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(f64),
    String(String),
    Identifier(String),
    Let,
    Const,
    Var,
    True,
    False,
    Null,
    Undefined,
    If,
    Else,
    While,
    Function,
    Return,
    Semicolon,
    LeftParen,
    RightParen,
    LeftBracket,
    RightBracket,
    LeftBrace,
    RightBrace,
    Colon,
    Dot,
    Ellipsis,
    Arrow,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Assign,
    Equal,
    StrictEqual,
    NotEqual,
    StrictNotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    Bang,
    And,
    Or,
    Comma,
    Eof,
}

fn tokenize(source: &str) -> Result<Vec<Token>, JsError> {
    if source.len() > MAX_SOURCE_SIZE {
        return Err(JsError::LimitExceeded("source size"));
    }

    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;

    while index < chars.len() {
        let ch = chars[index];

        if ch.is_whitespace() {
            index += 1;
            continue;
        }

        if ch == '/' && chars.get(index + 1) == Some(&'/') {
            index += 2;
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            continue;
        }

        if ch == '/' && chars.get(index + 1) == Some(&'*') {
            index += 2;
            let mut closed = false;

            while index + 1 < chars.len() {
                if chars[index] == '*' && chars[index + 1] == '/' {
                    index += 2;
                    closed = true;
                    break;
                }
                index += 1;
            }

            if !closed {
                return Err(JsError::Syntax("Unterminated comment".into()));
            }
            continue;
        }

        if ch.is_ascii_digit() {
            let start = index;
            index += 1;

            while index < chars.len() && (chars[index].is_ascii_digit() || chars[index] == '.') {
                index += 1;
            }

            let raw: String = chars[start..index].iter().collect();
            let number = raw
                .parse::<f64>()
                .map_err(|_| JsError::Syntax(format!("Invalid number: {raw}")))?;

            tokens.push(Token::Number(number));
            continue;
        }

        if ch == '"' || ch == '\'' {
            let quote = ch;
            index += 1;
            let mut value = String::new();
            let mut closed = false;

            while index < chars.len() {
                let current = chars[index];
                index += 1;

                if current == quote {
                    closed = true;
                    break;
                }

                if current == '\\' {
                    if index >= chars.len() {
                        break;
                    }

                    let escaped = chars[index];
                    index += 1;

                    value.push(match escaped {
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        other => other,
                    });
                } else {
                    value.push(current);
                }
            }

            if !closed {
                return Err(JsError::Syntax("Unterminated string".into()));
            }

            tokens.push(Token::String(value));
            continue;
        }

        if ch.is_ascii_alphabetic() || ch == '_' || ch == '$' {
            let start = index;
            index += 1;

            while index < chars.len()
                && (chars[index].is_ascii_alphanumeric()
                    || chars[index] == '_'
                    || chars[index] == '$')
            {
                index += 1;
            }

            let name: String = chars[start..index].iter().collect();

            tokens.push(match name.as_str() {
                "let" => Token::Let,
                "const" => Token::Const,
                "var" => Token::Var,
                "true" => Token::True,
                "false" => Token::False,
                "null" => Token::Null,
                "undefined" => Token::Undefined,
                "if" => Token::If,
                "else" => Token::Else,
                "while" => Token::While,
                "function" => Token::Function,
                "return" => Token::Return,
                _ => Token::Identifier(name),
            });
            continue;
        }

        let remaining = &chars[index..];

        let (token, width) = if remaining.starts_with(&['.', '.', '.']) {
            (Token::Ellipsis, 3)
        } else if remaining.starts_with(&['=', '>']) {
            (Token::Arrow, 2)
        } else if remaining.starts_with(&['=', '=', '=']) {
            (Token::StrictEqual, 3)
        } else if remaining.starts_with(&['!', '=', '=']) {
            (Token::StrictNotEqual, 3)
        } else if remaining.starts_with(&['=', '=']) {
            (Token::Equal, 2)
        } else if remaining.starts_with(&['!', '=']) {
            (Token::NotEqual, 2)
        } else if remaining.starts_with(&['<', '=']) {
            (Token::LessEqual, 2)
        } else if remaining.starts_with(&['>', '=']) {
            (Token::GreaterEqual, 2)
        } else if remaining.starts_with(&['&', '&']) {
            (Token::And, 2)
        } else if remaining.starts_with(&['|', '|']) {
            (Token::Or, 2)
        } else {
            let token = match ch {
                ';' => Token::Semicolon,
                '(' => Token::LeftParen,
                ')' => Token::RightParen,
                '[' => Token::LeftBracket,
                ']' => Token::RightBracket,
                '{' => Token::LeftBrace,
                '}' => Token::RightBrace,
                ':' => Token::Colon,
                '.' => Token::Dot,
                '+' => Token::Plus,
                '-' => Token::Minus,
                '*' => Token::Star,
                '/' => Token::Slash,
                '%' => Token::Percent,
                '=' => Token::Assign,
                '<' => Token::Less,
                '>' => Token::Greater,
                '!' => Token::Bang,
                ',' => Token::Comma,
                _ => {
                    return Err(JsError::Syntax(format!("Unexpected character: {ch}")));
                }
            };
            (token, 1)
        };

        tokens.push(token);
        index += width;
    }

    tokens.push(Token::Eof);
    Ok(tokens)
}

#[derive(Clone, Debug)]
enum Expr {
    Literal(Value),
    Variable(String),
    Object(Vec<(String, Expr)>),
    Array(Vec<Expr>),
    Spread(Box<Expr>),
    Function(Option<String>, Vec<String>, Vec<Stmt>),
    Member(Box<Expr>, String),
    ComputedMember(Box<Expr>, Box<Expr>),
    Unary(Token, Box<Expr>),
    Binary(Box<Expr>, Token, Box<Expr>),
    Assign(Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
}

#[derive(Clone, Debug)]
enum Stmt {
    Expression(Expr),
    Declaration(String, Expr, bool),
    VarDeclaration(Vec<(String, Option<Expr>)>),
    Block(Vec<Stmt>),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    While(Expr, Box<Stmt>),
    FunctionDeclaration(String, Vec<String>, Vec<Stmt>),
    Return(Option<Expr>),
}

#[derive(Clone, Debug)]
enum ModuleBodyItem {
    Statement(Stmt),
    DefaultExport(Expr),
    DefaultFunction(Expr),
}

/// A binding introduced by a static ES module import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModuleImportBinding {
    /// The default export, bound to this local name.
    Default { local: String },
    /// The complete module namespace, bound to this local name.
    Namespace { local: String },
    /// A named export, optionally aliased to a local name.
    Named { imported: String, local: String },
}

impl ModuleImportBinding {
    fn local_name(&self) -> &str {
        match self {
            Self::Default { local } | Self::Namespace { local } | Self::Named { local, .. } => {
                local
            }
        }
    }
}

/// A static import declaration and its source module specifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleImport {
    /// The string literal identifying the dependency.
    pub specifier: String,
    /// Imported bindings. An empty list represents a side-effect import.
    pub bindings: Vec<ModuleImportBinding>,
}

/// An exported name discovered while parsing a module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleExport {
    /// The name visible to importing modules.
    pub exported_name: String,
    /// The local binding name, or `None` for a default expression.
    pub local_name: Option<String>,
    /// The source module for a re-export, or `None` for a local export.
    pub from: Option<String>,
}

/// Parsed module source and its static dependency/export metadata.
///
/// This represents syntax only. It does not resolve dependencies, create
/// bindings, or execute the module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleLocalBinding {
    name: String,
    constant: bool,
}

impl ModuleLocalBinding {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_constant(&self) -> bool {
        self.constant
    }
}

#[derive(Clone, Debug)]
pub struct ParsedModule {
    source: String,
    imports: Vec<ModuleImport>,
    exports: Vec<ModuleExport>,
    local_bindings: Vec<String>,
    local_binding_metadata: Vec<ModuleLocalBinding>,
    body: Vec<ModuleBodyItem>,
}

impl ParsedModule {
    /// Returns the original source supplied to the module parser.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Returns static imports in source order.
    pub fn imports(&self) -> &[ModuleImport] {
        &self.imports
    }

    /// Returns exported names in source order.
    pub fn exports(&self) -> &[ModuleExport] {
        &self.exports
    }

    /// Returns module-level lexical and function declarations in source order.
    pub fn local_bindings(&self) -> &[String] {
        &self.local_bindings
    }

    pub fn local_binding_metadata(&self) -> &[ModuleLocalBinding] {
        &self.local_binding_metadata
    }
}

type BindingRef = Rc<RefCell<Binding>>;

#[derive(Clone, Debug)]
struct BindingView {
    cell: BindingRef,
    read_only: bool,
}

type Scope = HashMap<String, BindingView>;

pub struct FunctionValue {
    name: String,
    parameters: Vec<String>,
    body: Vec<Stmt>,
    // Captured scopes share binding cells so closures see later assignments.
    closure: Vec<Scope>,
}

impl std::fmt::Debug for FunctionValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FunctionValue")
            .field("name", &self.name)
            .field("parameters", &self.parameters)
            .finish_non_exhaustive()
    }
}

struct Parser {
    tokens: Vec<Token>,
    position: usize,
}

impl Parser {
    fn current(&self) -> &Token {
        self.tokens.get(self.position).unwrap_or(&Token::Eof)
    }

    fn advance(&mut self) -> Token {
        let token = self.current().clone();
        if token != Token::Eof {
            self.position += 1;
        }
        token
    }

    fn consume(&mut self, expected: Token) -> Result<(), JsError> {
        if *self.current() == expected {
            self.advance();
            Ok(())
        } else {
            Err(JsError::Syntax(format!(
                "Expected {expected:?}, found {:?}",
                self.current()
            )))
        }
    }

    fn parse_program(&mut self) -> Result<Vec<Stmt>, JsError> {
        let mut statements = Vec::new();

        while *self.current() != Token::Eof {
            statements.push(self.statement()?);
        }

        Ok(statements)
    }

    fn is_contextual_keyword(&self, keyword: &str) -> bool {
        matches!(self.current(), Token::Identifier(name) if name == keyword)
    }

    fn consume_contextual_keyword(&mut self, keyword: &str) -> Result<(), JsError> {
        if self.is_contextual_keyword(keyword) {
            self.advance();
            Ok(())
        } else {
            Err(JsError::Syntax(format!(
                "Expected '{keyword}', found {:?}",
                self.current()
            )))
        }
    }

    fn expect_module_identifier(&mut self, role: &str) -> Result<String, JsError> {
        match self.advance() {
            Token::Identifier(name) if !is_reserved_module_binding_identifier(&name) => Ok(name),
            Token::Identifier(name) => Err(JsError::Syntax(format!(
                "Reserved word cannot be used as {role}: {name}"
            ))),
            other => Err(JsError::Syntax(format!("Expected {role}, found {other:?}"))),
        }
    }

    fn expect_module_string(&mut self, role: &str) -> Result<String, JsError> {
        match self.advance() {
            Token::String(value) => Ok(value),
            other => Err(JsError::Syntax(format!(
                "Expected {role} string, found {other:?}"
            ))),
        }
    }

    // Module export names use IdentifierName (or, in modern modules,
    // a string-literal export name), which is broader than a local binding.
    fn expect_module_export_name(&mut self, role: &str) -> Result<(String, bool), JsError> {
        match self.advance() {
            Token::Identifier(name) => {
                let is_binding_identifier = !is_reserved_module_binding_identifier(&name);
                Ok((name, is_binding_identifier))
            }
            Token::String(name) => Ok((name, false)),
            Token::Let => Ok(("let".into(), false)),
            Token::Var => Ok(("var".into(), false)),
            Token::Const => Ok(("const".into(), false)),
            Token::True => Ok(("true".into(), false)),
            Token::False => Ok(("false".into(), false)),
            Token::Null => Ok(("null".into(), false)),
            Token::Undefined => Ok(("undefined".into(), false)),
            Token::If => Ok(("if".into(), false)),
            Token::Else => Ok(("else".into(), false)),
            Token::While => Ok(("while".into(), false)),
            Token::Function => Ok(("function".into(), false)),
            Token::Return => Ok(("return".into(), false)),
            other => Err(JsError::Syntax(format!("Expected {role}, found {other:?}"))),
        }
    }

    fn optional_semicolon(&mut self) {
        if *self.current() == Token::Semicolon {
            self.advance();
        }
    }

    fn parse_module_program(&mut self, source: &str) -> Result<ParsedModule, JsError> {
        let mut imports = Vec::new();
        let mut exports: Vec<ModuleExport> = Vec::new();
        let mut local_bindings = Vec::new();
        let mut local_binding_metadata = Vec::new();
        let mut body = Vec::new();

        while *self.current() != Token::Eof {
            if self.is_contextual_keyword("import") {
                let declaration = self.parse_import_declaration()?;

                for binding in &declaration.bindings {
                    let local = binding.local_name();

                    if imports.iter().any(|previous: &ModuleImport| {
                        previous
                            .bindings
                            .iter()
                            .any(|existing| existing.local_name() == local)
                    }) {
                        return Err(JsError::Syntax(format!(
                            "Duplicate imported binding: {local}"
                        )));
                    }
                }

                imports.push(declaration);
            } else if self.is_contextual_keyword("export") {
                for export in self.parse_export_declaration(
                    &mut local_bindings,
                    &mut local_binding_metadata,
                    &mut body,
                )? {
                    if exports
                        .iter()
                        .any(|existing| existing.exported_name == export.exported_name)
                    {
                        return Err(JsError::Syntax(format!(
                            "Duplicate exported name: {}",
                            export.exported_name
                        )));
                    }

                    exports.push(export);
                }
            } else {
                // Return statements are only valid inside function bodies,
                // never at module top level (including nested blocks).
                let statement = self.statement()?;

                if contains_module_level_return(&statement) {
                    return Err(JsError::Syntax(
                        "Return statement is not allowed at module top level".into(),
                    ));
                }

                match &statement {
                    Stmt::Declaration(name, _, constant) => {
                        register_module_local_binding(
                            &mut local_bindings,
                            &mut local_binding_metadata,
                            name,
                            *constant,
                        )?;
                    }
                    Stmt::VarDeclaration(declarations) => {
                        for (name, _) in declarations {
                            if !local_bindings.iter().any(|existing| existing == name) {
                                register_module_local_binding(
                                    &mut local_bindings,
                                    &mut local_binding_metadata,
                                    name,
                                    false,
                                )?;
                            }
                        }
                    }
                    Stmt::FunctionDeclaration(name, _, _) => {
                        register_module_local_binding(
                            &mut local_bindings,
                            &mut local_binding_metadata,
                            name,
                            false,
                        )?;
                    }
                    _ => {}
                }

                body.push(ModuleBodyItem::Statement(statement));
            }
        }

        // Imported names and local declarations share one module namespace.
        for import in &imports {
            for binding in &import.bindings {
                let local = binding.local_name();

                if local_bindings.iter().any(|declared| declared == local) {
                    return Err(JsError::Syntax(format!(
                        "Imported binding conflicts with module declaration: {local}"
                    )));
                }
            }
        }

        // Local exports must refer to an actual declaration or import.
        // Re-exports are validated later by the module linker.
        for export in &exports {
            if export.from.is_some() {
                continue;
            }

            if let Some(local) = &export.local_name {
                let declared_locally = local_bindings.iter().any(|name| name == local);

                let imported_locally = imports.iter().any(|import| {
                    import
                        .bindings
                        .iter()
                        .any(|binding| binding.local_name() == local)
                });

                if !declared_locally && !imported_locally {
                    return Err(JsError::Syntax(format!(
                        "Exported binding is not declared: {local}"
                    )));
                }
            }
        }

        Ok(ParsedModule {
            source: source.to_owned(),
            imports,
            exports,
            local_bindings,
            local_binding_metadata,
            body,
        })
    }

    fn parse_import_declaration(&mut self) -> Result<ModuleImport, JsError> {
        self.consume_contextual_keyword("import")?;

        // Side-effect-only import: import "./setup.js";
        if matches!(self.current(), Token::String(_)) {
            let specifier = self.expect_module_string("module specifier")?;
            self.optional_semicolon();

            return Ok(ModuleImport {
                specifier,
                bindings: Vec::new(),
            });
        }

        let mut bindings = Vec::new();

        match self.current() {
            Token::Identifier(_) => {
                let local = self.expect_module_identifier("default import binding")?;
                bindings.push(ModuleImportBinding::Default { local });

                if *self.current() == Token::Comma {
                    self.advance();
                    self.parse_import_clause_tail(&mut bindings)?;
                }
            }
            Token::Star | Token::LeftBrace => {
                self.parse_import_clause_tail(&mut bindings)?;
            }
            other => {
                return Err(JsError::Syntax(format!("Invalid import clause: {other:?}")));
            }
        }

        // Every binding form other than a side-effect import requires `from`.
        self.consume_contextual_keyword("from")?;
        let specifier = self.expect_module_string("module specifier")?;
        self.optional_semicolon();

        let mut local_names: Vec<String> = Vec::new();

        for binding in &bindings {
            let local = binding.local_name();

            if local_names.iter().any(|existing| existing == local) {
                return Err(JsError::Syntax(format!(
                    "Duplicate imported binding: {local}"
                )));
            }

            local_names.push(local.to_owned());
        }

        Ok(ModuleImport {
            specifier,
            bindings,
        })
    }

    fn parse_import_clause_tail(
        &mut self,
        bindings: &mut Vec<ModuleImportBinding>,
    ) -> Result<(), JsError> {
        match self.current() {
            Token::Star => {
                self.advance();
                self.consume_contextual_keyword("as")?;

                let local = self.expect_module_identifier("namespace import binding")?;
                bindings.push(ModuleImportBinding::Namespace { local });
            }
            Token::LeftBrace => {
                self.advance();

                while *self.current() != Token::RightBrace {
                    if *self.current() == Token::Eof {
                        return Err(JsError::Syntax("Unterminated named import list".into()));
                    }

                    let (imported, is_binding_identifier) =
                        self.expect_module_export_name("imported name")?;

                    let local = if self.is_contextual_keyword("as") {
                        self.advance();
                        self.expect_module_identifier("local import binding")?
                    } else {
                        if !is_binding_identifier {
                            return Err(JsError::Syntax(format!(
                                "Imported name '{imported}' requires a local alias"
                            )));
                        }
                        imported.clone()
                    };

                    bindings.push(ModuleImportBinding::Named { imported, local });

                    if *self.current() != Token::Comma {
                        break;
                    }

                    self.advance();

                    if *self.current() == Token::RightBrace {
                        break;
                    }
                }

                self.consume(Token::RightBrace)?;
            }
            other => {
                return Err(JsError::Syntax(format!(
                    "Expected namespace or named import, found {other:?}"
                )));
            }
        }

        Ok(())
    }

    fn parse_export_declaration(
        &mut self,
        local_bindings: &mut Vec<String>,
        local_binding_metadata: &mut Vec<ModuleLocalBinding>,
        body: &mut Vec<ModuleBodyItem>,
    ) -> Result<Vec<ModuleExport>, JsError> {
        self.consume_contextual_keyword("export")?;

        // Default expression or function export.
        if self.is_contextual_keyword("default") {
            self.advance();

            // A named default function declaration also creates a local
            // module binding. Anonymous default functions do not.
            if *self.current() == Token::Function {
                self.advance();

                let expression = self.function_expression()?;

                let local_name = match &expression {
                    Expr::Function(Some(name), _, _) => Some(name.clone()),
                    _ => None,
                };

                if let Some(name) = &local_name {
                    register_module_local_binding(
                        local_bindings,
                        local_binding_metadata,
                        name,
                        false,
                    )?;

                    match expression {
                        Expr::Function(_, parameters, statements) => {
                            body.push(ModuleBodyItem::Statement(Stmt::FunctionDeclaration(
                                name.clone(),
                                parameters,
                                statements,
                            )));
                        }
                        _ => unreachable!("function_expression returns a function"),
                    }
                } else {
                    body.push(ModuleBodyItem::DefaultFunction(expression));
                }

                self.optional_semicolon();

                return Ok(vec![ModuleExport {
                    exported_name: "default".into(),
                    local_name,
                    from: None,
                }]);
            }

            let expression = self.expression()?;
            body.push(ModuleBodyItem::DefaultExport(expression));
            self.optional_semicolon();

            return Ok(vec![ModuleExport {
                exported_name: "default".into(),
                local_name: None,
                from: None,
            }]);
        }

        // Named exports and named re-exports.
        if *self.current() == Token::LeftBrace {
            self.advance();

            let mut specifiers: Vec<(String, String)> = Vec::new();

            while *self.current() != Token::RightBrace {
                if *self.current() == Token::Eof {
                    return Err(JsError::Syntax("Unterminated export list".into()));
                }

                let (local, _) = self.expect_module_export_name("local export name")?;

                let exported = if self.is_contextual_keyword("as") {
                    self.advance();
                    self.expect_module_export_name("exported name")?.0
                } else {
                    local.clone()
                };

                specifiers.push((local, exported));

                if *self.current() != Token::Comma {
                    break;
                }

                self.advance();

                if *self.current() == Token::RightBrace {
                    break;
                }
            }

            self.consume(Token::RightBrace)?;

            let from = if self.is_contextual_keyword("from") {
                self.advance();
                Some(self.expect_module_string("re-export source")?)
            } else {
                None
            };

            self.optional_semicolon();

            return Ok(specifiers
                .into_iter()
                .map(|(local_name, exported_name)| ModuleExport {
                    exported_name,
                    local_name: Some(local_name),
                    from: from.clone(),
                })
                .collect());
        }

        // Exported lexical declarations and function declarations.
        if matches!(self.current(), Token::Let | Token::Const | Token::Function) {
            let statement = self.statement()?;

            let (local_name, constant) = match &statement {
                Stmt::Declaration(name, _, constant) => (name.clone(), *constant),
                Stmt::FunctionDeclaration(name, _, _) => (name.clone(), false),
                _ => {
                    return Err(JsError::Syntax("Expected an exportable declaration".into()));
                }
            };

            register_module_local_binding(
                local_bindings,
                local_binding_metadata,
                &local_name,
                constant,
            )?;

            body.push(ModuleBodyItem::Statement(statement));

            return Ok(vec![ModuleExport {
                exported_name: local_name.clone(),
                local_name: Some(local_name),
                from: None,
            }]);
        }

        Err(JsError::Syntax(format!(
            "Unsupported or invalid export declaration: {:?}",
            self.current()
        )))
    }

    fn block_contents(&mut self) -> Result<Vec<Stmt>, JsError> {
        self.consume(Token::LeftBrace)?;
        let mut statements = Vec::new();

        while *self.current() != Token::RightBrace && *self.current() != Token::Eof {
            statements.push(self.statement()?);
        }

        self.consume(Token::RightBrace)?;
        Ok(statements)
    }

    fn statement(&mut self) -> Result<Stmt, JsError> {
        match self.current() {
            Token::Var => {
                self.advance();
                let mut declarations = Vec::new();

                loop {
                    let name = match self.advance() {
                        Token::Identifier(name) => name,
                        other => {
                            return Err(JsError::Syntax(format!(
                                "Expected variable name after 'var', found {other:?}"
                            )));
                        }
                    };

                    let initializer = if *self.current() == Token::Assign {
                        self.advance();
                        Some(self.expression()?)
                    } else {
                        None
                    };

                    declarations.push((name, initializer));

                    if declarations.len() > 255 {
                        return Err(JsError::LimitExceeded("variable declarations"));
                    }

                    if *self.current() != Token::Comma {
                        break;
                    }
                    self.advance();
                }

                if *self.current() == Token::Semicolon {
                    self.advance();
                }

                Ok(Stmt::VarDeclaration(declarations))
            }

            Token::Let | Token::Const => {
                let constant = self.advance() == Token::Const;

                let name = match self.advance() {
                    Token::Identifier(name) => name,
                    other => {
                        return Err(JsError::Syntax(format!(
                            "Expected variable name, found {other:?}"
                        )));
                    }
                };

                self.consume(Token::Assign)?;
                let initializer = self.expression()?;

                if *self.current() == Token::Semicolon {
                    self.advance();
                }

                Ok(Stmt::Declaration(name, initializer, constant))
            }

            Token::LeftBrace => Ok(Stmt::Block(self.block_contents()?)),

            Token::If => {
                self.advance();
                self.consume(Token::LeftParen)?;
                let condition = self.expression()?;
                self.consume(Token::RightParen)?;

                let then_branch = Box::new(self.statement()?);

                let else_branch = if *self.current() == Token::Else {
                    self.advance();
                    Some(Box::new(self.statement()?))
                } else {
                    None
                };

                Ok(Stmt::If(condition, then_branch, else_branch))
            }

            Token::While => {
                self.advance();
                self.consume(Token::LeftParen)?;
                let condition = self.expression()?;
                self.consume(Token::RightParen)?;
                let body = Box::new(self.statement()?);
                Ok(Stmt::While(condition, body))
            }

            Token::Function => {
                self.advance();

                let name = match self.advance() {
                    Token::Identifier(name) => name,
                    other => {
                        return Err(JsError::Syntax(format!(
                            "Expected function name, found {other:?}"
                        )));
                    }
                };

                self.consume(Token::LeftParen)?;

                let mut parameters = Vec::new();

                if *self.current() != Token::RightParen {
                    loop {
                        let parameter = match self.advance() {
                            Token::Identifier(name) => name,
                            other => {
                                return Err(JsError::Syntax(format!(
                                    "Expected parameter name, found {other:?}"
                                )));
                            }
                        };

                        if parameters.contains(&parameter) {
                            return Err(JsError::Syntax(format!(
                                "Duplicate parameter name: {parameter}"
                            )));
                        }

                        parameters.push(parameter);

                        if parameters.len() > 255 {
                            return Err(JsError::LimitExceeded("function parameters"));
                        }

                        if *self.current() != Token::Comma {
                            break;
                        }

                        self.advance();
                    }
                }

                self.consume(Token::RightParen)?;
                let body = self.block_contents()?;

                Ok(Stmt::FunctionDeclaration(name, parameters, body))
            }

            Token::Return => {
                self.advance();

                let expression = if matches!(
                    self.current(),
                    Token::Semicolon | Token::RightBrace | Token::Eof
                ) {
                    None
                } else {
                    Some(self.expression()?)
                };

                if *self.current() == Token::Semicolon {
                    self.advance();
                }

                Ok(Stmt::Return(expression))
            }

            _ => {
                let expression = self.expression()?;

                if *self.current() == Token::Semicolon {
                    self.advance();
                }

                Ok(Stmt::Expression(expression))
            }
        }
    }

    fn expression(&mut self) -> Result<Expr, JsError> {
        self.assignment()
    }

    fn assignment(&mut self) -> Result<Expr, JsError> {
        let expression = self.logical_or()?;

        if *self.current() == Token::Assign {
            self.advance();
            let value = self.assignment()?;

            if matches!(
                &expression,
                Expr::Variable(_) | Expr::Member(_, _) | Expr::ComputedMember(_, _)
            ) {
                return Ok(Expr::Assign(Box::new(expression), Box::new(value)));
            }

            return Err(JsError::Syntax("Invalid assignment target".into()));
        }

        Ok(expression)
    }

    fn logical_or(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.logical_and()?;

        while *self.current() == Token::Or {
            let operator = self.advance();
            let right = self.logical_and()?;
            expression = Expr::Binary(Box::new(expression), operator, Box::new(right));
        }

        Ok(expression)
    }

    fn logical_and(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.equality()?;

        while *self.current() == Token::And {
            let operator = self.advance();
            let right = self.equality()?;
            expression = Expr::Binary(Box::new(expression), operator, Box::new(right));
        }

        Ok(expression)
    }

    fn equality(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.comparison()?;

        while matches!(
            self.current(),
            Token::Equal | Token::StrictEqual | Token::NotEqual | Token::StrictNotEqual
        ) {
            let operator = self.advance();
            let right = self.comparison()?;
            expression = Expr::Binary(Box::new(expression), operator, Box::new(right));
        }

        Ok(expression)
    }

    fn comparison(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.term()?;

        while matches!(
            self.current(),
            Token::Less | Token::LessEqual | Token::Greater | Token::GreaterEqual
        ) {
            let operator = self.advance();
            let right = self.term()?;
            expression = Expr::Binary(Box::new(expression), operator, Box::new(right));
        }

        Ok(expression)
    }

    fn term(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.factor()?;

        while matches!(self.current(), Token::Plus | Token::Minus) {
            let operator = self.advance();
            let right = self.factor()?;
            expression = Expr::Binary(Box::new(expression), operator, Box::new(right));
        }

        Ok(expression)
    }

    fn factor(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.unary()?;

        while matches!(self.current(), Token::Star | Token::Slash | Token::Percent) {
            let operator = self.advance();
            let right = self.unary()?;
            expression = Expr::Binary(Box::new(expression), operator, Box::new(right));
        }

        Ok(expression)
    }

    fn unary(&mut self) -> Result<Expr, JsError> {
        if matches!(self.current(), Token::Bang | Token::Minus | Token::Plus) {
            let operator = self.advance();
            return Ok(Expr::Unary(operator, Box::new(self.unary()?)));
        }

        self.call()
    }

    fn call(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.primary()?;

        loop {
            match self.current() {
                Token::LeftParen => {
                    self.advance();
                    let mut arguments = Vec::new();

                    if *self.current() != Token::RightParen {
                        loop {
                            arguments.push(self.expression()?);

                            if arguments.len() > 255 {
                                return Err(JsError::LimitExceeded("function arguments"));
                            }

                            if *self.current() != Token::Comma {
                                break;
                            }

                            self.advance();
                        }
                    }

                    self.consume(Token::RightParen)?;
                    expression = Expr::Call(Box::new(expression), arguments);
                }

                Token::Dot => {
                    self.advance();

                    let property = match self.advance() {
                        Token::Identifier(name) => name,
                        other => {
                            return Err(JsError::Syntax(format!(
                                "Expected property name after '.', found {other:?}"
                            )));
                        }
                    };

                    expression = Expr::Member(Box::new(expression), property);
                }

                Token::LeftBracket => {
                    self.advance();
                    let property = self.expression()?;
                    self.consume(Token::RightBracket)?;
                    expression = Expr::ComputedMember(Box::new(expression), Box::new(property));
                }

                _ => break,
            }
        }

        Ok(expression)
    }

    fn object_literal(&mut self) -> Result<Expr, JsError> {
        let mut properties = Vec::new();

        while *self.current() != Token::RightBrace {
            if *self.current() == Token::Eof {
                return Err(JsError::Syntax("Unterminated object literal".into()));
            }

            let key = match self.advance() {
                Token::Identifier(name) | Token::String(name) => name,
                Token::Number(value) => Value::Number(value).to_js_string(),
                Token::True => "true".into(),
                Token::False => "false".into(),
                Token::Null => "null".into(),
                Token::Undefined => "undefined".into(),
                Token::Let => "let".into(),
                Token::Const => "const".into(),
                Token::Var => "var".into(),
                Token::If => "if".into(),
                Token::Else => "else".into(),
                Token::While => "while".into(),
                Token::Function => "function".into(),
                Token::Return => "return".into(),
                other => {
                    return Err(JsError::Syntax(format!(
                        "Invalid object property name: {other:?}"
                    )));
                }
            };

            self.consume(Token::Colon)?;
            let value = self.expression()?;
            properties.push((key, value));

            if properties.len() > MAX_ARRAY_LENGTH {
                return Err(JsError::LimitExceeded("object properties"));
            }

            if *self.current() == Token::Comma {
                self.advance();

                if *self.current() == Token::RightBrace {
                    break;
                }
            } else {
                break;
            }
        }

        self.consume(Token::RightBrace)?;
        Ok(Expr::Object(properties))
    }

    fn array_literal(&mut self) -> Result<Expr, JsError> {
        let mut elements = Vec::new();

        while *self.current() != Token::RightBracket {
            if *self.current() == Token::Eof {
                return Err(JsError::Syntax("Unterminated array literal".into()));
            }

            let element = if *self.current() == Token::Ellipsis {
                self.advance();
                Expr::Spread(Box::new(self.expression()?))
            } else {
                self.expression()?
            };

            elements.push(element);

            if elements.len() > MAX_ARRAY_LENGTH {
                return Err(JsError::LimitExceeded("array length"));
            }

            if *self.current() == Token::Comma {
                self.advance();

                if *self.current() == Token::RightBracket {
                    break;
                }
            } else {
                break;
            }
        }

        self.consume(Token::RightBracket)?;
        Ok(Expr::Array(elements))
    }

    fn function_expression(&mut self) -> Result<Expr, JsError> {
        let name = match self.current() {
            Token::Identifier(name) => {
                let name = name.clone();
                self.advance();
                Some(name)
            }
            _ => None,
        };

        self.consume(Token::LeftParen)?;

        let mut parameters = Vec::new();

        if *self.current() != Token::RightParen {
            loop {
                let parameter = match self.advance() {
                    Token::Identifier(name) => name,
                    other => {
                        return Err(JsError::Syntax(format!(
                            "Expected parameter name, found {other:?}"
                        )));
                    }
                };

                if parameters.contains(&parameter) {
                    return Err(JsError::Syntax(format!(
                        "Duplicate parameter name: {parameter}"
                    )));
                }

                parameters.push(parameter);

                if parameters.len() > 255 {
                    return Err(JsError::LimitExceeded("function parameters"));
                }

                if *self.current() != Token::Comma {
                    break;
                }

                self.advance();
            }
        }

        self.consume(Token::RightParen)?;
        let body = self.block_contents()?;

        Ok(Expr::Function(name, parameters, body))
    }

    fn is_parenthesized_arrow(&self) -> bool {
        let mut cursor = self.position;

        if self.tokens.get(cursor) == Some(&Token::RightParen) {
            cursor += 1;
        } else {
            loop {
                if !matches!(self.tokens.get(cursor), Some(Token::Identifier(_))) {
                    return false;
                }

                cursor += 1;

                match self.tokens.get(cursor) {
                    Some(Token::Comma) => cursor += 1,
                    Some(Token::RightParen) => {
                        cursor += 1;
                        break;
                    }
                    _ => return false,
                }
            }
        }

        self.tokens.get(cursor) == Some(&Token::Arrow)
    }

    fn arrow_parameters(&mut self) -> Result<Vec<String>, JsError> {
        let mut parameters = Vec::new();

        if *self.current() != Token::RightParen {
            loop {
                let parameter = match self.advance() {
                    Token::Identifier(name) => name,
                    other => {
                        return Err(JsError::Syntax(format!(
                            "Expected arrow parameter, found {other:?}"
                        )));
                    }
                };

                if parameters.contains(&parameter) {
                    return Err(JsError::Syntax(format!(
                        "Duplicate arrow parameter: {parameter}"
                    )));
                }

                parameters.push(parameter);

                if parameters.len() > 255 {
                    return Err(JsError::LimitExceeded("function parameters"));
                }

                if *self.current() != Token::Comma {
                    break;
                }
                self.advance();
            }
        }

        self.consume(Token::RightParen)?;
        Ok(parameters)
    }

    fn arrow_function(&mut self, parameters: Vec<String>) -> Result<Expr, JsError> {
        self.consume(Token::Arrow)?;

        let body = if *self.current() == Token::LeftBrace {
            self.block_contents()?
        } else {
            vec![Stmt::Return(Some(self.assignment()?))]
        };

        Ok(Expr::Function(None, parameters, body))
    }

    fn primary(&mut self) -> Result<Expr, JsError> {
        match self.advance() {
            Token::Number(value) => Ok(Expr::Literal(Value::Number(value))),
            Token::String(value) => Ok(Expr::Literal(Value::String(value))),
            Token::True => Ok(Expr::Literal(Value::Boolean(true))),
            Token::False => Ok(Expr::Literal(Value::Boolean(false))),
            Token::Null => Ok(Expr::Literal(Value::Null)),
            Token::Undefined => Ok(Expr::Literal(Value::Undefined)),
            Token::Identifier(name) => {
                if *self.current() == Token::Arrow {
                    self.arrow_function(vec![name])
                } else {
                    Ok(Expr::Variable(name))
                }
            }
            Token::Function => self.function_expression(),

            Token::LeftParen => {
                if self.is_parenthesized_arrow() {
                    let parameters = self.arrow_parameters()?;
                    self.arrow_function(parameters)
                } else {
                    let expression = self.expression()?;
                    self.consume(Token::RightParen)?;
                    Ok(expression)
                }
            }

            Token::LeftBrace => self.object_literal(),
            Token::LeftBracket => self.array_literal(),

            other => Err(JsError::Syntax(format!("Unexpected token: {other:?}"))),
        }
    }
}

fn is_reserved_module_binding_identifier(name: &str) -> bool {
    matches!(
        name,
        "arguments"
            | "await"
            | "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "implements"
            | "import"
            | "in"
            | "instanceof"
            | "interface"
            | "let"
            | "new"
            | "null"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "static"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "undefined"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
            | "eval"
    )
}

fn register_module_local_binding(
    bindings: &mut Vec<String>,
    metadata: &mut Vec<ModuleLocalBinding>,
    name: &str,
    constant: bool,
) -> Result<(), JsError> {
    if is_reserved_module_binding_identifier(name) {
        return Err(JsError::Syntax(format!(
            "Reserved word cannot be used as a module binding: {name}"
        )));
    }

    if bindings.iter().any(|existing| existing == name) {
        return Err(JsError::Syntax(format!("Duplicate module binding: {name}")));
    }

    bindings.push(name.to_owned());
    metadata.push(ModuleLocalBinding {
        name: name.to_owned(),
        constant,
    });
    Ok(())
}

fn contains_module_level_return(statement: &Stmt) -> bool {
    match statement {
        Stmt::Return(_) => true,
        Stmt::Block(statements) => statements.iter().any(contains_module_level_return),
        Stmt::If(_, then_branch, else_branch) => {
            contains_module_level_return(then_branch)
                || else_branch
                    .as_deref()
                    .is_some_and(contains_module_level_return)
        }
        Stmt::While(_, body) => contains_module_level_return(body),
        // A function declaration establishes a new function boundary.
        Stmt::FunctionDeclaration(_, _, _) => false,
        // Return statements inside function expressions are also separate.
        Stmt::Expression(_) | Stmt::Declaration(_, _, _) | Stmt::VarDeclaration(_) => false,
    }
}

/// Parses static import/export declarations and validates module syntax.
///
/// This is a syntax-only operation. It does not fetch dependencies, link
/// imported bindings, or execute module code.
pub fn parse_module(source: &str) -> Result<ParsedModule, JsError> {
    let tokens = tokenize(source)?;
    let mut parser = Parser {
        tokens,
        position: 0,
    };

    parser.parse_module_program(source)
}

/// Source text returned by a host-controlled module loader.
///
/// `canonical_url` is the final URL after redirects, when applicable. The
/// module graph uses it as the module identity and as the base for imports
/// declared by this module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleSource {
    pub canonical_url: String,
    pub source: String,
}

/// Host-controlled resolution and loading of JavaScript modules.
///
/// Implementations own URL policy, filesystem access, network access,
/// redirects, security checks, and resource loading. The JavaScript
/// interpreter itself receives no network capability.
pub trait ModuleResolver {
    /// Resolve a module specifier relative to its referring module.
    ///
    /// The returned string must be a canonical module URL or identifier.
    fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, JsError>;

    /// Load source text for a previously resolved canonical module URL.
    ///
    /// The host must enforce `max_bytes` before buffering or returning the
    /// response. The graph independently checks the returned string length.
    fn load(&self, canonical_url: &str, max_bytes: usize) -> Result<String, JsError>;

    /// Load a module and report its final canonical URL after redirects.
    ///
    /// Existing resolvers remain compatible: by default, the requested
    /// canonical URL is retained. Browser hosts should override this method
    /// so relative imports use the final response URL.
    fn load_module(&self, canonical_url: &str, max_bytes: usize) -> Result<ModuleSource, JsError> {
        let source = self.load(canonical_url, max_bytes)?;
        Ok(ModuleSource {
            canonical_url: canonical_url.to_owned(),
            source,
        })
    }
}

/// Resource limits applied while constructing a module graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleGraphLimits {
    /// Maximum number of distinct modules in the graph.
    pub max_modules: usize,
    /// Maximum combined source size, measured in UTF-8 bytes.
    pub max_total_source_bytes: usize,
}

impl Default for ModuleGraphLimits {
    fn default() -> Self {
        Self {
            max_modules: 1024,
            max_total_source_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Identifies how a module depends on another module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModuleDependencyKind {
    Import,
    ReExport,
}

/// One resolved edge in the module dependency graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleDependency {
    /// Original import or re-export specifier.
    pub specifier: String,
    /// Canonical URL returned by the host resolver.
    pub resolved_url: String,
    /// Whether this edge came from an import or a re-export.
    pub kind: ModuleDependencyKind,
}

/// One parsed module and its resolved outgoing dependencies.
#[derive(Clone, Debug)]
pub struct ModuleRecord {
    canonical_url: String,
    parsed: ParsedModule,
    dependencies: Vec<ModuleDependency>,
}

impl ModuleRecord {
    /// Returns this module's canonical URL.
    pub fn canonical_url(&self) -> &str {
        &self.canonical_url
    }

    /// Returns the parsed module syntax and metadata.
    pub fn parsed_module(&self) -> &ParsedModule {
        &self.parsed
    }

    /// Returns dependencies in the order they were discovered.
    pub fn dependencies(&self) -> &[ModuleDependency] {
        &self.dependencies
    }
}

/// A deduplicated graph of parsed JavaScript modules.
///
/// Graph construction loads and parses dependencies but does not link
/// imported bindings or execute module bodies. Cycles are supported:
/// each canonical module URL is loaded at most once.
#[derive(Clone, Debug)]
pub struct ModuleGraph {
    entry_url: String,
    modules: HashMap<String, ModuleRecord>,
    load_order: Vec<String>,
}

fn canonicalize_module_redirect(
    url: &str,
    redirects: &HashMap<String, String>,
) -> Result<String, JsError> {
    let mut current = url.to_owned();
    let mut visited = HashSet::new();

    loop {
        if !visited.insert(current.clone()) {
            return Err(JsError::Reference(format!(
                "Circular module URL redirect involving '{current}'"
            )));
        }

        let Some(next) = redirects.get(&current) else {
            return Ok(current);
        };

        current = next.clone();
    }
}

impl ModuleGraph {
    /// Build a graph using the default resource limits.
    ///
    /// `entry_url` must already be a canonical URL supplied by the host.
    pub fn build(
        entry_url: impl Into<String>,
        resolver: &dyn ModuleResolver,
    ) -> Result<Self, JsError> {
        Self::build_with_limits(entry_url, resolver, ModuleGraphLimits::default())
    }

    /// Build a graph using explicit resource limits.
    pub fn build_with_limits(
        entry_url: impl Into<String>,
        resolver: &dyn ModuleResolver,
        limits: ModuleGraphLimits,
    ) -> Result<Self, JsError> {
        let requested_entry_url = entry_url.into();

        if requested_entry_url.trim().is_empty() {
            return Err(JsError::Syntax("Module entry URL cannot be empty".into()));
        }

        if limits.max_modules == 0 {
            return Err(JsError::LimitExceeded("module graph modules"));
        }

        let mut modules = HashMap::new();
        let mut load_order = Vec::new();
        let mut redirects: HashMap<String, String> = HashMap::new();

        // Iterative traversal avoids unbounded recursive graph walks.
        let mut pending = vec![requested_entry_url.clone()];
        let mut scheduled = HashSet::new();
        scheduled.insert(requested_entry_url.clone());

        let mut next_pending = 0;
        let mut total_source_bytes = 0usize;
        let mut resolution_cache: HashMap<(String, String), String> = HashMap::new();

        while next_pending < pending.len() {
            let requested_url = pending[next_pending].clone();
            next_pending += 1;

            let canonical_url = canonicalize_module_redirect(&requested_url, &redirects)?;

            if modules.contains_key(&canonical_url) {
                continue;
            }

            if modules.len() >= limits.max_modules {
                return Err(JsError::LimitExceeded("module graph modules"));
            }

            let remaining_source_bytes = limits
                .max_total_source_bytes
                .saturating_sub(total_source_bytes);
            let max_source_bytes = remaining_source_bytes.min(MAX_SOURCE_SIZE);

            let loaded = resolver
                .load_module(&canonical_url, max_source_bytes)
                .map_err(|error| match error {
                    JsError::LimitExceeded(limit) => JsError::LimitExceeded(limit),
                    other => JsError::Reference(format!(
                        "Failed to load module '{canonical_url}': {other}"
                    )),
                })?;

            let loaded_canonical_url = loaded.canonical_url;
            let source = loaded.source;

            if loaded_canonical_url.trim().is_empty() {
                return Err(JsError::Reference(format!(
                    "Module resolver returned an empty canonical URL for '{canonical_url}'"
                )));
            }

            // Verify the host honored the supplied byte budget.
            if source.len() > max_source_bytes {
                return Err(JsError::LimitExceeded("module graph source size"));
            }

            if loaded_canonical_url != canonical_url {
                redirects.insert(canonical_url.clone(), loaded_canonical_url.clone());
            }

            // Different requested URLs may redirect to the same module.
            // Keep only one record and execute that canonical module once.
            if modules.contains_key(&loaded_canonical_url) {
                continue;
            }

            let canonical_url = loaded_canonical_url;

            total_source_bytes = total_source_bytes
                .checked_add(source.len())
                .ok_or(JsError::LimitExceeded("module graph source size"))?;

            let parsed = parse_module(&source).map_err(|error| {
                JsError::Syntax(format!("Failed to parse module '{canonical_url}': {error}"))
            })?;

            let mut dependencies = Vec::new();

            // Resolve imports while preserving individual import edges.
            for import in parsed.imports() {
                let resolved_url = resolve_module_dependency(
                    resolver,
                    &canonical_url,
                    &import.specifier,
                    &mut resolution_cache,
                )?;

                dependencies.push(ModuleDependency {
                    specifier: import.specifier.clone(),
                    resolved_url: resolved_url.clone(),
                    kind: ModuleDependencyKind::Import,
                });

                if scheduled.insert(resolved_url.clone()) {
                    if scheduled.len() > limits.max_modules {
                        return Err(JsError::LimitExceeded("module graph modules"));
                    }
                    pending.push(resolved_url);
                }
            }

            // Re-exports also introduce module graph dependencies.
            for export in parsed.exports() {
                let Some(specifier) = &export.from else {
                    continue;
                };

                let resolved_url = resolve_module_dependency(
                    resolver,
                    &canonical_url,
                    specifier,
                    &mut resolution_cache,
                )?;

                dependencies.push(ModuleDependency {
                    specifier: specifier.clone(),
                    resolved_url: resolved_url.clone(),
                    kind: ModuleDependencyKind::ReExport,
                });

                if scheduled.insert(resolved_url.clone()) {
                    if scheduled.len() > limits.max_modules {
                        return Err(JsError::LimitExceeded("module graph modules"));
                    }
                    pending.push(resolved_url);
                }
            }

            load_order.push(canonical_url.clone());

            modules.insert(
                canonical_url.clone(),
                ModuleRecord {
                    canonical_url,
                    parsed,
                    dependencies,
                },
            );
        }

        // A dependency may have been discovered before its target's
        // redirect was known. Normalize every edge after graph construction.
        for record in modules.values_mut() {
            for dependency in &mut record.dependencies {
                dependency.resolved_url =
                    canonicalize_module_redirect(&dependency.resolved_url, &redirects)?;
            }
        }

        let entry_url = canonicalize_module_redirect(&requested_entry_url, &redirects)?;

        Ok(Self {
            entry_url,
            modules,
            load_order,
        })
    }

    /// Returns the canonical URL of the entry module.
    pub fn entry_url(&self) -> &str {
        &self.entry_url
    }

    /// Returns the number of distinct modules in this graph.
    pub fn len(&self) -> usize {
        self.modules.len()
    }

    /// Returns whether this graph contains no modules.
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    /// Finds a module by canonical URL.
    pub fn get(&self, canonical_url: &str) -> Option<&ModuleRecord> {
        self.modules.get(canonical_url)
    }

    /// Returns canonical URLs in graph discovery order.
    pub fn load_order(&self) -> &[String] {
        &self.load_order
    }

    /// Iterates over records in graph discovery order.
    pub fn modules_in_load_order(&self) -> impl Iterator<Item = &ModuleRecord> {
        self.load_order
            .iter()
            .filter_map(|url| self.modules.get(url))
    }
}

impl ModuleGraph {
    /// Link imports and exports without evaluating module bodies.
    pub fn link(&self) -> Result<LinkedModuleGraph, JsError> {
        ModuleLinker::link(self)
    }
}

/// A view of a binding cell shared by its defining and importing modules.
#[derive(Clone, Debug)]
pub struct LinkedBinding {
    binding: BindingRef,
    read_only: bool,
}

impl LinkedBinding {
    /// Read the current value, returning a reference error before initialization.
    pub fn read(&self) -> Result<Value, JsError> {
        let binding = self.binding.borrow();

        if !binding.initialized {
            return Err(JsError::Reference(
                "Cannot access an uninitialized module binding".into(),
            ));
        }

        Ok(binding.value.clone())
    }

    /// Initialize a binding cell exactly once.
    pub fn initialize(&self, value: Value) -> Result<(), JsError> {
        if self.read_only {
            return Err(JsError::Type(
                "This module binding view is read-only".into(),
            ));
        }

        let mut binding = self.binding.borrow_mut();

        if binding.initialized {
            return Err(JsError::Type(
                "Module binding has already been initialized".into(),
            ));
        }

        binding.value = value;
        binding.initialized = true;
        Ok(())
    }

    /// Assign to an initialized mutable local binding.
    pub fn write(&self, value: Value) -> Result<(), JsError> {
        if self.read_only {
            return Err(JsError::Type(
                "This module binding view is read-only".into(),
            ));
        }

        let mut binding = self.binding.borrow_mut();

        if !binding.initialized {
            return Err(JsError::Reference(
                "Cannot assign to an uninitialized module binding".into(),
            ));
        }

        if binding.constant {
            return Err(JsError::Type(
                "Assignment to constant module binding".into(),
            ));
        }

        binding.value = value;
        Ok(())
    }

    /// Returns whether this view prevents writes.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Returns whether the underlying declaration is constant.
    pub fn is_constant(&self) -> bool {
        self.binding.borrow().constant
    }

    /// Returns whether two views point to the same live binding cell.
    pub fn same_cell_as(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.binding, &other.binding)
    }
}

/// Read-only, live view of all exports from one linked JavaScript module.
#[derive(Debug)]
pub struct ModuleNamespaceValue {
    module_url: String,
    exports: HashMap<String, LinkedBinding>,
}

impl ModuleNamespaceValue {
    pub fn module_url(&self) -> &str {
        &self.module_url
    }

    pub fn export_names(&self) -> Vec<&str> {
        let mut names: Vec<_> = self.exports.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    /// Reads an export through its original live binding cell.
    pub fn get(&self, name: &str) -> Result<Value, JsError> {
        match self.exports.get(name) {
            Some(binding) => binding.read(),
            None => Ok(Value::Undefined),
        }
    }
}

/// Linked local, import, and export tables for one module.
#[derive(Clone, Debug)]
pub struct LinkedModuleEnvironment {
    canonical_url: String,
    locals: HashMap<String, LinkedBinding>,
    imports: HashMap<String, LinkedBinding>,
    exports: HashMap<String, LinkedBinding>,
    default_export_local_binding: Option<LinkedBinding>,
    body: Vec<ModuleBodyItem>,
}

impl LinkedModuleEnvironment {
    /// Returns this module's canonical URL.
    pub fn canonical_url(&self) -> &str {
        &self.canonical_url
    }

    /// Looks up a local declaration.
    pub fn local_binding(&self, name: &str) -> Option<&LinkedBinding> {
        self.locals.get(name)
    }

    /// Looks up an imported local name.
    pub fn imported_binding(&self, name: &str) -> Option<&LinkedBinding> {
        self.imports.get(name)
    }

    /// Looks up a name exported by this module.
    pub fn exported_binding(&self, name: &str) -> Option<&LinkedBinding> {
        self.exports.get(name)
    }

    /// Returns this module's local declaration views.
    pub fn local_bindings(&self) -> &HashMap<String, LinkedBinding> {
        &self.locals
    }

    /// Returns this module's imported binding views.
    pub fn imports(&self) -> &HashMap<String, LinkedBinding> {
        &self.imports
    }

    /// Returns this module's exported binding views.
    pub fn exports(&self) -> &HashMap<String, LinkedBinding> {
        &self.exports
    }

    /// Returns the initializer for an expression or anonymous default export.
    ///
    /// Named default function declarations use their ordinary local binding.
    pub fn default_export_local_binding(&self) -> Option<&LinkedBinding> {
        self.default_export_local_binding.as_ref()
    }

    fn runtime_scope(&self) -> Result<Scope, JsError> {
        let mut scope = HashMap::new();

        for (name, binding) in &self.locals {
            scope.insert(
                name.clone(),
                BindingView {
                    cell: binding.binding.clone(),
                    read_only: false,
                },
            );
        }

        for (name, binding) in &self.imports {
            if scope
                .insert(
                    name.clone(),
                    BindingView {
                        cell: binding.binding.clone(),
                        read_only: true,
                    },
                )
                .is_some()
            {
                return Err(JsError::Syntax(format!(
                    "Duplicate module scope binding: {name}"
                )));
            }
        }

        Ok(scope)
    }
}

/// A module graph with import and export binding relationships linked.
#[derive(Clone, Debug)]
pub struct LinkedModuleGraph {
    entry_url: String,
    modules: HashMap<String, LinkedModuleEnvironment>,
    evaluation_order: Vec<String>,
}

impl LinkedModuleGraph {
    /// Returns the entry module's canonical URL.
    pub fn entry_url(&self) -> &str {
        &self.entry_url
    }

    /// Returns the number of linked modules.
    pub fn len(&self) -> usize {
        self.modules.len()
    }

    /// Returns whether the linked graph contains no modules.
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    /// Looks up a linked module by canonical URL.
    pub fn module(&self, canonical_url: &str) -> Option<&LinkedModuleEnvironment> {
        self.modules.get(canonical_url)
    }

    /// Returns dependency-first module evaluation order.
    pub fn evaluation_order(&self) -> &[String] {
        &self.evaluation_order
    }
}

/// Creates live binding relationships and namespace objects for a parsed
/// module graph. Linking does not evaluate module source.
pub struct ModuleLinker;

impl ModuleLinker {
    /// Link all imports and exports in a module graph.
    pub fn link(graph: &ModuleGraph) -> Result<LinkedModuleGraph, JsError> {
        let mut local_cells: HashMap<String, HashMap<String, BindingRef>> = HashMap::new();
        let mut default_cells: HashMap<String, BindingRef> = HashMap::new();

        // Allocate every local cell before resolving imports. This permits
        // circular module dependencies to refer to uninitialized declarations.
        for record in graph.modules_in_load_order() {
            let mut cells = HashMap::new();

            for metadata in record.parsed_module().local_binding_metadata() {
                cells.insert(
                    metadata.name().to_owned(),
                    Rc::new(RefCell::new(Binding {
                        value: Value::Undefined,
                        constant: metadata.is_constant(),
                        initialized: false,
                    })),
                );
            }

            // Expressions and anonymous functions exported as default do not
            // have a source-level local name, so they receive a synthetic cell.
            let has_synthetic_default = record.parsed_module().exports().iter().any(|export| {
                export.exported_name == "default"
                    && export.from.is_none()
                    && export.local_name.is_none()
            });

            if has_synthetic_default {
                default_cells.insert(
                    record.canonical_url().to_owned(),
                    Rc::new(RefCell::new(Binding {
                        value: Value::Undefined,
                        constant: true,
                        initialized: false,
                    })),
                );
            }

            local_cells.insert(record.canonical_url().to_owned(), cells);
        }

        let mut modules = HashMap::new();

        // Construct the local views for every module first.
        for record in graph.modules_in_load_order() {
            let url = record.canonical_url();
            let cells = local_cells.get(url).ok_or_else(|| {
                JsError::Reference(format!("Missing local cells for module '{url}'"))
            })?;

            let locals = cells
                .iter()
                .map(|(name, binding)| {
                    (
                        name.clone(),
                        LinkedBinding {
                            binding: binding.clone(),
                            read_only: false,
                        },
                    )
                })
                .collect();

            let default_export_local_binding =
                default_cells.get(url).map(|binding| LinkedBinding {
                    binding: binding.clone(),
                    read_only: false,
                });

            modules.insert(
                url.to_owned(),
                LinkedModuleEnvironment {
                    canonical_url: url.to_owned(),
                    locals,
                    imports: HashMap::new(),
                    exports: HashMap::new(),
                    default_export_local_binding,
                    body: record.parsed.body.clone(),
                },
            );
        }

        // Namespace imports are deferred until every module's export table
        // has been constructed.
        let mut namespace_imports: Vec<(String, String, String)> = Vec::new();

        // Imported views point directly at the target module's binding cell.
        for record in graph.modules_in_load_order() {
            for import in record.parsed_module().imports() {
                let dependency_url = find_linker_dependency(
                    record,
                    &import.specifier,
                    &ModuleDependencyKind::Import,
                )?;

                for imported_binding in &import.bindings {
                    let (local_name, imported_name) = match imported_binding {
                        ModuleImportBinding::Default { local } => {
                            (local.clone(), "default".to_owned())
                        }
                        ModuleImportBinding::Named { imported, local } => {
                            (local.clone(), imported.clone())
                        }
                        ModuleImportBinding::Namespace { local } => {
                            namespace_imports.push((
                                record.canonical_url().to_owned(),
                                local.clone(),
                                dependency_url.clone(),
                            ));
                            continue;
                        }
                    };

                    let target = resolve_linker_binding(
                        graph,
                        &local_cells,
                        &default_cells,
                        &dependency_url,
                        &imported_name,
                        true,
                    )?;

                    let environment = modules.get_mut(record.canonical_url()).ok_or_else(|| {
                        JsError::Reference(format!(
                            "Missing linked environment for module '{}'",
                            record.canonical_url()
                        ))
                    })?;

                    environment.imports.insert(
                        local_name,
                        LinkedBinding {
                            binding: target,
                            read_only: true,
                        },
                    );
                }
            }
        }

        // Local exports and re-exports also point to original binding cells.
        for record in graph.modules_in_load_order() {
            for export in record.parsed_module().exports() {
                let target = if let Some(specifier) = &export.from {
                    let dependency_url =
                        find_linker_dependency(record, specifier, &ModuleDependencyKind::ReExport)?;

                    let imported_name = export.local_name.as_deref().ok_or_else(|| {
                        JsError::Syntax("Re-export is missing its source name".into())
                    })?;

                    resolve_linker_binding(
                        graph,
                        &local_cells,
                        &default_cells,
                        &dependency_url,
                        imported_name,
                        true,
                    )?
                } else if let Some(local_name) = &export.local_name {
                    resolve_linker_binding(
                        graph,
                        &local_cells,
                        &default_cells,
                        record.canonical_url(),
                        local_name,
                        false,
                    )?
                } else {
                    default_cells
                        .get(record.canonical_url())
                        .cloned()
                        .ok_or_else(|| {
                            JsError::Reference(format!(
                                "Missing synthetic default binding for module '{}'",
                                record.canonical_url()
                            ))
                        })?
                };

                let environment = modules.get_mut(record.canonical_url()).ok_or_else(|| {
                    JsError::Reference(format!(
                        "Missing linked environment for module '{}'",
                        record.canonical_url()
                    ))
                })?;

                environment.exports.insert(
                    export.exported_name.clone(),
                    LinkedBinding {
                        binding: target,
                        read_only: true,
                    },
                );
            }
        }

        // Create exactly one namespace object per module in this linked
        // graph. Multiple imports of the same module share its identity.
        let namespaces: HashMap<String, Rc<ModuleNamespaceValue>> = modules
            .iter()
            .map(|(url, environment)| {
                (
                    url.clone(),
                    Rc::new(ModuleNamespaceValue {
                        module_url: url.clone(),
                        exports: environment.exports.clone(),
                    }),
                )
            })
            .collect();

        // Namespace imports are immutable local bindings containing the
        // shared namespace object for their target module.
        for (importer_url, local_name, dependency_url) in namespace_imports {
            let namespace = namespaces.get(&dependency_url).cloned().ok_or_else(|| {
                JsError::Reference(format!(
                    "Missing namespace object for module '{dependency_url}'"
                ))
            })?;

            let environment = modules.get_mut(&importer_url).ok_or_else(|| {
                JsError::Reference(format!(
                    "Missing linked environment for module '{importer_url}'"
                ))
            })?;

            let binding = Rc::new(RefCell::new(Binding {
                value: Value::ModuleNamespace(namespace),
                constant: true,
                initialized: true,
            }));

            if environment
                .imports
                .insert(
                    local_name.clone(),
                    LinkedBinding {
                        binding,
                        read_only: true,
                    },
                )
                .is_some()
            {
                return Err(JsError::Syntax(format!(
                    "Duplicate namespace import binding: {local_name}"
                )));
            }
        }

        let evaluation_order = module_evaluation_order(graph)?;

        Ok(LinkedModuleGraph {
            entry_url: graph.entry_url().to_owned(),
            modules,
            evaluation_order,
        })
    }
}

fn module_evaluation_order(graph: &ModuleGraph) -> Result<Vec<String>, JsError> {
    let entry = graph.entry_url().to_owned();
    let mut states: HashMap<String, u8> = HashMap::new();
    let mut stack = vec![(entry, false)];
    let mut order = Vec::with_capacity(graph.len());

    while let Some((url, expanded)) = stack.pop() {
        if expanded {
            if states.get(&url) == Some(&1) {
                states.insert(url.clone(), 2);
                order.push(url);
            }
            continue;
        }

        match states.get(&url) {
            Some(1) | Some(2) => continue,
            _ => {}
        }

        let record = graph.get(&url).ok_or_else(|| {
            JsError::Reference(format!(
                "Module '{url}' is not present while computing evaluation order"
            ))
        })?;

        states.insert(url.clone(), 1);
        stack.push((url, true));

        for dependency in record.dependencies().iter().rev() {
            if !states.contains_key(&dependency.resolved_url) {
                stack.push((dependency.resolved_url.clone(), false));
            }
        }
    }

    if order.len() != graph.len() {
        return Err(JsError::Reference(
            "Module graph contains modules unreachable from its entry".into(),
        ));
    }

    Ok(order)
}

fn find_linker_dependency(
    record: &ModuleRecord,
    specifier: &str,
    expected_kind: &ModuleDependencyKind,
) -> Result<String, JsError> {
    record
        .dependencies()
        .iter()
        .find(|dependency| dependency.specifier == specifier && &dependency.kind == expected_kind)
        .map(|dependency| dependency.resolved_url.clone())
        .ok_or_else(|| {
            JsError::Reference(format!(
                "Missing resolved dependency '{specifier}' from module '{}'",
                record.canonical_url()
            ))
        })
}

/// Resolve an export or local name to its original binding cell.
///
/// The iterative traversal avoids recursive Rust calls on long re-export chains.
fn resolve_linker_binding(
    graph: &ModuleGraph,
    local_cells: &HashMap<String, HashMap<String, BindingRef>>,
    default_cells: &HashMap<String, BindingRef>,
    start_url: &str,
    start_name: &str,
    start_as_export: bool,
) -> Result<BindingRef, JsError> {
    let mut current_url = start_url.to_owned();
    let mut current_name = start_name.to_owned();
    let mut resolving_export = start_as_export;
    let mut visited: HashSet<(String, String, bool)> = HashSet::new();

    loop {
        if !visited.insert((current_url.clone(), current_name.clone(), resolving_export)) {
            return Err(JsError::Reference(format!(
                "Circular module binding resolution for '{current_name}' in '{current_url}'"
            )));
        }

        let record = graph.get(&current_url).ok_or_else(|| {
            JsError::Reference(format!(
                "Module '{current_url}' is not present in the module graph"
            ))
        })?;

        if resolving_export {
            let export = record
                .parsed_module()
                .exports()
                .iter()
                .find(|export| export.exported_name == current_name)
                .ok_or_else(|| {
                    JsError::Reference(format!(
                        "Module '{current_url}' does not export '{current_name}'"
                    ))
                })?;

            if let Some(specifier) = export.from.clone() {
                let source_name = export.local_name.clone().ok_or_else(|| {
                    JsError::Syntax("Re-export is missing its source name".into())
                })?;

                let next_url =
                    find_linker_dependency(record, &specifier, &ModuleDependencyKind::ReExport)?;

                current_url = next_url;
                current_name = source_name;
                resolving_export = true;
                continue;
            }

            if let Some(local_name) = export.local_name.clone() {
                current_name = local_name;
                resolving_export = false;
                continue;
            }

            return default_cells.get(&current_url).cloned().ok_or_else(|| {
                JsError::Reference(format!(
                    "Module '{current_url}' has no default binding cell"
                ))
            });
        }

        if let Some(binding) = local_cells
            .get(&current_url)
            .and_then(|bindings| bindings.get(&current_name))
        {
            return Ok(binding.clone());
        }

        // An exported local name may refer to an imported binding.
        let imported = record.parsed_module().imports().iter().find_map(|import| {
            import
                .bindings
                .iter()
                .find(|binding| binding.local_name() == current_name)
                .map(|binding| (import.specifier.clone(), binding.clone()))
        });

        let Some((specifier, imported_binding)) = imported else {
            return Err(JsError::Reference(format!(
                "Module '{current_url}' has no local or imported binding named '{current_name}'"
            )));
        };

        let imported_name = match imported_binding {
            ModuleImportBinding::Default { .. } => "default".to_owned(),
            ModuleImportBinding::Named { imported, .. } => imported,
            ModuleImportBinding::Namespace { .. } => {
                return Err(JsError::Unsupported(
                    "Namespace imports are not yet supported by the module linker".into(),
                ));
            }
        };

        current_url = find_linker_dependency(record, &specifier, &ModuleDependencyKind::Import)?;
        current_name = imported_name;
        resolving_export = true;
    }
}

fn resolve_module_dependency(
    resolver: &dyn ModuleResolver,
    referrer: &str,
    specifier: &str,
    cache: &mut HashMap<(String, String), String>,
) -> Result<String, JsError> {
    let key = (referrer.to_owned(), specifier.to_owned());

    if let Some(cached) = cache.get(&key) {
        return Ok(cached.clone());
    }

    let resolved = resolver.resolve(referrer, specifier).map_err(|error| {
        JsError::Reference(format!(
            "Failed to resolve module specifier '{specifier}' from '{referrer}': {error}"
        ))
    })?;

    if resolved.trim().is_empty() {
        return Err(JsError::Syntax(format!(
            "Resolver returned an empty URL for module specifier '{specifier}'"
        )));
    }

    cache.insert(key, resolved.clone());
    Ok(resolved)
}

#[derive(Clone, Debug)]
struct Binding {
    value: Value,
    constant: bool,
    initialized: bool,
}

enum Completion {
    Normal(Value),
    Return(Value),
}

enum AssignmentTarget {
    Binding(BindingView),
    Property(Value, String),
}

pub struct Runtime {
    globals: HashMap<String, BindingRef>,
    // Local scopes are shared by binding cells when closures capture them.
    scopes: Vec<Scope>,
    instruction_limit: usize,
    call_depth_limit: usize,
    scope_depth_limit: usize,
    binding_limit: usize,
    object_property_limit: usize,
    call_depth: usize,
}

/// Restricted access to the active runtime while a trusted host callback runs.
///
/// The context intentionally exposes function invocation rather than mutable
/// runtime internals. Nested calls consume the originating script's budget.
pub struct CallContext<'a> {
    runtime: &'a mut Runtime,
    budget: &'a mut usize,
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Runtime {
    pub fn new() -> Self {
        Self {
            globals: HashMap::new(),
            scopes: Vec::new(),
            instruction_limit: 100_000,
            call_depth_limit: 128,
            scope_depth_limit: 256,
            binding_limit: 100_000,
            object_property_limit: 10_000,
            call_depth: 0,
        }
    }

    pub fn with_instruction_limit(mut self, limit: usize) -> Self {
        self.instruction_limit = limit;
        self
    }

    pub fn with_call_depth_limit(mut self, limit: usize) -> Self {
        self.call_depth_limit = limit;
        self
    }

    pub fn with_scope_depth_limit(mut self, limit: usize) -> Self {
        self.scope_depth_limit = limit;
        self
    }

    pub fn with_binding_limit(mut self, limit: usize) -> Self {
        self.binding_limit = limit;
        self
    }

    pub fn with_object_property_limit(mut self, limit: usize) -> Self {
        self.object_property_limit = limit;
        self
    }

    /// Registers a trusted host callback as an immutable global function.
    ///
    /// Only callbacks explicitly registered by the embedding application are
    /// visible to scripts. Host callbacks should be bounded and avoid panicking.
    pub fn register_native_function<F>(
        &mut self,
        name: impl Into<String>,
        callback: F,
    ) -> Result<(), JsError>
    where
        F: Fn(&[Value]) -> Result<Value, JsError> + 'static,
    {
        let name = name.into();

        if !is_valid_native_name(&name) {
            return Err(JsError::Syntax(format!(
                "Invalid native function name: {name}"
            )));
        }

        if self.globals.contains_key(&name) {
            return Err(JsError::Syntax(format!(
                "Identifier '{name}' has already been declared"
            )));
        }

        if self.globals.len() >= self.binding_limit {
            return Err(JsError::LimitExceeded("bindings per scope"));
        }

        let value = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: name.clone(),
            kind: NativeFunctionKind::Host(Rc::new(callback)),
        }));

        self.globals.insert(
            name,
            Rc::new(RefCell::new(Binding {
                value,
                constant: true,

                initialized: true,
            })),
        );

        Ok(())
    }

    /// Registers a host callback that may invoke interpreted JavaScript.
    ///
    /// The callback receives a restricted context. Calls through that context
    /// share this runtime's active instruction budget and call-depth limits.
    pub fn register_native_function_with_context<F>(
        &mut self,
        name: impl Into<String>,
        callback: F,
    ) -> Result<(), JsError>
    where
        F: for<'a> Fn(&[Value], &mut CallContext<'a>) -> Result<Value, JsError> + 'static,
    {
        let name = name.into();

        if !is_valid_native_name(&name) {
            return Err(JsError::Syntax(format!(
                "Invalid native function name: {name}"
            )));
        }

        if self.globals.contains_key(&name) {
            return Err(JsError::Syntax(format!(
                "Identifier '{name}' has already been declared"
            )));
        }

        if self.globals.len() >= self.binding_limit {
            return Err(JsError::LimitExceeded("bindings per scope"));
        }

        let value = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: name.clone(),
            kind: NativeFunctionKind::HostWithContext(Rc::new(callback)),
        }));

        self.globals.insert(
            name,
            Rc::new(RefCell::new(Binding {
                value,
                constant: true,

                initialized: true,
            })),
        );

        Ok(())
    }

    /// Registers an opaque host object as an immutable global binding.
    pub fn register_host_object(
        &mut self,
        name: impl Into<String>,
        object: Rc<dyn HostObject>,
    ) -> Result<(), JsError> {
        let name = name.into();

        if !is_valid_native_name(&name) {
            return Err(JsError::Syntax(format!("Invalid host object name: {name}")));
        }

        if self.globals.contains_key(&name) {
            return Err(JsError::Syntax(format!(
                "Identifier '{name}' has already been declared"
            )));
        }

        if self.globals.len() >= self.binding_limit {
            return Err(JsError::LimitExceeded("bindings per scope"));
        }

        self.globals.insert(
            name,
            Rc::new(RefCell::new(Binding {
                value: Value::HostObject(object),
                constant: true,

                initialized: true,
            })),
        );

        Ok(())
    }

    pub fn get_global(&self, name: &str) -> Option<Value> {
        self.globals
            .get(name)
            .map(|binding| binding.borrow().value.clone())
    }

    fn declare(&mut self, name: &str, value: Value, constant: bool) -> Result<(), JsError> {
        let binding_limit = self.binding_limit;
        let cell = Rc::new(RefCell::new(Binding {
            value,
            constant,
            initialized: true,
        }));

        if let Some(scope) = self.scopes.last_mut() {
            if scope.contains_key(name) {
                return Err(JsError::Syntax(format!(
                    "Identifier '{name}' has already been declared"
                )));
            }

            if scope.len() >= binding_limit {
                return Err(JsError::LimitExceeded("bindings per scope"));
            }

            scope.insert(
                name.to_owned(),
                BindingView {
                    cell,
                    read_only: false,
                },
            );
        } else {
            if self.globals.contains_key(name) {
                return Err(JsError::Syntax(format!(
                    "Identifier '{name}' has already been declared"
                )));
            }

            if self.globals.len() >= binding_limit {
                return Err(JsError::LimitExceeded("bindings per scope"));
            }

            self.globals.insert(name.to_owned(), cell);
        }

        Ok(())
    }

    fn initialize_or_declare(
        &mut self,
        name: &str,
        value: Value,
        constant: bool,
    ) -> Result<(), JsError> {
        let existing = self
            .scopes
            .last()
            .and_then(|scope| scope.get(name))
            .cloned();

        let Some(view) = existing else {
            return self.declare(name, value, constant);
        };

        if view.read_only {
            return Err(JsError::Type(
                "Cannot initialize an imported binding".into(),
            ));
        }

        let mut binding = view.cell.borrow_mut();

        if binding.initialized {
            return Err(JsError::Syntax(format!(
                "Identifier '{name}' has already been initialized"
            )));
        }

        if binding.constant != constant {
            return Err(JsError::Syntax(format!(
                "Declaration mutability mismatch for '{name}'"
            )));
        }

        binding.value = value;
        binding.initialized = true;
        Ok(())
    }

    fn declare_var(&mut self, name: &str, value: Option<Value>) -> Result<(), JsError> {
        // Initial implementation: reuse a binding in the current scope.
        // Function-wide hoisting across nested blocks is not implemented yet.
        let existing = if let Some(scope) = self.scopes.last() {
            scope.get(name).cloned()
        } else {
            self.globals.get(name).map(|cell| BindingView {
                cell: cell.clone(),
                read_only: false,
            })
        };

        if let Some(view) = existing {
            if view.read_only {
                return Err(JsError::Type(
                    "Cannot redeclare an imported binding with var".into(),
                ));
            }

            let mut binding = view.cell.borrow_mut();

            if binding.constant {
                return Err(JsError::Syntax(format!(
                    "Identifier '{name}' has already been declared"
                )));
            }

            if let Some(value) = value {
                binding.value = value;
                binding.initialized = true;
            }

            return Ok(());
        }

        self.declare(name, value.unwrap_or(Value::Undefined), false)
    }

    fn find_binding(&self, name: &str) -> Option<BindingView> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned())
            .or_else(|| {
                self.globals.get(name).map(|cell| BindingView {
                    cell: cell.clone(),
                    read_only: false,
                })
            })
    }

    fn read_binding(view: &BindingView) -> Result<Value, JsError> {
        let binding = view.cell.borrow();

        if !binding.initialized {
            return Err(JsError::Reference(
                "Cannot access an uninitialized binding".into(),
            ));
        }

        Ok(binding.value.clone())
    }

    /// Invoke a callable value from trusted embedding code.
    ///
    /// The invocation receives a fresh instruction budget and uses the
    /// runtime's normal call-depth and scope-depth safeguards.
    pub fn call_value(&mut self, callee: Value, arguments: Vec<Value>) -> Result<Value, JsError> {
        let mut budget = self.instruction_limit;

        match callee {
            Value::Function(function) => self.call_function(function, arguments, &mut budget),
            Value::NativeFunction(function) => {
                call_native_function(function, arguments, self, &mut budget)
            }
            _ => Err(JsError::Type("Value is not callable".into())),
        }
    }

    pub fn evaluate(&mut self, source: &str) -> Result<Value, JsError> {
        let mut budget = self.instruction_limit;
        self.evaluate_with_budget(source, &mut budget)
    }

    /// Evaluate a module body in an isolated top-level lexical scope.
    ///
    /// Closures retain captured module bindings after evaluation completes.
    /// This does not yet implement module linking, imports, exports, or
    /// the complete ECMAScript module semantics.
    pub fn evaluate_module(&mut self, source: &str) -> Result<Value, JsError> {
        let mut budget = self.instruction_limit;

        let tokens = tokenize(source)?;
        let mut parser = Parser {
            tokens,
            position: 0,
        };
        let statements = parser.parse_program()?;

        if self.scopes.len() >= self.scope_depth_limit {
            return Err(JsError::LimitExceeded("scope depth"));
        }

        self.scopes.push(HashMap::new());

        let execution = self.execute_statements(&statements, &mut budget);
        self.scopes.pop();

        match execution? {
            Completion::Normal(value) => Ok(value),
            Completion::Return(_) => Err(JsError::Syntax("return outside function".into())),
        }
    }

    /// Link and execute a complete module graph.
    ///
    /// The returned graph retains live exported bindings after evaluation.
    /// Each module is evaluated once, in dependency-first order.
    pub fn evaluate_module_graph(
        &mut self,
        graph: &ModuleGraph,
    ) -> Result<LinkedModuleGraph, JsError> {
        let linked = graph.link()?;
        self.evaluate_linked_module_graph(&linked)?;
        Ok(linked)
    }

    /// Execute an already linked module graph.
    ///
    /// Top-level functions are initialized across the graph before any module
    /// body executes. Each module then runs in its own lexical scope.
    pub fn evaluate_linked_module_graph(
        &mut self,
        linked: &LinkedModuleGraph,
    ) -> Result<(), JsError> {
        // Module execution must not inherit a caller's lexical locals. Restore
        // the caller's scopes even when parsing, instantiation, or execution fails.
        let previous_scopes = std::mem::take(&mut self.scopes);

        let execution = (|| {
            if self.scope_depth_limit == 0 {
                return Err(JsError::LimitExceeded("scope depth"));
            }

            let mut module_scopes: HashMap<String, Scope> =
                HashMap::with_capacity(linked.modules.len());

            for (url, environment) in &linked.modules {
                let scope = environment.runtime_scope()?;

                if scope.len() > self.binding_limit {
                    return Err(JsError::LimitExceeded("bindings per scope"));
                }

                module_scopes.insert(url.clone(), scope);
            }

            // ECMAScript module instantiation initializes top-level function
            // declarations before evaluation starts anywhere in the graph.
            for url in &linked.evaluation_order {
                let environment = linked.module(url).ok_or_else(|| {
                    JsError::Reference(format!("Missing linked module environment for '{url}'"))
                })?;

                let scope = module_scopes.get(url).ok_or_else(|| {
                    JsError::Reference(format!("Missing runtime scope for linked module '{url}'"))
                })?;

                for item in &environment.body {
                    let ModuleBodyItem::Statement(Stmt::FunctionDeclaration(
                        name,
                        parameters,
                        body,
                    )) = item
                    else {
                        continue;
                    };

                    let view = scope.get(name).ok_or_else(|| {
                        JsError::Reference(format!(
                            "Function declaration '{name}' has no module binding"
                        ))
                    })?;

                    if view.read_only {
                        return Err(JsError::Type(format!(
                            "Function declaration '{name}' conflicts with an imported binding"
                        )));
                    }

                    let mut cell = view.cell.borrow_mut();

                    if cell.initialized {
                        return Err(JsError::Syntax(format!(
                            "Function binding '{name}' was already initialized"
                        )));
                    }

                    cell.value = Value::Function(Rc::new(FunctionValue {
                        name: name.clone(),
                        parameters: parameters.clone(),
                        body: body.clone(),
                        closure: vec![scope.clone()],
                    }));
                    cell.initialized = true;
                }
            }

            // Anonymous default function declarations are hoisted too.
            // Their synthetic default cell must be ready before any module
            // body runs, including bodies in the same cyclic dependency set.
            for url in &linked.evaluation_order {
                let environment = linked.module(url).ok_or_else(|| {
                    JsError::Reference(format!("Missing linked module environment for '{url}'"))
                })?;

                let scope = module_scopes.get(url).ok_or_else(|| {
                    JsError::Reference(format!("Missing runtime scope for linked module '{url}'"))
                })?;

                for item in &environment.body {
                    let ModuleBodyItem::DefaultFunction(Expr::Function(name, parameters, body)) =
                        item
                    else {
                        if matches!(item, ModuleBodyItem::DefaultFunction(_)) {
                            return Err(JsError::Syntax(
                                "Invalid anonymous default function representation".into(),
                            ));
                        }
                        continue;
                    };

                    let default_binding =
                        environment.default_export_local_binding().ok_or_else(|| {
                            JsError::Reference(format!(
                                "Module '{url}' has no synthetic default binding"
                            ))
                        })?;

                    let mut cell = default_binding.binding.borrow_mut();

                    if cell.initialized {
                        return Err(JsError::Syntax(format!(
                            "Default function binding in '{url}' was already initialized"
                        )));
                    }

                    cell.value = Value::Function(Rc::new(FunctionValue {
                        name: name.clone().unwrap_or_default(),
                        parameters: parameters.clone(),
                        body: body.clone(),
                        closure: vec![scope.clone()],
                    }));
                    cell.initialized = true;
                }
            }

            let mut budget = self.instruction_limit;
            let mut entry_result = Value::Undefined;

            for url in &linked.evaluation_order {
                let environment = linked.module(url).ok_or_else(|| {
                    JsError::Reference(format!("Missing linked module environment for '{url}'"))
                })?;

                let scope = module_scopes.get(url).ok_or_else(|| {
                    JsError::Reference(format!("Missing runtime scope for linked module '{url}'"))
                })?;

                self.scopes = vec![scope.clone()];
                let mut last_value = Value::Undefined;

                for item in &environment.body {
                    match item {
                        // Already initialized during graph-wide instantiation.
                        ModuleBodyItem::Statement(Stmt::FunctionDeclaration(_, _, _)) => {}

                        ModuleBodyItem::Statement(statement) => {
                            match self.execute(statement, &mut budget)? {
                                Completion::Normal(value) => last_value = value,
                                Completion::Return(_) => {
                                    return Err(JsError::Syntax(
                                        "Return statement is not allowed at module top level"
                                            .into(),
                                    ));
                                }
                            }
                        }

                        // Already initialized during module instantiation.
                        ModuleBodyItem::DefaultFunction(_) => {}

                        ModuleBodyItem::DefaultExport(expression) => {
                            let value = self.eval(expression, &mut budget)?;
                            let default_binding =
                                environment.default_export_local_binding().ok_or_else(|| {
                                    JsError::Reference(format!(
                                        "Module '{url}' has no synthetic default binding"
                                    ))
                                })?;

                            default_binding.initialize(value.clone())?;
                            last_value = value;
                        }
                    }
                }

                if url == linked.entry_url() {
                    entry_result = last_value;
                }
            }

            // Keep the entry completion available to callers inspecting the
            // execution result in a debugger; the graph API returns bindings.
            let _ = entry_result;
            Ok(())
        })();

        self.scopes = previous_scopes;
        execution
    }

    fn evaluate_with_budget(&mut self, source: &str, budget: &mut usize) -> Result<Value, JsError> {
        let tokens = tokenize(source)?;
        let mut parser = Parser {
            tokens,
            position: 0,
        };

        let statements = parser.parse_program()?;

        match self.execute_statements(&statements, budget)? {
            Completion::Normal(value) => Ok(value),
            Completion::Return(_) => Err(JsError::Syntax("return outside function".into())),
        }
    }

    fn tick(budget: &mut usize) -> Result<(), JsError> {
        if *budget == 0 {
            return Err(JsError::LimitExceeded("instruction count"));
        }

        *budget -= 1;
        Ok(())
    }

    fn execute_statements(
        &mut self,
        statements: &[Stmt],
        budget: &mut usize,
    ) -> Result<Completion, JsError> {
        let mut last = Value::Undefined;

        for statement in statements {
            match self.execute(statement, budget)? {
                Completion::Normal(value) => last = value,
                completion @ Completion::Return(_) => return Ok(completion),
            }
        }

        Ok(Completion::Normal(last))
    }

    fn execute(&mut self, statement: &Stmt, budget: &mut usize) -> Result<Completion, JsError> {
        Self::tick(budget)?;

        match statement {
            Stmt::Expression(expression) => Ok(Completion::Normal(self.eval(expression, budget)?)),

            Stmt::Declaration(name, expression, constant) => {
                let value = self.eval(expression, budget)?;
                self.initialize_or_declare(name, value.clone(), *constant)?;
                Ok(Completion::Normal(value))
            }

            Stmt::VarDeclaration(declarations) => {
                for (name, initializer) in declarations {
                    let value = match initializer {
                        Some(expression) => Some(self.eval(expression, budget)?),
                        None => None,
                    };

                    self.declare_var(name, value)?;
                }

                Ok(Completion::Normal(Value::Undefined))
            }

            Stmt::Block(statements) => {
                if self.scopes.len() >= self.scope_depth_limit {
                    return Err(JsError::LimitExceeded("scope depth"));
                }

                self.scopes.push(HashMap::new());
                let result = self.execute_statements(statements, budget);
                self.scopes.pop();
                result
            }

            Stmt::If(condition, then_branch, else_branch) => {
                if self.eval(condition, budget)?.is_truthy() {
                    self.execute(then_branch, budget)
                } else if let Some(branch) = else_branch {
                    self.execute(branch, budget)
                } else {
                    Ok(Completion::Normal(Value::Undefined))
                }
            }

            Stmt::While(condition, body) => {
                let mut last = Value::Undefined;
                let mut iterations = 0usize;

                while self.eval(condition, budget)?.is_truthy() {
                    match self.execute(body, budget)? {
                        Completion::Normal(value) => last = value,
                        completion @ Completion::Return(_) => return Ok(completion),
                    }

                    iterations += 1;

                    if iterations > self.instruction_limit {
                        return Err(JsError::LimitExceeded("loop iterations"));
                    }
                }

                Ok(Completion::Normal(last))
            }

            Stmt::FunctionDeclaration(name, parameters, body) => {
                let function = Rc::new(FunctionValue {
                    name: name.clone(),
                    parameters: parameters.clone(),
                    body: body.clone(),
                    closure: self.scopes.clone(),
                });

                let value = Value::Function(function);
                self.declare(name, value.clone(), false)?;
                Ok(Completion::Normal(value))
            }

            Stmt::Return(expression) => {
                let value = match expression {
                    Some(expression) => self.eval(expression, budget)?,
                    None => Value::Undefined,
                };

                Ok(Completion::Return(value))
            }
        }
    }

    fn call_function(
        &mut self,
        function: Rc<FunctionValue>,
        arguments: Vec<Value>,
        budget: &mut usize,
    ) -> Result<Value, JsError> {
        if self.call_depth >= self.call_depth_limit {
            return Err(JsError::LimitExceeded("call depth"));
        }

        if function.closure.len().saturating_add(1) > self.scope_depth_limit {
            return Err(JsError::LimitExceeded("scope depth"));
        }

        let previous_scopes = std::mem::replace(&mut self.scopes, function.closure.clone());
        let previous_call_depth = self.call_depth;
        let binding_limit = self.binding_limit;

        self.call_depth = previous_call_depth.saturating_add(1);
        self.scopes.push(HashMap::new());

        // All fallible setup and execution happen inside this closure.
        let result = (|| {
            if !function.name.is_empty() {
                let self_value = Value::Function(function.clone());
                self.declare(&function.name, self_value, false)?;
            }

            for (index, parameter) in function.parameters.iter().enumerate() {
                let value = arguments.get(index).cloned().unwrap_or(Value::Undefined);
                let scope = self
                    .scopes
                    .last_mut()
                    .expect("function activation scope exists");

                if !scope.contains_key(parameter) && scope.len() >= binding_limit {
                    return Err(JsError::LimitExceeded("bindings per scope"));
                }

                scope.insert(
                    parameter.clone(),
                    BindingView {
                        cell: Rc::new(RefCell::new(Binding {
                            value,
                            constant: false,
                            initialized: true,
                        })),
                        read_only: false,
                    },
                );
            }

            self.execute_statements(&function.body, budget)
        })();

        self.call_depth = previous_call_depth;
        self.scopes = previous_scopes;

        match result? {
            Completion::Normal(_) => Ok(Value::Undefined),
            Completion::Return(value) => Ok(value),
        }
    }

    fn resolve_assignment_target(
        &mut self,
        target: &Expr,
        budget: &mut usize,
    ) -> Result<AssignmentTarget, JsError> {
        match target {
            Expr::Variable(name) => {
                let binding = self
                    .find_binding(name)
                    .ok_or_else(|| JsError::Reference(format!("{name} is not defined")))?;

                Ok(AssignmentTarget::Binding(binding))
            }

            Expr::Member(object, property) => {
                let object = self.eval(object, budget)?;
                Ok(AssignmentTarget::Property(object, property.clone()))
            }

            Expr::ComputedMember(object, property) => {
                let object = self.eval(object, budget)?;
                let property = self.eval(property, budget)?.to_js_string();
                Ok(AssignmentTarget::Property(object, property))
            }

            _ => Err(JsError::Syntax("Invalid assignment target".into())),
        }
    }

    fn eval(&mut self, expression: &Expr, budget: &mut usize) -> Result<Value, JsError> {
        Self::tick(budget)?;

        match expression {
            Expr::Literal(value) => Ok(value.clone()),

            Expr::Object(properties) => {
                let object = Rc::new(RefCell::new(ObjectValue {
                    properties: HashMap::new(),
                }));

                for (key, expression) in properties {
                    let value = self.eval(expression, budget)?;
                    let mut object = object.borrow_mut();

                    if !object.properties.contains_key(key)
                        && object.properties.len() >= self.object_property_limit
                    {
                        return Err(JsError::LimitExceeded("object properties"));
                    }

                    object.properties.insert(key.clone(), value);
                }

                Ok(Value::Object(object))
            }

            Expr::Array(elements) => {
                let mut values = Vec::with_capacity(elements.len());

                for expression in elements {
                    match expression {
                        Expr::Spread(spread_expression) => {
                            match self.eval(spread_expression, budget)? {
                                Value::Array(array) => {
                                    let spread_values = array.elements.borrow();
                                    if values.len().saturating_add(spread_values.len())
                                        > MAX_ARRAY_LENGTH
                                    {
                                        return Err(JsError::LimitExceeded("array length"));
                                    }
                                    values.extend(spread_values.iter().cloned());
                                }
                                Value::String(string) => {
                                    let remaining = MAX_ARRAY_LENGTH.saturating_sub(values.len());
                                    if string.chars().count() > remaining {
                                        return Err(JsError::LimitExceeded("array length"));
                                    }
                                    values.extend(
                                        string
                                            .chars()
                                            .map(|character| Value::String(character.to_string())),
                                    );
                                }
                                Value::HostObject(host) => {
                                    let Some(spread_values) = host.iterable_values()? else {
                                        return Err(JsError::Type(
                                            "Host object is not iterable".into(),
                                        ));
                                    };

                                    if values.len().saturating_add(spread_values.len())
                                        > MAX_ARRAY_LENGTH
                                    {
                                        return Err(JsError::LimitExceeded("array length"));
                                    }

                                    values.extend(spread_values);
                                }
                                other => {
                                    return Err(JsError::Type(format!(
                                        "Value is not iterable: {}",
                                        other.to_js_string()
                                    )));
                                }
                            }
                        }
                        other => {
                            values.push(self.eval(other, budget)?);
                        }
                    }

                    if values.len() > MAX_ARRAY_LENGTH {
                        return Err(JsError::LimitExceeded("array length"));
                    }
                }

                Ok(Value::Array(Rc::new(ArrayValue {
                    elements: RefCell::new(values),
                    properties: RefCell::new(HashMap::new()),
                })))
            }

            Expr::Spread(_) => Err(JsError::Syntax(
                "Spread is only valid in array literals".into(),
            )),

            Expr::Function(name, parameters, body) => Ok(Value::Function(Rc::new(FunctionValue {
                name: name.clone().unwrap_or_default(),
                parameters: parameters.clone(),
                body: body.clone(),
                closure: self.scopes.clone(),
            }))),

            Expr::Variable(name) => {
                let binding = self
                    .find_binding(name)
                    .ok_or_else(|| JsError::Reference(format!("{name} is not defined")))?;
                Self::read_binding(&binding)
            }

            Expr::Member(object, property) => {
                let object = self.eval(object, budget)?;
                get_property(&object, property)
            }

            Expr::ComputedMember(object, property) => {
                let object = self.eval(object, budget)?;
                let property = self.eval(property, budget)?.to_js_string();
                get_property(&object, &property)
            }

            Expr::Assign(target, expression) => {
                let target = self.resolve_assignment_target(target, budget)?;
                let value = self.eval(expression, budget)?;

                match target {
                    AssignmentTarget::Binding(binding) => {
                        if binding.read_only {
                            return Err(JsError::Type("Assignment to an imported binding".into()));
                        }

                        let mut cell = binding.cell.borrow_mut();

                        if !cell.initialized {
                            return Err(JsError::Reference(
                                "Cannot assign to an uninitialized binding".into(),
                            ));
                        }

                        if cell.constant {
                            return Err(JsError::Type("Assignment to constant variable".into()));
                        }

                        cell.value = value.clone();
                    }

                    AssignmentTarget::Property(object, property) => {
                        set_property(
                            &object,
                            &property,
                            value.clone(),
                            self.object_property_limit,
                        )?;
                    }
                }

                Ok(value)
            }

            Expr::Unary(operator, expression) => {
                let value = self.eval(expression, budget)?;

                match operator {
                    Token::Bang => Ok(Value::Boolean(!value.is_truthy())),
                    Token::Minus => Ok(Value::Number(-value.to_number())),
                    Token::Plus => Ok(Value::Number(value.to_number())),
                    _ => Err(JsError::Unsupported("Unary operator".into())),
                }
            }

            Expr::Call(callee, arguments) => {
                let callee = self.eval(callee, budget)?;
                let mut values = Vec::with_capacity(arguments.len());

                for argument in arguments {
                    values.push(self.eval(argument, budget)?);
                }

                match callee {
                    Value::Function(function) => self.call_function(function, values, budget),
                    Value::NativeFunction(function) => {
                        call_native_function(function, values, self, budget)
                    }
                    _ => Err(JsError::Type("Value is not callable".into())),
                }
            }

            Expr::Binary(left, operator, right) => {
                let left = self.eval(left, budget)?;

                if *operator == Token::And && !left.is_truthy() {
                    return Ok(left);
                }

                if *operator == Token::Or && left.is_truthy() {
                    return Ok(left);
                }

                let right = self.eval(right, budget)?;

                match operator {
                    Token::Plus => {
                        if matches!(left, Value::String(_)) || matches!(right, Value::String(_)) {
                            Ok(Value::String(format!(
                                "{}{}",
                                left.to_js_string(),
                                right.to_js_string()
                            )))
                        } else {
                            Ok(Value::Number(left.to_number() + right.to_number()))
                        }
                    }

                    Token::Minus => Ok(Value::Number(left.to_number() - right.to_number())),
                    Token::Star => Ok(Value::Number(left.to_number() * right.to_number())),
                    Token::Slash => Ok(Value::Number(left.to_number() / right.to_number())),
                    Token::Percent => Ok(Value::Number(left.to_number() % right.to_number())),
                    Token::Less => Ok(Value::Boolean(left.to_number() < right.to_number())),
                    Token::LessEqual => Ok(Value::Boolean(left.to_number() <= right.to_number())),
                    Token::Greater => Ok(Value::Boolean(left.to_number() > right.to_number())),
                    Token::GreaterEqual => {
                        Ok(Value::Boolean(left.to_number() >= right.to_number()))
                    }
                    Token::Equal | Token::StrictEqual => Ok(Value::Boolean(left == right)),
                    Token::NotEqual | Token::StrictNotEqual => Ok(Value::Boolean(left != right)),
                    Token::And | Token::Or => Ok(right),
                    _ => Err(JsError::Unsupported("Binary operator".into())),
                }
            }
        }
    }
}

fn is_valid_native_name(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };

    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }

    if !characters
        .all(|character| character.is_ascii_alphanumeric() || character == '_' || character == '$')
    {
        return false;
    }

    !matches!(
        name,
        "let"
            | "const"
            | "true"
            | "false"
            | "null"
            | "undefined"
            | "if"
            | "else"
            | "while"
            | "function"
            | "return"
    )
}

fn array_index(property: &str) -> Option<usize> {
    let index = property.parse::<usize>().ok()?;

    if index.to_string() == property {
        Some(index)
    } else {
        None
    }
}

fn get_property(object: &Value, property: &str) -> Result<Value, JsError> {
    match object {
        Value::Object(object) => Ok(object
            .borrow()
            .properties
            .get(property)
            .cloned()
            .unwrap_or(Value::Undefined)),

        Value::ModuleNamespace(namespace) => namespace.get(property),

        Value::Array(array) => {
            if property == "length" {
                return Ok(Value::Number(array.elements.borrow().len() as f64));
            }

            if let Some(value) = array.properties.borrow().get(property).cloned() {
                return Ok(value);
            }

            match property {
                "push" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "push".into(),
                        kind: NativeFunctionKind::ArrayPush(array.clone()),
                    })));
                }
                "pop" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "pop".into(),
                        kind: NativeFunctionKind::ArrayPop(array.clone()),
                    })));
                }
                "some" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "some".into(),
                        kind: NativeFunctionKind::ArraySome(array.clone()),
                    })));
                }
                "find" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "find".into(),
                        kind: NativeFunctionKind::ArrayFind(array.clone()),
                    })));
                }
                _ => {}
            }

            if let Some(index) = array_index(property) {
                return Ok(array
                    .elements
                    .borrow()
                    .get(index)
                    .cloned()
                    .unwrap_or(Value::Undefined));
            }

            Ok(Value::Undefined)
        }

        Value::HostObject(host) => host.get(property),

        Value::String(value) => {
            if property == "split" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "split".into(),
                    kind: NativeFunctionKind::StringSplit(value.clone()),
                })));
            }

            if property == "length" {
                return Ok(Value::Number(value.chars().count() as f64));
            }

            if let Some(index) = array_index(property) {
                return Ok(value
                    .chars()
                    .nth(index)
                    .map(|character| Value::String(character.to_string()))
                    .unwrap_or(Value::Undefined));
            }

            Ok(Value::Undefined)
        }

        Value::Null | Value::Undefined => Err(JsError::Type(format!(
            "Cannot read properties of {}",
            object.to_js_string()
        ))),

        Value::Boolean(_) | Value::Number(_) | Value::Function(_) | Value::NativeFunction(_) => {
            Ok(Value::Undefined)
        }
    }
}

fn set_property(
    object: &Value,
    property: &str,
    value: Value,
    property_limit: usize,
) -> Result<(), JsError> {
    match object {
        Value::Object(object) => {
            let mut object = object.borrow_mut();

            if !object.properties.contains_key(property)
                && object.properties.len() >= property_limit
            {
                return Err(JsError::LimitExceeded("object properties"));
            }

            object.properties.insert(property.into(), value);
            Ok(())
        }

        Value::Array(array) => {
            if property == "length" {
                let length = value.to_number();

                if !length.is_finite()
                    || length < 0.0
                    || length.fract() != 0.0
                    || length > MAX_ARRAY_LENGTH as f64
                {
                    return Err(JsError::Type(
                        "Array length must be a non-negative integer within the limit".into(),
                    ));
                }

                array
                    .elements
                    .borrow_mut()
                    .resize(length as usize, Value::Undefined);

                return Ok(());
            }

            if let Some(index) = array_index(property) {
                if index >= MAX_ARRAY_LENGTH {
                    return Err(JsError::LimitExceeded("array length"));
                }

                let mut elements = array.elements.borrow_mut();

                if index >= elements.len() {
                    elements.resize(index + 1, Value::Undefined);
                }

                elements[index] = value;
                return Ok(());
            }

            let mut properties = array.properties.borrow_mut();

            if !properties.contains_key(property) && properties.len() >= property_limit {
                return Err(JsError::LimitExceeded("object properties"));
            }

            properties.insert(property.into(), value);
            Ok(())
        }

        Value::HostObject(host) => host.set(property, value),

        Value::ModuleNamespace(_) => Err(JsError::Type(format!(
            "Cannot assign to read-only module namespace property '{property}'"
        ))),

        _ => Err(JsError::Type(format!(
            "Cannot set property '{property}' on {}",
            object.to_js_string()
        ))),
    }
}

impl<'a> CallContext<'a> {
    /// Invoke an interpreted or native function with the current execution budget.
    pub fn call_value(&mut self, callee: Value, arguments: Vec<Value>) -> Result<Value, JsError> {
        match callee {
            Value::Function(function) => {
                self.runtime.call_function(function, arguments, self.budget)
            }
            Value::NativeFunction(function) => {
                call_native_function(function, arguments, self.runtime, self.budget)
            }
            _ => Err(JsError::Type("Value is not callable".into())),
        }
    }

    /// Evaluate a new script in global scope using the active execution budget.
    ///
    /// The caller's lexical scopes are restored even when parsing or evaluation
    /// fails. The active call depth is retained for re-entrant execution limits.
    pub fn evaluate_script(&mut self, source: &str) -> Result<Value, JsError> {
        let runtime = &mut *self.runtime;
        let previous_scopes = std::mem::take(&mut runtime.scopes);
        let result = runtime.evaluate_with_budget(source, &mut *self.budget);
        runtime.scopes = previous_scopes;
        result
    }
}

fn call_array_predicate(
    array: &Rc<ArrayValue>,
    callback: &Value,
    runtime: &mut Runtime,
    budget: &mut usize,
    find_value: bool,
) -> Result<Value, JsError> {
    let elements = array.elements.borrow().clone();

    for (index, value) in elements.into_iter().enumerate() {
        let arguments = vec![
            value.clone(),
            Value::Number(index as f64),
            Value::Array(array.clone()),
        ];

        let result = match callback.clone() {
            Value::Function(function) => runtime.call_function(function, arguments, budget)?,
            Value::NativeFunction(function) => {
                call_native_function(function, arguments, runtime, budget)?
            }
            _ => return Err(JsError::Type("Array callback is not callable".into())),
        };

        if result.is_truthy() {
            return if find_value {
                Ok(value)
            } else {
                Ok(Value::Boolean(true))
            };
        }
    }

    if find_value {
        Ok(Value::Undefined)
    } else {
        Ok(Value::Boolean(false))
    }
}

fn call_native_function(
    function: Rc<NativeFunctionValue>,
    arguments: Vec<Value>,
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    match &function.kind {
        NativeFunctionKind::ArrayPush(array) => {
            let mut elements = array.elements.borrow_mut();

            if elements.len().saturating_add(arguments.len()) > MAX_ARRAY_LENGTH {
                return Err(JsError::LimitExceeded("array length"));
            }

            elements.extend(arguments);
            Ok(Value::Number(elements.len() as f64))
        }

        NativeFunctionKind::ArrayPop(array) => Ok(array
            .elements
            .borrow_mut()
            .pop()
            .unwrap_or(Value::Undefined)),
        NativeFunctionKind::ArraySome(array) => {
            let callback = arguments
                .first()
                .ok_or_else(|| JsError::Type("Array.some requires a callback".into()))?;
            call_array_predicate(array, callback, runtime, budget, false)
        }
        NativeFunctionKind::ArrayFind(array) => {
            let callback = arguments
                .first()
                .ok_or_else(|| JsError::Type("Array.find requires a callback".into()))?;
            call_array_predicate(array, callback, runtime, budget, true)
        }
        NativeFunctionKind::StringSplit(string) => {
            let parts = match arguments.first() {
                None | Some(Value::Undefined) => vec![string.clone()],
                Some(Value::String(separator)) if separator.is_empty() => string
                    .chars()
                    .map(|character| character.to_string())
                    .collect(),
                Some(separator) => string
                    .split(&separator.to_js_string())
                    .map(str::to_owned)
                    .collect(),
            };

            if parts.len() > MAX_ARRAY_LENGTH {
                return Err(JsError::LimitExceeded("array length"));
            }

            Ok(Value::Array(Rc::new(ArrayValue {
                elements: RefCell::new(parts.into_iter().map(Value::String).collect()),
                properties: RefCell::new(HashMap::new()),
            })))
        }
        NativeFunctionKind::Host(callback) => callback(&arguments),
        NativeFunctionKind::HostWithContext(callback) => {
            let mut context = CallContext { runtime, budget };
            callback(&arguments, &mut context)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HostObject, JsError, ModuleDependencyKind, ModuleGraph, ModuleGraphLimits,
        ModuleImportBinding, ModuleResolver, Runtime, Value, parse_module,
    };
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    #[derive(Default)]
    struct MapModuleResolver {
        sources: HashMap<String, String>,
        resolutions: HashMap<(String, String), String>,
        load_counts: RefCell<HashMap<String, usize>>,
        load_limits: RefCell<HashMap<String, usize>>,
        resolve_counts: RefCell<HashMap<(String, String), usize>>,
    }

    impl MapModuleResolver {
        fn new(sources: &[(&str, &str)], resolutions: &[(&str, &str, &str)]) -> Self {
            Self {
                sources: sources
                    .iter()
                    .map(|(url, source)| ((*url).to_owned(), (*source).to_owned()))
                    .collect(),
                resolutions: resolutions
                    .iter()
                    .map(|(referrer, specifier, url)| {
                        (
                            ((*referrer).to_owned(), (*specifier).to_owned()),
                            (*url).to_owned(),
                        )
                    })
                    .collect(),
                load_counts: RefCell::new(HashMap::new()),
                load_limits: RefCell::new(HashMap::new()),
                resolve_counts: RefCell::new(HashMap::new()),
            }
        }
    }

    impl ModuleResolver for MapModuleResolver {
        fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, JsError> {
            let key = (referrer.to_owned(), specifier.to_owned());

            *self
                .resolve_counts
                .borrow_mut()
                .entry(key.clone())
                .or_insert(0) += 1;

            self.resolutions.get(&key).cloned().ok_or_else(|| {
                JsError::Reference(format!(
                    "No test resolution for '{specifier}' from '{referrer}'"
                ))
            })
        }

        fn load(&self, canonical_url: &str, max_bytes: usize) -> Result<String, JsError> {
            *self
                .load_counts
                .borrow_mut()
                .entry(canonical_url.to_owned())
                .or_insert(0) += 1;

            self.load_limits
                .borrow_mut()
                .insert(canonical_url.to_owned(), max_bytes);

            let source = self.sources.get(canonical_url).ok_or_else(|| {
                JsError::Reference(format!("No test source for '{canonical_url}'"))
            })?;

            if source.len() > max_bytes {
                return Err(JsError::LimitExceeded("module source size"));
            }

            Ok(source.clone())
        }
    }

    #[derive(Debug)]
    struct TestHostObject {
        value: RefCell<Value>,
    }

    impl HostObject for TestHostObject {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn get(&self, property: &str) -> Result<Value, JsError> {
            match property {
                "value" => Ok(self.value.borrow().clone()),
                "add" => Ok(Value::native_function("add", |arguments| {
                    let left = arguments
                        .first()
                        .ok_or_else(|| JsError::Type("missing first argument".into()))?
                        .to_number();
                    let right = arguments
                        .get(1)
                        .ok_or_else(|| JsError::Type("missing second argument".into()))?
                        .to_number();

                    Ok(Value::Number(left + right))
                })),
                _ => Ok(Value::Undefined),
            }
        }

        fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
            match property {
                "value" => {
                    *self.value.borrow_mut() = value;
                    Ok(())
                }
                _ => Err(JsError::Type(format!(
                    "Host property '{property}' is read-only or unavailable"
                ))),
            }
        }
    }

    #[test]
    fn module_execution_runs_dependencies_and_preserves_live_imports() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/counter.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import { count, increment } from "./counter.js";
                        export const first = count;
                        export const second = increment();
                        export const third = count;
                    "#,
                ),
                (
                    dependency,
                    r#"
                        export let count = 1;
                        export function increment() {
                            count = count + 1;
                            return count;
                        }
                    "#,
                ),
            ],
            &[(entry, "./counter.js", dependency)],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let mut runtime = Runtime::new();
        let linked = runtime.evaluate_module_graph(&graph).unwrap();

        let entry_env = linked.module(entry).unwrap();
        let dependency_env = linked.module(dependency).unwrap();

        assert_eq!(
            entry_env.exported_binding("first").unwrap().read().unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(
            entry_env
                .exported_binding("second")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(
            entry_env.exported_binding("third").unwrap().read().unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(
            dependency_env
                .exported_binding("count")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(
            entry_env.imported_binding("count").unwrap().read().unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn module_execution_supports_live_namespace_imports_and_default_export() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/counter.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import * as namespace from "./counter.js";
                        import * as alias from "./counter.js";

                        export const initial = namespace.count;
                        namespace.increment();
                        export const updated = namespace.count;
                        export const defaultValue = namespace.default;
                    "#,
                ),
                (
                    dependency,
                    r#"
                        export let count = 1;
                        export function increment() {
                            count = count + 1;
                        }
                        export default 42;
                    "#,
                ),
            ],
            &[(entry, "./counter.js", dependency)],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let mut runtime = Runtime::new();
        let linked = runtime.evaluate_module_graph(&graph).unwrap();

        let entry_environment = linked.module(entry).unwrap();
        let dependency_environment = linked.module(dependency).unwrap();

        assert_eq!(
            entry_environment
                .exported_binding("initial")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(
            entry_environment
                .exported_binding("updated")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(
            entry_environment
                .exported_binding("defaultValue")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(42.0)
        );
        assert_eq!(
            dependency_environment
                .exported_binding("count")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(2.0)
        );

        let namespace = entry_environment
            .imported_binding("namespace")
            .unwrap()
            .read()
            .unwrap();
        let alias = entry_environment
            .imported_binding("alias")
            .unwrap()
            .read()
            .unwrap();
        assert_eq!(namespace, alias);
    }

    #[test]
    fn module_execution_rejects_namespace_property_writes() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/dep.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import * as namespace from "./dep.js";
                        namespace.value = 9;
                    "#,
                ),
                (dependency, "export let value = 1;"),
            ],
            &[(entry, "./dep.js", dependency)],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let linked = graph.link().unwrap();
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate_linked_module_graph(&linked),
            Err(JsError::Type(message))
                if message.contains("read-only module namespace property")
        ));

        assert_eq!(
            linked
                .module(dependency)
                .unwrap()
                .local_binding("value")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(1.0)
        );
    }

    #[test]
    fn module_execution_rejects_namespace_binding_reassignment() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/dep.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import * as namespace from "./dep.js";
                        namespace = {};
                    "#,
                ),
                (dependency, "export const value = 1;"),
            ],
            &[(entry, "./dep.js", dependency)],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate_module_graph(&graph),
            Err(JsError::Type(message))
                if message.contains("Assignment to an imported binding")
        ));
    }

    #[test]
    fn module_execution_namespace_reads_obey_temporal_dead_zone() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/dep.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import * as dependency from "./dep.js";
                        export const entryValue = 1;
                    "#,
                ),
                (
                    dependency,
                    r#"
                        import * as entry from "./main.js";
                        export const observed = entry.entryValue;
                    "#,
                ),
            ],
            &[
                (entry, "./dep.js", dependency),
                (dependency, "./main.js", entry),
            ],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate_module_graph(&graph),
            Err(JsError::Reference(message))
                if message.contains("uninitialized")
        ));
    }

    #[test]
    fn module_execution_evaluates_default_export_expressions() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/value.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import answer from "./value.js";
                        export const result = answer + 1;
                    "#,
                ),
                (dependency, "export default 40 + 2;"),
            ],
            &[(entry, "./value.js", dependency)],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let mut runtime = Runtime::new();
        let linked = runtime.evaluate_module_graph(&graph).unwrap();

        assert_eq!(
            linked
                .module(dependency)
                .unwrap()
                .default_export_local_binding()
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(42.0)
        );

        assert_eq!(
            linked
                .module(entry)
                .unwrap()
                .exported_binding("result")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(43.0)
        );
    }

    #[test]
    fn module_execution_hoists_functions_across_circular_dependencies() {
        let first = "https://example.test/first.js";
        let second = "https://example.test/second.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    first,
                    r#"
                        import { readSecond } from "./second.js";
                        export function readFirst() {
                            return 10;
                        }
                        export const observed = readSecond();
                    "#,
                ),
                (
                    second,
                    r#"
                        import { readFirst } from "./first.js";
                        export function readSecond() {
                            return readFirst();
                        }
                    "#,
                ),
            ],
            &[
                (first, "./second.js", second),
                (second, "./first.js", first),
            ],
        );

        let graph = ModuleGraph::build(first, &resolver).unwrap();
        let mut runtime = Runtime::new();
        let linked = runtime.evaluate_module_graph(&graph).unwrap();

        assert_eq!(
            linked
                .module(first)
                .unwrap()
                .exported_binding("observed")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(10.0)
        );
    }

    #[test]
    fn module_execution_hoists_anonymous_default_functions_across_cycles() {
        let first = "https://example.test/first.js";
        let second = "https://example.test/second.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    first,
                    r#"
                        import defaultValue from "./second.js";
                        export function callDefault() {
                            return defaultValue();
                        }
                        export const observed = defaultValue();
                    "#,
                ),
                (
                    second,
                    r#"
                        import { callDefault } from "./first.js";
                        export const beforeDefaultDeclaration = callDefault();
                        export default function() {
                            return 42;
                        }
                    "#,
                ),
            ],
            &[
                (first, "./second.js", second),
                (second, "./first.js", first),
            ],
        );

        let graph = ModuleGraph::build(first, &resolver).unwrap();
        let mut runtime = Runtime::new();
        let linked = runtime.evaluate_module_graph(&graph).unwrap();

        assert_eq!(
            linked
                .module(second)
                .unwrap()
                .exported_binding("beforeDefaultDeclaration")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(42.0)
        );

        assert_eq!(
            linked
                .module(first)
                .unwrap()
                .exported_binding("observed")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(42.0)
        );
    }

    #[test]
    fn module_execution_rejects_temporal_dead_zone_reads_in_cycles() {
        let first = "https://example.test/first.js";
        let second = "https://example.test/second.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    first,
                    r#"
                        import { early } from "./second.js";
                        export let later = 5;
                    "#,
                ),
                (
                    second,
                    r#"
                        import { later } from "./first.js";
                        export const early = later;
                    "#,
                ),
            ],
            &[
                (first, "./second.js", second),
                (second, "./first.js", first),
            ],
        );

        let graph = ModuleGraph::build(first, &resolver).unwrap();
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate_module_graph(&graph),
            Err(JsError::Reference(_))
        ));

        // The runtime must restore its caller scope after a module failure.
        assert_eq!(runtime.evaluate("20 + 22").unwrap(), Value::Number(42.0));
    }

    #[test]
    fn module_execution_rejects_assignment_to_imported_bindings() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/dep.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import { value } from "./dep.js";
                        value = 99;
                    "#,
                ),
                (dependency, "export let value = 1;"),
            ],
            &[(entry, "./dep.js", dependency)],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate_module_graph(&graph),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn module_execution_runs_reexported_imports_in_dependency_order() {
        let entry = "https://example.test/main.js";
        let barrel = "https://example.test/barrel.js";
        let source_module = "https://example.test/source.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import { value, bump } from "./barrel.js";
                        record("entry");
                        export const before = value;
                        bump();
                        export const after = value;
                    "#,
                ),
                (
                    barrel,
                    r#"
                        import { value, bump } from "./source.js";
                        record("barrel");
                        export { value, bump };
                    "#,
                ),
                (
                    source_module,
                    r#"
                        record("source");
                        export let value = 5;
                        export function bump() {
                            value = value + 1;
                        }
                    "#,
                ),
            ],
            &[
                (entry, "./barrel.js", barrel),
                (barrel, "./source.js", source_module),
            ],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let mut runtime = Runtime::new();

        let execution_order = Rc::new(RefCell::new(Vec::<String>::new()));
        let captured_order = execution_order.clone();

        runtime
            .register_native_function("record", move |arguments| {
                let Some(Value::String(label)) = arguments.first() else {
                    return Err(JsError::Type("record expects one string argument".into()));
                };

                captured_order.borrow_mut().push(label.clone());
                Ok(Value::Undefined)
            })
            .unwrap();

        let linked = runtime.evaluate_module_graph(&graph).unwrap();

        assert_eq!(*execution_order.borrow(), vec!["source", "barrel", "entry"]);

        let entry_env = linked.module(entry).unwrap();
        let barrel_env = linked.module(barrel).unwrap();
        let source_env = linked.module(source_module).unwrap();

        assert_eq!(
            entry_env
                .exported_binding("before")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(5.0)
        );
        assert_eq!(
            entry_env.exported_binding("after").unwrap().read().unwrap(),
            Value::Number(6.0)
        );
        assert_eq!(
            source_env
                .exported_binding("value")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(6.0)
        );

        assert!(
            barrel_env
                .exported_binding("value")
                .unwrap()
                .same_cell_as(source_env.exported_binding("value").unwrap())
        );

        assert!(
            entry_env
                .imported_binding("value")
                .unwrap()
                .same_cell_as(source_env.exported_binding("value").unwrap())
        );

        assert_eq!(
            linked.evaluation_order(),
            &[
                source_module.to_owned(),
                barrel.to_owned(),
                entry.to_owned()
            ]
        );
    }

    #[test]
    fn module_execution_runs_a_shared_dependency_only_once() {
        use std::cell::Cell;

        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/side-effect.js";
        let executions = Rc::new(Cell::new(0));
        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import "./side-effect.js";
                        import "./side-effect.js";
                        export const completed = true;
                    "#,
                ),
                (dependency, "recordExecution(); export const value = 1;"),
            ],
            &[(entry, "./side-effect.js", dependency)],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let mut runtime = Runtime::new();
        let execution_counter = executions.clone();

        runtime
            .register_native_function("recordExecution", move |_| {
                execution_counter.set(execution_counter.get() + 1);
                Ok(Value::Undefined)
            })
            .unwrap();

        let linked = runtime.evaluate_module_graph(&graph).unwrap();

        assert_eq!(executions.get(), 1);
        assert_eq!(
            linked
                .module(entry)
                .unwrap()
                .exported_binding("completed")
                .unwrap()
                .read()
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn module_linker_enforces_initialization_and_const_rules() {
        let entry = "https://example.test/main.js";
        let resolver = MapModuleResolver::new(
            &[(entry, "export let mutable = 1; export const fixed = 2;")],
            &[],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let linked = graph.link().unwrap();
        let environment = linked.module(entry).unwrap();

        let mutable = environment.local_binding("mutable").unwrap();
        let fixed = environment.local_binding("fixed").unwrap();
        let exported_fixed = environment.exported_binding("fixed").unwrap();

        assert!(!mutable.is_constant());
        assert!(fixed.is_constant());

        assert!(matches!(mutable.read(), Err(JsError::Reference(_))));
        assert!(matches!(fixed.read(), Err(JsError::Reference(_))));

        mutable.initialize(Value::Number(1.0)).unwrap();
        fixed.initialize(Value::Number(2.0)).unwrap();

        assert!(matches!(
            mutable.initialize(Value::Number(8.0)),
            Err(JsError::Type(_))
        ));
        assert!(matches!(
            fixed.write(Value::Number(8.0)),
            Err(JsError::Type(_))
        ));
        assert!(matches!(
            exported_fixed.initialize(Value::Number(8.0)),
            Err(JsError::Type(_))
        ));

        mutable.write(Value::Number(3.0)).unwrap();
        assert_eq!(mutable.read().unwrap(), Value::Number(3.0));
        assert_eq!(fixed.read().unwrap(), Value::Number(2.0));
    }

    #[test]
    fn module_linker_shares_live_bindings_and_rejects_import_writes() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/dep.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import { value as imported } from "./dep.js";
                        export { imported as forwarded };
                    "#,
                ),
                (dependency, "export let value = 1;"),
            ],
            &[(entry, "./dep.js", dependency)],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let linked = graph.link().unwrap();

        let importer = linked.module(entry).unwrap();
        let exporter = linked.module(dependency).unwrap();

        let local = exporter.local_binding("value").unwrap();
        let imported = importer.imported_binding("imported").unwrap();
        let exported = exporter.exported_binding("value").unwrap();
        let forwarded = importer.exported_binding("forwarded").unwrap();

        assert!(local.same_cell_as(imported));
        assert!(local.same_cell_as(exported));
        assert!(local.same_cell_as(forwarded));

        local.initialize(Value::Number(1.0)).unwrap();
        assert_eq!(imported.read().unwrap(), Value::Number(1.0));

        local.write(Value::Number(2.0)).unwrap();
        assert_eq!(imported.read().unwrap(), Value::Number(2.0));
        assert_eq!(forwarded.read().unwrap(), Value::Number(2.0));

        assert!(imported.is_read_only());
        assert!(matches!(
            imported.write(Value::Number(3.0)),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn module_linker_resolves_reexport_chains_and_default_exports() {
        let entry = "https://example.test/main.js";
        let barrel = "https://example.test/barrel.js";
        let middle = "https://example.test/middle.js";
        let source = "https://example.test/source.js";
        let default_module = "https://example.test/default.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import { value as observed, defaultValue } from "./barrel.js";
                        export { observed, defaultValue };
                    "#,
                ),
                (
                    barrel,
                    r#"
                        export { value } from "./middle.js";
                        export { default as defaultValue } from "./default.js";
                    "#,
                ),
                (middle, r#"export { value } from "./source.js";"#),
                (source, "export const value = 17;"),
                (default_module, "export default 23;"),
            ],
            &[
                (entry, "./barrel.js", barrel),
                (barrel, "./middle.js", middle),
                (barrel, "./default.js", default_module),
                (middle, "./source.js", source),
            ],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let linked = graph.link().unwrap();

        let source_env = linked.module(source).unwrap();
        let default_env = linked.module(default_module).unwrap();
        let importer = linked.module(entry).unwrap();

        let source_local = source_env.local_binding("value").unwrap();
        let default_local = default_env.default_export_local_binding().unwrap();
        let imported_value = importer.imported_binding("observed").unwrap();
        let imported_default = importer.imported_binding("defaultValue").unwrap();

        assert!(source_local.same_cell_as(imported_value));
        assert!(default_local.same_cell_as(imported_default));

        source_local.initialize(Value::Number(17.0)).unwrap();
        default_local.initialize(Value::Number(23.0)).unwrap();

        assert_eq!(imported_value.read().unwrap(), Value::Number(17.0));
        assert_eq!(imported_default.read().unwrap(), Value::Number(23.0));

        assert!(
            importer
                .exported_binding("observed")
                .unwrap()
                .same_cell_as(source_local)
        );
        assert!(
            importer
                .exported_binding("defaultValue")
                .unwrap()
                .same_cell_as(default_local)
        );
    }

    #[test]
    fn module_linker_supports_circular_import_graphs() {
        let first = "https://example.test/first.js";
        let second = "https://example.test/second.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    first,
                    r#"
                        import { secondValue } from "./second.js";
                        export let firstValue = 1;
                    "#,
                ),
                (
                    second,
                    r#"
                        import { firstValue } from "./first.js";
                        export let secondValue = 2;
                    "#,
                ),
            ],
            &[
                (first, "./second.js", second),
                (second, "./first.js", first),
            ],
        );

        let graph = ModuleGraph::build(first, &resolver).unwrap();
        let linked = graph.link().unwrap();

        let first_env = linked.module(first).unwrap();
        let second_env = linked.module(second).unwrap();

        let first_local = first_env.local_binding("firstValue").unwrap();
        let second_local = second_env.local_binding("secondValue").unwrap();

        assert!(first_local.same_cell_as(second_env.imported_binding("firstValue").unwrap()));
        assert!(second_local.same_cell_as(first_env.imported_binding("secondValue").unwrap()));

        first_local.initialize(Value::Number(1.0)).unwrap();
        second_local.initialize(Value::Number(2.0)).unwrap();

        assert_eq!(
            second_env
                .imported_binding("firstValue")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(
            first_env
                .imported_binding("secondValue")
                .unwrap()
                .read()
                .unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn module_linker_rejects_imports_of_missing_exports() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/dep.js";

        let resolver = MapModuleResolver::new(
            &[
                (entry, r#"import { absent } from "./dep.js";"#),
                (dependency, "export const present = 1;"),
            ],
            &[(entry, "./dep.js", dependency)],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();

        assert!(matches!(graph.link(), Err(JsError::Reference(_))));
    }

    #[test]
    fn module_linker_rejects_unresolvable_circular_reexports() {
        let first = "https://example.test/first.js";
        let second = "https://example.test/second.js";

        let resolver = MapModuleResolver::new(
            &[
                (first, r#"export { value } from "./second.js";"#),
                (second, r#"export { value } from "./first.js";"#),
            ],
            &[
                (first, "./second.js", second),
                (second, "./first.js", first),
            ],
        );

        let graph = ModuleGraph::build(first, &resolver).unwrap();

        assert!(matches!(graph.link(), Err(JsError::Reference(_))));
    }

    #[test]
    fn module_linker_supports_namespace_imports_and_shares_identity() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/dep.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import * as namespace from "./dep.js";
                        import * as alias from "./dep.js";
                    "#,
                ),
                (dependency, "export let value = 1; export default 2;"),
            ],
            &[(entry, "./dep.js", dependency)],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();
        let linked = graph.link().unwrap();
        let importer = linked.module(entry).unwrap();

        let namespace = importer
            .imported_binding("namespace")
            .unwrap()
            .read()
            .unwrap();
        let alias = importer.imported_binding("alias").unwrap().read().unwrap();

        assert_eq!(namespace, alias);

        let Value::ModuleNamespace(namespace_object) = namespace else {
            panic!("Expected a module namespace value");
        };

        assert_eq!(namespace_object.module_url(), dependency);
        assert_eq!(namespace_object.export_names(), vec!["default", "value"]);
        assert!(matches!(
            namespace_object.get("value"),
            Err(JsError::Reference(_))
        ));
    }

    #[test]
    fn module_graph_loads_imports_and_re_exports() {
        let entry = "https://example.test/app/main.js";
        let dependency = "https://example.test/app/dep.js";
        let barrel = "https://example.test/app/barrel.js";
        let nested = "https://example.test/app/nested.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import { value } from "./dep.js";
                        export { name as publicName } from "./barrel.js";
                    "#,
                ),
                (dependency, "export const value = 7;"),
                (barrel, r#"export { name } from "./nested.js";"#),
                (nested, "export const name = 9;"),
            ],
            &[
                (entry, "./dep.js", dependency),
                (entry, "./barrel.js", barrel),
                (barrel, "./nested.js", nested),
            ],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();

        assert_eq!(graph.entry_url(), entry);
        assert_eq!(graph.len(), 4);
        assert!(!graph.is_empty());

        let entry_record = graph.get(entry).unwrap();
        assert_eq!(entry_record.dependencies().len(), 2);
        assert_eq!(
            entry_record.dependencies()[0].kind,
            ModuleDependencyKind::Import
        );
        assert_eq!(
            entry_record.dependencies()[1].kind,
            ModuleDependencyKind::ReExport
        );
        assert_eq!(entry_record.dependencies()[0].resolved_url, dependency);
        assert_eq!(entry_record.dependencies()[1].resolved_url, barrel);

        assert_eq!(
            graph.get(barrel).unwrap().dependencies()[0].resolved_url,
            nested
        );

        assert_eq!(
            graph.load_order(),
            &[
                entry.to_owned(),
                dependency.to_owned(),
                barrel.to_owned(),
                nested.to_owned()
            ]
        );

        for url in [entry, dependency, barrel, nested] {
            assert_eq!(
                *resolver.load_counts.borrow().get(url).unwrap(),
                1,
                "module should only be loaded once: {url}"
            );
        }

        assert_eq!(graph.modules_in_load_order().count(), 4);
    }

    #[test]
    fn module_graph_handles_cycles_without_reloading_modules() {
        let first = "https://example.test/first.js";
        let second = "https://example.test/second.js";

        let resolver = MapModuleResolver::new(
            &[
                (first, r#"import "./second.js"; export const first = 1;"#),
                (second, r#"import "./first.js"; export const second = 2;"#),
            ],
            &[
                (first, "./second.js", second),
                (second, "./first.js", first),
            ],
        );

        let graph = ModuleGraph::build(first, &resolver).unwrap();

        assert_eq!(graph.len(), 2);
        assert_eq!(
            graph.get(first).unwrap().dependencies()[0].resolved_url,
            second
        );
        assert_eq!(
            graph.get(second).unwrap().dependencies()[0].resolved_url,
            first
        );

        assert_eq!(*resolver.load_counts.borrow().get(first).unwrap(), 1);
        assert_eq!(*resolver.load_counts.borrow().get(second).unwrap(), 1);
    }

    #[test]
    fn module_graph_deduplicates_repeated_dependency_resolution_and_loading() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/dep.js";

        let resolver = MapModuleResolver::new(
            &[
                (
                    entry,
                    r#"
                        import "./dep.js";
                        import { value } from "./dep.js";
                    "#,
                ),
                (dependency, "export const value = 1;"),
            ],
            &[(entry, "./dep.js", dependency)],
        );

        let graph = ModuleGraph::build(entry, &resolver).unwrap();

        assert_eq!(graph.len(), 2);
        assert_eq!(graph.get(entry).unwrap().dependencies().len(), 2);
        assert_eq!(*resolver.load_counts.borrow().get(dependency).unwrap(), 1);
        assert_eq!(
            *resolver
                .resolve_counts
                .borrow()
                .get(&(entry.to_owned(), "./dep.js".to_owned()))
                .unwrap(),
            1
        );
    }

    #[test]
    fn module_graph_enforces_module_count_limit() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/dep.js";

        let resolver = MapModuleResolver::new(
            &[
                (entry, r#"import "./dep.js";"#),
                (dependency, "const value = 1;"),
            ],
            &[(entry, "./dep.js", dependency)],
        );

        let result = ModuleGraph::build_with_limits(
            entry,
            &resolver,
            ModuleGraphLimits {
                max_modules: 1,
                max_total_source_bytes: 1024,
            },
        );

        assert!(matches!(
            result,
            Err(JsError::LimitExceeded("module graph modules"))
        ));
    }

    #[test]
    fn module_graph_checks_module_limit_before_queueing_dependencies() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/dep.js";

        let resolver = MapModuleResolver::new(
            &[
                (entry, r#"import "./dep.js";"#),
                (dependency, "const value = 1;"),
            ],
            &[(entry, "./dep.js", dependency)],
        );

        let result = ModuleGraph::build_with_limits(
            entry,
            &resolver,
            ModuleGraphLimits {
                max_modules: 1,
                max_total_source_bytes: 1024,
            },
        );

        assert!(matches!(
            result,
            Err(JsError::LimitExceeded("module graph modules"))
        ));
        assert!(!resolver.load_counts.borrow().contains_key(dependency));
    }

    #[test]
    fn module_graph_passes_remaining_source_budget_to_resolver() {
        let entry = "https://example.test/main.js";
        let dependency = "https://example.test/dep.js";
        let entry_source = r#"import "./dep.js";"#;
        let dependency_source = "const value = 1;";
        let total_limit = entry_source.len() + dependency_source.len();

        let resolver = MapModuleResolver::new(
            &[(entry, entry_source), (dependency, dependency_source)],
            &[(entry, "./dep.js", dependency)],
        );

        ModuleGraph::build_with_limits(
            entry,
            &resolver,
            ModuleGraphLimits {
                max_modules: 2,
                max_total_source_bytes: total_limit,
            },
        )
        .unwrap();

        assert_eq!(
            *resolver.load_limits.borrow().get(entry).unwrap(),
            total_limit
        );
        assert_eq!(
            *resolver.load_limits.borrow().get(dependency).unwrap(),
            dependency_source.len()
        );
    }

    #[test]
    fn module_graph_rejects_resolver_that_ignores_source_budget() {
        struct OversizedResolver;

        impl ModuleResolver for OversizedResolver {
            fn resolve(&self, _referrer: &str, _specifier: &str) -> Result<String, JsError> {
                Err(JsError::Reference("Unexpected resolution".into()))
            }

            fn load(&self, _canonical_url: &str, _max_bytes: usize) -> Result<String, JsError> {
                // Deliberately violate the resolver's byte-budget contract.
                Ok("x".repeat(32))
            }
        }

        let result = ModuleGraph::build_with_limits(
            "https://example.test/main.js",
            &OversizedResolver,
            ModuleGraphLimits {
                max_modules: 1,
                max_total_source_bytes: 8,
            },
        );

        assert!(matches!(
            result,
            Err(JsError::LimitExceeded("module graph source size"))
        ));
    }

    #[test]
    fn module_graph_enforces_total_source_size_limit() {
        let entry = "https://example.test/main.js";
        let resolver = MapModuleResolver::new(&[(entry, "const value = 123;")], &[]);

        let result = ModuleGraph::build_with_limits(
            entry,
            &resolver,
            ModuleGraphLimits {
                max_modules: 4,
                max_total_source_bytes: 8,
            },
        );

        assert!(matches!(result, Err(JsError::LimitExceeded(_))));
    }

    #[test]
    fn module_graph_reports_resolution_and_load_failures() {
        let entry = "https://example.test/main.js";

        let missing_resolution =
            MapModuleResolver::new(&[(entry, r#"import "./missing.js";"#)], &[]);

        assert!(matches!(
            ModuleGraph::build(entry, &missing_resolution),
            Err(JsError::Reference(_))
        ));

        let missing_source = MapModuleResolver::new(
            &[(entry, r#"import "./missing.js";"#)],
            &[(entry, "./missing.js", "https://example.test/missing.js")],
        );

        assert!(matches!(
            ModuleGraph::build(entry, &missing_source),
            Err(JsError::Reference(_))
        ));
    }

    #[test]
    fn module_parser_recognizes_static_import_forms() {
        let parsed = parse_module(
            r#"
                import "./setup.js";
                import defaultValue from "./default.js";
                import * as namespace from "./namespace.js";
                import { value, other as renamed } from "./named.js";
                import combined, { value as combinedValue } from "./combined.js";
            "#,
        )
        .unwrap();

        let imports = parsed.imports();

        assert_eq!(imports.len(), 5);
        assert!(imports[0].bindings.is_empty());

        assert_eq!(
            imports[1].bindings,
            vec![ModuleImportBinding::Default {
                local: "defaultValue".into(),
            }]
        );

        assert_eq!(
            imports[2].bindings,
            vec![ModuleImportBinding::Namespace {
                local: "namespace".into(),
            }]
        );

        assert_eq!(
            imports[3].bindings,
            vec![
                ModuleImportBinding::Named {
                    imported: "value".into(),
                    local: "value".into(),
                },
                ModuleImportBinding::Named {
                    imported: "other".into(),
                    local: "renamed".into(),
                },
            ]
        );

        assert_eq!(
            imports[4].bindings,
            vec![
                ModuleImportBinding::Default {
                    local: "combined".into(),
                },
                ModuleImportBinding::Named {
                    imported: "value".into(),
                    local: "combinedValue".into(),
                },
            ]
        );

        assert_eq!(imports[3].specifier, "./named.js");
        assert!(parsed.exports().is_empty());
    }

    #[test]
    fn module_parser_recognizes_named_default_and_re_exports() {
        let parsed = parse_module(
            r#"
                const localValue = 40;
                function readValue() {
                    return localValue;
                }

                export { localValue as publicValue, readValue };
                export const count = 2;
                export function increment() {
                    return count + 1;
                }
                export default function () {
                    return localValue;
                }
                export { remoteValue as reexportedValue } from "./other.js";
            "#,
        )
        .unwrap();

        let exports = parsed.exports();

        assert_eq!(exports.len(), 6);

        assert_eq!(exports[0].exported_name, "publicValue");
        assert_eq!(exports[0].local_name.as_deref(), Some("localValue"));
        assert_eq!(exports[0].from, None);

        assert_eq!(exports[1].exported_name, "readValue");
        assert_eq!(exports[1].local_name.as_deref(), Some("readValue"));

        assert_eq!(exports[2].exported_name, "count");
        assert_eq!(exports[2].local_name.as_deref(), Some("count"));

        assert_eq!(exports[3].exported_name, "increment");
        assert_eq!(exports[3].local_name.as_deref(), Some("increment"));

        assert_eq!(exports[4].exported_name, "default");
        assert_eq!(exports[4].local_name, None);
        assert_eq!(exports[4].from, None);

        assert_eq!(exports[5].exported_name, "reexportedValue");
        assert_eq!(exports[5].local_name.as_deref(), Some("remoteValue"));
        assert_eq!(exports[5].from.as_deref(), Some("./other.js"));
    }

    #[test]
    fn module_parser_rejects_malformed_and_duplicate_declarations() {
        let invalid_modules = [
            r#"import value from ;"#,
            r#"import { value as } from "./dep.js";"#,
            r#"import * value from "./dep.js";"#,
            r#"import value from "./one.js"; import value from "./two.js";"#,
            r#"export { value as };"#,
            r#"export default ;"#,
            r#"export 42;"#,
            r#"export const value = 1; export { value };"#,
            r#"export { value }; export { other as value };"#,
            r#"return 1;"#,
            r#"{ return 1; }"#,
            r#"if (true) return 1;"#,
            r#"while (true) { return; }"#,
            r#"import value from "./dep.js"; const value = 1;"#,
            r#"const value = 1; import value from "./dep.js";"#,
            r#"export { missing };"#,
            r#"const duplicate = 1; function duplicate() {}"#,
        ];

        for source in invalid_modules {
            assert!(
                parse_module(source).is_err(),
                "Expected module syntax to be rejected: {source}"
            );
        }
    }

    #[test]
    fn module_parser_allows_exporting_an_imported_binding() {
        let parsed = parse_module(
            r#"
                import { value as localValue } from "./dependency.js";
                export { localValue as publicValue };
                const ownValue = 7;
                export { ownValue };
            "#,
        )
        .unwrap();

        assert_eq!(parsed.local_bindings(), &["ownValue".to_owned()]);
        assert_eq!(parsed.imports().len(), 1);
        assert_eq!(parsed.exports().len(), 2);
    }

    #[test]
    fn module_parser_accepts_reserved_and_string_export_names() {
        let parsed = parse_module(
            r#"
                import { if as conditional, "dash-name" as dashed } from "./names.js";
                const localValue = 1;
                export { localValue as if, localValue as "public-name" };
                export { default as remoteDefault, return as remoteReturn } from "./other.js";
            "#,
        )
        .unwrap();

        assert_eq!(parsed.imports().len(), 1);
        assert_eq!(parsed.imports()[0].bindings.len(), 2);

        assert_eq!(parsed.exports().len(), 4);
        assert_eq!(parsed.exports()[0].exported_name, "if");
        assert_eq!(parsed.exports()[1].exported_name, "public-name");
        assert_eq!(parsed.exports()[2].exported_name, "remoteDefault");
        assert_eq!(parsed.exports()[3].exported_name, "remoteReturn");
    }

    #[test]
    fn module_parser_rejects_reserved_import_name_without_local_alias() {
        assert!(parse_module(r#"import { if } from "./names.js";"#).is_err());
    }

    #[test]
    fn module_parser_rejects_reserved_words_as_binding_identifiers() {
        assert!(parse_module(r#"import class from "dep";"#).is_err());
        assert!(parse_module(r#"import * as await from "dep";"#).is_err());
        assert!(parse_module(r#"import { class } from "dep";"#).is_err());

        assert!(parse_module(r#"import { class as local_class } from "dep";"#).is_ok());

        assert!(parse_module("const class = 1;").is_err());
        assert!(parse_module("const valid_name = 1;").is_ok());
    }

    #[test]
    fn module_parser_tracks_named_default_function_binding() {
        let named = parse_module("export default function namedDefault() { return 1; }").unwrap();

        assert_eq!(named.local_bindings(), &["namedDefault".to_owned()]);
        assert_eq!(named.exports().len(), 1);
        assert_eq!(
            named.exports()[0].local_name.as_deref(),
            Some("namedDefault")
        );

        let anonymous = parse_module("export default function() { return 2; }").unwrap();

        assert!(anonymous.local_bindings().is_empty());
        assert_eq!(anonymous.exports()[0].local_name, None);
    }

    #[test]
    fn module_parser_preserves_source_and_accepts_regular_statements() {
        let source = "const answer = 42; function getAnswer() { return answer; }";
        let parsed = parse_module(source).unwrap();

        assert_eq!(parsed.source(), source);
        assert!(parsed.imports().is_empty());
        assert!(parsed.exports().is_empty());
    }

    #[test]
    fn module_evaluation_has_isolated_scope_and_preserves_captured_bindings() {
        let mut runtime = Runtime::new();

        runtime.evaluate("let module_callback = 0;").unwrap();

        runtime
            .evaluate_module(
                r#"
                let module_value = 40;
                const module_constant = 2;
                module_callback = function() {
                    return module_value + module_constant;
                };
                "#,
            )
            .unwrap();

        assert!(matches!(
            runtime.evaluate("module_value"),
            Err(JsError::Reference(_))
        ));
        assert!(matches!(
            runtime.evaluate("module_constant"),
            Err(JsError::Reference(_))
        ));

        assert_eq!(
            runtime.evaluate("module_callback()").unwrap(),
            Value::Number(42.0)
        );

        // A later module gets a fresh scope and cannot change the
        // bindings captured by the earlier module's closure.
        runtime.evaluate_module("let module_value = 100;").unwrap();

        assert_eq!(
            runtime.evaluate("module_callback()").unwrap(),
            Value::Number(42.0)
        );
    }

    #[test]
    fn module_scope_is_restored_after_execution_errors() {
        let mut runtime = Runtime::new();

        assert!(
            runtime
                .evaluate_module("let temporary_module_binding = 1; missing_module_function();")
                .is_err()
        );

        // The previous module scope was removed even though execution failed.
        assert!(
            runtime
                .evaluate_module("let temporary_module_binding = 2;")
                .is_ok()
        );

        assert!(matches!(
            runtime.evaluate("temporary_module_binding"),
            Err(JsError::Reference(_))
        ));
    }

    #[test]
    fn evaluates_arithmetic_and_precedence() {
        let mut runtime = Runtime::new();

        assert_eq!(runtime.evaluate("1 + 2 * 3").unwrap(), Value::Number(7.0));
    }

    #[test]
    fn supports_variables_and_assignment() {
        let mut runtime = Runtime::new();

        runtime
            .evaluate("let count = 2; count = count + 3;")
            .unwrap();

        assert_eq!(runtime.get_global("count"), Some(Value::Number(5.0)));
    }

    #[test]
    fn enforces_const_bindings() {
        let mut runtime = Runtime::new();

        runtime.evaluate("const answer = 42;").unwrap();

        assert!(matches!(
            runtime.evaluate("answer = 10;"),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn handles_if_and_while() {
        let mut runtime = Runtime::new();

        runtime
            .evaluate(
                "let n = 0; \
                 while (n < 5) { n = n + 1; } \
                 if (n == 5) { n = 10; }",
            )
            .unwrap();

        assert_eq!(runtime.get_global("n"), Some(Value::Number(10.0)));
    }

    #[test]
    fn preserves_globals_between_evaluations() {
        let mut runtime = Runtime::new();

        runtime.evaluate("let x = 12;").unwrap();
        runtime.evaluate("x = x * 2;").unwrap();

        assert_eq!(runtime.get_global("x"), Some(Value::Number(24.0)));
    }

    #[test]
    fn enforces_instruction_budget() {
        let mut runtime = Runtime::new().with_instruction_limit(20);

        assert!(matches!(
            runtime.evaluate("while (true) { 1; }"),
            Err(JsError::LimitExceeded(_))
        ));
    }

    #[test]
    fn rejects_unknown_variables() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate("missing + 1"),
            Err(JsError::Reference(_))
        ));
    }

    #[test]
    fn named_function_expressions_support_recursion_without_global_leaks() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "let recurse = function innerName(n) { \
                 if (n == 0) { return 1; } \
                 return innerName(n - 1); \
                 }; recurse(5)",
            )
            .unwrap();

        assert_eq!(result, Value::Number(1.0));
        assert!(runtime.get_global("recurse").is_some());
        assert!(runtime.get_global("innerName").is_none());
    }

    #[test]
    fn supports_anonymous_function_expressions_and_closures() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "let offset = 10; \
                 let callback = function(value) { return value + offset; }; \
                 callback(32)",
            )
            .unwrap();

        assert_eq!(result, Value::Number(42.0));
    }

    #[test]
    fn supports_anonymous_function_expressions_as_arguments() {
        let mut runtime = Runtime::new();

        runtime
            .register_native_function_with_context("invoke", |arguments, context| {
                let callback = arguments
                    .first()
                    .cloned()
                    .ok_or_else(|| JsError::Type("missing callback".into()))?;
                context.call_value(callback, vec![Value::Number(21.0)])
            })
            .unwrap();

        let result = runtime
            .evaluate("invoke(function(value) { return value * 2; })")
            .unwrap();

        assert_eq!(result, Value::Number(42.0));
    }

    #[test]
    fn supports_function_parameters_and_return_values() {
        let mut runtime = Runtime::new();

        runtime
            .evaluate(
                "function add(a, b) { return a + b; } \
                 let result = add(10, 32);",
            )
            .unwrap();

        assert_eq!(runtime.get_global("result"), Some(Value::Number(42.0)));
    }

    #[test]
    fn supports_nested_function_calls() {
        let mut runtime = Runtime::new();

        runtime
            .evaluate(
                "function add(a, b) { return a + b; } \
                 function twice(x) { return add(x, x); } \
                 let result = twice(9);",
            )
            .unwrap();

        assert_eq!(runtime.get_global("result"), Some(Value::Number(18.0)));
    }

    #[test]
    fn supports_recursive_functions() {
        let mut runtime = Runtime::new();

        runtime
            .evaluate(
                "function factorial(n) { \
                    if (n <= 1) { return 1; } \
                    return n * factorial(n - 1); \
                 } \
                 let result = factorial(5);",
            )
            .unwrap();

        assert_eq!(runtime.get_global("result"), Some(Value::Number(120.0)));
    }

    #[test]
    fn closures_capture_and_mutate_outer_variables() {
        let mut runtime = Runtime::new();

        runtime
            .evaluate(
                "function makeCounter() { \
                    let count = 0; \
                    function increment() { \
                        count = count + 1; \
                        return count; \
                    } \
                    return increment; \
                 } \
                 let counter = makeCounter(); \
                 let first = counter(); \
                 let second = counter();",
            )
            .unwrap();

        assert_eq!(runtime.get_global("first"), Some(Value::Number(1.0)));
        assert_eq!(runtime.get_global("second"), Some(Value::Number(2.0)));
    }

    #[test]
    fn enforces_call_depth_limit() {
        let mut runtime = Runtime::new().with_call_depth_limit(4);

        assert!(matches!(
            runtime.evaluate("function recurse() { return recurse(); } recurse();"),
            Err(JsError::LimitExceeded("call depth"))
        ));
    }

    #[test]
    fn return_outside_function_is_rejected() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate("return 42;"),
            Err(JsError::Syntax(_))
        ));
    }

    #[test]
    fn function_without_return_produces_undefined() {
        let mut runtime = Runtime::new();

        runtime
            .evaluate("function noop() { let x = 1; } let result = noop();")
            .unwrap();

        assert_eq!(runtime.get_global("result"), Some(Value::Undefined));
    }

    #[test]
    fn functions_are_values_and_non_functions_are_not_callable() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate("let x = 4; x();"),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn supports_object_literals_and_property_access() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate("let profile = { name: 'Katz', level: 2 }; profile.name")
            .unwrap();

        assert_eq!(result, Value::String("Katz".into()));
        assert_eq!(
            runtime.evaluate("profile.level").unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn supports_nested_and_computed_object_properties() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "let key = 'score'; \
                 let app = { user: { score: 7 }, items: [3, 5] }; \
                 app.user[key] + app.items[1]",
            )
            .unwrap();

        assert_eq!(result, Value::Number(12.0));
    }

    #[test]
    fn supports_object_property_mutation_and_aliasing() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "let first = { name: 'before' }; \
                 let second = first; \
                 second.name = 'after'; \
                 first.name",
            )
            .unwrap();

        assert_eq!(result, Value::String("after".into()));
    }

    #[test]
    fn supports_array_literals_indexing_and_length() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate("let values = [10, 20, 30]; values[1] + values.length")
            .unwrap();

        assert_eq!(result, Value::Number(23.0));
    }

    #[test]
    fn supports_array_push_and_pop() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "let values = []; \
                 let newLength = values.push(4, 5, 6); \
                 let removed = values.pop(); \
                 newLength + removed + values.length",
            )
            .unwrap();

        assert_eq!(result, Value::Number(11.0));
        assert_eq!(
            runtime.evaluate("values[0] + values[1]").unwrap(),
            Value::Number(9.0)
        );
    }

    #[test]
    fn supports_array_mutation_through_aliases_and_const_bindings() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "const values = [1]; \
                 let alias = values; \
                 alias[0] = 9; \
                 values.push(10); \
                 values[0] + values[1]",
            )
            .unwrap();

        assert_eq!(result, Value::Number(19.0));
    }

    #[test]
    fn supports_array_length_changes_and_sparse_indices() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "let values = [1, 2, 3]; \
                 values.length = 2; \
                 values[4] = 9; \
                 values.length",
            )
            .unwrap();

        assert_eq!(result, Value::Number(5.0));
        assert_eq!(
            runtime.evaluate("values[2] == undefined").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(runtime.evaluate("values[4]").unwrap(), Value::Number(9.0));
    }

    #[test]
    fn objects_and_arrays_use_reference_identity() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "let object = {}; \
                 let sameObject = object; \
                 let otherObject = {}; \
                 let array = []; \
                 let sameArray = array; \
                 (object == sameObject) && \
                 (object != otherObject) && \
                 (array == sameArray)",
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn supports_custom_array_properties() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "let values = [2]; \
                 values.label = 'scores'; \
                 values.label + values[0]",
            )
            .unwrap();

        assert_eq!(result, Value::String("scores2".into()));
    }

    #[test]
    fn property_access_on_null_is_rejected() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate("let value = null; value.name"),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn assigning_properties_to_primitives_is_rejected() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate("let value = 5; value.name = 'test';"),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn restores_function_context_after_native_error() {
        let mut runtime = Runtime::new().with_call_depth_limit(1);
        runtime
            .register_native_function("reject", |_arguments| {
                Err(JsError::Type("host operation rejected".into()))
            })
            .unwrap();

        runtime
            .evaluate(
                r#"function outer() { { let privateValue = 1; reject(); } }
                   function safe() { return 42; }"#,
            )
            .unwrap();

        assert!(matches!(runtime.evaluate("outer()"), Err(JsError::Type(_))));
        assert_eq!(runtime.get_global("privateValue"), None);
        assert_eq!(runtime.evaluate("safe()").unwrap(), Value::Number(42.0));
    }

    #[test]
    fn restores_function_context_after_parameter_binding_limit() {
        let mut runtime = Runtime::new().with_binding_limit(2);
        runtime
            .evaluate("function pair(a, b) { return a + b; }")
            .unwrap();

        assert!(matches!(
            runtime.evaluate("pair(1, 2)"),
            Err(JsError::LimitExceeded("bindings per scope"))
        ));

        assert_eq!(
            runtime
                .evaluate("let recovered = 40; recovered + 2")
                .unwrap(),
            Value::Number(42.0)
        );
    }

    #[test]
    fn restores_call_depth_after_recursion_limit() {
        let mut runtime = Runtime::new().with_call_depth_limit(4);
        runtime
            .evaluate(
                r#"function recurse() { return recurse(); }
                   function safe() { return 42; }"#,
            )
            .unwrap();

        assert!(matches!(
            runtime.evaluate("recurse()"),
            Err(JsError::LimitExceeded("call depth"))
        ));
        assert_eq!(runtime.evaluate("safe()").unwrap(), Value::Number(42.0));
    }

    #[test]
    fn enforces_scope_depth_and_recovers_after_limit_error() {
        let mut runtime = Runtime::new().with_scope_depth_limit(2);

        assert!(matches!(
            runtime.evaluate("{{{ 1; }}}"),
            Err(JsError::LimitExceeded("scope depth"))
        ));

        assert_eq!(runtime.evaluate("40 + 2").unwrap(), Value::Number(42.0));
    }

    #[test]
    fn enforces_binding_limit_per_scope() {
        let mut runtime = Runtime::new().with_binding_limit(2);

        assert!(matches!(
            runtime.evaluate("let first = 1; let second = 2; let third = 3;"),
            Err(JsError::LimitExceeded("bindings per scope"))
        ));

        assert_eq!(
            runtime.evaluate("first + second").unwrap(),
            Value::Number(3.0)
        );
    }

    #[test]
    fn enforces_object_and_array_property_limits() {
        let mut runtime = Runtime::new().with_object_property_limit(1);
        runtime
            .evaluate("let object = { first: 1 }; let values = [];")
            .unwrap();

        assert!(matches!(
            runtime.evaluate("object.second = 2"),
            Err(JsError::LimitExceeded("object properties"))
        ));
        assert!(matches!(
            runtime.evaluate("values.label = 'items'; values.extra = 1"),
            Err(JsError::LimitExceeded("object properties"))
        ));

        assert_eq!(
            runtime.evaluate("object.first").unwrap(),
            Value::Number(1.0)
        );
    }

    #[test]
    fn exposes_only_explicitly_registered_native_capabilities() {
        use std::cell::Cell;
        use std::rc::Rc;

        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate("hostAdd(20, 22)"),
            Err(JsError::Reference(_))
        ));

        let calls = Rc::new(Cell::new(0));
        let observed_calls = calls.clone();

        runtime
            .register_native_function("hostAdd", move |arguments| {
                observed_calls.set(observed_calls.get() + 1);

                let left = arguments
                    .first()
                    .ok_or_else(|| JsError::Type("missing first argument".into()))?
                    .to_number();
                let right = arguments
                    .get(1)
                    .ok_or_else(|| JsError::Type("missing second argument".into()))?
                    .to_number();

                Ok(Value::Number(left + right))
            })
            .unwrap();

        assert_eq!(
            runtime.evaluate("hostAdd(20, 22)").unwrap(),
            Value::Number(42.0)
        );
        assert_eq!(calls.get(), 1);

        assert!(matches!(
            runtime.evaluate("hostAdd = 0"),
            Err(JsError::Type(_))
        ));

        assert!(matches!(
            runtime.register_native_function("let", |_arguments| Ok(Value::Undefined)),
            Err(JsError::Syntax(_))
        ));
    }

    #[test]
    fn plain_object_own_properties_can_be_read_by_host_integrations() {
        let mut runtime = Runtime::new();
        let options = runtime
            .evaluate("({ capture: true, once: false })")
            .unwrap();

        assert_eq!(
            options.get_own_property("capture"),
            Some(Value::Boolean(true))
        );
        assert_eq!(
            options.get_own_property("once"),
            Some(Value::Boolean(false))
        );
        assert_eq!(options.get_own_property("missing"), None);
        assert_eq!(Value::Null.get_own_property("capture"), None);
    }

    #[test]
    fn context_aware_host_callback_can_invoke_javascript_functions() {
        let mut runtime = Runtime::new();

        runtime
            .register_native_function_with_context("invoke", |arguments, context| {
                let callback = arguments
                    .first()
                    .cloned()
                    .ok_or_else(|| JsError::Type("missing callback".into()))?;
                let value = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                context.call_value(callback, vec![value])
            })
            .unwrap();

        let result = runtime
            .evaluate("function double(value) { return value * 2; } invoke(double, 21)")
            .unwrap();

        assert_eq!(result, Value::Number(42.0));
    }

    #[test]
    fn context_script_evaluation_uses_global_scope() {
        let mut runtime = Runtime::new();
        runtime.evaluate("let sharedValue = 40;").unwrap();

        runtime
            .register_native_function_with_context("runScript", |_arguments, context| {
                context.evaluate_script("sharedValue + 2")
            })
            .unwrap();

        let result = runtime
            .evaluate(
                "function caller() {                     let sharedValue = 100;                     return runScript();                  }                  caller()",
            )
            .unwrap();

        assert_eq!(result, Value::Number(42.0));
    }

    #[test]
    fn context_script_evaluation_restores_caller_scope_after_error() {
        let mut runtime = Runtime::new();

        runtime
            .register_native_function_with_context("runScript", |_arguments, context| {
                assert!(matches!(
                    context.evaluate_script("missingFromDynamicScript"),
                    Err(JsError::Reference(_))
                ));

                context.evaluate_script("1 + 1")
            })
            .unwrap();

        let result = runtime
            .evaluate(
                "function caller() {                     let localValue = 42;                     runScript();                     return localValue;                  }                  caller()",
            )
            .unwrap();

        assert_eq!(result, Value::Number(42.0));
    }

    #[test]
    fn context_script_evaluation_shares_the_active_instruction_budget() {
        let mut runtime = Runtime::new().with_instruction_limit(50);

        runtime
            .register_native_function_with_context("runScript", |_arguments, context| {
                context.evaluate_script("while (true) { 1; }")
            })
            .unwrap();

        assert!(matches!(
            runtime.evaluate("runScript()"),
            Err(JsError::LimitExceeded("instruction count"))
        ));
    }

    #[test]
    fn context_aware_calls_share_the_active_instruction_budget() {
        let mut runtime = Runtime::new().with_instruction_limit(50);

        runtime
            .register_native_function_with_context("invoke", |arguments, context| {
                let callback = arguments
                    .first()
                    .cloned()
                    .ok_or_else(|| JsError::Type("missing callback".into()))?;
                context.call_value(callback, Vec::new())
            })
            .unwrap();

        assert!(matches!(
            runtime.evaluate("function spin() { while (true) { 1; } } invoke(spin)"),
            Err(JsError::LimitExceeded("instruction count"))
        ));
    }

    #[test]
    fn host_objects_support_restricted_property_reads_and_writes() {
        let mut runtime = Runtime::new();
        let host = Rc::new(TestHostObject {
            value: RefCell::new(Value::Number(7.0)),
        });

        runtime.register_host_object("host", host.clone()).unwrap();

        assert_eq!(runtime.evaluate("host.value").unwrap(), Value::Number(7.0));

        runtime.evaluate("host.value = 42").unwrap();
        assert_eq!(*host.value.borrow(), Value::Number(42.0));

        assert_eq!(
            runtime.evaluate("host.add(20, 22)").unwrap(),
            Value::Number(42.0)
        );

        assert_eq!(
            runtime.evaluate("host.unknownProperty").unwrap(),
            Value::Undefined
        );

        assert!(matches!(
            runtime.evaluate("host.other = 1"),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn host_object_global_binding_is_immutable() {
        let mut runtime = Runtime::new();
        let host = Rc::new(TestHostObject {
            value: RefCell::new(Value::Null),
        });

        runtime.register_host_object("host", host).unwrap();

        assert!(matches!(
            runtime.evaluate("host = 42"),
            Err(JsError::Type(_))
        ));

        assert!(matches!(
            runtime.register_host_object(
                "host",
                Rc::new(TestHostObject {
                    value: RefCell::new(Value::Null),
                }),
            ),
            Err(JsError::Syntax(_))
        ));
    }

    #[test]
    fn var_declarations_parse_multiple_bindings_and_optional_initializers() {
        let tokens = super::tokenize("var B = document.body, P, p = 3;").unwrap();
        let mut parser = super::Parser {
            tokens,
            position: 0,
        };

        let statements = parser.parse_program().unwrap();
        assert_eq!(statements.len(), 1);

        match &statements[0] {
            super::Stmt::VarDeclaration(declarations) => {
                assert_eq!(declarations.len(), 3);
                assert_eq!(declarations[0].0, "B");
                assert!(declarations[0].1.is_some());
                assert_eq!(declarations[1].0, "P");
                assert!(declarations[1].1.is_none());
                assert_eq!(declarations[2].0, "p");
                assert!(declarations[2].1.is_some());
            }
            other => panic!("Expected var declaration, got {other:?}"),
        }
    }

    #[test]
    fn arrow_functions_support_identifier_and_parenthesized_parameters() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate("var offset = 4; var add = (x, y) => x + y + offset; add(2, 3);")
            .unwrap();
        assert_eq!(value, Value::Number(9.0));

        let value = runtime
            .evaluate("var twice = x => { return x * 2; }; twice(5);")
            .unwrap();
        assert_eq!(value, Value::Number(10.0));

        let value = runtime.evaluate("var empty = () => 7; empty();").unwrap();
        assert_eq!(value, Value::Number(7.0));
    }

    #[test]
    fn array_spread_expands_arrays_and_strings() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                "var source = [1, 2, 3]; var copy = [0, ...source, 4];                  copy.length === 5 && copy[0] === 0 && copy[3] === 3 && copy[4] === 4;",
            )
            .unwrap();
        assert_eq!(value, Value::Boolean(true));

        let value = runtime
            .evaluate("var letters = [...\"cat\"]; letters[1] === \"a\";")
            .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_some_and_find_execute_arrow_callbacks() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                "var values = [1, 2, 3, 4];                  values.some(x => x === 3) && values.find(x => x > 2) === 3;",
            )
            .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_callback_methods_reject_non_callable_arguments() {
        let mut runtime = Runtime::new();

        assert!(runtime.evaluate("[1, 2].some(3);").is_err());
        assert!(runtime.evaluate("[1, 2].find();").is_err());
    }

    #[test]
    fn string_split_supports_separators_and_empty_separator() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"var parts = "alpha-beta-gamma".split("-");                    parts.length === 3 && parts[1] === "beta" && parts[2] === "gamma";"#,
            )
            .unwrap();
        assert_eq!(value, Value::Boolean(true));

        let value = runtime
            .evaluate(
                r#"var letters = "cat".split("");                    letters.length === 3 && letters[0] === "c" && letters[2] === "t";"#,
            )
            .unwrap();
        assert_eq!(value, Value::Boolean(true));

        let value = runtime
            .evaluate(r#"var whole = "cat".split(); whole.length === 1 && whole[0] === "cat";"#)
            .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }
}
