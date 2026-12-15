use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Clone, Debug)]
pub enum Value {
    Undefined,
    Null,
    Boolean(bool),
    Number(f64),
    String(String),
    Function(Rc<FunctionValue>),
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
            _ => false,
        }
    }
}

impl Value {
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
            Self::Undefined | Self::Function(_) => f64::NAN,
            Self::String(value) => value.trim().parse().unwrap_or(f64::NAN),
        }
    }

    pub fn to_js_string(&self) -> String {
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
        }
    }

    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Boolean(value) => *value,
            Self::Number(value) => *value != 0.0 && !value.is_nan(),
            Self::String(value) => !value.is_empty(),
            Self::Function(_) => true,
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
    LeftBrace,
    RightBrace,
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
    if source.len() > 1024 * 1024 {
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

        let (token, width) = if remaining.starts_with(&['=', '=', '=']) {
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
                '{' => Token::LeftBrace,
                '}' => Token::RightBrace,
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
    Unary(Token, Box<Expr>),
    Binary(Box<Expr>, Token, Box<Expr>),
    Assign(String, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
}

#[derive(Clone, Debug)]
enum Stmt {
    Expression(Expr),
    Declaration(String, Expr, bool),
    Block(Vec<Stmt>),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    While(Expr, Box<Stmt>),
    FunctionDeclaration(String, Vec<String>, Vec<Stmt>),
    Return(Option<Expr>),
}

type BindingRef = Rc<RefCell<Binding>>;

pub struct FunctionValue {
    name: String,
    parameters: Vec<String>,
    body: Vec<Stmt>,
    // Captured scopes share binding cells so closures see later assignments.
    closure: Vec<HashMap<String, BindingRef>>,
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

            if let Expr::Variable(name) = expression {
                return Ok(Expr::Assign(name, Box::new(value)));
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

        while *self.current() == Token::LeftParen {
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

        Ok(expression)
    }

    fn primary(&mut self) -> Result<Expr, JsError> {
        match self.advance() {
            Token::Number(value) => Ok(Expr::Literal(Value::Number(value))),
            Token::String(value) => Ok(Expr::Literal(Value::String(value))),
            Token::True => Ok(Expr::Literal(Value::Boolean(true))),
            Token::False => Ok(Expr::Literal(Value::Boolean(false))),
            Token::Null => Ok(Expr::Literal(Value::Null)),
            Token::Undefined => Ok(Expr::Literal(Value::Undefined)),
            Token::Identifier(name) => Ok(Expr::Variable(name)),

            Token::LeftParen => {
                let expression = self.expression()?;
                self.consume(Token::RightParen)?;
                Ok(expression)
            }

            other => Err(JsError::Syntax(format!("Unexpected token: {other:?}"))),
        }
    }
}

#[derive(Clone, Debug)]
struct Binding {
    value: Value,
    constant: bool,
}

enum Completion {
    Normal(Value),
    Return(Value),
}

pub struct Runtime {
    globals: HashMap<String, BindingRef>,
    // Local scopes are shared by binding cells when closures capture them.
    scopes: Vec<HashMap<String, BindingRef>>,
    instruction_limit: usize,
    call_depth_limit: usize,
    call_depth: usize,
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

    pub fn get_global(&self, name: &str) -> Option<Value> {
        self.globals
            .get(name)
            .map(|binding| binding.borrow().value.clone())
    }

    fn declare(&mut self, name: &str, value: Value, constant: bool) -> Result<(), JsError> {
        let target = if let Some(scope) = self.scopes.last_mut() {
            scope
        } else {
            &mut self.globals
        };

        if target.contains_key(name) {
            return Err(JsError::Syntax(format!(
                "Identifier '{name}' has already been declared"
            )));
        }

        target.insert(
            name.to_owned(),
            Rc::new(RefCell::new(Binding { value, constant })),
        );

        Ok(())
    }

    fn find_binding(&self, name: &str) -> Option<BindingRef> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned())
            .or_else(|| self.globals.get(name).cloned())
    }

    pub fn evaluate(&mut self, source: &str) -> Result<Value, JsError> {
        let tokens = tokenize(source)?;
        let mut parser = Parser {
            tokens,
            position: 0,
        };

        let statements = parser.parse_program()?;
        let mut budget = self.instruction_limit;

        match self.execute_statements(&statements, &mut budget)? {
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
                self.declare(name, value.clone(), *constant)?;
                Ok(Completion::Normal(value))
            }

            Stmt::Block(statements) => {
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

        let previous_scopes = std::mem::replace(&mut self.scopes, function.closure.clone());

        self.scopes.push(HashMap::new());

        // Bind the function's own name to support direct recursion.
        if !function.name.is_empty() {
            let self_value = Value::Function(function.clone());
            self.declare(&function.name, self_value, false)?;
        }

        for (index, parameter) in function.parameters.iter().enumerate() {
            let value = arguments.get(index).cloned().unwrap_or(Value::Undefined);

            // Parameters are mutable bindings in the activation scope.
            let scope = self
                .scopes
                .last_mut()
                .expect("function activation scope exists");

            scope.insert(
                parameter.clone(),
                Rc::new(RefCell::new(Binding {
                    value,
                    constant: false,
                })),
            );
        }

        self.call_depth += 1;
        let result = self.execute_statements(&function.body, budget);
        self.call_depth -= 1;

        self.scopes = previous_scopes;

        match result? {
            Completion::Normal(_) => Ok(Value::Undefined),
            Completion::Return(value) => Ok(value),
        }
    }

    fn eval(&mut self, expression: &Expr, budget: &mut usize) -> Result<Value, JsError> {
        Self::tick(budget)?;

        match expression {
            Expr::Literal(value) => Ok(value.clone()),

            Expr::Variable(name) => self
                .find_binding(name)
                .map(|binding| binding.borrow().value.clone())
                .ok_or_else(|| JsError::Reference(format!("{name} is not defined"))),

            Expr::Assign(name, expression) => {
                let value = self.eval(expression, budget)?;

                let binding = self
                    .find_binding(name)
                    .ok_or_else(|| JsError::Reference(format!("{name} is not defined")))?;

                let mut binding = binding.borrow_mut();

                if binding.constant {
                    return Err(JsError::Type(format!(
                        "Assignment to constant variable '{name}'"
                    )));
                }

                binding.value = value.clone();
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

                let Value::Function(function) = callee else {
                    return Err(JsError::Type("Value is not callable".into()));
                };

                let mut values = Vec::with_capacity(arguments.len());

                for argument in arguments {
                    values.push(self.eval(argument, budget)?);
                }

                self.call_function(function, values, budget)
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

#[cfg(test)]
mod tests {
    use super::{JsError, Runtime, Value};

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
}
